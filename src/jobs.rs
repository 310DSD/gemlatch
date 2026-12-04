//! Bounded background shell jobs with cursor-based, incremental output polling.
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::process::{ProcessOutputChunk, ProcessResult, ProcessStream};

pub const MAX_POLL_WAIT_MS: u64 = 60_000;
const MAX_ACTIVE_JOBS: usize = 4;
const MAX_COMPLETED_JOBS: usize = 64;
const MAX_STREAM_BUFFER_BYTES: usize = 256 * 1024;

#[derive(Default)]
struct StreamBuffer {
    bytes: VecDeque<u8>,
    total: u64,
}

impl StreamBuffer {
    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        if bytes.len() >= MAX_STREAM_BUFFER_BYTES {
            self.bytes.clear();
            self.bytes
                .extend(&bytes[bytes.len() - MAX_STREAM_BUFFER_BYTES..]);
            return;
        }
        let remove = self
            .bytes
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(MAX_STREAM_BUFFER_BYTES);
        self.bytes.drain(..remove);
        self.bytes.extend(bytes);
    }

    fn delta(&self, requested: usize) -> (String, usize, bool) {
        let base = self.total.saturating_sub(self.bytes.len() as u64) as usize;
        let truncated = requested < base;
        let actual = requested.max(base).min(self.total as usize);
        let local = actual.saturating_sub(base).min(self.bytes.len());
        let bytes = self.bytes.iter().skip(local).copied().collect::<Vec<_>>();
        (
            String::from_utf8_lossy(&bytes).into_owned(),
            self.total.min(usize::MAX as u64) as usize,
            truncated,
        )
    }
}

#[derive(Default)]
struct JobState {
    stdout: StreamBuffer,
    stderr: StreamBuffer,
    result: Option<ProcessResult>,
    error: Option<String>,
}

impl JobState {
    fn completed(&self) -> bool {
        self.result.is_some() || self.error.is_some()
    }

    fn push(&mut self, chunk: ProcessOutputChunk) {
        match chunk.stream {
            ProcessStream::Stdout => self.stdout.push(&chunk.bytes),
            ProcessStream::Stderr => self.stderr.push(&chunk.bytes),
        }
    }
}

struct Job {
    cancel: CancellationToken,
    task: JoinHandle<()>,
    state: Arc<Mutex<JobState>>,
    changed: watch::Receiver<u64>,
}

/// Registry for a small number of long-running shell jobs.
pub struct JobRegistry {
    jobs: Mutex<BTreeMap<String, Job>>,
    active: Arc<AtomicUsize>,
    next_id: AtomicU64,
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl JobRegistry {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(BTreeMap::new()),
            active: Arc::new(AtomicUsize::new(0)),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn spawn<F, Fut>(&self, cancel: CancellationToken, task: F) -> io::Result<String>
    where
        F: FnOnce(mpsc::Sender<ProcessOutputChunk>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = io::Result<ProcessResult>> + Send + 'static,
    {
        let mut active = self.active.load(Ordering::Acquire);
        loop {
            if active >= MAX_ACTIVE_JOBS {
                return Err(io::Error::other(
                    "background job limit reached (4 active jobs)",
                ));
            }
            match self.active.compare_exchange_weak(
                active,
                active + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(current) => active = current,
            }
        }
        let id = format!("job-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let state = Arc::new(Mutex::new(JobState::default()));
        let (notify, changed) = watch::channel(0u64);
        let (sender, mut receiver) = mpsc::channel(32);
        let future = task(sender);
        let worker_state = state.clone();
        let active_count = self.active.clone();
        let worker = tokio::spawn(async move {
            tokio::pin!(future);
            let output = loop {
                tokio::select! {
                    result = &mut future => break result,
                    chunk = receiver.recv() => {
                        if let Some(chunk) = chunk {
                            if let Ok(mut state) = worker_state.lock() { state.push(chunk); }
                            notify.send_modify(|version| *version = version.wrapping_add(1));
                        }
                    }
                }
            };
            while let Ok(chunk) = receiver.try_recv() {
                if let Ok(mut state) = worker_state.lock() {
                    state.push(chunk);
                }
            }
            if let Ok(mut state) = worker_state.lock() {
                match output {
                    Ok(result) => state.result = Some(result),
                    Err(error) => state.error = Some(error.to_string()),
                }
            }
            active_count.fetch_sub(1, Ordering::AcqRel);
            notify.send_modify(|version| *version = version.wrapping_add(1));
        });
        let mut jobs = self
            .jobs
            .lock()
            .map_err(|_| io::Error::other("job registry lock poisoned"))?;
        while jobs.len() >= MAX_COMPLETED_JOBS {
            let completed = jobs.iter().find_map(|(id, job)| {
                job.state
                    .lock()
                    .ok()
                    .filter(|state| state.completed())
                    .map(|_| id.clone())
            });
            if let Some(id) = completed {
                jobs.remove(&id);
            } else {
                break;
            }
        }
        jobs.insert(
            id.clone(),
            Job {
                cancel,
                task: worker,
                state,
                changed,
            },
        );
        Ok(id)
    }

    pub fn has_active_jobs(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }
    pub fn active_jobs(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    pub async fn poll(
        &self,
        id: &str,
        stdout_offset: usize,
        stderr_offset: usize,
        wait_ms: u64,
    ) -> io::Result<JobPollResult> {
        self.poll_with_options(id, stdout_offset, stderr_offset, wait_ms, false)
            .await
    }

    pub async fn poll_with_options(
        &self,
        id: &str,
        stdout_offset: usize,
        stderr_offset: usize,
        wait_ms: u64,
        wake_on_output: bool,
    ) -> io::Result<JobPollResult> {
        if wait_ms > MAX_POLL_WAIT_MS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "wait_ms is capped at 60000",
            ));
        }
        let (state, mut changed) = {
            let jobs = self
                .jobs
                .lock()
                .map_err(|_| io::Error::other("job registry lock poisoned"))?;
            let job = jobs
                .get(id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown job_id"))?;
            (job.state.clone(), job.changed.clone())
        };
        if wait_ms > 0 {
            let _ = timeout(Duration::from_millis(wait_ms), async {
                loop {
                    let _ = changed.borrow_and_update();
                    let should_wake = state
                        .lock()
                        .map(|state| {
                            state.completed()
                                || (wake_on_output
                                    && (state.stdout.total > stdout_offset as u64
                                        || state.stderr.total > stderr_offset as u64))
                        })
                        .unwrap_or(true);
                    if should_wake || changed.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        render_poll(id, &state, stdout_offset, stderr_offset)
    }

    pub async fn kill(&self, id: &str) -> io::Result<JobPollResult> {
        let (cancel, state, mut changed) = {
            let jobs = self
                .jobs
                .lock()
                .map_err(|_| io::Error::other("job registry lock poisoned"))?;
            let job = jobs
                .get(id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "unknown job_id"))?;
            (job.cancel.clone(), job.state.clone(), job.changed.clone())
        };
        cancel.cancel();
        let _ = timeout(Duration::from_secs(2), async {
            loop {
                let _ = changed.borrow_and_update();
                if state.lock().map(|state| state.completed()).unwrap_or(true) {
                    break;
                }
                if changed.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        render_poll(id, &state, 0, 0)
    }

    pub fn kill_all(&self) -> usize {
        let Ok(jobs) = self.jobs.lock() else { return 0 };
        let mut count = 0;
        for job in jobs.values() {
            if job
                .state
                .lock()
                .map(|state| !state.completed())
                .unwrap_or(false)
            {
                job.cancel.cancel();
                count += 1;
            }
        }
        count
    }
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        if let Ok(jobs) = self.jobs.get_mut() {
            for job in jobs.values() {
                job.cancel.cancel();
                job.task.abort();
            }
        }
    }
}

fn render_poll(
    id: &str,
    state: &Arc<Mutex<JobState>>,
    stdout_offset: usize,
    stderr_offset: usize,
) -> io::Result<JobPollResult> {
    let state = state
        .lock()
        .map_err(|_| io::Error::other("job state lock poisoned"))?;
    let (stdout, stdout_next, stdout_truncated) = state.stdout.delta(stdout_offset);
    let (stderr, stderr_next, stderr_truncated) = state.stderr.delta(stderr_offset);
    let (status, exit_code, duration_ms, timed_out, cancelled, error) =
        if let Some(result) = &state.result {
            (
                "completed",
                result.exit_code,
                Some(result.duration_ms),
                Some(result.timed_out),
                Some(result.cancelled),
                None,
            )
        } else if let Some(error) = &state.error {
            ("failed", None, None, None, None, Some(error.clone()))
        } else {
            ("running", None, None, None, None, None)
        };
    Ok(JobPollResult {
        job_id: id.to_owned(),
        status,
        stdout,
        stderr,
        stdout_offset: stdout_next,
        stderr_offset: stderr_next,
        stdout_total_bytes: state.stdout.total,
        stderr_total_bytes: state.stderr.total,
        stdout_truncated,
        stderr_truncated,
        exit_code,
        duration_ms,
        error,
        timed_out,
        cancelled,
    })
}

#[derive(Debug, Serialize)]
pub struct JobPollResult {
    pub job_id: String,
    pub status: &'static str,
    pub stdout: String,
    pub stderr: String,
    pub stdout_offset: usize,
    pub stderr_offset: usize,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timed_out: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cancelled: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_result() -> ProcessResult {
        ProcessResult {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 1,
            timed_out: false,
            cancelled: false,
            truncated: false,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_total_bytes: 0,
            stderr_total_bytes: 0,
            stdout_omitted_bytes: 0,
            stderr_omitted_bytes: 0,
        }
    }

    #[tokio::test]
    async fn caps_active_jobs_and_keeps_a_bounded_cursor_buffer() {
        let registry = JobRegistry::new();
        let mut tokens = Vec::new();
        for _ in 0..MAX_ACTIVE_JOBS {
            let token = CancellationToken::new();
            let child = token.clone();
            let id = registry
                .spawn(token.clone(), move |_| async move {
                    child.cancelled().await;
                    Ok(empty_result())
                })
                .unwrap();
            tokens.push((id, token));
        }
        assert_eq!(registry.active_jobs(), MAX_ACTIVE_JOBS);
        assert!(
            registry
                .spawn(CancellationToken::new(), |_| async { Ok(empty_result()) })
                .is_err()
        );
        for (id, token) in tokens {
            token.cancel();
            let _ = registry.poll(&id, 0, 0, 100).await.unwrap();
        }
        assert!(!registry.has_active_jobs());

        let bytes = vec![b'x'; MAX_STREAM_BUFFER_BYTES + 40_000];
        let registry = JobRegistry::new();
        let id = registry
            .spawn(CancellationToken::new(), move |sender| async move {
                sender
                    .send(ProcessOutputChunk {
                        stream: ProcessStream::Stdout,
                        bytes,
                    })
                    .await
                    .unwrap();
                Ok(empty_result())
            })
            .unwrap();
        let result = registry.poll(&id, 0, 0, 100).await.unwrap();
        assert_eq!(result.stdout.len(), MAX_STREAM_BUFFER_BYTES);
        assert_eq!(result.stdout_offset, MAX_STREAM_BUFFER_BYTES + 40_000);
        assert!(result.stdout_truncated);
        assert_eq!(
            result.stdout_total_bytes,
            (MAX_STREAM_BUFFER_BYTES + 40_000) as u64
        );
    }

    #[tokio::test]
    async fn poll_returns_incremental_output_and_kill_cancels_task() {
        let registry = JobRegistry::new();
        let token = CancellationToken::new();
        let child = token.clone();
        let id = registry.spawn(token, move |sender| async move {
            sender.send(ProcessOutputChunk { stream: ProcessStream::Stdout, bytes: b"partial".to_vec() }).await.unwrap();
            tokio::select! {
                _ = child.cancelled() => Ok(ProcessResult {
                    exit_code: None, stdout: "partial".into(), stderr: String::new(), duration_ms: 1,
                    timed_out: false, cancelled: true, truncated: false, stdout_truncated: false,
                    stderr_truncated: false, stdout_total_bytes: 7, stderr_total_bytes: 0,
                    stdout_omitted_bytes: 0, stderr_omitted_bytes: 0,
                }),
                _ = tokio::time::sleep(Duration::from_secs(10)) => unreachable!(),
            }
        }).unwrap();
        assert!(registry.has_active_jobs());
        let first = registry.poll(&id, 0, 0, 100).await.unwrap();
        assert_eq!(first.stdout, "partial");
        assert_eq!(first.status, "running");
        let result = registry.kill(&id).await.unwrap();
        assert_eq!(result.status, "completed");
        assert_eq!(result.cancelled, Some(true));
        assert!(!registry.has_active_jobs());
        let next = registry.poll(&id, 7, 0, 0).await.unwrap();
        assert_eq!(next.stdout, "");
        assert_eq!(next.stdout_offset, 7);
    }
    #[tokio::test]
    async fn poll_suppresses_early_output_wakeups_by_default_and_supports_wake_on_output() {
        let registry = JobRegistry::new();
        let token = CancellationToken::new();
        let child = token.clone();
        let id = registry
            .spawn(token, move |sender| async move {
                sender
                    .send(ProcessOutputChunk {
                        stream: ProcessStream::Stdout,
                        bytes: b"ready".to_vec(),
                    })
                    .await
                    .unwrap();
                child.cancelled().await;
                Ok(empty_result())
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        let start = std::time::Instant::now();
        let quiet = registry.poll(&id, 0, 0, 150).await.unwrap();
        assert!(
            start.elapsed() >= Duration::from_millis(120),
            "default poll must not wake early on partial output: {:?}",
            start.elapsed()
        );
        assert_eq!(quiet.stdout, "ready");
        assert_eq!(quiet.status, "running");

        let streaming = tokio::time::timeout(
            Duration::from_secs(1),
            registry.poll_with_options(&id, 0, 0, 10_000, true),
        )
        .await
        .expect("wake_on_output=true should return immediately when output is available")
        .unwrap();
        assert_eq!(streaming.stdout, "ready");
        assert_eq!(streaming.status, "running");

        let killed = registry.kill(&id).await.unwrap();
        assert_eq!(killed.status, "completed");
    }
}

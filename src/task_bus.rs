use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;
use tokio::sync::watch;

use crate::guard::truncate_utf8;
use crate::sandbox::{SandboxError, SandboxPath};

const TASKS_PATH: &str = ".mcp-trash/tasks.json";
const MAX_TASK_HISTORY: usize = 20;
const MAX_RECENT_TOOLS: usize = 16;
const MAX_REPORT_SUMMARY_BYTES: usize = 8 * 1024;
const MAX_PROMPT_BYTES: usize = 64 * 1024;
pub const DEFAULT_ACCEPTANCE_TIMEOUT_SEC: u64 = 180;
pub const MAX_ACCEPTANCE_TIMEOUT_SEC: u64 = 600;
pub const DEFAULT_MAX_ACCEPTANCE_RETRIES: u32 = 3;
pub const MAX_ACCEPTANCE_RETRIES_LIMIT: u32 = 10;

fn default_acceptance_timeout_sec() -> u64 {
    DEFAULT_ACCEPTANCE_TIMEOUT_SEC
}

fn default_max_acceptance_retries() -> u32 {
    DEFAULT_MAX_ACCEPTANCE_RETRIES
}

#[derive(Debug, Error)]
pub enum TaskBusError {
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("task storage must not be a symbolic link: {0}")]
    UnsafeStorage(PathBuf),
    #[error("an active task is already running: {0}")]
    Conflict(String),
    #[error("task not found: {0}")]
    NotFound(String),
    #[error("invalid task request: {0}")]
    InvalidInput(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Claimed,
    Running,
    Completed,
    Failed,
    NeedsInput,
    CompletedUnreported,
    NeedsHuman,
    Cancelled,
    TimedOut,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Claimed | Self::Running)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportStatus {
    Completed,
    Failed,
    NeedsInput,
}

impl From<ReportStatus> for TaskStatus {
    fn from(value: ReportStatus) -> Self {
        match value {
            ReportStatus::Completed => TaskStatus::Completed,
            ReportStatus::Failed => TaskStatus::Failed,
            ReportStatus::NeedsInput => TaskStatus::NeedsInput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TaskTemplate {
    Recon,
    Build,
    Test,
    Review,
}

impl TaskTemplate {
    pub fn instructions(self) -> &'static str {
        match self {
            Self::Recon => {
                "TEMPLATE [recon]: Strictly read-only (do NOT write files or run mutating commands). Issue independent read-only calls (`workspace_snapshot`, `code_outline`, `find_files`, `code_search`, `batch_read`, `git_diff`, `readonly_exec`) IN PARALLEL in the same turn to minimize steps. Return exact file_path:line_number references, key symbol signatures, call chains, and risk points."
            }
            Self::Build => {
                "TEMPLATE [build]: Issue independent read-only inspections IN PARALLEL first, then batch multi-file edits into `safe_patch` (concurrent `safe_patch` calls also auto-coalesce into one atomic snapshot and deduplicated verify pass). Stay strictly within directory boundaries; do NOT run git commit/push. Ensure acceptance commands pass before submitting and populate risk_points."
            }
            Self::Test => {
                "TEMPLATE [test]: Read target modules IN PARALLEL, then focus on test coverage, edge cases, and deterministic tests. Batch or coalesce test file writes via `safe_patch`; do NOT weaken assertions or alter unrelated production logic."
            }
            Self::Review => {
                "TEMPLATE [review]: Strictly read-only review — fire `git_diff`, `batch_read`, and `code_search` IN PARALLEL in the same turn. Categorize findings as BLOCKER / WARNING / NIT and conclude with APPROVE or CHANGES_REQUESTED."
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCommandResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub output_tail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceAttempt {
    pub attempt: u32,
    pub timestamp: String,
    pub passed: bool,
    pub total_duration_ms: u64,
    pub results: Vec<AcceptanceCommandResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskReport {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub acceptance_passed: Option<bool>,
    pub reported_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRecord {
    pub task_id: String,
    pub mode: String,
    pub status: TaskStatus,
    pub prompt: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default = "default_acceptance_timeout_sec")]
    pub acceptance_timeout_sec: u64,
    #[serde(default = "default_max_acceptance_retries")]
    pub max_acceptance_retries: u32,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    pub created_at: String,
    pub claimed_at: Option<String>,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub report: Option<TaskReport>,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitTaskRequest {
    pub prompt: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub acceptance_commands: Vec<String>,
    #[serde(default)]
    pub acceptance_cwd: Option<String>,
    #[serde(default)]
    pub acceptance_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_acceptance_retries: Option<u32>,
    #[serde(default)]
    pub template: Option<TaskTemplate>,
    #[serde(default)]
    pub context_files: Vec<String>,
    #[serde(default)]
    pub review_feedback: Option<String>,
    #[serde(default)]
    pub base_head: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub batch_index: Option<usize>,
    #[serde(default)]
    pub force: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelTaskRequest {
    #[serde(default)]
    pub abort_inflight: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeTaskRequest {
    pub status: TaskStatus,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
    #[serde(default)]
    pub abort_inflight: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolTrace {
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub timestamp: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpHeartbeat {
    pub in_flight_calls: usize,
    pub total_calls_for_task: u64,
    pub last_tool_name: Option<String>,
    pub last_activity_at: Option<String>,
    pub recent_tools: Vec<ToolTrace>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task: TaskRecord,
    pub mcp_heartbeat: McpHeartbeat,
    pub seq: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct TaskStoreData {
    tasks: Vec<TaskRecord>,
}

struct BusState {
    data: TaskStoreData,
    heartbeat: McpHeartbeat,
    seq: u64,
}

pub struct TaskBus {
    sandbox: SandboxPath,
    state: Mutex<BusState>,
    notify_tx: watch::Sender<u64>,
}

impl TaskBus {
    pub fn load(root: impl AsRef<Path>) -> Result<Self, TaskBusError> {
        let sandbox = SandboxPath::new(root)?;
        let path = storage_path(&sandbox)?;
        let mut data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<TaskStoreData>(&bytes)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => TaskStoreData::default(),
            Err(error) => return Err(error.into()),
        };
        let excess = data.tasks.len().saturating_sub(MAX_TASK_HISTORY);
        data.tasks.drain(..excess);
        let initial_seq = data.tasks.iter().map(|task| task.seq).max().unwrap_or(0);
        let (notify_tx, _) = watch::channel(initial_seq);
        Ok(Self {
            sandbox,
            state: Mutex::new(BusState {
                data,
                heartbeat: McpHeartbeat::default(),
                seq: initial_seq,
            }),
            notify_tx,
        })
    }

    pub fn with_unrestricted(mut self, enabled: bool) -> Self {
        self.sandbox = self.sandbox.clone().with_unrestricted(enabled);
        self
    }

    pub fn submit_task(&self, req: SubmitTaskRequest) -> Result<TaskRecord, TaskBusError> {
        if req.prompt.trim().is_empty() {
            return Err(TaskBusError::InvalidInput(
                "prompt must not be empty".into(),
            ));
        }
        for cmd in &req.acceptance_commands {
            if cmd.trim().is_empty() || cmd.contains('\0') {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_commands must not be empty or contain NUL".into(),
                ));
            }
        }
        if let Some(ref cwd) = req.acceptance_cwd {
            crate::shell::resolve_cwd_with_sandbox(&self.sandbox, Some(cwd)).map_err(|err| {
                TaskBusError::InvalidInput(format!("invalid acceptance_cwd '{cwd}': {err}"))
            })?;
        }
        let acceptance_timeout_sec = match req.acceptance_timeout_sec {
            Some(0) => {
                return Err(TaskBusError::InvalidInput(
                    "acceptance_timeout_sec must be between 1 and 600".into(),
                ));
            }
            Some(sec) => sec.min(MAX_ACCEPTANCE_TIMEOUT_SEC),
            None => DEFAULT_ACCEPTANCE_TIMEOUT_SEC,
        };
        let max_acceptance_retries = match req.max_acceptance_retries {
            Some(n) if !(1..=MAX_ACCEPTANCE_RETRIES_LIMIT).contains(&n) => {
                return Err(TaskBusError::InvalidInput(format!(
                    "max_acceptance_retries must be between 1 and {MAX_ACCEPTANCE_RETRIES_LIMIT}"
                )));
            }
            Some(n) => n,
            None => DEFAULT_MAX_ACCEPTANCE_RETRIES,
        };
        let mode = match req.mode.as_deref().unwrap_or("new") {
            "new" => "new".to_owned(),
            "continue" => "continue".to_owned(),
            other => {
                return Err(TaskBusError::InvalidInput(format!(
                    "unsupported mode '{other}'; expected 'new' or 'continue'"
                )));
            }
        };

        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let timestamp = now();
        let mut next_seq = guard.seq;

        if let Some(active) = next_data
            .tasks
            .iter_mut()
            .rev()
            .find(|task| !task.status.is_terminal())
        {
            if !req.force {
                return Err(TaskBusError::Conflict(active.task_id.clone()));
            }
            next_seq = next_seq.saturating_add(1);
            active.status = TaskStatus::Cancelled;
            active.updated_at = timestamp.clone();
            active.completed_at = Some(timestamp.clone());
            active.seq = next_seq;
        }

        next_seq = next_seq.saturating_add(1);
        let record = TaskRecord {
            task_id: generate_task_id(),
            mode,
            status: TaskStatus::Pending,
            prompt: truncate_utf8(&req.prompt, MAX_PROMPT_BYTES, "\n[prompt truncated]"),
            constraints: req.constraints,
            acceptance_criteria: req.acceptance_criteria,
            acceptance_commands: req.acceptance_commands,
            acceptance_cwd: req.acceptance_cwd,
            acceptance_timeout_sec,
            max_acceptance_retries,
            acceptance_attempts: 0,
            acceptance_history: Vec::new(),
            template: req.template,
            context_files: req.context_files,
            review_feedback: req.review_feedback,
            base_head: req.base_head,
            batch_id: req.batch_id,
            batch_index: req.batch_index,
            created_at: timestamp.clone(),
            claimed_at: None,
            updated_at: timestamp,
            completed_at: None,
            report: None,
            seq: next_seq,
        };
        next_data.tasks.push(record.clone());
        let excess = next_data.tasks.len().saturating_sub(MAX_TASK_HISTORY);
        next_data.tasks.drain(..excess);

        persist_store(&self.sandbox, &next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        guard.heartbeat.total_calls_for_task = 0;
        guard.heartbeat.last_tool_name = None;
        guard.heartbeat.last_activity_at = None;
        guard.heartbeat.recent_tools.clear();
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }
    pub fn claim_pending_task(
        &self,
        task_id: Option<&str>,
    ) -> Result<Option<TaskRecord>, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = match task_id {
            Some(id) => next_data
                .tasks
                .iter()
                .rposition(|task| task.task_id == id && !task.status.is_terminal()),
            None => next_data
                .tasks
                .iter()
                .rposition(|task| !task.status.is_terminal()),
        };
        let Some(index) = index else {
            return Ok(None);
        };
        let mut changed = false;
        let mut next_seq = guard.seq;
        if next_data.tasks[index].status == TaskStatus::Pending {
            let timestamp = now();
            next_seq = next_seq.saturating_add(1);
            let task = &mut next_data.tasks[index];
            task.status = TaskStatus::Claimed;
            task.claimed_at = Some(timestamp.clone());
            task.updated_at = timestamp;
            task.seq = next_seq;
            changed = true;
        }
        let record = next_data.tasks[index].clone();
        if changed {
            persist_store(&self.sandbox, &next_data)?;
            guard.data = next_data;
            guard.seq = next_seq;
            let _ = self.notify_tx.send(next_seq);
        }
        Ok(Some(record))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn report_task_done(
        &self,
        task_id: &str,
        status: ReportStatus,
        summary: String,
        changed_files: Vec<String>,
        verification: Option<String>,
        blockers: Vec<String>,
        questions: Vec<String>,
        risk_points: Vec<String>,
        acceptance_passed: Option<bool>,
    ) -> Result<TaskRecord, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let target_status: TaskStatus = status.into();
        let current = next_data.tasks[index].status;
        if current == target_status {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = target_status;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status,
            summary: truncate_utf8(&summary, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]"),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed,
            reported_at: timestamp,
        });
        let record = task.clone();
        persist_store(&self.sandbox, &next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_acceptance_pass_and_complete(
        &self,
        task_id: &str,
        total_duration_ms: u64,
        results: Vec<AcceptanceCommandResult>,
        summary: String,
        changed_files: Vec<String>,
        verification: Option<String>,
        blockers: Vec<String>,
        questions: Vec<String>,
        risk_points: Vec<String>,
    ) -> Result<TaskRecord, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current == TaskStatus::Completed {
            return Ok(next_data.tasks[index].clone());
        }
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: task.acceptance_attempts,
            timestamp: timestamp.clone(),
            passed: true,
            total_duration_ms,
            results,
        });
        task.status = TaskStatus::Completed;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        task.report = Some(TaskReport {
            status: ReportStatus::Completed,
            summary: truncate_utf8(&summary, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]"),
            changed_files,
            verification,
            blockers,
            questions,
            risk_points,
            acceptance_passed: Some(true),
            reported_at: timestamp,
        });
        let record = task.clone();
        persist_store(&self.sandbox, &next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_acceptance_failure(
        &self,
        task_id: &str,
        total_duration_ms: u64,
        results: Vec<AcceptanceCommandResult>,
        summary: String,
        changed_files: Vec<String>,
        verification: Option<String>,
        mut blockers: Vec<String>,
        questions: Vec<String>,
        risk_points: Vec<String>,
    ) -> Result<(TaskRecord, bool, u32), TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        let current = next_data.tasks[index].status;
        if current.is_terminal() {
            return Err(TaskBusError::Conflict(format!(
                "task {task_id} is already finalized with status {current:?}"
            )));
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.acceptance_attempts = task.acceptance_attempts.saturating_add(1);
        let attempt_num = task.acceptance_attempts;
        let exhausted = attempt_num >= task.max_acceptance_retries;
        let failed_summary: Vec<String> = results
            .iter()
            .filter(|r| !r.passed)
            .map(|r| {
                if r.timed_out {
                    format!("{} (timed out after {}ms)", r.command, r.duration_ms)
                } else {
                    format!("{} (exit={:?})", r.command, r.exit_code)
                }
            })
            .collect();
        task.acceptance_history.push(AcceptanceAttempt {
            attempt: attempt_num,
            timestamp: timestamp.clone(),
            passed: false,
            total_duration_ms,
            results,
        });
        task.updated_at = timestamp.clone();
        task.seq = next_seq;
        if exhausted {
            task.status = TaskStatus::Failed;
            task.completed_at = Some(timestamp.clone());
            blockers.push(format!(
                "Acceptance gate failed {attempt_num}/{} times: {}",
                task.max_acceptance_retries,
                failed_summary.join("; ")
            ));
            task.report = Some(TaskReport {
                status: ReportStatus::Failed,
                summary: truncate_utf8(&summary, MAX_REPORT_SUMMARY_BYTES, "\n[summary truncated]"),
                changed_files,
                verification,
                blockers,
                questions,
                risk_points,
                acceptance_passed: Some(false),
                reported_at: timestamp,
            });
        } else if task.status != TaskStatus::Running {
            task.status = TaskStatus::Running;
        }
        let record = task.clone();
        persist_store(&self.sandbox, &next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok((record, exhausted, attempt_num))
    }

    pub fn cancel_task(&self, task_id: &str) -> Result<TaskRecord, TaskBusError> {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        if next_data.tasks[index].status.is_terminal() {
            return Ok(next_data.tasks[index].clone());
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = TaskStatus::Cancelled;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp);
        task.seq = next_seq;
        let record = task.clone();
        persist_store(&self.sandbox, &next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn finalize_task(
        &self,
        task_id: &str,
        req: FinalizeTaskRequest,
    ) -> Result<TaskRecord, TaskBusError> {
        if !req.status.is_terminal() {
            return Err(TaskBusError::InvalidInput(format!(
                "finalize status must be terminal, got {:?}",
                req.status
            )));
        }
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let mut next_data = guard.data.clone();
        let index = next_data
            .tasks
            .iter()
            .rposition(|task| task.task_id == task_id)
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        if next_data.tasks[index].status.is_terminal() {
            return Ok(next_data.tasks[index].clone());
        }
        let timestamp = now();
        let next_seq = guard.seq.saturating_add(1);
        let task = &mut next_data.tasks[index];
        task.status = req.status;
        task.updated_at = timestamp.clone();
        task.completed_at = Some(timestamp.clone());
        task.seq = next_seq;
        if req.summary.is_some()
            || !req.changed_files.is_empty()
            || req.verification.is_some()
            || !req.blockers.is_empty()
            || !req.questions.is_empty()
        {
            let report_status = match req.status {
                TaskStatus::Completed | TaskStatus::CompletedUnreported => ReportStatus::Completed,
                TaskStatus::NeedsInput => ReportStatus::NeedsInput,
                _ => ReportStatus::Failed,
            };
            task.report = Some(TaskReport {
                status: report_status,
                summary: truncate_utf8(
                    req.summary.as_deref().unwrap_or(""),
                    MAX_REPORT_SUMMARY_BYTES,
                    "
[summary truncated]",
                ),
                changed_files: req.changed_files,
                verification: req.verification,
                blockers: req.blockers,
                questions: req.questions,
                risk_points: req.risk_points,
                acceptance_passed: None,
                reported_at: timestamp,
            });
        }
        let record = task.clone();
        persist_store(&self.sandbox, &next_data)?;
        guard.data = next_data;
        guard.seq = next_seq;
        let _ = self.notify_tx.send(next_seq);
        Ok(record)
    }

    pub fn get_task(&self, task_id: &str) -> Result<TaskSnapshot, TaskBusError> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| task.task_id == task_id)
            .cloned()
            .ok_or_else(|| TaskBusError::NotFound(task_id.to_owned()))?;
        Ok(TaskSnapshot {
            task,
            mcp_heartbeat: guard.heartbeat.clone(),
            seq: guard.seq,
        })
    }

    pub fn latest_task(&self) -> Option<TaskSnapshot> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        let task = guard.data.tasks.last().cloned()?;
        Some(TaskSnapshot {
            task,
            mcp_heartbeat: guard.heartbeat.clone(),
            seq: guard.seq,
        })
    }

    pub async fn wait_for_change(
        &self,
        task_id: &str,
        after_seq: u64,
        timeout: Duration,
    ) -> Result<TaskSnapshot, TaskBusError> {
        let mut rx = self.notify_tx.subscribe();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snapshot = self.get_task(task_id)?;
            if snapshot.task.status.is_terminal() || snapshot.seq > after_seq {
                return Ok(snapshot);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(snapshot);
            }
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => continue,
                Ok(Err(_)) | Err(_) => return self.get_task(task_id),
            }
        }
    }

    pub fn on_tool_start(&self, tool_name: &str) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let timestamp = now();
        guard.heartbeat.in_flight_calls = guard.heartbeat.in_flight_calls.saturating_add(1);
        guard.heartbeat.last_tool_name = Some(tool_name.to_owned());
        guard.heartbeat.last_activity_at = Some(timestamp.clone());
        let mut should_notify = false;
        if let Some(index) = guard
            .data
            .tasks
            .iter()
            .rposition(|task| !task.status.is_terminal())
        {
            guard.heartbeat.total_calls_for_task =
                guard.heartbeat.total_calls_for_task.saturating_add(1);
            if guard.data.tasks[index].status == TaskStatus::Claimed
                && tool_name != "get_pending_task"
                && tool_name != "report_task_done"
            {
                let next_seq = guard.seq.saturating_add(1);
                let active = &mut guard.data.tasks[index];
                active.status = TaskStatus::Running;
                active.updated_at = timestamp;
                active.seq = next_seq;
                guard.seq = next_seq;
                // Avoid sync fsync under std::sync::Mutex on Tokio async worker threads.
                should_notify = true;
            }
        }
        if should_notify {
            let _ = self.notify_tx.send(guard.seq);
        }
    }

    pub fn on_tool_finish(&self, tool_name: &str, ok: bool, duration_ms: u64) {
        let mut guard = self.state.lock().expect("task bus mutex poisoned");
        let timestamp = now();
        guard.heartbeat.in_flight_calls = guard.heartbeat.in_flight_calls.saturating_sub(1);
        guard.heartbeat.last_tool_name = Some(tool_name.to_owned());
        guard.heartbeat.last_activity_at = Some(timestamp.clone());
        guard.heartbeat.recent_tools.push(ToolTrace {
            tool: tool_name.to_owned(),
            ok,
            duration_ms,
            timestamp,
        });
        let excess = guard
            .heartbeat
            .recent_tools
            .len()
            .saturating_sub(MAX_RECENT_TOOLS);
        guard.heartbeat.recent_tools.drain(..excess);
    }

    pub fn active_task_id(&self) -> Option<String> {
        let guard = self.state.lock().expect("task bus mutex poisoned");
        guard
            .data
            .tasks
            .iter()
            .rev()
            .find(|task| !task.status.is_terminal())
            .map(|task| task.task_id.clone())
    }

    pub fn in_flight_calls(&self) -> usize {
        self.state
            .lock()
            .expect("task bus mutex poisoned")
            .heartbeat
            .in_flight_calls
    }
}
fn storage_path(sandbox: &SandboxPath) -> Result<PathBuf, TaskBusError> {
    for path in [
        sandbox.root().join(".mcp-trash"),
        sandbox.root().join(TASKS_PATH),
    ] {
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(TaskBusError::UnsafeStorage(path));
        }
    }
    Ok(sandbox.resolve_for_write(TASKS_PATH)?)
}

fn persist_store(sandbox: &SandboxPath, data: &TaskStoreData) -> Result<(), TaskBusError> {
    let path = storage_path(sandbox)?;
    let parent = path.parent().expect("tasks path has a parent");
    fs::create_dir_all(parent)?;
    let path = storage_path(sandbox)?;
    let mut temporary = NamedTempFile::new_in(path.parent().expect("tasks parent"))?;
    temporary.write_all(&serde_json::to_vec_pretty(data)?)?;
    temporary.as_file().sync_all()?;
    if storage_path(sandbox)? != path {
        return Err(TaskBusError::UnsafeStorage(path));
    }
    temporary.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

fn generate_task_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "task_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn sample_req(prompt: &str, force: bool) -> SubmitTaskRequest {
        SubmitTaskRequest {
            prompt: prompt.into(),
            mode: None,
            constraints: vec!["no unwrap".into()],
            acceptance_criteria: vec!["cargo test passes".into()],
            acceptance_commands: vec![],
            acceptance_cwd: None,
            acceptance_timeout_sec: None,
            max_acceptance_retries: None,
            template: None,
            context_files: vec!["src/main.rs".into()],
            review_feedback: None,
            base_head: Some("abc1234".into()),
            batch_id: None,
            batch_index: None,
            force,
        }
    }

    #[tokio::test]
    async fn submit_claim_report_wakes_waiter_immediately() {
        let temp = tempdir().unwrap();
        let bus = Arc::new(TaskBus::load(temp.path()).unwrap());
        let created = bus
            .submit_task(sample_req("Implement feature", false))
            .unwrap();
        assert_eq!(created.status, TaskStatus::Pending);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(created.task_id.as_str())
        );

        let claimed = bus
            .claim_pending_task(Some(&created.task_id))
            .unwrap()
            .unwrap();
        assert_eq!(claimed.status, TaskStatus::Claimed);
        assert!(claimed.claimed_at.is_some());

        let waiter_bus = bus.clone();
        let task_id = created.task_id.clone();
        let seq = claimed.seq;
        let waiter = tokio::spawn(async move {
            waiter_bus
                .wait_for_change(&task_id, seq, Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(20)).await;
        let started = tokio::time::Instant::now();
        bus.report_task_done(
            &created.task_id,
            ReportStatus::Completed,
            "All done".into(),
            vec!["src/lib.rs".into()],
            Some("cargo check ok".into()),
            vec![],
            vec![],
            vec![],
            None,
        )
        .unwrap();

        let snap = waiter.await.unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(snap.task.status, TaskStatus::Completed);
        assert_eq!(snap.task.report.unwrap().summary, "All done");
    }

    #[test]
    fn conflict_and_force_override_work() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let first = bus.submit_task(sample_req("First", false)).unwrap();
        let err = bus.submit_task(sample_req("Second", false)).unwrap_err();
        assert!(matches!(err, TaskBusError::Conflict(id) if id == first.task_id));

        let second = bus.submit_task(sample_req("Second", true)).unwrap();
        assert_ne!(second.task_id, first.task_id);
        let old = bus.get_task(&first.task_id).unwrap();
        assert_eq!(old.task.status, TaskStatus::Cancelled);
        assert_eq!(
            bus.active_task_id().as_deref(),
            Some(second.task_id.as_str())
        );
    }

    #[test]
    fn corrupt_tasks_json_fails_closed() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        fs::write(temp.path().join(TASKS_PATH), "{not-valid-json").unwrap();
        assert!(TaskBus::load(temp.path()).is_err());
        assert_eq!(
            fs::read_to_string(temp.path().join(TASKS_PATH)).unwrap(),
            "{not-valid-json"
        );
    }

    #[test]
    fn heartbeat_tracks_inflight_and_promotes_claimed_to_running() {
        let temp = tempdir().unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let task = bus.submit_task(sample_req("Analyze", false)).unwrap();
        bus.claim_pending_task(None).unwrap();
        bus.on_tool_start("code_search");
        assert_eq!(bus.in_flight_calls(), 1);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.task.status, TaskStatus::Running);
        assert_eq!(snap.mcp_heartbeat.total_calls_for_task, 1);
        bus.on_tool_finish("code_search", true, 42);
        assert_eq!(bus.in_flight_calls(), 0);
        let snap = bus.get_task(&task.task_id).unwrap();
        assert_eq!(snap.mcp_heartbeat.recent_tools.len(), 1);
        assert_eq!(snap.mcp_heartbeat.recent_tools[0].tool, "code_search");
    }

    #[test]
    fn legacy_tasks_json_deserializes_with_serde_defaults() {
        let temp = tempdir().unwrap();
        fs::create_dir_all(temp.path().join(".mcp-trash")).unwrap();
        let legacy = serde_json::json!({
            "tasks": [{
                "task_id": "task_legacy_1",
                "mode": "new",
                "status": "completed",
                "prompt": "Legacy prompt",
                "constraints": [],
                "acceptance_criteria": ["old note"],
                "context_files": [],
                "review_feedback": null,
                "base_head": null,
                "created_at": "2026-01-01T00:00:00Z",
                "claimed_at": null,
                "updated_at": "2026-01-01T00:00:00Z",
                "completed_at": "2026-01-01T00:01:00Z",
                "report": {
                    "status": "completed",
                    "summary": "Done",
                    "changed_files": [],
                    "verification": null,
                    "blockers": [],
                    "questions": [],
                    "reported_at": "2026-01-01T00:01:00Z"
                },
                "seq": 1
            }]
        });
        fs::write(
            temp.path().join(TASKS_PATH),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        let bus = TaskBus::load(temp.path()).unwrap();
        let snap = bus.get_task("task_legacy_1").unwrap();
        assert_eq!(
            snap.task.acceptance_timeout_sec,
            DEFAULT_ACCEPTANCE_TIMEOUT_SEC
        );
        assert_eq!(
            snap.task.max_acceptance_retries,
            DEFAULT_MAX_ACCEPTANCE_RETRIES
        );
        assert!(snap.task.acceptance_commands.is_empty());
        assert!(snap.task.template.is_none());
        let rep = snap.task.report.unwrap();
        assert!(rep.risk_points.is_empty());
        assert!(rep.acceptance_passed.is_none());
    }

    #[test]
    fn acceptance_cwd_validation_enforces_sandbox_and_unrestricted_mode() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        let sub = root.join("sub");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let sandbox_bus = TaskBus::load(&root).unwrap();
        let mut bad_rel = sample_req("bad cwd", false);
        bad_rel.acceptance_cwd = Some("../outside".into());
        assert!(matches!(
            sandbox_bus.submit_task(bad_rel),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut missing = sample_req("missing cwd", false);
        missing.acceptance_cwd = Some("nope".into());
        assert!(matches!(
            sandbox_bus.submit_task(missing),
            Err(TaskBusError::InvalidInput(_))
        ));

        let mut good = sample_req("good cwd", true);
        good.acceptance_cwd = Some("sub".into());
        assert!(sandbox_bus.submit_task(good).is_ok());

        let unrestricted_bus = TaskBus::load(&root).unwrap().with_unrestricted(true);
        let mut abs = sample_req("abs cwd", true);
        abs.acceptance_cwd = Some(outside.display().to_string());
        assert!(unrestricted_bus.submit_task(abs).is_ok());
    }
}

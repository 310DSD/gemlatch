//! Per-turn MCP tool quota soft-landing hints and Chrome CDP auto-relay watcher.
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::cdp::{CdpClient, list_targets};
use crate::gemini_dom::{
    DomSelectors, RELAY_CONTINUE_SENTINEL, has_relay_continue_sentinel, input_is_empty,
    parse_sentinel, probe_page, read_last_reply, send_prompt_quiet,
};

pub const DEFAULT_RELAY_THRESHOLD: u32 = 8;
pub const DEFAULT_MAX_AUTO_RELAYS: u32 = 5;
pub const DEFAULT_CDP_PORT: u16 = 9222;
pub const DEFAULT_CONTINUE_PROMPT: &str = "继续";

const IDLE_TURN_RESET: Duration = Duration::from_secs(300);
const POST_HINT_TURN_RESET: Duration = Duration::from_secs(6);
const RELAY_STREAK_RESET: Duration = Duration::from_secs(900);
const ARMED_WINDOW_DURATION: Duration = Duration::from_secs(300);

pub type ActiveDelegateCheck = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone, Debug)]
pub struct RelayOptions {
    pub threshold: u32,
    pub auto_relay: bool,
    pub cdp_port: u16,
    pub max_auto_relays: u32,
    pub selectors_path: Option<PathBuf>,
}

impl Default for RelayOptions {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_RELAY_THRESHOLD,
            auto_relay: cfg!(not(target_os = "android")),
            cdp_port: DEFAULT_CDP_PORT,
            max_auto_relays: DEFAULT_MAX_AUTO_RELAYS,
            selectors_path: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RelayStatusSnapshot {
    pub enabled: bool,
    pub threshold: u32,
    pub auto_relay: bool,
    pub cdp_port: u16,
    pub max_auto_relays: u32,
    pub in_flight: usize,
    pub calls_in_turn: u32,
    pub consecutive_relays: u32,
    pub total_auto_relays: u64,
    pub armed: bool,
}

struct TrackerState {
    threshold: u32,
    auto_relay: bool,
    cdp_port: u16,
    max_auto_relays: u32,
    in_flight: usize,
    calls_in_turn: u32,
    consecutive_relays: u32,
    total_auto_relays: u64,
    soft_landing_emitted: bool,
    last_finished_at: Option<Instant>,
    armed_until: Option<Instant>,
    armed_epoch: u64,
}

pub struct TurnQuotaTracker {
    state: Mutex<TrackerState>,
    wakeup: Notify,
}

pub struct CallTurnGuard {
    tracker: Arc<TurnQuotaTracker>,
    tool_name: String,
    call_index: u32,
    finished: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReplySig {
    tab_id: String,
    reply_count: usize,
    reply_len: usize,
}

struct MatchedTab {
    sig: ReplySig,
    ws_url: String,
}

struct CandidateTab {
    sig: ReplySig,
    ticks: u8,
}

impl TurnQuotaTracker {
    pub fn new(opts: RelayOptions) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(TrackerState {
                threshold: opts.threshold,
                auto_relay: opts.auto_relay,
                cdp_port: opts.cdp_port,
                max_auto_relays: opts.max_auto_relays,
                in_flight: 0,
                calls_in_turn: 0,
                consecutive_relays: 0,
                total_auto_relays: 0,
                soft_landing_emitted: false,
                last_finished_at: None,
                armed_until: None,
                armed_epoch: 0,
            }),
            wakeup: Notify::new(),
        })
    }

    pub fn begin_call(self: &Arc<Self>, tool_name: &str) -> CallTurnGuard {
        let mut state = self.state.lock().expect("turn quota mutex poisoned");
        let now = Instant::now();
        if state.in_flight == 0
            && let Some(last) = state.last_finished_at
        {
            let elapsed = now.saturating_duration_since(last);
            if elapsed >= RELAY_STREAK_RESET {
                state.calls_in_turn = 0;
                state.soft_landing_emitted = false;
                state.consecutive_relays = 0;
                state.armed_until = None;
            } else if (state.soft_landing_emitted && elapsed >= POST_HINT_TURN_RESET)
                || elapsed >= IDLE_TURN_RESET
            {
                state.calls_in_turn = 0;
                state.soft_landing_emitted = false;
                state.armed_until = None;
            }
        }
        if tool_name == "get_pending_task" {
            state.calls_in_turn = 0;
            state.soft_landing_emitted = false;
            state.consecutive_relays = 0;
            state.armed_until = None;
        }
        state.in_flight = state.in_flight.saturating_add(1);
        state.calls_in_turn = state.calls_in_turn.saturating_add(1);
        let call_index = state.calls_in_turn;
        CallTurnGuard {
            tracker: Arc::clone(self),
            tool_name: tool_name.to_owned(),
            call_index,
            finished: false,
        }
    }

    pub fn reset_for_relay(&self, increment_streak: bool) -> bool {
        let mut state = self.state.lock().expect("turn quota mutex poisoned");
        if increment_streak && state.consecutive_relays >= state.max_auto_relays {
            state.armed_until = None;
            return false;
        }
        state.calls_in_turn = 0;
        state.soft_landing_emitted = false;
        state.armed_until = None;
        if increment_streak {
            state.consecutive_relays = state.consecutive_relays.saturating_add(1);
            state.total_auto_relays = state.total_auto_relays.saturating_add(1);
        } else {
            state.consecutive_relays = 0;
        }
        true
    }

    pub fn rollback_failed_relay(&self) {
        let mut state = self.state.lock().expect("turn quota mutex poisoned");
        state.consecutive_relays = state.consecutive_relays.saturating_sub(1);
        state.total_auto_relays = state.total_auto_relays.saturating_sub(1);
    }

    pub fn disarm(&self) {
        let mut state = self.state.lock().expect("turn quota mutex poisoned");
        state.armed_until = None;
    }

    pub fn snapshot(&self) -> RelayStatusSnapshot {
        let state = self.state.lock().expect("turn quota mutex poisoned");
        let now = Instant::now();
        RelayStatusSnapshot {
            enabled: state.threshold > 0,
            threshold: state.threshold,
            auto_relay: state.auto_relay,
            cdp_port: state.cdp_port,
            max_auto_relays: state.max_auto_relays,
            in_flight: state.in_flight,
            calls_in_turn: state.calls_in_turn,
            consecutive_relays: state.consecutive_relays,
            total_auto_relays: state.total_auto_relays,
            armed: state.armed_until.is_some_and(|until| now < until),
        }
    }

    fn armed_state(&self) -> Option<(u64, Instant, u16)> {
        let mut state = self.state.lock().expect("turn quota mutex poisoned");
        if !state.auto_relay || state.threshold == 0 {
            state.armed_until = None;
            return None;
        }
        let until = state.armed_until?;
        if Instant::now() >= until {
            state.armed_until = None;
            return None;
        }
        Some((state.armed_epoch, until, state.cdp_port))
    }

    fn is_turn_settled(&self, quiet_window: Duration) -> bool {
        let state = self.state.lock().expect("turn quota mutex poisoned");
        state.in_flight == 0
            && state
                .last_finished_at
                .is_none_or(|t| t.elapsed() >= quiet_window)
    }

    fn in_flight(&self) -> usize {
        self.state
            .lock()
            .expect("turn quota mutex poisoned")
            .in_flight
    }

    fn consecutive_relays(&self) -> u32 {
        self.state
            .lock()
            .expect("turn quota mutex poisoned")
            .consecutive_relays
    }
}

impl CallTurnGuard {
    pub fn finish_and_decorate(
        mut self,
        text: String,
        is_err: bool,
        active_task_id: Option<&str>,
    ) -> String {
        self.finished = true;
        let mut wake_watcher = false;
        let notice = {
            let mut state = self
                .tracker
                .state
                .lock()
                .expect("turn quota mutex poisoned");
            state.in_flight = state.in_flight.saturating_sub(1);
            state.last_finished_at = Some(Instant::now());

            let skip_tool = self.tool_name == "report_task_done" && !is_err;
            if state.threshold > 0
                && !skip_tool
                && !state.soft_landing_emitted
                && self.call_index >= state.threshold
            {
                state.soft_landing_emitted = true;
                if state.auto_relay
                    && active_task_id.is_none()
                    && state.consecutive_relays < state.max_auto_relays
                {
                    state.armed_until = Some(Instant::now() + ARMED_WINDOW_DURATION);
                    state.armed_epoch = state.armed_epoch.wrapping_add(1);
                    wake_watcher = true;
                }
                Some(build_quota_notice(
                    self.call_index,
                    state.threshold,
                    state.consecutive_relays,
                    state.max_auto_relays,
                    active_task_id,
                ))
            } else {
                if state.soft_landing_emitted && state.armed_until.is_some() && !skip_tool {
                    state.armed_until = Some(Instant::now() + ARMED_WINDOW_DURATION);
                    wake_watcher = true;
                }
                None
            }
        };
        if wake_watcher {
            self.tracker.wakeup.notify_one();
        }
        match notice {
            Some(notice) => append_quota_notice(text, &notice),
            None => text,
        }
    }
}

impl Drop for CallTurnGuard {
    fn drop(&mut self) {
        if !self.finished
            && let Ok(mut state) = self.tracker.state.lock()
        {
            state.in_flight = state.in_flight.saturating_sub(1);
            state.last_finished_at = Some(Instant::now());
        }
    }
}

fn build_quota_notice(
    call_index: u32,
    threshold: u32,
    consecutive_relays: u32,
    max_auto_relays: u32,
    active_task_id: Option<&str>,
) -> String {
    if consecutive_relays >= max_auto_relays {
        return format!(
            "[GEMLATCH TURN QUOTA NOTICE] Tool call #{call_index} reached the per-turn soft threshold ({threshold}), and the automatic relay cap ({max_auto_relays}) has been reached. Persist your work, summarize progress and remaining steps clearly, and do NOT output {RELAY_CONTINUE_SENTINEL}."
        );
    }
    if let Some(task_id) = active_task_id {
        format!(
            "[GEMLATCH TURN QUOTA NOTICE] Tool call #{call_index} reached the per-turn soft threshold ({threshold}; relay {}/{max_auto_relays}). If task \"{task_id}\" is ALREADY complete, call report_task_done now. If more tool calls are still needed, stop calling tools before hitting the host hard cap, write a concise checkpoint + next action summary, and end your reply with a standalone final line: {RELAY_CONTINUE_SENTINEL}",
            consecutive_relays + 1
        )
    } else {
        format!(
            "[GEMLATCH TURN QUOTA NOTICE] Tool call #{call_index} reached the per-turn soft threshold ({threshold}; relay {}/{max_auto_relays}). If the user's request is ALREADY complete, answer normally and do NOT output any relay marker. If more tool calls are still needed, stop calling tools before hitting the host hard cap, checkpoint your progress + exact next step, and end your reply with a standalone final line: {RELAY_CONTINUE_SENTINEL}",
            consecutive_relays + 1
        )
    }
}

pub fn append_quota_notice(text: String, notice: &str) -> String {
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&text) {
        map.insert(
            "_gemlatch_quota_notice".to_owned(),
            Value::String(notice.to_owned()),
        );
        if let Ok(serialized) = serde_json::to_string(&Value::Object(map)) {
            return serialized;
        }
    }
    format!("{text}\n\n{notice}")
}

#[derive(Clone, Debug)]
pub struct WatcherTimings {
    pub quiet_after_call: Duration,
    pub poll_interval: Duration,
    pub cdp_retry_interval: Duration,
    pub required_stable_ticks: u8,
}

impl Default for WatcherTimings {
    fn default() -> Self {
        Self {
            quiet_after_call: Duration::from_millis(1500),
            poll_interval: Duration::from_millis(1200),
            cdp_retry_interval: Duration::from_millis(3000),
            required_stable_ticks: 3,
        }
    }
}

pub fn spawn_interactive_relay_watcher(
    tracker: Arc<TurnQuotaTracker>,
    has_active_delegate_task: ActiveDelegateCheck,
    selectors_path: Option<PathBuf>,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    spawn_interactive_relay_watcher_with_timings(
        tracker,
        has_active_delegate_task,
        selectors_path,
        WatcherTimings::default(),
        shutdown,
    )
}

pub fn spawn_interactive_relay_watcher_with_timings(
    tracker: Arc<TurnQuotaTracker>,
    has_active_delegate_task: ActiveDelegateCheck,
    selectors_path: Option<PathBuf>,
    timings: WatcherTimings,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let selectors = DomSelectors::load_optional(selectors_path.as_deref()).unwrap_or_default();
        let mut relayed_signatures: VecDeque<ReplySig> = VecDeque::new();

        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tracker.wakeup.notified() => {}
            }

            let Some((mut active_epoch, mut deadline, mut cdp_port)) = tracker.armed_state() else {
                continue;
            };

            let mut stale_tabs: HashSet<ReplySig> = HashSet::new();
            if tracker.in_flight() > 0 {
                collect_already_idle_tabs(cdp_port, &selectors, &mut stale_tabs).await;
            }

            let mut candidate: Option<CandidateTab> = None;

            while Instant::now() < deadline && !shutdown.is_cancelled() {
                match tracker.armed_state() {
                    None => break,
                    Some((epoch, new_deadline, new_port)) => {
                        if epoch != active_epoch {
                            active_epoch = epoch;
                            candidate = None;
                            if tracker.in_flight() > 0 {
                                collect_already_idle_tabs(new_port, &selectors, &mut stale_tabs)
                                    .await;
                            }
                        }
                        deadline = new_deadline;
                        cdp_port = new_port;
                    }
                }

                if has_active_delegate_task() {
                    tracker.disarm();
                    break;
                }

                if !tracker.is_turn_settled(timings.quiet_after_call) {
                    candidate = None;
                    if sleep_or_cancel(&shutdown, timings.poll_interval).await {
                        return;
                    }
                    continue;
                }

                let Ok(targets) = list_targets(cdp_port, Duration::from_millis(1500)).await else {
                    candidate = None;
                    if sleep_or_cancel(&shutdown, timings.cdp_retry_interval).await {
                        return;
                    }
                    continue;
                };

                let mut matched_this_round: Option<MatchedTab> = None;
                for tab in targets {
                    if tab.target_type != "page" || !tab.url.contains("gemini.google.com") {
                        continue;
                    }
                    let Some(ws_url) = tab.web_socket_debugger_url else {
                        continue;
                    };
                    let Ok(cdp) = CdpClient::connect(&ws_url, Duration::from_millis(1500)).await
                    else {
                        continue;
                    };
                    let Ok(probe) = probe_page(&cdp, &selectors).await else {
                        continue;
                    };
                    if probe.login_redirect
                        || probe.captcha_or_rate_limit
                        || probe.approval_card_visible
                        || !probe.input_ready
                        || probe.generating
                        || probe.reply_count == 0
                        || probe.last_reply_len == 0
                    {
                        continue;
                    }
                    let sig = ReplySig {
                        tab_id: tab.id,
                        reply_count: probe.reply_count,
                        reply_len: probe.last_reply_len,
                    };
                    if relayed_signatures.contains(&sig) || stale_tabs.contains(&sig) {
                        continue;
                    }
                    let Ok(reply_text) = read_last_reply(&cdp, &selectors).await else {
                        continue;
                    };
                    if parse_sentinel(&reply_text).is_some()
                        || !has_relay_continue_sentinel(&reply_text)
                    {
                        continue;
                    }
                    if !matches!(input_is_empty(&cdp, &selectors).await, Ok(true)) {
                        continue;
                    }
                    matched_this_round = Some(MatchedTab { sig, ws_url });
                    break;
                }

                if let Some(matched) = matched_this_round {
                    let next_ticks = match &candidate {
                        Some(prev) if prev.sig == matched.sig => prev.ticks.saturating_add(1),
                        _ => 1,
                    };
                    candidate = Some(CandidateTab {
                        sig: matched.sig.clone(),
                        ticks: next_ticks,
                    });

                    if next_ticks >= timings.required_stable_ticks {
                        if has_active_delegate_task()
                            || !tracker.is_turn_settled(timings.quiet_after_call)
                        {
                            candidate = None;
                            continue;
                        }
                        if let Ok(cdp) =
                            CdpClient::connect(&matched.ws_url, Duration::from_millis(1500)).await
                        {
                            if !tracker.reset_for_relay(true) {
                                break;
                            }
                            match send_prompt_quiet(&cdp, &selectors, DEFAULT_CONTINUE_PROMPT).await
                            {
                                Ok(true) => {
                                    let tab_id = matched.sig.tab_id.clone();
                                    if relayed_signatures.len() >= 32 {
                                        relayed_signatures.pop_front();
                                    }
                                    relayed_signatures.push_back(matched.sig);
                                    eprintln!(
                                        "[gemlatch auto-relay] Sent continuation to Gemini Web tab {tab_id} (relay #{})",
                                        tracker.consecutive_relays()
                                    );
                                    break;
                                }
                                _ => {
                                    tracker.rollback_failed_relay();
                                    candidate = None;
                                }
                            }
                        }
                    }
                } else {
                    candidate = None;
                }

                if sleep_or_cancel(&shutdown, timings.poll_interval).await {
                    return;
                }
            }
        }
    })
}

async fn collect_already_idle_tabs(
    cdp_port: u16,
    selectors: &DomSelectors,
    stale: &mut HashSet<ReplySig>,
) {
    let Ok(targets) = list_targets(cdp_port, Duration::from_millis(800)).await else {
        return;
    };
    for tab in targets {
        if tab.target_type != "page" || !tab.url.contains("gemini.google.com") {
            continue;
        }
        let Some(ws_url) = tab.web_socket_debugger_url else {
            continue;
        };
        if let Ok(cdp) = CdpClient::connect(&ws_url, Duration::from_millis(800)).await
            && let Ok(probe) = probe_page(&cdp, selectors).await
            && !probe.generating
            && probe.reply_count > 0
        {
            stale.insert(ReplySig {
                tab_id: tab.id,
                reply_count: probe.reply_count,
                reply_len: probe.last_reply_len,
            });
        }
    }
}

async fn sleep_or_cancel(shutdown: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = shutdown.cancelled() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn quota_notice_preserves_json_objects_and_caps_relays() {
        let tracker = TurnQuotaTracker::new(RelayOptions {
            threshold: 3,
            auto_relay: true,
            cdp_port: 9222,
            max_auto_relays: 1,
            selectors_path: None,
        });

        for i in 1..=2 {
            let g = tracker.begin_call("batch_read");
            let out = g.finish_and_decorate(format!("ok-{i}"), false, None);
            assert_eq!(out, format!("ok-{i}"));
        }

        // 3rd call crosses threshold on JSON output -> valid JSON with _gemlatch_quota_notice.
        let g3 = tracker.begin_call("shell_exec");
        let json_out =
            g3.finish_and_decorate(r#"{"exit_code":0,"stdout":"hi"}"#.into(), false, None);
        let parsed: Value = serde_json::from_str(&json_out).expect("must stay valid JSON");
        assert_eq!(parsed["exit_code"], 0);
        assert!(
            parsed["_gemlatch_quota_notice"]
                .as_str()
                .unwrap()
                .contains(RELAY_CONTINUE_SENTINEL)
        );
        assert!(tracker.snapshot().armed);

        // Subsequent parallel call in the same turn does not duplicate notice.
        let g4 = tracker.begin_call("batch_read");
        assert_eq!(g4.finish_and_decorate("plain".into(), false, None), "plain");

        // Consume 1st auto-relay -> reaches max_auto_relays (1).
        assert!(tracker.reset_for_relay(true));
        assert_eq!(tracker.snapshot().calls_in_turn, 0);
        assert_eq!(tracker.snapshot().consecutive_relays, 1);

        for _ in 1..=2 {
            let g = tracker.begin_call("batch_read");
            let _ = g.finish_and_decorate("ok".into(), false, None);
        }
        let g_cap = tracker.begin_call("batch_read");
        let capped = g_cap.finish_and_decorate("plain".into(), false, None);
        assert!(capped.contains("do NOT output GEMLATCH_RELAY: CONTINUE"));
        assert!(!tracker.snapshot().armed);
        assert!(!tracker.reset_for_relay(true));
    }

    #[test]
    fn slow_thinking_gap_under_300s_preserves_turn_count_while_idle_gaps_reset_cleanly() {
        let tracker = TurnQuotaTracker::new(RelayOptions {
            threshold: 4,
            auto_relay: true,
            cdp_port: 9222,
            max_auto_relays: 5,
            selectors_path: None,
        });
        assert!(tracker.reset_for_relay(true));
        assert_eq!(tracker.snapshot().consecutive_relays, 1);

        let g1 = tracker.begin_call("batch_read");
        let _ = g1.finish_and_decorate("ok".into(), false, None);
        assert_eq!(tracker.snapshot().calls_in_turn, 1);

        // Simulate a 240s deep Thinking + multi-file codegen pause mid-turn (< 300s IDLE_TURN_RESET):
        // turn count must NOT reset.
        tracker.state.lock().unwrap().last_finished_at =
            Some(Instant::now() - Duration::from_secs(240));
        let g2 = tracker.begin_call("code_search");
        let _ = g2.finish_and_decorate("ok".into(), false, None);
        assert_eq!(tracker.snapshot().calls_in_turn, 2);
        assert_eq!(tracker.snapshot().consecutive_relays, 1);

        // Simulate a 310s idle gap (>= 300s IDLE_TURN_RESET, < 900s RELAY_STREAK_RESET):
        // turn count resets to 1, while relay streak stays intact.
        tracker.state.lock().unwrap().last_finished_at =
            Some(Instant::now() - Duration::from_secs(310));
        let g3 = tracker.begin_call("find_files");
        let _ = g3.finish_and_decorate("ok".into(), false, None);
        assert_eq!(tracker.snapshot().calls_in_turn, 1);
        assert_eq!(tracker.snapshot().consecutive_relays, 1);

        // Simulate a 905s idle gap (>= 900s RELAY_STREAK_RESET): both turn count and streak reset.
        tracker.state.lock().unwrap().last_finished_at =
            Some(Instant::now() - Duration::from_secs(905));
        let g4 = tracker.begin_call("find_files");
        let _ = g4.finish_and_decorate("ok".into(), false, None);
        assert_eq!(tracker.snapshot().calls_in_turn, 1);
        assert_eq!(tracker.snapshot().consecutive_relays, 0);
    }

    #[tokio::test]
    async fn interactive_watcher_sends_continue_only_when_sentinel_settles_and_input_empty() {
        let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let cdp_port = http_listener.local_addr().unwrap().port();
        let ws_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();

        let sent_texts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let reply_body = Arc::new(Mutex::new(
            "Checkpoint 1 saved.\nGEMLATCH_RELAY: CONTINUE".to_owned(),
        ));
        let input_buf = Arc::new(Mutex::new(String::new()));

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = http_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let body = json!([{
                    "id": "TAB_INTERACTIVE",
                    "type": "page",
                    "title": "Gemini",
                    "url": "https://gemini.google.com/app/chat42",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/page/TAB_INTERACTIVE")
                }])
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let recorded = sent_texts.clone();
        let reply_ref = reply_body.clone();
        let input_ref = input_buf.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = ws_listener.accept().await {
                let recorded = recorded.clone();
                let reply_ref = reply_ref.clone();
                let input_ref = input_ref.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let req: Value = serde_json::from_str(&text).unwrap();
                        let id = req["id"].as_u64().unwrap();
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "Input.insertText" => {
                                let t = req["params"]["text"].as_str().unwrap_or("").to_owned();
                                *input_ref.lock().unwrap() = t.clone();
                                recorded.lock().unwrap().push(t);
                                json!({})
                            }
                            "Runtime.evaluate" => {
                                let expr = req["params"]["expression"].as_str().unwrap_or("");
                                let r = reply_ref.lock().unwrap().clone();
                                let cur_in = input_ref.lock().unwrap().clone();
                                let val = if expr.contains("loginRedirect") {
                                    json!({
                                        "url": "https://gemini.google.com/app/chat42",
                                        "ready_state": "complete",
                                        "logged_in": true,
                                        "login_redirect": false,
                                        "captcha_or_rate_limit": false,
                                        "input_ready": true,
                                        "send_enabled": !cur_in.is_empty(),
                                        "generating": false,
                                        "approval_card_visible": false,
                                        "reply_count": 1,
                                        "last_reply_len": r.len(),
                                        "last_reply_preview": r,
                                    })
                                } else if expr.contains(".length === 0") {
                                    json!(cur_in.is_empty())
                                } else if expr.contains("btn.click()") {
                                    input_ref.lock().unwrap().clear();
                                    json!(true)
                                } else if expr.contains("el.focus()") {
                                    json!(true)
                                } else {
                                    json!(r)
                                };
                                json!({ "result": { "value": val } })
                            }
                            _ => json!({}),
                        };
                        let _ = ws
                            .send(Message::Text(
                                json!({ "id": id, "result": result }).to_string().into(),
                            ))
                            .await;
                    }
                });
            }
        });

        let tracker = TurnQuotaTracker::new(RelayOptions {
            threshold: 2,
            auto_relay: true,
            cdp_port,
            max_auto_relays: 3,
            selectors_path: None,
        });
        let shutdown = CancellationToken::new();
        let _handle = spawn_interactive_relay_watcher_with_timings(
            tracker.clone(),
            Arc::new(|| false),
            None,
            WatcherTimings {
                quiet_after_call: Duration::from_millis(40),
                poll_interval: Duration::from_millis(40),
                cdp_retry_interval: Duration::from_millis(80),
                required_stable_ticks: 2,
            },
            shutdown.clone(),
        );

        let g1 = tracker.begin_call("find_files");
        let _ = g1.finish_and_decorate("f1".into(), false, None);
        let g2 = tracker.begin_call("batch_read");
        let out2 = g2.finish_and_decorate("f2".into(), false, None);
        assert!(out2.contains(RELAY_CONTINUE_SENTINEL));

        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if !sent_texts.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        shutdown.cancel();

        assert_eq!(*sent_texts.lock().unwrap(), vec!["继续".to_owned()]);
        let snap = tracker.snapshot();
        assert_eq!(snap.calls_in_turn, 0);
        assert_eq!(snap.consecutive_relays, 1);
        assert_eq!(snap.total_auto_relays, 1);
        assert!(!snap.armed);
    }
}

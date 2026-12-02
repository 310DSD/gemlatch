//! Orchestration for `gemlatch delegate` and `gemlatch task` subcommands.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::cdp::{CdpClient, CdpTarget, list_targets, open_tab};
use crate::gemini_dom::{
    DomSelectors, PageProbe, ensure_ui_mode, ensure_web_model, parse_sentinel, probe_page,
    read_last_reply, send_prompt, ui_mode_matches, web_model_matches,
};
use crate::guard::truncate_utf8;
use crate::local_http::{get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{McpHeartbeat, TaskRecord, TaskStatus};

const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
const SESSION_REL_PATH: &str = ".mcp-trash/delegate-session.json";
const MAX_REPORT_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Markdown,
}

#[derive(Clone, Debug)]
pub struct DelegateOptions {
    pub prompt: String,
    pub constraints: Vec<String>,
    pub acceptance_criteria: Vec<String>,
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    pub web_model: Option<String>,
    pub continue_chat: bool,
    pub force: bool,
    pub timeout_sec: u64,
    pub approval_timeout_sec: u64,
    pub nudge_once: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
struct WebSessionMeta {
    ui_mode: Option<String>,
    web_model: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DelegateSession {
    target_id: String,
    chat_url: String,
    mentioned_app: Option<String>,
    #[serde(default)]
    ui_mode: Option<String>,
    #[serde(default)]
    web_model: Option<String>,
    updated_at: String,
}

#[derive(Clone, Debug, Deserialize)]
struct HealthResponse {
    status: String,
    delegate: Option<bool>,
    root: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct SubmitResponse {
    task_id: String,
    seq: u64,
}

#[derive(Clone, Debug, Deserialize)]
struct TaskEnvelope {
    task: TaskRecord,
    mcp_heartbeat: McpHeartbeat,
    seq: u64,
    ledger_summary: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub git_diff_stat: String,
    pub ledger_summary: String,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    pub web_reply_excerpt: Option<String>,
    pub action_required: Option<String>,
}

pub fn exit_code_for_status(status: TaskStatus) -> i32 {
    match status {
        TaskStatus::Completed | TaskStatus::CompletedUnreported => 0,
        TaskStatus::Failed => 2,
        TaskStatus::NeedsInput => 3,
        TaskStatus::NeedsHuman => 4,
        TaskStatus::TimedOut | TaskStatus::Cancelled => 5,
        TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running => 1,
    }
}

pub async fn run_probe_cdp(cdp_port: u16, selectors_path: Option<&Path>) -> i32 {
    let selectors = match DomSelectors::load_optional(selectors_path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("gemlatch task probe-cdp: {err}");
            return 1;
        }
    };
    let targets = match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(err) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "cdp_port": cdp_port,
                    "error": err.to_string(),
                    "hint": format!("Start Chrome with: chrome.exe --remote-debugging-port={cdp_port}")
                }))
                .unwrap_or_default()
            );
            return 1;
        }
    };
    let page_targets: Vec<&CdpTarget> =
        targets.iter().filter(|t| t.target_type == "page").collect();
    let gemini_tab = page_targets
        .iter()
        .find(|t| t.url.contains("gemini.google.com"))
        .copied();
    let mut probe_result: Option<PageProbe> = None;
    let mut probe_error: Option<String> = None;
    if let Some(tab) = gemini_tab
        && let Some(ws_url) = &tab.web_socket_debugger_url
    {
        match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
            Ok(cdp) => match probe_page(&cdp, &selectors).await {
                Ok(probe) => probe_result = Some(probe),
                Err(err) => probe_error = Some(err.to_string()),
            },
            Err(err) => probe_error = Some(err.to_string()),
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": probe_error.is_none(),
            "cdp_port": cdp_port,
            "page_tabs": page_targets.len(),
            "gemini_tab_found": gemini_tab.is_some(),
            "gemini_tab": gemini_tab.map(|t| json!({"id": t.id, "title": t.title, "url": t.url})),
            "probe": probe_result,
            "error": probe_error,
        }))
        .unwrap_or_default()
    );
    if probe_error.is_none() { 0 } else { 1 }
}

pub async fn run_task_status(port: u16, task_id: Option<&str>) -> i32 {
    let path = match task_id {
        Some(id) => format!("/local/tasks/{id}"),
        None => "/local/tasks".to_owned(),
    };
    match get_json::<Value>(port, &path, Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task status: {err}");
            1
        }
    }
}

pub async fn run_task_cancel(port: u16, task_id: &str, abort_inflight: bool) -> i32 {
    let path = format!("/local/tasks/{task_id}/cancel");
    match post_json::<Value>(
        port,
        &path,
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task cancel: {err}");
            1
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_task_submit(
    port: u16,
    prompt: &str,
    constraints: Vec<String>,
    acceptance_criteria: Vec<String>,
    context_files: Vec<String>,
    review_feedback: Option<String>,
    force: bool,
) -> i32 {
    match post_json::<Value>(
        port,
        "/local/tasks",
        &json!({
            "prompt": prompt,
            "constraints": constraints,
            "acceptance_criteria": acceptance_criteria,
            "context_files": context_files,
            "review_feedback": review_feedback,
            "force": force,
        }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch task submit: {err}");
            1
        }
    }
}

pub async fn run_workspace_get(port: u16) -> i32 {
    match get_json::<Value>(port, "/local/workspace", Duration::from_secs(5)).await {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch workspace get: {err}");
            1
        }
    }
}

pub async fn run_workspace_set(port: u16, path: &Path) -> i32 {
    if path.as_os_str().is_empty() || !path.is_dir() {
        eprintln!(
            "gemlatch workspace set: path must be a non-empty existing directory: {}",
            path.display()
        );
        return 1;
    }
    let canonical = match fs::canonicalize(path) {
        Ok(p) => strip_verbatim_prefix(p),
        Err(err) => {
            eprintln!(
                "gemlatch workspace set: cannot resolve {}: {err}",
                path.display()
            );
            return 1;
        }
    };
    match post_json::<Value>(
        port,
        "/local/workspace",
        &json!({ "root": canonical.display().to_string() }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
            0
        }
        Err(err) => {
            eprintln!("gemlatch workspace set: {err}");
            1
        }
    }
}
pub async fn run_delegate(opts: DelegateOptions) -> i32 {
    let started = Instant::now();
    let selectors = match DomSelectors::load_optional(opts.selectors_path.as_deref()) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("gemlatch delegate: {err}");
            return 1;
        }
    };

    let health =
        match get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(3)).await {
            Ok(h) if h.status == "ok" => h,
            Ok(_) => {
                eprintln!(
                    "gemlatch delegate: gateway on port {} is not healthy",
                    opts.port
                );
                return 1;
            }
            Err(err) => {
                eprintln!(
                    "gemlatch delegate: cannot reach gateway on 127.0.0.1:{}: {err}",
                    opts.port
                );
                return 1;
            }
        };
    if !health.delegate.unwrap_or(false) {
        eprintln!(
            "gemlatch delegate: gateway on port {} has delegate disabled; restart with --enable-delegate",
            opts.port
        );
        return 1;
    }
    let mut workspace_root = health.root.map(PathBuf::from);
    if let Some(target_ws) = &opts.workspace {
        let canonical_target = match fs::canonicalize(target_ws) {
            Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
            Ok(p) => {
                eprintln!(
                    "gemlatch delegate: --workspace is not a directory: {}",
                    p.display()
                );
                return 1;
            }
            Err(err) => {
                eprintln!(
                    "gemlatch delegate: invalid --workspace {}: {err}",
                    target_ws.display()
                );
                return 1;
            }
        };
        let current_norm = workspace_root
            .as_deref()
            .and_then(|p| fs::canonicalize(p).ok())
            .map(strip_verbatim_prefix);
        let same = current_norm.as_ref().is_some_and(|cur| {
            if cfg!(windows) {
                cur.to_string_lossy()
                    .eq_ignore_ascii_case(&canonical_target.to_string_lossy())
            } else {
                cur == &canonical_target
            }
        });
        if !same {
            match post_json::<Value>(
                opts.port,
                "/local/workspace",
                &json!({ "root": canonical_target.display().to_string() }),
                Duration::from_secs(5),
            )
            .await
            {
                Ok(resp) => {
                    let new_root = resp
                        .get("root")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or(canonical_target);
                    workspace_root = Some(new_root);
                }
                Err(err) => {
                    eprintln!(
                        "gemlatch delegate: failed to switch workspace to {}: {err}",
                        canonical_target.display()
                    );
                    return 1;
                }
            }
        }
    }

    let targets = match list_targets(opts.cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(err) => {
            eprintln!(
                "gemlatch delegate: Chrome CDP on 127.0.0.1:{} unavailable ({err}). Launch Chrome with --remote-debugging-port={}",
                opts.cdp_port, opts.cdp_port
            );
            return 1;
        }
    };

    let mode = if opts.continue_chat {
        "continue"
    } else {
        "new"
    };
    let submitted = match post_json::<SubmitResponse>(
        opts.port,
        "/local/tasks",
        &json!({
            "prompt": opts.prompt,
            "mode": mode,
            "constraints": opts.constraints,
            "acceptance_criteria": opts.acceptance_criteria,
            "context_files": opts.context_files,
            "review_feedback": opts.review_feedback,
            "force": opts.force,
        }),
        Duration::from_secs(5),
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            eprintln!("gemlatch delegate: failed to submit task: {err}");
            return 1;
        }
    };
    let task_id = submitted.task_id;
    let mut last_seq = submitted.seq;

    let session = workspace_root.as_deref().and_then(load_session);
    let (target, skip_mention) = match select_or_open_tab(
        opts.cdp_port,
        &targets,
        session.as_ref(),
        opts.continue_chat,
    )
    .await
    {
        Ok(pair) => pair,
        Err(err) => {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            eprintln!("gemlatch delegate: {err}");
            return 1;
        }
    };
    let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
        let _ = cancel_remote(opts.port, &task_id, false).await;
        eprintln!("gemlatch delegate: selected Chrome tab has no webSocketDebuggerUrl");
        return 1;
    };
    let cdp = match CdpClient::connect(ws_url, Duration::from_secs(5)).await {
        Ok(c) => c,
        Err(err) => {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            eprintln!("gemlatch delegate: CDP connect failed: {err}");
            return 1;
        }
    };

    let mut baseline_replies;
    let mut current_url = target.url.clone();
    let mut web_meta = WebSessionMeta::default();
    let ready_deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Ok(probe) = probe_page(&cdp, &selectors).await {
            if !probe.url.is_empty() {
                current_url = probe.url.clone();
            }
            if probe.login_redirect || probe.captcha_or_rate_limit {
                let reason = if probe.login_redirect {
                    "Chrome redirected to Google login; please sign in to gemini.google.com and retry."
                } else {
                    "Gemini Web displayed a captcha or rate-limit prompt; please resolve it in Chrome."
                };
                let _ = finalize_remote(
                    opts.port,
                    &task_id,
                    TaskStatus::NeedsHuman,
                    Some(reason),
                    &[],
                    None,
                    &[reason.to_owned()],
                    &[],
                    false,
                )
                .await;
                let report = build_human_report(
                    &task_id,
                    started,
                    Some(current_url),
                    &web_meta,
                    reason,
                    None,
                    workspace_root.as_deref(),
                );
                emit_report(&report, opts.format);
                return exit_code_for_status(TaskStatus::NeedsHuman);
            }
            let page_loaded = probe.ready_state.is_empty() || probe.ready_state == "complete";
            let fresh_chat_ok =
                opts.continue_chat || (probe.reply_count == 0 && !probe.url.starts_with("about:"));
            if probe.input_ready && page_loaded && fresh_chat_ok {
                baseline_replies = probe.reply_count;
                web_meta.ui_mode = probe.ui_mode;
                web_meta.web_model = probe.web_model;
                break;
            }
        }
        if Instant::now() >= ready_deadline {
            let _ = cancel_remote(opts.port, &task_id, false).await;
            eprintln!("gemlatch delegate: Gemini Web input box did not become ready within 25s");
            return 1;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    // Hard fail-closed gate for UI mode (e.g. "task") and Web model (e.g. "Hydrogen").
    // Switch UI mode first, then Web model, then re-verify both right before sending.
    if let Some(req_mode) = opts.ui_mode.as_deref() {
        if opts.continue_chat && web_meta.ui_mode.is_none() {
            let saved_mode = session.as_ref().and_then(|s| s.ui_mode.as_deref());
            if ui_mode_matches(saved_mode, req_mode) {
                web_meta.ui_mode = saved_mode.map(str::to_owned);
            } else {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                eprintln!(
                    "gemlatch delegate: cannot verify required --ui-mode '{req_mode}' on --continue tab (saved session ui_mode: {saved_mode:?}); start a fresh tab with --new-chat"
                );
                return 1;
            }
        } else {
            match ensure_ui_mode(&cdp, &selectors, req_mode).await {
                Ok(observed) => web_meta.ui_mode = Some(observed),
                Err(err) => {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    eprintln!("gemlatch delegate: {err}");
                    return 1;
                }
            }
        }
    }

    if let Some(req_model) = opts.web_model.as_deref() {
        match ensure_web_model(&cdp, &selectors, req_model).await {
            Ok(observed) => web_meta.web_model = Some(observed),
            Err(err) => {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                eprintln!("gemlatch delegate: {err}");
                return 1;
            }
        }
    }

    if opts.ui_mode.is_some() || opts.web_model.is_some() {
        match probe_page(&cdp, &selectors).await {
            Ok(verify) => {
                if let Some(req_mode) = opts.ui_mode.as_deref()
                    && (!opts.continue_chat || verify.ui_mode.is_some())
                    && !ui_mode_matches(verify.ui_mode.as_deref(), req_mode)
                {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    eprintln!(
                        "gemlatch delegate: pre-send verification failed for --ui-mode '{req_mode}' (observed: {:?})",
                        verify.ui_mode
                    );
                    return 1;
                }
                if let Some(req_model) = opts.web_model.as_deref()
                    && !web_model_matches(verify.web_model.as_deref(), req_model)
                {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    eprintln!(
                        "gemlatch delegate: pre-send verification failed for --web-model '{req_model}' (observed: {:?})",
                        verify.web_model
                    );
                    return 1;
                }
                if verify.ui_mode.is_some() {
                    web_meta.ui_mode = verify.ui_mode;
                }
                if verify.web_model.is_some() {
                    web_meta.web_model = verify.web_model;
                }
                baseline_replies = verify.reply_count;
            }
            Err(err) => {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                eprintln!("gemlatch delegate: pre-send verification probe failed: {err}");
                return 1;
            }
        }
    }

    let mention_to_use = if skip_mention {
        None
    } else {
        opts.mention.as_deref()
    };
    let trigger = format!(
        "Please call gemlatch tool `get_pending_task` with task_id=\"{task_id}\" to read the full specification, complete the task using gemlatch tools (batch edits into minimal safe_patch calls with verification), and call `report_task_done` with task_id=\"{task_id}\" when finished. If report_task_done is unavailable, end your final message with a single line: GEMLATCH_DONE: {{\"status\":\"completed\",\"summary\":\"...\"}}"
    );
    if let Err(err) = send_prompt(&cdp, &selectors, mention_to_use, &trigger).await {
        let _ = cancel_remote(opts.port, &task_id, false).await;
        eprintln!("gemlatch delegate: failed to send trigger prompt: {err}");
        return 1;
    }
    if let Ok(probe) = probe_page(&cdp, &selectors).await
        && !probe.url.is_empty()
    {
        current_url = probe.url;
    }
    let mut session_state = DelegateSession {
        target_id: target.id.clone(),
        chat_url: current_url.clone(),
        mentioned_app: opts.mention.clone(),
        ui_mode: web_meta.ui_mode.clone(),
        web_model: web_meta.web_model.clone(),
        updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    let mut last_saved_url = if is_specific_gemini_chat_url(&session_state.chat_url) {
        session_state.chat_url.clone()
    } else {
        String::new()
    };
    if let Some(root) = workspace_root.as_deref() {
        let _ = save_session(root, &session_state);
    }

    watchdog_loop(
        &opts,
        &cdp,
        &selectors,
        &task_id,
        &mut last_seq,
        baseline_replies,
        current_url,
        &mut session_state,
        &mut last_saved_url,
        &web_meta,
        workspace_root.as_deref(),
        started,
    )
    .await
}

pub fn is_specific_gemini_chat_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority.split(':').next().unwrap_or("");
    if !host.eq_ignore_ascii_case("gemini.google.com") {
        return false;
    }
    let path = path_and_query.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["app", id] => !id.is_empty(),
        ["u", user_idx, "app", id] => {
            !user_idx.is_empty() && user_idx.bytes().all(|b| b.is_ascii_digit()) && !id.is_empty()
        }
        _ => false,
    }
}

fn maybe_update_session_chat_url(
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    candidate_url: &str,
) {
    if !is_specific_gemini_chat_url(candidate_url) || candidate_url == *last_saved_url {
        return;
    }
    session.chat_url = candidate_url.to_owned();
    session.updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    if let Some(root) = workspace_root {
        let _ = save_session(root, session);
    }
    *last_saved_url = candidate_url.to_owned();
}

async fn refresh_final_chat_url(
    cdp: &CdpClient,
    current_url: &mut String,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) {
    if is_specific_gemini_chat_url(current_url) {
        maybe_update_session_chat_url(workspace_root, session, last_saved_url, current_url);
        return;
    }
    if let Ok(Ok(val)) = tokio::time::timeout(
        Duration::from_millis(800),
        cdp.eval_json("location.href || ''"),
    )
    .await
        && let Some(fresh_url) = val.as_str()
        && !fresh_url.is_empty()
        && is_specific_gemini_chat_url(fresh_url)
    {
        *current_url = fresh_url.to_owned();
        maybe_update_session_chat_url(workspace_root, session, last_saved_url, fresh_url);
    }
}

#[allow(clippy::too_many_arguments)]
async fn watchdog_loop(
    opts: &DelegateOptions,
    cdp: &CdpClient,
    selectors: &DomSelectors,
    task_id: &str,
    last_seq: &mut u64,
    baseline_replies: usize,
    mut current_url: String,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    web_meta: &WebSessionMeta,
    workspace_root: Option<&Path>,
    started: Instant,
) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(opts.timeout_sec.max(5));
    let mut idle_samples = 0u8;
    let mut last_idle_sample_at: Option<Instant> = None;
    let mut last_reply_len = 0usize;
    let mut nudged = false;
    let mut nudge_deadline: Option<Instant> = None;
    let mut approval_since: Option<Instant> = None;
    let mut approval_warned = false;
    let mut last_envelope: Option<TaskEnvelope> = None;

    loop {
        let iter_started = Instant::now();
        if Instant::now() >= deadline {
            refresh_final_chat_url(
                cdp,
                &mut current_url,
                workspace_root,
                session,
                last_saved_url,
            )
            .await;
            let _ = finalize_remote(
                opts.port,
                task_id,
                TaskStatus::TimedOut,
                Some("Delegation exceeded --timeout-sec"),
                &[],
                None,
                &["Delegation exceeded --timeout-sec".into()],
                &[],
                true,
            )
            .await;
            let report = build_final_report(
                task_id,
                TaskStatus::TimedOut,
                started,
                Some(current_url),
                web_meta,
                last_envelope.as_ref(),
                workspace_root,
                None,
                Some("Delegation exceeded --timeout-sec".into()),
            );
            emit_report(&report, opts.format);
            return exit_code_for_status(TaskStatus::TimedOut);
        }

        let wait_path = format!(
            "/local/tasks/{task_id}/wait?timeout_ms=2000&after_seq={}",
            *last_seq
        );
        let wait_fut = get_json::<TaskEnvelope>(opts.port, &wait_path, Duration::from_secs(5));
        let probe_fut = probe_page(cdp, selectors);

        let (wait_res, probe_res) = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = cancel_remote(opts.port, task_id, true).await;
                let report = build_final_report(
                    task_id, TaskStatus::Cancelled, started, Some(current_url), web_meta,
                    last_envelope.as_ref(), workspace_root, None, Some("Cancelled by Ctrl+C".into()),
                );
                emit_report(&report, opts.format);
                return exit_code_for_status(TaskStatus::Cancelled);
            }
            pair = async { tokio::join!(wait_fut, probe_fut) } => pair,
        };

        if let Ok(env) = wait_res {
            *last_seq = env.seq;
            if env.task.status.is_terminal() {
                refresh_final_chat_url(
                    cdp,
                    &mut current_url,
                    workspace_root,
                    session,
                    last_saved_url,
                )
                .await;
                let status = env.task.status;
                let report = build_final_report(
                    task_id,
                    status,
                    started,
                    Some(current_url),
                    web_meta,
                    Some(&env),
                    workspace_root,
                    None,
                    None,
                );
                emit_report(&report, opts.format);
                return exit_code_for_status(status);
            }
            last_envelope = Some(env);
        }

        let heartbeat_active = last_envelope.as_ref().is_some_and(|env| {
            env.mcp_heartbeat.in_flight_calls > 0
                || recent_activity(&env.mcp_heartbeat, Duration::from_secs(15))
        });

        if let Ok(probe) = probe_res {
            if !probe.url.is_empty() {
                if is_specific_gemini_chat_url(&probe.url)
                    || !is_specific_gemini_chat_url(&current_url)
                {
                    current_url = probe.url.clone();
                }
                maybe_update_session_chat_url(workspace_root, session, last_saved_url, &probe.url);
            }
            if probe.login_redirect || probe.captcha_or_rate_limit {
                let reason = if probe.login_redirect {
                    "Session expired: redirected to Google login."
                } else {
                    "Gemini Web hit captcha or rate limit."
                };
                let _ = finalize_remote(
                    opts.port,
                    task_id,
                    TaskStatus::NeedsHuman,
                    Some(reason),
                    &[],
                    None,
                    &[reason.to_owned()],
                    &[],
                    false,
                )
                .await;
                let report = build_human_report(
                    task_id,
                    started,
                    Some(current_url),
                    web_meta,
                    reason,
                    last_envelope.as_ref(),
                    workspace_root,
                );
                emit_report(&report, opts.format);
                return exit_code_for_status(TaskStatus::NeedsHuman);
            }

            let in_flight = last_envelope
                .as_ref()
                .map_or(0, |e| e.mcp_heartbeat.in_flight_calls);
            if probe.approval_card_visible && in_flight == 0 {
                let since = *approval_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_secs(5) && !approval_warned {
                    eprintln!(
                        "\x07[gemlatch delegate] Action required in Chrome: please click Allow/Deny on the Gemini Web tool card."
                    );
                    approval_warned = true;
                }
                if opts.approval_timeout_sec == 0
                    || since.elapsed() >= Duration::from_secs(opts.approval_timeout_sec)
                {
                    let reason = "Pending Allow/Deny approval card in Chrome timed out.";
                    let _ = finalize_remote(
                        opts.port,
                        task_id,
                        TaskStatus::NeedsHuman,
                        Some(reason),
                        &[],
                        None,
                        &[reason.to_owned()],
                        &[],
                        false,
                    )
                    .await;
                    let report = build_human_report(
                        task_id,
                        started,
                        Some(current_url),
                        web_meta,
                        reason,
                        last_envelope.as_ref(),
                        workspace_root,
                    );
                    emit_report(&report, opts.format);
                    return exit_code_for_status(TaskStatus::NeedsHuman);
                }
                idle_samples = 0;
                last_idle_sample_at = None;
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            } else {
                approval_since = None;
                approval_warned = false;
            }

            if heartbeat_active || probe.generating {
                idle_samples = 0;
                last_idle_sample_at = None;
                last_reply_len = probe.last_reply_len;
                sleep_remainder(iter_started, Duration::from_millis(500)).await;
                continue;
            }

            let has_new_reply = probe.reply_count > baseline_replies && probe.last_reply_len > 0;
            if has_new_reply && probe.last_reply_len == last_reply_len {
                if last_idle_sample_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                    idle_samples = idle_samples.saturating_add(1);
                    last_idle_sample_at = Some(Instant::now());
                }
            } else {
                idle_samples = 0;
                last_idle_sample_at = None;
                last_reply_len = probe.last_reply_len;
            }

            if idle_samples >= 3 {
                if opts.nudge_once && !nudged {
                    nudged = true;
                    idle_samples = 0;
                    last_idle_sample_at = None;
                    nudge_deadline = Some(Instant::now() + Duration::from_secs(30));
                    let nudge =
                        format!("Please call report_task_done for task_id=\"{task_id}\" now.");
                    let _ = send_prompt(cdp, selectors, None, &nudge).await;
                    continue;
                }
                if nudge_deadline.is_none_or(|d| Instant::now() >= d) {
                    refresh_final_chat_url(
                        cdp,
                        &mut current_url,
                        workspace_root,
                        session,
                        last_saved_url,
                    )
                    .await;
                    let reply_text = read_last_reply(cdp, selectors).await.unwrap_or_default();
                    return finish_with_fallback(
                        opts.port,
                        task_id,
                        started,
                        Some(current_url),
                        web_meta,
                        &reply_text,
                        last_envelope.as_ref(),
                        workspace_root,
                        opts.format,
                    )
                    .await;
                }
            }
        }
        sleep_remainder(iter_started, Duration::from_millis(500)).await;
    }
}

async fn sleep_remainder(started: Instant, min_interval: Duration) {
    let elapsed = started.elapsed();
    if elapsed < min_interval {
        tokio::time::sleep(min_interval - elapsed).await;
    }
}

async fn select_or_open_tab(
    cdp_port: u16,
    targets: &[CdpTarget],
    session: Option<&DelegateSession>,
    continue_chat: bool,
) -> Result<(CdpTarget, bool), String> {
    let pages: Vec<&CdpTarget> = targets
        .iter()
        .filter(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
        .collect();
    if continue_chat {
        if let Some(sess) = session
            && let Some(found) = pages
                .iter()
                .find(|t| t.id == sess.target_id || t.url == sess.chat_url)
        {
            return Ok(((*found).clone(), true));
        }
        return Err(
            "no matching previous delegate session tab found for --continue; start a fresh chat with --new-chat".into(),
        );
    }
    open_tab(cdp_port, GEMINI_APP_URL, Duration::from_secs(5))
        .await
        .map(|tab| (tab, false))
        .map_err(|e| format!("failed to open Gemini tab via CDP: {e}"))
}

async fn cancel_remote(port: u16, task_id: &str, abort_inflight: bool) -> Result<(), String> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/cancel"),
        &json!({ "abort_inflight": abort_inflight }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn finalize_remote(
    port: u16,
    task_id: &str,
    status: TaskStatus,
    summary: Option<&str>,
    changed_files: &[String],
    verification: Option<&str>,
    blockers: &[String],
    questions: &[String],
    abort_inflight: bool,
) -> Result<(), String> {
    post_json::<Value>(
        port,
        &format!("/local/tasks/{task_id}/finalize"),
        &json!({
            "status": status,
            "summary": summary,
            "changed_files": changed_files,
            "verification": verification,
            "blockers": blockers,
            "questions": questions,
            "abort_inflight": abort_inflight,
        }),
        Duration::from_secs(3),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

fn recent_activity(hb: &McpHeartbeat, window: Duration) -> bool {
    let Some(ts) = hb.last_activity_at.as_deref() else {
        return false;
    };
    let Ok(parsed) = DateTime::parse_from_rfc3339(ts) else {
        return false;
    };
    let elapsed = Utc::now().signed_duration_since(parsed.with_timezone(&Utc));
    elapsed.to_std().is_ok_and(|d| d < window)
}

#[allow(clippy::too_many_arguments)]
async fn finish_with_fallback(
    port: u16,
    task_id: &str,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &WebSessionMeta,
    reply_text: &str,
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
    format: OutputFormat,
) -> i32 {
    let git_stat = workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    if let Some(sentinel) = parse_sentinel(reply_text) {
        let status: TaskStatus = sentinel.status.into();
        let _ = finalize_remote(
            port,
            task_id,
            status,
            Some(&sentinel.summary),
            &sentinel.changed_files,
            sentinel.verification.as_deref(),
            &sentinel.blockers,
            &sentinel.questions,
            false,
        )
        .await;
        let report = DelegateReport {
            task_id: task_id.to_owned(),
            status,
            duration_ms: started.elapsed().as_millis() as u64,
            mcp_tool_calls: envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task),
            chat_url,
            ui_mode: web_meta.ui_mode.clone(),
            web_model: web_meta.web_model.clone(),
            summary: truncate_utf8(&sentinel.summary, 4096, "…"),
            changed_files: sentinel.changed_files,
            verification: sentinel.verification,
            git_diff_stat: truncate_utf8(&git_stat, 3072, "\n[diff stat truncated]"),
            ledger_summary: truncate_utf8(
                envelope
                    .and_then(|e| e.ledger_summary.as_deref())
                    .unwrap_or(""),
                1024,
                "…",
            ),
            questions: sentinel.questions,
            blockers: sentinel.blockers,
            web_reply_excerpt: Some(truncate_utf8(reply_text, 2048, "…")),
            action_required: None,
        };
        emit_report(&report, format);
        return exit_code_for_status(status);
    }

    let trimmed = reply_text.trim();
    let looks_like_question =
        (trimmed.ends_with('?') || trimmed.ends_with('？')) && git_stat.trim().is_empty();
    let status = if looks_like_question {
        TaskStatus::NeedsInput
    } else {
        TaskStatus::CompletedUnreported
    };
    let fallback_summary = if looks_like_question {
        "Gemini Web asked a clarifying question; see web_reply_excerpt."
    } else {
        "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat."
    };
    let _ = finalize_remote(
        port,
        task_id,
        status,
        Some(fallback_summary),
        &[],
        None,
        &[],
        &[],
        false,
    )
    .await;
    let report = build_final_report(
        task_id,
        status,
        started,
        chat_url,
        web_meta,
        envelope,
        workspace_root,
        Some(truncate_utf8(trimmed, 3072, "…")),
        None,
    );
    emit_report(&report, format);
    exit_code_for_status(status)
}

#[allow(clippy::too_many_arguments)]
fn build_final_report(
    task_id: &str,
    status: TaskStatus,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &WebSessionMeta,
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
    web_reply_excerpt: Option<String>,
    action_required: Option<String>,
) -> DelegateReport {
    let git_stat = workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    let rep = envelope.and_then(|e| e.task.report.as_ref());
    let summary = rep.map(|r| r.summary.clone()).unwrap_or_else(|| match status {
        TaskStatus::CompletedUnreported => "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.".into(),
        TaskStatus::NeedsInput => "Gemini Web asked a clarifying question; see web_reply_excerpt.".into(),
        TaskStatus::TimedOut => "Delegated task timed out.".into(),
        TaskStatus::Cancelled => "Delegated task was cancelled.".into(),
        _ => format!("Task ended with status {status:?}."),
    });
    DelegateReport {
        task_id: task_id.to_owned(),
        status,
        duration_ms: started.elapsed().as_millis() as u64,
        mcp_tool_calls: envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task),
        chat_url,
        ui_mode: web_meta.ui_mode.clone(),
        web_model: web_meta.web_model.clone(),
        summary: truncate_utf8(&summary, 4096, "…"),
        changed_files: rep.map(|r| r.changed_files.clone()).unwrap_or_default(),
        verification: rep.and_then(|r| r.verification.clone()),
        git_diff_stat: truncate_utf8(&git_stat, 3072, "\n[diff stat truncated]"),
        ledger_summary: truncate_utf8(
            envelope
                .and_then(|e| e.ledger_summary.as_deref())
                .unwrap_or(""),
            1024,
            "…",
        ),
        questions: rep.map(|r| r.questions.clone()).unwrap_or_default(),
        blockers: rep.map(|r| r.blockers.clone()).unwrap_or_default(),
        web_reply_excerpt,
        action_required,
    }
}

fn build_human_report(
    task_id: &str,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &WebSessionMeta,
    reason: &str,
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
) -> DelegateReport {
    let ledger_summary = envelope
        .and_then(|e| e.ledger_summary.as_deref())
        .unwrap_or("");
    DelegateReport {
        task_id: task_id.to_owned(),
        status: TaskStatus::NeedsHuman,
        duration_ms: started.elapsed().as_millis() as u64,
        mcp_tool_calls: envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task),
        chat_url,
        ui_mode: web_meta.ui_mode.clone(),
        web_model: web_meta.web_model.clone(),
        summary: reason.to_owned(),
        changed_files: Vec::new(),
        verification: None,
        git_diff_stat: workspace_root
            .map(compute_git_diff_stat)
            .unwrap_or_default(),
        ledger_summary: truncate_utf8(ledger_summary, 1024, "…"),
        questions: Vec::new(),
        blockers: vec![reason.to_owned()],
        web_reply_excerpt: None,
        action_required: Some(reason.to_owned()),
    }
}

pub fn serialize_bounded_json(report: &DelegateReport, max_bytes: usize) -> String {
    if let Ok(pretty) = serde_json::to_string_pretty(report)
        && pretty.len() <= max_bytes
    {
        return pretty;
    }
    let mut trimmed = report.clone();
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    for cap in [2048usize, 512, 128, 0] {
        if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
            *excerpt = truncate_utf8(excerpt, cap, "…");
        }
        trimmed.git_diff_stat = truncate_utf8(&trimmed.git_diff_stat, cap, "…");
        trimmed.ledger_summary = truncate_utf8(&trimmed.ledger_summary, cap.min(512), "…");
        trimmed.summary = truncate_utf8(&trimmed.summary, cap.max(256), "…");
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.web_reply_excerpt = None;
    trimmed.git_diff_stat.clear();
    trimmed.ledger_summary.clear();
    trimmed.changed_files.truncate(16);
    trimmed.questions.truncate(4);
    trimmed.blockers.truncate(4);
    trimmed.summary = truncate_utf8(&trimmed.summary, 256, "…");
    serde_json::to_string(&trimmed).unwrap_or_else(|_| "{}".into())
}

fn emit_report(report: &DelegateReport, format: OutputFormat) {
    match format {
        OutputFormat::Json => println!("{}", serialize_bounded_json(report, MAX_REPORT_BYTES)),
        OutputFormat::Markdown => {
            let mut out = format!(
                "## GemLatch Delegate Report (`{}`)\n- **Status**: `{:?}`\n- **Duration**: {} ms\n- **MCP calls**: {}\n",
                report.task_id, report.status, report.duration_ms, report.mcp_tool_calls
            );
            if let Some(url) = &report.chat_url {
                out.push_str(&format!("- **Chat**: {url}\n"));
            }
            if let Some(mode) = &report.ui_mode {
                out.push_str(&format!("- **UI Mode**: `{mode}`\n"));
            }
            if let Some(model) = &report.web_model {
                out.push_str(&format!("- **Web Model**: `{model}`\n"));
            }
            out.push_str(&format!("\n### Summary\n{}\n", report.summary));
            if let Some(v) = &report.verification {
                out.push_str(&format!("\n### Verification\n{v}\n"));
            }
            if !report.git_diff_stat.trim().is_empty() {
                out.push_str(&format!(
                    "\n### Git Diff Stat\n```text\n{}\n```\n",
                    report.git_diff_stat.trim()
                ));
            }
            if let Some(action) = &report.action_required {
                out.push_str(&format!("\n### Action Required\n{action}\n"));
            }
            println!("{}", truncate_utf8(&out, MAX_REPORT_BYTES, "\n[truncated]"));
        }
    }
}

fn compute_git_diff_stat(root: &Path) -> String {
    let output = std::process::Command::new("git")
        .current_dir(strip_verbatim_prefix(root))
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--",
            ".",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    }
}

fn session_path(root: &Path) -> Option<PathBuf> {
    let trash = root.join(".mcp-trash");
    let file = root.join(SESSION_REL_PATH);
    for p in [&trash, &file] {
        if fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
    }
    Some(file)
}

fn load_session(root: &Path) -> Option<DelegateSession> {
    let path = session_path(root)?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn save_session(root: &Path, session: &DelegateSession) -> Result<(), String> {
    let path = session_path(root).ok_or_else(|| "unsafe session storage path".to_owned())?;
    let parent = path.parent().ok_or_else(|| "missing parent".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(&serde_json::to_vec_pretty(session).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(&path).map_err(|e| e.error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn specific_gemini_chat_url_detection() {
        assert!(is_specific_gemini_chat_url(
            "https://gemini.google.com/app/9f3eb000901ad530"
        ));
        assert!(is_specific_gemini_chat_url(
            "https://gemini.google.com/u/1/app/9f3eb000901ad530?hl=en"
        ));
        assert!(!is_specific_gemini_chat_url(
            "https://gemini.google.com/app"
        ));
        assert!(!is_specific_gemini_chat_url(
            "https://gemini.google.com/app/"
        ));
        assert!(!is_specific_gemini_chat_url(
            "https://gemini.google.com/app?hl=en"
        ));
        assert!(!is_specific_gemini_chat_url(
            "https://gemini.google.com/u/1/app"
        ));
        assert!(!is_specific_gemini_chat_url(
            "https://example.com/app/9f3eb000901ad530"
        ));
        assert!(!is_specific_gemini_chat_url("about:blank"));
    }

    #[test]
    fn session_chat_url_updates_only_for_specific_urls_without_regression() {
        let dir = tempdir().unwrap();
        let mut session = DelegateSession {
            target_id: "TAB_1".into(),
            chat_url: "https://gemini.google.com/app".into(),
            mentioned_app: Some("gemlatch".into()),
            ui_mode: Some("task".into()),
            web_model: Some("Hydrogen".into()),
            updated_at: "t0".into(),
        };
        save_session(dir.path(), &session).unwrap();
        let mut last_saved = String::new();

        // Bare /app never overwrites.
        maybe_update_session_chat_url(
            Some(dir.path()),
            &mut session,
            &mut last_saved,
            "https://gemini.google.com/app?hl=en",
        );
        assert_eq!(session.chat_url, "https://gemini.google.com/app");
        assert!(last_saved.is_empty());

        // Redirect to specific /app/<id> updates disk and memory.
        let specific = "https://gemini.google.com/app/9f3eb000901ad530";
        maybe_update_session_chat_url(Some(dir.path()), &mut session, &mut last_saved, specific);
        assert_eq!(session.chat_url, specific);
        assert_eq!(last_saved, specific);
        let reloaded = load_session(dir.path()).unwrap();
        assert_eq!(reloaded.chat_url, specific);

        // Subsequent bare /app never regresses saved specific URL.
        maybe_update_session_chat_url(
            Some(dir.path()),
            &mut session,
            &mut last_saved,
            "https://gemini.google.com/app",
        );
        assert_eq!(session.chat_url, specific);
        assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);
    }
}

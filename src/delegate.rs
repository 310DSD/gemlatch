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
use crate::ext_bridge::{
    BridgeTab, client_activate_tab, client_ensure_ui_mode, client_ensure_web_model_candidates,
    client_list_tabs, client_open_tab, client_probe_page, client_read_last_reply,
    client_send_prompt, client_status as bridge_client_status,
};
use crate::gemini_dom::{
    DomError, DomSelectors, PageProbe, ensure_ui_mode, ensure_web_model_candidates,
    has_relay_continue_sentinel, parse_sentinel, probe_page, read_last_reply, send_prompt,
    send_prompt_quiet, ui_mode_matches, web_model_matches,
};
use crate::guard::truncate_utf8;
use crate::local_http::{LocalHttpError, get_json, post_json};
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::{AcceptanceAttempt, McpHeartbeat, TaskRecord, TaskStatus, TaskTemplate};

const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
const SESSION_REL_PATH: &str = ".mcp-trash/delegate-session.json";
pub const MAX_COMPACT_REPORT_BYTES: usize = 3 * 1024;
const MAX_WEB_EXCERPT_BYTES: usize = 400;

pub const EXIT_COMPLETED: i32 = 0;
pub const EXIT_LOCAL_ERROR: i32 = 1;
pub const EXIT_FAILED: i32 = 2;
pub const EXIT_NEEDS_INPUT: i32 = 3;
pub const EXIT_NEEDS_HUMAN: i32 = 4;
pub const EXIT_TIMED_OUT: i32 = 5;
pub const EXIT_CANCELLED: i32 = 6;
pub const EXIT_COMPLETED_UNREPORTED: i32 = 7;
pub const EXIT_GATEWAY_UNREACHABLE: i32 = 10;
pub const EXIT_WORKSPACE_CONFLICT: i32 = 11;
pub const EXIT_CDP_UNAVAILABLE: i32 = 12;
pub const EXIT_GATE_MISMATCH: i32 = 13;
pub const EXIT_REVIEW_REJECTED: i32 = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelegateErrorKind {
    LocalError,
    GatewayUnreachable,
    WorkspaceConflict,
    CdpUnavailable,
    GateMismatch,
}

impl DelegateErrorKind {
    pub fn exit_code(self) -> i32 {
        match self {
            Self::LocalError => EXIT_LOCAL_ERROR,
            Self::GatewayUnreachable => EXIT_GATEWAY_UNREACHABLE,
            Self::WorkspaceConflict => EXIT_WORKSPACE_CONFLICT,
            Self::CdpUnavailable => EXIT_CDP_UNAVAILABLE,
            Self::GateMismatch => EXIT_GATE_MISMATCH,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::LocalError => "local_error",
            Self::GatewayUnreachable => "gateway_unreachable",
            Self::WorkspaceConflict => "workspace_conflict",
            Self::CdpUnavailable => "cdp_unavailable",
            Self::GateMismatch => "gate_mismatch",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct DelegateError {
    pub kind: DelegateErrorKind,
    pub message: String,
}

impl DelegateError {
    pub fn new(kind: DelegateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

pub fn parse_web_model_candidates(values: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in values {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty()
                && !out
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(trimmed))
            {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

pub fn exit_reason_for_code(code: i32) -> &'static str {
    match code {
        EXIT_COMPLETED => "completed",
        EXIT_FAILED => "failed",
        EXIT_NEEDS_INPUT => "needs_input",
        EXIT_NEEDS_HUMAN => "needs_human",
        EXIT_TIMED_OUT => "timed_out",
        EXIT_CANCELLED => "cancelled",
        EXIT_COMPLETED_UNREPORTED => "completed_unreported",
        EXIT_GATEWAY_UNREACHABLE => "gateway_unreachable",
        EXIT_WORKSPACE_CONFLICT => "workspace_conflict",
        EXIT_CDP_UNAVAILABLE => "cdp_unavailable",
        EXIT_GATE_MISMATCH => "gate_mismatch",
        EXIT_REVIEW_REJECTED => "review_rejected",
        _ => "local_error",
    }
}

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
    pub acceptance_commands: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: u64,
    pub max_acceptance_retries: u32,
    pub template: Option<TaskTemplate>,
    pub context_files: Vec<String>,
    pub review_feedback: Option<String>,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    pub web_model_candidates: Vec<String>,
    pub continue_chat: bool,
    pub force: bool,
    pub timeout_sec: u64,
    pub approval_timeout_sec: u64,
    pub max_auto_relays: u32,
    pub nudge_once: bool,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub report_path: Option<PathBuf>,
    pub max_stdout_bytes: usize,
    pub cross_review: bool,
    pub review_model_candidates: Vec<String>,
    pub review_timeout_sec: u64,
    pub fail_on_review_blocker: bool,
    pub persist_session: bool,
    pub batch_id: Option<String>,
    pub batch_index: Option<usize>,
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CrossReviewSummary {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<String>,
    #[serde(default)]
    pub blocker_count: usize,
    #[serde(default)]
    pub warning_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_report_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FullDelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub auto_relays: u32,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default)]
    pub acceptance_summary: Vec<String>,
    #[serde(default)]
    pub acceptance_history: Vec<AcceptanceAttempt>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub verification: Option<String>,
    pub git_diff_stat: String,
    pub ledger_summary: String,
    #[serde(default)]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    pub web_reply_excerpt: Option<String>,
    pub action_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CrossReviewSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DelegateReport {
    pub task_id: String,
    pub status: TaskStatus,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    pub mcp_tool_calls: u64,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub auto_relays: u32,
    pub chat_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_passed: Option<bool>,
    #[serde(default)]
    pub acceptance_attempts: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub acceptance_summary: Vec<String>,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub git_diff_stat: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_points: Vec<String>,
    pub questions: Vec<String>,
    pub blockers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_reply_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_required: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<CrossReviewSummary>,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

pub fn exit_code_for_status(status: TaskStatus) -> i32 {
    match status {
        TaskStatus::Completed => EXIT_COMPLETED,
        TaskStatus::Failed => EXIT_FAILED,
        TaskStatus::NeedsInput => EXIT_NEEDS_INPUT,
        TaskStatus::NeedsHuman => EXIT_NEEDS_HUMAN,
        TaskStatus::TimedOut => EXIT_TIMED_OUT,
        TaskStatus::Cancelled => EXIT_CANCELLED,
        TaskStatus::CompletedUnreported => EXIT_COMPLETED_UNREPORTED,
        TaskStatus::Pending | TaskStatus::Claimed | TaskStatus::Running => EXIT_LOCAL_ERROR,
    }
}

pub fn exit_reason_for_status(status: TaskStatus) -> &'static str {
    exit_reason_for_code(exit_code_for_status(status))
}

enum WebBackend {
    Extension {
        port: u16,
    },
    Cdp {
        cdp_port: u16,
        targets: Vec<CdpTarget>,
    },
}

enum WebTabSession {
    Extension { port: u16, tab_id: i64 },
    Cdp(CdpClient),
}

impl WebTabSession {
    async fn probe_page(&self, selectors: &DomSelectors) -> Result<PageProbe, DomError> {
        match self {
            Self::Extension { port, tab_id } => client_probe_page(*port, *tab_id, selectors).await,
            Self::Cdp(cdp) => probe_page(cdp, selectors).await,
        }
    }

    async fn read_last_reply(&self, selectors: &DomSelectors) -> Result<String, DomError> {
        match self {
            Self::Extension { port, tab_id } => {
                client_read_last_reply(*port, *tab_id, selectors).await
            }
            Self::Cdp(cdp) => read_last_reply(cdp, selectors).await,
        }
    }

    async fn ensure_ui_mode(
        &self,
        selectors: &DomSelectors,
        expected_mode: &str,
    ) -> Result<String, DomError> {
        match self {
            Self::Extension { port, tab_id } => {
                client_ensure_ui_mode(*port, *tab_id, selectors, expected_mode).await
            }
            Self::Cdp(cdp) => ensure_ui_mode(cdp, selectors, expected_mode).await,
        }
    }

    async fn ensure_web_model_candidates(
        &self,
        selectors: &DomSelectors,
        candidates: &[String],
    ) -> Result<String, DomError> {
        match self {
            Self::Extension { port, tab_id } => {
                client_ensure_web_model_candidates(*port, *tab_id, selectors, candidates).await
            }
            Self::Cdp(cdp) => ensure_web_model_candidates(cdp, selectors, candidates).await,
        }
    }

    async fn send_prompt(
        &self,
        selectors: &DomSelectors,
        mention: Option<&str>,
        text: &str,
    ) -> Result<(), DomError> {
        match self {
            Self::Extension { port, tab_id } => {
                let _ = client_send_prompt(*port, *tab_id, selectors, mention, text, false).await?;
                Ok(())
            }
            Self::Cdp(cdp) => send_prompt(cdp, selectors, mention, text).await,
        }
    }

    async fn send_prompt_quiet(
        &self,
        selectors: &DomSelectors,
        text: &str,
    ) -> Result<bool, DomError> {
        match self {
            Self::Extension { port, tab_id } => {
                client_send_prompt(*port, *tab_id, selectors, None, text, true).await
            }
            Self::Cdp(cdp) => send_prompt_quiet(cdp, selectors, text).await,
        }
    }

    async fn eval_current_url(&self, selectors: &DomSelectors) -> Option<String> {
        match self {
            Self::Extension { port, tab_id } => client_probe_page(*port, *tab_id, selectors)
                .await
                .ok()
                .map(|p| p.url)
                .filter(|u| !u.is_empty()),
            Self::Cdp(cdp) => tokio::time::timeout(
                Duration::from_millis(800),
                cdp.eval_json("location.href || ''"),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .and_then(|v| v.as_str().map(str::to_owned))
            .filter(|u| !u.is_empty()),
        }
    }
}

pub async fn run_probe_cdp(cdp_port: u16, selectors_path: Option<&Path>) -> i32 {
    run_probe_browser(None, cdp_port, selectors_path).await
}

pub async fn run_probe_browser(
    gateway_port: Option<u16>,
    cdp_port: u16,
    selectors_path: Option<&Path>,
) -> i32 {
    let selectors = match DomSelectors::load_optional(selectors_path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("gemlatch task probe-cdp: {err}");
            return 1;
        }
    };

    let check_bridge_port = gateway_port.or(if cdp_port == 9222 { Some(3006) } else { None });
    if let Some(gw_port) = check_bridge_port
        && cdp_port == 9222
        && let Some(st) = bridge_client_status(gw_port).await
        && st.connected
    {
        return probe_via_extension_bridge(gw_port, cdp_port, &selectors, st.extension_version)
            .await;
    }

    let targets = match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(t) => t,
        Err(err) => {
            if let Some(gw_port) = check_bridge_port
                && let Some(st) = bridge_client_status(gw_port).await
                && st.connected
            {
                return probe_via_extension_bridge(
                    gw_port,
                    cdp_port,
                    &selectors,
                    st.extension_version,
                )
                .await;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "transport": "none",
                    "cdp_port": cdp_port,
                    "gateway_port": check_bridge_port,
                    "error": err.to_string(),
                    "hint": format!("Load chrome-extension/ in everyday Chrome (zero-CDP mode) or start Chrome with: chrome.exe --remote-debugging-port={cdp_port}")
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
            "transport": "cdp",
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

async fn probe_via_extension_bridge(
    gw_port: u16,
    cdp_port: u16,
    selectors: &DomSelectors,
    extension_version: Option<String>,
) -> i32 {
    match client_list_tabs(gw_port).await {
        Ok(tabs) => {
            let gemini_tab = tabs.iter().find(|t| t.url.contains("gemini.google.com"));
            let mut probe_result: Option<PageProbe> = None;
            let mut probe_error: Option<String> = None;
            if let Some(tab) = gemini_tab {
                match client_probe_page(gw_port, tab.tab_id, selectors).await {
                    Ok(p) => probe_result = Some(p),
                    Err(e) => probe_error = Some(e.to_string()),
                }
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": probe_error.is_none(),
                    "transport": "extension_bridge",
                    "gateway_port": gw_port,
                    "cdp_port": cdp_port,
                    "extension_version": extension_version,
                    "page_tabs": tabs.len(),
                    "gemini_tab_found": gemini_tab.is_some(),
                    "gemini_tab": gemini_tab.map(|t| json!({"id": t.id, "tab_id": t.tab_id, "title": t.title, "url": t.url})),
                    "probe": probe_result,
                    "error": probe_error,
                }))
                .unwrap_or_default()
            );
            if probe_error.is_none() { 0 } else { 1 }
        }
        Err(err) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "transport": "extension_bridge",
                    "gateway_port": gw_port,
                    "error": err,
                }))
                .unwrap_or_default()
            );
            1
        }
    }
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
    acceptance_commands: Vec<String>,
    acceptance_cwd: Option<String>,
    acceptance_timeout_sec: u64,
    max_acceptance_retries: u32,
    template: Option<TaskTemplate>,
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
            "acceptance_commands": acceptance_commands,
            "acceptance_cwd": acceptance_cwd,
            "acceptance_timeout_sec": acceptance_timeout_sec,
            "max_acceptance_retries": max_acceptance_retries,
            "template": template,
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
fn classify_http_error(err: &LocalHttpError, context: &str) -> DelegateError {
    match err {
        LocalHttpError::HttpStatus { status: 409, body } => DelegateError::new(
            DelegateErrorKind::WorkspaceConflict,
            format!("{context}: HTTP 409: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 403, body } => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: HTTP 403: {body}"),
        ),
        LocalHttpError::HttpStatus { status: 400, body } => DelegateError::new(
            DelegateErrorKind::LocalError,
            format!("{context}: HTTP 400: {body}"),
        ),
        _ => DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!("{context}: {err}"),
        ),
    }
}

fn classify_dom_error(err: DomError) -> DelegateError {
    let kind = match &err {
        DomError::UiModeMismatch { .. }
        | DomError::ModelMismatch { .. }
        | DomError::ModelCandidatesMismatch { .. } => DelegateErrorKind::GateMismatch,
        DomError::Selectors(_) => DelegateErrorKind::LocalError,
        DomError::Cdp(_) | DomError::InputNotFound | DomError::SendFailed => {
            DelegateErrorKind::CdpUnavailable
        }
    };
    DelegateError::new(kind, err.to_string())
}

pub fn emit_error_json(err: &DelegateError) -> String {
    serde_json::to_string(&json!({
        "ok": false,
        "exit_code": err.kind.exit_code(),
        "reason": err.kind.reason(),
        "detail": err.message,
    }))
    .unwrap_or_else(|_| "{\"ok\":false,\"exit_code\":1,\"reason\":\"local_error\"}".into())
}

pub async fn run_delegate(opts: DelegateOptions) -> i32 {
    let format = opts.format;
    let max_stdout_bytes = opts.max_stdout_bytes;
    match Box::pin(execute_delegate_internal(opts)).await {
        Ok(report) => {
            emit_report(&report, format, max_stdout_bytes);
            report.exit_code
        }
        Err(err) => {
            eprintln!("gemlatch delegate: {}", err.message);
            if format == OutputFormat::Json {
                println!("{}", emit_error_json(&err));
            }
            err.kind.exit_code()
        }
    }
}

async fn execute_delegate_internal(opts: DelegateOptions) -> Result<DelegateReport, DelegateError> {
    let started = Instant::now();
    let selectors = DomSelectors::load_optional(opts.selectors_path.as_deref())
        .map_err(|err| DelegateError::new(DelegateErrorKind::LocalError, err.to_string()))?;

    let health =
        match get_json::<HealthResponse>(opts.port, "/health", Duration::from_secs(3)).await {
            Ok(h) if h.status == "ok" => h,
            Ok(_) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::GatewayUnreachable,
                    format!("gateway on port {} is not healthy", opts.port),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::GatewayUnreachable,
                    format!("cannot reach gateway on 127.0.0.1:{}: {err}", opts.port),
                ));
            }
        };
    if !health.delegate.unwrap_or(false) {
        return Err(DelegateError::new(
            DelegateErrorKind::GatewayUnreachable,
            format!(
                "gateway on port {} has delegate disabled; restart with --enable-delegate",
                opts.port
            ),
        ));
    }
    let mut workspace_root = health.root.map(PathBuf::from);
    if let Some(target_ws) = &opts.workspace {
        let canonical_target = match fs::canonicalize(target_ws) {
            Ok(p) if p.is_dir() => strip_verbatim_prefix(p),
            Ok(p) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("--workspace is not a directory: {}", p.display()),
                ));
            }
            Err(err) => {
                return Err(DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!("invalid --workspace {}: {err}", target_ws.display()),
                ));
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
                    return Err(classify_http_error(
                        &err,
                        &format!(
                            "failed to switch workspace to {}",
                            canonical_target.display()
                        ),
                    ));
                }
            }
        }
    }

    let backend = resolve_web_backend(opts.port, opts.cdp_port).await?;

    let mode = if opts.continue_chat {
        "continue"
    } else {
        "new"
    };
    let submitted = post_json::<SubmitResponse>(
        opts.port,
        "/local/tasks",
        &json!({
            "prompt": opts.prompt,
            "mode": mode,
            "constraints": opts.constraints,
            "acceptance_criteria": opts.acceptance_criteria,
            "acceptance_commands": opts.acceptance_commands,
            "acceptance_cwd": opts.acceptance_cwd,
            "acceptance_timeout_sec": opts.acceptance_timeout_sec,
            "max_acceptance_retries": opts.max_acceptance_retries,
            "template": opts.template,
            "context_files": opts.context_files,
            "review_feedback": opts.review_feedback,
            "batch_id": opts.batch_id,
            "batch_index": opts.batch_index,
            "force": opts.force,
        }),
        Duration::from_secs(5),
    )
    .await
    .map_err(|err| classify_http_error(&err, "failed to submit task"))?;
    let task_id = submitted.task_id;
    let mut last_seq = submitted.seq;

    let session = if opts.continue_chat {
        workspace_root.as_deref().and_then(load_session)
    } else {
        None
    };
    let (target_id, initial_url, web, skip_mention) =
        match open_backend_session(backend, session.as_ref(), opts.continue_chat).await {
            Ok(quad) => quad,
            Err(err) => {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(err);
            }
        };

    let mut baseline_replies;
    let mut current_url = initial_url;
    let mut web_meta = WebSessionMeta::default();
    let ready_deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Ok(probe) = web.probe_page(&selectors).await {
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
                    &opts.web_model_candidates,
                    reason,
                    None,
                    workspace_root.as_deref(),
                    opts.report_path.as_deref(),
                );
                return Ok(report);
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
            return Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                "Gemini Web input box did not become ready within 25s",
            ));
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    // Hard fail-closed gate for UI mode (e.g. "task") and Web model candidates.
    if let Some(req_mode) = opts.ui_mode.as_deref() {
        if opts.continue_chat && web_meta.ui_mode.is_none() {
            let saved_mode = session.as_ref().and_then(|s| s.ui_mode.as_deref());
            if ui_mode_matches(saved_mode, req_mode) {
                web_meta.ui_mode = saved_mode.map(str::to_owned);
            } else {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(DelegateError::new(
                    DelegateErrorKind::GateMismatch,
                    format!(
                        "cannot verify required --ui-mode '{req_mode}' on --continue tab (saved session ui_mode: {saved_mode:?}); start a fresh tab with --new-chat"
                    ),
                ));
            }
        } else {
            match web.ensure_ui_mode(&selectors, req_mode).await {
                Ok(observed) => web_meta.ui_mode = Some(observed),
                Err(err) => {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    return Err(classify_dom_error(err));
                }
            }
        }
    }

    if !opts.web_model_candidates.is_empty() {
        match web
            .ensure_web_model_candidates(&selectors, &opts.web_model_candidates)
            .await
        {
            Ok(observed) => web_meta.web_model = Some(observed),
            Err(err) => {
                let _ = cancel_remote(opts.port, &task_id, false).await;
                return Err(classify_dom_error(err));
            }
        }
    }

    if opts.ui_mode.is_some() || !opts.web_model_candidates.is_empty() {
        match web.probe_page(&selectors).await {
            Ok(verify) => {
                if let Some(req_mode) = opts.ui_mode.as_deref()
                    && (!opts.continue_chat || verify.ui_mode.is_some())
                    && !ui_mode_matches(verify.ui_mode.as_deref(), req_mode)
                {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    return Err(DelegateError::new(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "pre-send verification failed for --ui-mode '{req_mode}' (observed: {:?})",
                            verify.ui_mode
                        ),
                    ));
                }
                if !opts.web_model_candidates.is_empty()
                    && !opts
                        .web_model_candidates
                        .iter()
                        .any(|c| web_model_matches(verify.web_model.as_deref(), c))
                {
                    let _ = cancel_remote(opts.port, &task_id, false).await;
                    return Err(DelegateError::new(
                        DelegateErrorKind::GateMismatch,
                        format!(
                            "pre-send verification failed for --web-model {:?} (observed: {:?})",
                            opts.web_model_candidates, verify.web_model
                        ),
                    ));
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
                return Err(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    format!("pre-send verification probe failed: {err}"),
                ));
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
    if let Err(err) = web.send_prompt(&selectors, mention_to_use, &trigger).await {
        let _ = cancel_remote(opts.port, &task_id, false).await;
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            format!("failed to send trigger prompt: {err}"),
        ));
    }
    if let Ok(probe) = web.probe_page(&selectors).await
        && !probe.url.is_empty()
    {
        current_url = probe.url;
    }
    let mut session_state = DelegateSession {
        target_id,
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
    if opts.persist_session
        && let Some(root) = workspace_root.as_deref()
    {
        let _ = save_session(root, &session_state);
    }

    let mut auto_relays = 0u32;
    let mut report = Box::pin(watchdog_loop(
        &opts,
        &web,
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
        &mut auto_relays,
    ))
    .await;
    if auto_relays > 0 {
        report.auto_relays = auto_relays;
        if let Some(ref rp) = report.report_path
            && let Ok(raw) = fs::read(rp)
            && let Ok(mut full) = serde_json::from_slice::<FullDelegateReport>(&raw)
        {
            full.auto_relays = auto_relays;
            if let Ok(bytes) = serde_json::to_vec_pretty(&full) {
                let _ = fs::write(rp, bytes);
            }
        }
    }

    if opts.cross_review && report.status == TaskStatus::Completed {
        let review = run_cross_review(&opts, &report, workspace_root.as_deref()).await;
        let rejected = opts.fail_on_review_blocker
            && (review.blocker_count > 0 || review.verdict.as_deref() == Some("CHANGES_REQUESTED"));
        report.review = Some(review);
        if rejected {
            report.exit_code = EXIT_REVIEW_REJECTED;
            report.exit_reason = "review_rejected".to_owned();
        }
        update_persisted_full_report(
            workspace_root.as_deref(),
            opts.report_path.as_deref(),
            &report,
        );
    }

    Ok(report)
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
    persist_session: bool,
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
    if persist_session && let Some(root) = workspace_root {
        let _ = save_session(root, session);
    }
    *last_saved_url = candidate_url.to_owned();
}

async fn refresh_final_chat_url(
    persist_session: bool,
    web: &WebTabSession,
    selectors: &DomSelectors,
    current_url: &mut String,
    workspace_root: Option<&Path>,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
) {
    if is_specific_gemini_chat_url(current_url) {
        maybe_update_session_chat_url(
            persist_session,
            workspace_root,
            session,
            last_saved_url,
            current_url,
        );
        return;
    }
    if let Some(fresh_url) = web.eval_current_url(selectors).await
        && is_specific_gemini_chat_url(&fresh_url)
    {
        *current_url = fresh_url.clone();
        maybe_update_session_chat_url(
            persist_session,
            workspace_root,
            session,
            last_saved_url,
            &fresh_url,
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn watchdog_loop(
    opts: &DelegateOptions,
    web: &WebTabSession,
    selectors: &DomSelectors,
    task_id: &str,
    last_seq: &mut u64,
    mut baseline_replies: usize,
    mut current_url: String,
    session: &mut DelegateSession,
    last_saved_url: &mut String,
    web_meta: &WebSessionMeta,
    workspace_root: Option<&Path>,
    started: Instant,
    auto_relays: &mut u32,
) -> DelegateReport {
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
                opts.persist_session,
                web,
                selectors,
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
            return build_final_report(
                task_id,
                TaskStatus::TimedOut,
                started,
                Some(current_url),
                web_meta,
                &opts.web_model_candidates,
                last_envelope.as_ref(),
                workspace_root,
                opts.report_path.as_deref(),
                None,
                Some("Delegation exceeded --timeout-sec".into()),
            );
        }

        let wait_path = format!(
            "/local/tasks/{task_id}/wait?timeout_ms=2000&after_seq={}",
            *last_seq
        );
        let wait_fut = get_json::<TaskEnvelope>(opts.port, &wait_path, Duration::from_secs(5));
        let probe_fut = web.probe_page(selectors);

        let (wait_res, probe_res) = tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                let _ = cancel_remote(opts.port, task_id, true).await;
                return build_final_report(
                    task_id, TaskStatus::Cancelled, started, Some(current_url), web_meta,
                    &opts.web_model_candidates, last_envelope.as_ref(), workspace_root, opts.report_path.as_deref(), None, Some("Cancelled by Ctrl+C".into()),
                );
            }
            pair = async { tokio::join!(wait_fut, probe_fut) } => pair,
        };

        if let Ok(env) = wait_res {
            *last_seq = env.seq;
            if env.task.status.is_terminal() {
                refresh_final_chat_url(
                    opts.persist_session,
                    web,
                    selectors,
                    &mut current_url,
                    workspace_root,
                    session,
                    last_saved_url,
                )
                .await;
                let status = env.task.status;
                return build_final_report(
                    task_id,
                    status,
                    started,
                    Some(current_url),
                    web_meta,
                    &opts.web_model_candidates,
                    Some(&env),
                    workspace_root,
                    opts.report_path.as_deref(),
                    None,
                    None,
                );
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
                maybe_update_session_chat_url(
                    opts.persist_session,
                    workspace_root,
                    session,
                    last_saved_url,
                    &probe.url,
                );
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
                return build_human_report(
                    task_id,
                    started,
                    Some(current_url),
                    web_meta,
                    &opts.web_model_candidates,
                    reason,
                    last_envelope.as_ref(),
                    workspace_root,
                    opts.report_path.as_deref(),
                );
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
                    return build_human_report(
                        task_id,
                        started,
                        Some(current_url),
                        web_meta,
                        &opts.web_model_candidates,
                        reason,
                        last_envelope.as_ref(),
                        workspace_root,
                        opts.report_path.as_deref(),
                    );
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
                let reply_text = web.read_last_reply(selectors).await.unwrap_or_default();
                if parse_sentinel(&reply_text).is_none()
                    && has_relay_continue_sentinel(&reply_text)
                    && *auto_relays < opts.max_auto_relays
                {
                    let _ = post_json::<Value>(
                        opts.port,
                        "/local/relay/reset",
                        &json!({ "increment_streak": true }),
                        Duration::from_secs(2),
                    )
                    .await;
                    let relay_msg = format!(
                        "继续执行任务 {task_id}（请从上一轮断点继续，全部完成后调用 report_task_done）。"
                    );
                    if web
                        .send_prompt_quiet(selectors, &relay_msg)
                        .await
                        .unwrap_or(false)
                    {
                        *auto_relays = auto_relays.saturating_add(1);
                        baseline_replies = probe.reply_count;
                        last_reply_len = 0;
                        idle_samples = 0;
                        last_idle_sample_at = None;
                        nudge_deadline = None;
                        continue;
                    }
                }
                if opts.nudge_once && !nudged {
                    nudged = true;
                    idle_samples = 0;
                    last_idle_sample_at = None;
                    nudge_deadline = Some(Instant::now() + Duration::from_secs(30));
                    let nudge =
                        format!("Please call report_task_done for task_id=\"{task_id}\" now.");
                    let _ = web.send_prompt(selectors, None, &nudge).await;
                    continue;
                }
                if nudge_deadline.is_none_or(|d| Instant::now() >= d) {
                    refresh_final_chat_url(
                        opts.persist_session,
                        web,
                        selectors,
                        &mut current_url,
                        workspace_root,
                        session,
                        last_saved_url,
                    )
                    .await;
                    return finish_with_fallback(
                        opts.port,
                        task_id,
                        started,
                        Some(current_url),
                        web_meta,
                        &opts.web_model_candidates,
                        &reply_text,
                        last_envelope.as_ref(),
                        workspace_root,
                        opts.report_path.as_deref(),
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

async fn resolve_web_backend(port: u16, cdp_port: u16) -> Result<WebBackend, DelegateError> {
    if cdp_port == 9222 {
        if let Some(st) = bridge_client_status(port).await
            && st.connected
        {
            return Ok(WebBackend::Extension { port });
        }
        if let Ok(targets) = list_targets(cdp_port, Duration::from_secs(2)).await {
            return Ok(WebBackend::Cdp { cdp_port, targets });
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        if let Some(st) = bridge_client_status(port).await
            && st.connected
        {
            return Ok(WebBackend::Extension { port });
        }
        return Err(DelegateError::new(
            DelegateErrorKind::CdpUnavailable,
            format!(
                "Neither GemLatch Chrome Extension Bridge (gateway 127.0.0.1:{port}) nor Chrome CDP (127.0.0.1:{cdp_port}) is available. Load `chrome-extension/` in everyday Chrome (`chrome://extensions`) or launch Chrome with `--remote-debugging-port={cdp_port}`."
            ),
        ));
    }

    match list_targets(cdp_port, Duration::from_secs(3)).await {
        Ok(targets) => Ok(WebBackend::Cdp { cdp_port, targets }),
        Err(err) => {
            if let Some(st) = bridge_client_status(port).await
                && st.connected
            {
                return Ok(WebBackend::Extension { port });
            }
            Err(DelegateError::new(
                DelegateErrorKind::CdpUnavailable,
                format!(
                    "Chrome CDP on 127.0.0.1:{cdp_port} unavailable ({err}). Load `chrome-extension/` in Chrome or launch Chrome with --remote-debugging-port={cdp_port}"
                ),
            ))
        }
    }
}

async fn open_backend_session(
    backend: WebBackend,
    session: Option<&DelegateSession>,
    continue_chat: bool,
) -> Result<(String, String, WebTabSession, bool), DelegateError> {
    match backend {
        WebBackend::Extension { port } => {
            if continue_chat {
                let tabs = client_list_tabs(port)
                    .await
                    .map_err(|e| DelegateError::new(DelegateErrorKind::CdpUnavailable, e))?;
                let found: Option<&BridgeTab> = session.and_then(|sess| {
                    tabs.iter()
                        .find(|t| t.id == sess.target_id || t.url == sess.chat_url)
                });
                let Some(tab) = found else {
                    return Err(DelegateError::new(
                        DelegateErrorKind::CdpUnavailable,
                        "no matching previous delegate session tab found for --continue; start a fresh chat with --new-chat",
                    ));
                };
                let _ = client_activate_tab(port, tab.tab_id).await;
                Ok((
                    tab.id.clone(),
                    tab.url.clone(),
                    WebTabSession::Extension {
                        port,
                        tab_id: tab.tab_id,
                    },
                    true,
                ))
            } else {
                let tab = client_open_tab(port, GEMINI_APP_URL).await.map_err(|e| {
                    DelegateError::new(
                        DelegateErrorKind::CdpUnavailable,
                        format!("failed to open Gemini tab via Extension Bridge: {e}"),
                    )
                })?;
                Ok((
                    tab.id,
                    tab.url,
                    WebTabSession::Extension {
                        port,
                        tab_id: tab.tab_id,
                    },
                    false,
                ))
            }
        }
        WebBackend::Cdp { cdp_port, targets } => {
            let (target, skip_mention) =
                select_or_open_tab(cdp_port, &targets, session, continue_chat)
                    .await
                    .map_err(|e| DelegateError::new(DelegateErrorKind::CdpUnavailable, e))?;
            let Some(ws_url) = target.web_socket_debugger_url.as_deref() else {
                return Err(DelegateError::new(
                    DelegateErrorKind::CdpUnavailable,
                    "selected Chrome tab has no webSocketDebuggerUrl",
                ));
            };
            let cdp = CdpClient::connect(ws_url, Duration::from_secs(5))
                .await
                .map_err(|err| {
                    DelegateError::new(
                        DelegateErrorKind::CdpUnavailable,
                        format!("CDP connect failed: {err}"),
                    )
                })?;
            Ok((target.id, target.url, WebTabSession::Cdp(cdp), skip_mention))
        }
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
    requested_models: &[String],
    reply_text: &str,
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
    report_path_override: Option<&Path>,
) -> DelegateReport {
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
        return assemble_and_persist_reports(
            task_id,
            status,
            started,
            chat_url,
            web_meta,
            requested_models,
            envelope,
            workspace_root,
            report_path_override,
            sentinel.summary,
            sentinel.changed_files,
            sentinel.verification,
            git_stat,
            sentinel.risk_points,
            sentinel.questions,
            sentinel.blockers,
            Some(reply_text.to_owned()),
            None,
            false,
        );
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
    build_final_report(
        task_id,
        status,
        started,
        chat_url,
        web_meta,
        requested_models,
        envelope,
        workspace_root,
        report_path_override,
        Some(trimmed.to_owned()),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_final_report(
    task_id: &str,
    status: TaskStatus,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &WebSessionMeta,
    requested_models: &[String],
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
    report_path_override: Option<&Path>,
    web_reply_excerpt: Option<String>,
    action_required: Option<String>,
) -> DelegateReport {
    let git_stat = workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    let rep = envelope.and_then(|e| e.task.report.as_ref());
    let raw_summary_empty = rep.is_none_or(|r| r.summary.trim().is_empty());
    let summary = rep.map(|r| r.summary.clone()).unwrap_or_else(|| match status {
        TaskStatus::CompletedUnreported => "Gemini Web finished without calling report_task_done; see web_reply_excerpt and git_diff_stat.".into(),
        TaskStatus::NeedsInput => "Gemini Web asked a clarifying question; see web_reply_excerpt.".into(),
        TaskStatus::TimedOut => "Delegated task timed out.".into(),
        TaskStatus::Cancelled => "Delegated task was cancelled.".into(),
        _ => format!("Task ended with status {status:?}."),
    });
    assemble_and_persist_reports(
        task_id,
        status,
        started,
        chat_url,
        web_meta,
        requested_models,
        envelope,
        workspace_root,
        report_path_override,
        summary,
        rep.map(|r| r.changed_files.clone()).unwrap_or_default(),
        rep.and_then(|r| r.verification.clone()),
        git_stat,
        rep.map(|r| r.risk_points.clone()).unwrap_or_default(),
        rep.map(|r| r.questions.clone()).unwrap_or_default(),
        rep.map(|r| r.blockers.clone()).unwrap_or_default(),
        web_reply_excerpt,
        action_required,
        raw_summary_empty,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_human_report(
    task_id: &str,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &WebSessionMeta,
    requested_models: &[String],
    reason: &str,
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
    report_path_override: Option<&Path>,
) -> DelegateReport {
    let git_stat = workspace_root
        .map(compute_git_diff_stat)
        .unwrap_or_default();
    assemble_and_persist_reports(
        task_id,
        TaskStatus::NeedsHuman,
        started,
        chat_url,
        web_meta,
        requested_models,
        envelope,
        workspace_root,
        report_path_override,
        reason.to_owned(),
        Vec::new(),
        None,
        git_stat,
        Vec::new(),
        Vec::new(),
        vec![reason.to_owned()],
        None,
        Some(reason.to_owned()),
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn assemble_and_persist_reports(
    task_id: &str,
    status: TaskStatus,
    started: Instant,
    chat_url: Option<String>,
    web_meta: &WebSessionMeta,
    requested_models: &[String],
    envelope: Option<&TaskEnvelope>,
    workspace_root: Option<&Path>,
    report_path_override: Option<&Path>,
    summary: String,
    changed_files: Vec<String>,
    verification: Option<String>,
    git_stat: String,
    risk_points: Vec<String>,
    questions: Vec<String>,
    blockers: Vec<String>,
    web_reply_excerpt: Option<String>,
    action_required: Option<String>,
    allow_compact_excerpt: bool,
) -> DelegateReport {
    let exit_code = exit_code_for_status(status);
    let exit_reason = exit_reason_for_code(exit_code).to_owned();
    let duration_ms = started.elapsed().as_millis() as u64;
    let mcp_tool_calls = envelope.map_or(0, |e| e.mcp_heartbeat.total_calls_for_task);
    let ledger_summary = envelope
        .and_then(|e| e.ledger_summary.as_deref())
        .unwrap_or("")
        .to_owned();
    let acceptance_attempts = envelope.map_or(0, |e| e.task.acceptance_attempts);
    let acceptance_history = envelope
        .map(|e| e.task.acceptance_history.clone())
        .unwrap_or_default();
    let acceptance_passed = if status == TaskStatus::CompletedUnreported
        && envelope.is_some_and(|e| !e.task.acceptance_commands.is_empty())
    {
        Some(false)
    } else {
        envelope
            .and_then(|e| e.task.report.as_ref().and_then(|r| r.acceptance_passed))
            .or_else(|| acceptance_history.last().map(|a| a.passed))
    };
    let acceptance_summary = format_acceptance_summary(&acceptance_history);

    let mut full_report = FullDelegateReport {
        task_id: task_id.to_owned(),
        status,
        exit_code,
        exit_reason: exit_reason.clone(),
        duration_ms,
        mcp_tool_calls,
        auto_relays: 0,
        chat_url: chat_url.clone(),
        ui_mode: web_meta.ui_mode.clone(),
        web_model: web_meta.web_model.clone(),
        requested_models: requested_models.to_vec(),
        report_path: None,
        acceptance_passed,
        acceptance_attempts,
        acceptance_summary: acceptance_summary.clone(),
        acceptance_history,
        summary: summary.clone(),
        changed_files: changed_files.clone(),
        verification,
        git_diff_stat: git_stat.clone(),
        ledger_summary,
        risk_points: risk_points.clone(),
        questions: questions.clone(),
        blockers: blockers.clone(),
        web_reply_excerpt: web_reply_excerpt.clone(),
        action_required: action_required.clone(),
        review: None,
    };
    let report_path = write_full_report(&mut full_report, workspace_root, report_path_override);

    let compact_excerpt = if allow_compact_excerpt
        && matches!(
            status,
            TaskStatus::CompletedUnreported | TaskStatus::NeedsInput | TaskStatus::NeedsHuman
        ) {
        web_reply_excerpt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| truncate_utf8(s, MAX_WEB_EXCERPT_BYTES, "…"))
    } else {
        None
    };
    let compact_requested_models = if requested_models.len() > 1 {
        requested_models.to_vec()
    } else {
        Vec::new()
    };

    DelegateReport {
        task_id: task_id.to_owned(),
        status,
        exit_code,
        exit_reason,
        duration_ms,
        mcp_tool_calls,
        auto_relays: 0,
        chat_url,
        ui_mode: web_meta.ui_mode.clone(),
        web_model: web_meta.web_model.clone(),
        requested_models: compact_requested_models,
        report_path,
        acceptance_passed,
        acceptance_attempts,
        acceptance_summary,
        summary,
        changed_files,
        git_diff_stat: git_stat,
        risk_points,
        questions,
        blockers,
        web_reply_excerpt: compact_excerpt,
        action_required,
        review: None,
    }
}

fn update_persisted_full_report(
    workspace_root: Option<&Path>,
    report_path_override: Option<&Path>,
    compact: &DelegateReport,
) {
    let raw_target = match report_path_override {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => workspace_root.unwrap_or(Path::new(".")).join(p),
        None => workspace_root
            .unwrap_or(Path::new("."))
            .join(".mcp-trash")
            .join("reports")
            .join(format!("{}.json", compact.task_id)),
    };
    let Ok(bytes) = fs::read(&raw_target) else {
        return;
    };
    let Ok(mut full) = serde_json::from_slice::<FullDelegateReport>(&bytes) else {
        return;
    };
    full.exit_code = compact.exit_code;
    full.exit_reason = compact.exit_reason.clone();
    full.review = compact.review.clone();
    let _ = write_full_report(&mut full, workspace_root, report_path_override);
}

fn format_acceptance_summary(history: &[AcceptanceAttempt]) -> Vec<String> {
    let Some(last) = history.last() else {
        return Vec::new();
    };
    last.results
        .iter()
        .map(|r| {
            let verdict = if r.passed { "PASS" } else { "FAIL" };
            let detail = if r.timed_out {
                "timeout".to_owned()
            } else if let Some(code) = r.exit_code {
                format!("exit={code}")
            } else {
                "exit=none".to_owned()
            };
            format!("{} => {verdict} ({detail}, {}ms)", r.command, r.duration_ms)
        })
        .collect()
}

fn write_full_report(
    report: &mut FullDelegateReport,
    workspace_root: Option<&Path>,
    override_path: Option<&Path>,
) -> Option<String> {
    let raw_target = match override_path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => workspace_root.unwrap_or(Path::new(".")).join(p),
        None => workspace_root
            .unwrap_or(Path::new("."))
            .join(".mcp-trash")
            .join("reports")
            .join(format!("{}.json", report.task_id)),
    };
    let parent = raw_target.parent()?;
    if fs::create_dir_all(parent).is_err() {
        return None;
    }
    let abs_target = fs::canonicalize(parent)
        .ok()
        .and_then(|p| raw_target.file_name().map(|name| p.join(name)))
        .unwrap_or_else(|| raw_target.clone());
    let display_path = strip_verbatim_prefix(&abs_target).display().to_string();
    report.report_path = Some(display_path.clone());
    let Ok(bytes) = serde_json::to_vec_pretty(report) else {
        return None;
    };
    let Ok(mut temp) = NamedTempFile::new_in(parent) else {
        return None;
    };
    if temp.write_all(&bytes).is_err() || temp.as_file().sync_all().is_err() {
        return None;
    }
    if temp.persist(&abs_target).is_err() {
        return None;
    }
    Some(display_path)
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
    if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
        *excerpt = truncate_utf8(excerpt, MAX_WEB_EXCERPT_BYTES, "…");
    }
    for cap in [1024usize, 512, 256, 128, 64, 0] {
        if cap == 0 {
            trimmed.web_reply_excerpt = None;
            if let Some(ref mut rev) = trimmed.review {
                rev.summary = None;
            }
        } else {
            if let Some(ref mut excerpt) = trimmed.web_reply_excerpt {
                *excerpt = truncate_utf8(excerpt, cap.min(MAX_WEB_EXCERPT_BYTES), "…");
            }
            if let Some(ref mut rev) = trimmed.review
                && let Some(ref mut rev_sum) = rev.summary
            {
                *rev_sum = truncate_utf8(rev_sum, cap.min(256), "…");
            }
        }
        trimmed.git_diff_stat = truncate_utf8(&trimmed.git_diff_stat, cap, "…");
        trimmed.summary = truncate_utf8(&trimmed.summary, cap.max(128), "…");
        if let Some(ref mut action) = trimmed.action_required {
            *action = truncate_utf8(action, cap.max(64), "…");
        }
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.web_reply_excerpt = None;
    trimmed.git_diff_stat.clear();
    trimmed.changed_files.truncate(8);
    trimmed.acceptance_summary.truncate(4);
    trimmed.risk_points.truncate(4);
    trimmed.questions.truncate(4);
    trimmed.blockers.truncate(4);
    trimmed.requested_models.clear();
    if let Some(ref mut rev) = trimmed.review {
        rev.summary = None;
        rev.review_chat_url = None;
        rev.review_report_path = None;
    }
    trimmed.summary = truncate_utf8(&trimmed.summary, 128, "…");
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    trimmed.changed_files.clear();
    trimmed.acceptance_summary.clear();
    trimmed.risk_points.clear();
    trimmed.questions.clear();
    trimmed.blockers.clear();
    trimmed.action_required = None;
    trimmed.chat_url = None;
    trimmed.ui_mode = None;
    trimmed.web_model = None;
    for sum_cap in [128usize, 64, 32, 0] {
        trimmed.summary = if sum_cap == 0 {
            String::new()
        } else {
            truncate_utf8(&trimmed.summary, sum_cap, "…")
        };
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.review = None;
    serde_json::to_string(&trimmed).unwrap_or_else(|_| "{}".into())
}

fn emit_report(report: &DelegateReport, format: OutputFormat, max_stdout_bytes: usize) {
    match format {
        OutputFormat::Json => {
            println!("{}", serialize_bounded_json(report, max_stdout_bytes));
        }
        OutputFormat::Markdown => {
            let mut out = format!(
                "## GemLatch Delegate Report (`{}`)\n- **Status**: `{:?}` (exit={})\n- **Duration**: {} ms\n- **MCP calls**: {}\n",
                report.task_id,
                report.status,
                report.exit_code,
                report.duration_ms,
                report.mcp_tool_calls
            );
            if let Some(path) = &report.report_path {
                out.push_str(&format!("- **Full Report**: `{path}`\n"));
            }
            if let Some(passed) = report.acceptance_passed {
                out.push_str(&format!(
                    "- **Acceptance**: {} (attempts: {})\n",
                    if passed { "PASS" } else { "FAIL" },
                    report.acceptance_attempts
                ));
            }
            if let Some(url) = &report.chat_url {
                out.push_str(&format!("- **Chat**: {url}\n"));
            }
            if let Some(mode) = &report.ui_mode {
                out.push_str(&format!("- **UI Mode**: `{mode}`\n"));
            }
            if let Some(model) = &report.web_model {
                out.push_str(&format!("- **Web Model**: `{model}`\n"));
            }
            if !report.acceptance_summary.is_empty() {
                out.push_str("\n### Acceptance Summary\n");
                for item in &report.acceptance_summary {
                    out.push_str(&format!("- {item}\n"));
                }
            }
            out.push_str(&format!("\n### Summary\n{}\n", report.summary));
            if !report.risk_points.is_empty() {
                out.push_str("\n### Risk Points\n");
                for r in &report.risk_points {
                    out.push_str(&format!("- {r}\n"));
                }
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
            println!("{}", truncate_utf8(&out, max_stdout_bytes, "\n[truncated]"));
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

fn has_workspace_git_diff(root: &Path) -> bool {
    if !compute_git_diff_stat(root).trim().is_empty() {
        return true;
    }
    let output = std::process::Command::new("git")
        .current_dir(strip_verbatim_prefix(root))
        .args([
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            "--",
            ".",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output();
    output.ok().is_some_and(|out| {
        out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    })
}

fn contains_unnegated_verdict_keyword(upper: &str, keyword: &str) -> bool {
    let bytes = upper.as_bytes();
    let mut search_from = 0;
    while let Some(rel_idx) = upper[search_from..].find(keyword) {
        let start = search_from + rel_idx;
        let end = start + keyword.len();
        search_from = end;

        let prev_ok = upper[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        let next_ok = upper[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
        if !prev_ok || !next_ok {
            continue;
        }

        let line_start = bytes[..start]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |idx| idx + 1);
        let prefix = upper[line_start..start].trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, '*' | '`' | '"' | '\'' | '(' | '[')
        });
        let prev_word = prefix
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
            .rfind(|w| !w.is_empty());
        if matches!(
            prev_word,
            Some(
                "NO" | "NOT"
                    | "CANNOT"
                    | "CAN'T"
                    | "CANT"
                    | "DON'T"
                    | "DONT"
                    | "DOESN'T"
                    | "DOESNT"
                    | "DIDN'T"
                    | "DIDNT"
                    | "WON'T"
                    | "WONT"
                    | "NEVER"
                    | "WITHOUT"
                    | "NEITHER"
                    | "NOR"
                    | "NONE"
            )
        ) {
            continue;
        }
        return true;
    }
    false
}

fn strip_finding_prefix(line: &str) -> &str {
    let mut s = line.trim();
    loop {
        let before = s;
        s = s.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '-' | '*' | '+' | '>' | '#' | '`' | '•')
        });
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            let rest = &s[digits..];
            if let Some(after_punct) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))
                && (after_punct.is_empty()
                    || after_punct.chars().next().is_some_and(char::is_whitespace))
            {
                s = after_punct.trim_start();
            }
        }
        if s == before {
            break;
        }
    }
    s
}

pub fn parse_review_findings(text: &str) -> (Option<String>, usize, usize) {
    let upper = text.to_ascii_uppercase();
    let mut blocker_count = 0usize;
    let mut warning_count = 0usize;
    let mut unfenced_lines = Vec::new();
    let mut in_fence = false;
    for line in upper.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        unfenced_lines.push(line);
        let finding = strip_finding_prefix(line);
        if finding.starts_with("[BLOCKER]") {
            blocker_count += 1;
        } else if finding.starts_with("[WARNING]") {
            warning_count += 1;
        }
    }
    let mut verdict = None;
    for line in unfenced_lines.iter().rev() {
        let stripped = line
            .trim()
            .trim_matches(|c: char| c.is_whitespace() || matches!(c, '*' | '`' | '#' | '-' | '>'));
        if let Some(rest) = stripped.strip_prefix("VERDICT:") {
            let token = rest
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| matches!(c, '*' | '`' | ',' | '.' | ';'));
            if matches!(token, "APPROVE" | "CHANGES_REQUESTED" | "COMMENT") {
                verdict = Some(token.to_owned());
                break;
            }
        }
    }
    if verdict.is_none() {
        let unfenced = unfenced_lines.join("\n");
        if contains_unnegated_verdict_keyword(&unfenced, "CHANGES_REQUESTED") {
            verdict = Some("CHANGES_REQUESTED".into());
        } else if contains_unnegated_verdict_keyword(&unfenced, "APPROVE") {
            verdict = Some("APPROVE".into());
        } else if contains_unnegated_verdict_keyword(&unfenced, "COMMENT") {
            verdict = Some("COMMENT".into());
        }
    }
    (verdict, blocker_count, warning_count)
}

async fn run_cross_review(
    primary_opts: &DelegateOptions,
    primary_report: &DelegateReport,
    workspace_root: Option<&Path>,
) -> CrossReviewSummary {
    let has_git_diff = workspace_root.is_some_and(has_workspace_git_diff);
    if primary_report.changed_files.is_empty() && !has_git_diff {
        return CrossReviewSummary {
            status: "skipped_no_changes".into(),
            verdict: None,
            blocker_count: 0,
            warning_count: 0,
            summary: Some("Skipped cross-review: no changed_files or workspace git diff.".into()),
            review_task_id: None,
            review_chat_url: None,
            review_report_path: None,
        };
    }

    let review_models = if primary_opts.review_model_candidates.is_empty() {
        primary_opts.web_model_candidates.clone()
    } else {
        primary_opts.review_model_candidates.clone()
    };
    let goal_excerpt = truncate_utf8(&primary_opts.prompt, 1200, "\n[truncated]");
    let constraints_text = if primary_opts.constraints.is_empty() {
        "(none)".into()
    } else {
        primary_opts.constraints.join("; ")
    };
    let files_text = if primary_report.changed_files.is_empty() {
        "(see git_diff)".into()
    } else {
        primary_report.changed_files.join(", ")
    };
    let acceptance_text = if primary_report.acceptance_summary.is_empty() {
        format!("{:?}", primary_report.acceptance_passed)
    } else {
        primary_report.acceptance_summary.join("; ")
    };
    let review_prompt = format!(
        "Perform an independent read-only cross-review of the primary task changes.\n\n\
         Primary task goal:\n{goal_excerpt}\n\n\
         Constraints: {constraints_text}\n\
         Reported changed_files: {files_text}\n\
         Acceptance result: {acceptance_text}\n\n\
         Instructions:\n\
         - Use ONLY read-only tools (`git_diff`, `batch_read`, `code_search`, `code_outline`) to inspect the real diff.\n\
         - Categorize every finding with `[BLOCKER]`, `[WARNING]`, or `[NIT]`.\n\
         - In your `report_task_done` `summary`, include an explicit `VERDICT: APPROVE`, `VERDICT: CHANGES_REQUESTED`, or `VERDICT: COMMENT`.\n\
         - Call `report_task_done` when finished."
    );

    let review_opts = DelegateOptions {
        prompt: review_prompt,
        constraints: vec![
            "Strictly read-only review: do NOT modify files or run mutating commands.".into(),
        ],
        acceptance_criteria: vec![],
        acceptance_commands: vec![],
        acceptance_cwd: None,
        acceptance_timeout_sec: primary_opts.acceptance_timeout_sec,
        max_acceptance_retries: 1,
        template: Some(TaskTemplate::Review),
        context_files: primary_report.changed_files.clone(),
        review_feedback: None,
        port: primary_opts.port,
        cdp_port: primary_opts.cdp_port,
        mention: primary_opts.mention.clone(),
        ui_mode: primary_opts.ui_mode.clone(),
        web_model_candidates: review_models,
        continue_chat: false,
        force: false,
        timeout_sec: primary_opts.review_timeout_sec.max(10),
        approval_timeout_sec: primary_opts.approval_timeout_sec,
        max_auto_relays: primary_opts.max_auto_relays,
        nudge_once: primary_opts.nudge_once,
        format: primary_opts.format,
        selectors_path: primary_opts.selectors_path.clone(),
        workspace: primary_opts.workspace.clone(),
        report_path: None,
        max_stdout_bytes: primary_opts.max_stdout_bytes,
        cross_review: false,
        review_model_candidates: vec![],
        review_timeout_sec: primary_opts.review_timeout_sec,
        fail_on_review_blocker: false,
        persist_session: false,
        batch_id: primary_opts.batch_id.clone(),
        batch_index: primary_opts.batch_index,
    };

    match Box::pin(execute_delegate_internal(review_opts)).await {
        Ok(rev) => {
            let combined_text = format!("{}\n{}", rev.summary, rev.blockers.join("\n"));
            let (verdict, blocker_count, warning_count) = parse_review_findings(&combined_text);
            CrossReviewSummary {
                status: rev.exit_reason,
                verdict,
                blocker_count,
                warning_count,
                summary: Some(truncate_utf8(&rev.summary, 600, "…")),
                review_task_id: Some(rev.task_id),
                review_chat_url: rev.chat_url,
                review_report_path: rev.report_path,
            }
        }
        Err(err) => CrossReviewSummary {
            status: err.kind.reason().into(),
            verdict: None,
            blocker_count: 0,
            warning_count: 0,
            summary: Some(truncate_utf8(&err.message, 400, "…")),
            review_task_id: None,
            review_chat_url: None,
            review_report_path: None,
        },
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BatchDefaults {
    pub workspace: Option<PathBuf>,
    pub ui_mode: Option<String>,
    pub web_model: Option<StringOrVec>,
    pub mention: Option<String>,
    pub timeout_sec: Option<u64>,
    pub approval_timeout_sec: Option<u64>,
    pub acceptance_timeout_sec: Option<u64>,
    pub max_acceptance_retries: Option<u32>,
    pub cross_review: Option<bool>,
    pub review_model: Option<StringOrVec>,
    pub review_timeout_sec: Option<u64>,
    pub fail_on_review_blocker: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BatchTaskItem {
    pub id: Option<String>,
    pub prompt: Option<String>,
    pub task_file: Option<PathBuf>,
    pub template: Option<TaskTemplate>,
    pub mode: Option<String>,
    pub workspace: Option<PathBuf>,
    #[serde(default, alias = "constraints")]
    pub constraint: Vec<String>,
    #[serde(default, alias = "acceptance_commands")]
    pub acceptance: Vec<String>,
    #[serde(default, alias = "acceptance_criteria")]
    pub acceptance_note: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: Option<u64>,
    pub max_acceptance_retries: Option<u32>,
    pub timeout_sec: Option<u64>,
    pub web_model: Option<StringOrVec>,
    pub ui_mode: Option<String>,
    pub cross_review: Option<bool>,
    pub fail_on_review_blocker: Option<bool>,
    pub continue_on_error: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BatchManifest {
    pub batch_id: Option<String>,
    pub stop_on_error: Option<bool>,
    #[serde(default)]
    pub defaults: BatchDefaults,
    pub tasks: Vec<BatchTaskItem>,
}

#[derive(Clone, Debug)]
pub struct BatchCliOptions {
    pub batch_file: PathBuf,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    pub web_model_candidates: Vec<String>,
    pub stop_on_error: bool,
    pub max_stdout_bytes: usize,
    pub report_path: Option<PathBuf>,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchItemCompact {
    pub id: String,
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub status: String,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchDelegateReport {
    pub batch_id: String,
    pub status: String,
    pub exit_code: i32,
    pub exit_reason: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    pub items: Vec<BatchItemCompact>,
}

fn generate_batch_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "batch_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

pub fn batch_exit_code_priority(code: i32) -> u8 {
    match code {
        EXIT_NEEDS_HUMAN => 12,
        EXIT_GATEWAY_UNREACHABLE => 11,
        EXIT_CDP_UNAVAILABLE => 10,
        EXIT_GATE_MISMATCH => 9,
        EXIT_WORKSPACE_CONFLICT => 8,
        EXIT_REVIEW_REJECTED => 7,
        EXIT_FAILED => 6,
        EXIT_TIMED_OUT => 5,
        EXIT_NEEDS_INPUT => 4,
        EXIT_COMPLETED_UNREPORTED => 3,
        EXIT_CANCELLED => 2,
        EXIT_COMPLETED => 0,
        _ => 1,
    }
}

pub fn aggregate_batch_exit_code(codes: &[i32]) -> i32 {
    codes
        .iter()
        .copied()
        .filter(|&c| c != EXIT_COMPLETED)
        .max_by_key(|&c| batch_exit_code_priority(c))
        .unwrap_or(EXIT_COMPLETED)
}

fn is_blocking_batch_exit(code: i32) -> bool {
    matches!(
        code,
        EXIT_NEEDS_HUMAN | EXIT_GATEWAY_UNREACHABLE | EXIT_CDP_UNAVAILABLE
    )
}

pub fn serialize_bounded_batch_json(report: &BatchDelegateReport, max_bytes: usize) -> String {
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
    for cap in [128usize, 48, 0] {
        for item in &mut trimmed.items {
            if cap == 0 {
                item.summary = None;
            } else if let Some(ref mut s) = item.summary {
                *s = truncate_utf8(s, cap, "…");
            }
        }
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    for item in &mut trimmed.items {
        item.report_path = None;
    }
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    while trimmed.items.len() > 1 {
        trimmed.items.pop();
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.items.clear();
    serde_json::to_string(&trimmed).unwrap_or_else(|_| "{}".into())
}

fn write_batch_report(
    report: &mut BatchDelegateReport,
    workspace_root: Option<&Path>,
    override_path: Option<&Path>,
) -> Option<String> {
    let raw_target = match override_path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => workspace_root.unwrap_or(Path::new(".")).join(p),
        None => workspace_root
            .unwrap_or(Path::new("."))
            .join(".mcp-trash")
            .join("reports")
            .join(format!("{}.json", report.batch_id)),
    };
    let parent = raw_target.parent()?;
    if fs::create_dir_all(parent).is_err() {
        return None;
    }
    let abs_target = fs::canonicalize(parent)
        .ok()
        .and_then(|p| raw_target.file_name().map(|name| p.join(name)))
        .unwrap_or_else(|| raw_target.clone());
    let display_path = strip_verbatim_prefix(&abs_target).display().to_string();
    report.report_path = Some(display_path.clone());
    let Ok(bytes) = serde_json::to_vec_pretty(report) else {
        return None;
    };
    let Ok(mut temp) = NamedTempFile::new_in(parent) else {
        return None;
    };
    if temp.write_all(&bytes).is_err() || temp.as_file().sync_all().is_err() {
        return None;
    }
    if temp.persist(&abs_target).is_err() {
        return None;
    }
    Some(display_path)
}

pub async fn run_delegate_batch(cli: BatchCliOptions) -> i32 {
    let started = Instant::now();
    let raw = match fs::read_to_string(&cli.batch_file) {
        Ok(s) => s,
        Err(err) => {
            let de = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!(
                    "failed to read batch file {}: {err}",
                    cli.batch_file.display()
                ),
            );
            eprintln!("gemlatch delegate-batch: {}", de.message);
            if cli.format == OutputFormat::Json {
                println!("{}", emit_error_json(&de));
            }
            return EXIT_LOCAL_ERROR;
        }
    };
    let manifest: BatchManifest = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(err) => {
            let de = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("invalid batch manifest JSON: {err}"),
            );
            eprintln!("gemlatch delegate-batch: {}", de.message);
            if cli.format == OutputFormat::Json {
                println!("{}", emit_error_json(&de));
            }
            return EXIT_LOCAL_ERROR;
        }
    };
    if manifest.tasks.is_empty() {
        let de = DelegateError::new(
            DelegateErrorKind::LocalError,
            "batch manifest must contain at least one task",
        );
        eprintln!("gemlatch delegate-batch: {}", de.message);
        if cli.format == OutputFormat::Json {
            println!("{}", emit_error_json(&de));
        }
        return EXIT_LOCAL_ERROR;
    }

    let manifest_dir = cli
        .batch_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut resolved_prompts = Vec::with_capacity(manifest.tasks.len());
    for (idx, item) in manifest.tasks.iter().enumerate() {
        let item_label = item
            .id
            .clone()
            .unwrap_or_else(|| format!("item_{}", idx + 1));
        if let Some(mode) = item.mode.as_deref()
            && !matches!(mode, "new" | "continue")
        {
            let de = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("task '{item_label}' has unsupported mode '{mode}'"),
            );
            eprintln!("gemlatch delegate-batch: {}", de.message);
            if cli.format == OutputFormat::Json {
                println!("{}", emit_error_json(&de));
            }
            return EXIT_LOCAL_ERROR;
        }
        let prompt = match (&item.prompt, &item.task_file) {
            (Some(p), None) if !p.trim().is_empty() => p.clone(),
            (None, Some(tf)) => {
                let path = if tf.is_absolute() {
                    tf.clone()
                } else {
                    manifest_dir.join(tf)
                };
                match fs::read_to_string(&path) {
                    Ok(content) if !content.trim().is_empty() => content,
                    Ok(_) => {
                        let de = DelegateError::new(
                            DelegateErrorKind::LocalError,
                            format!("task '{item_label}' task_file {} is empty", path.display()),
                        );
                        eprintln!("gemlatch delegate-batch: {}", de.message);
                        if cli.format == OutputFormat::Json {
                            println!("{}", emit_error_json(&de));
                        }
                        return EXIT_LOCAL_ERROR;
                    }
                    Err(err) => {
                        let de = DelegateError::new(
                            DelegateErrorKind::LocalError,
                            format!(
                                "task '{item_label}' cannot read task_file {}: {err}",
                                path.display()
                            ),
                        );
                        eprintln!("gemlatch delegate-batch: {}", de.message);
                        if cli.format == OutputFormat::Json {
                            println!("{}", emit_error_json(&de));
                        }
                        return EXIT_LOCAL_ERROR;
                    }
                }
            }
            _ => {
                let de = DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!(
                        "task '{item_label}' must specify either non-empty prompt or task_file"
                    ),
                );
                eprintln!("gemlatch delegate-batch: {}", de.message);
                if cli.format == OutputFormat::Json {
                    println!("{}", emit_error_json(&de));
                }
                return EXIT_LOCAL_ERROR;
            }
        };
        resolved_prompts.push(prompt);
    }

    let batch_id = manifest
        .batch_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(generate_batch_id);
    let global_stop_on_error = cli.stop_on_error || manifest.stop_on_error.unwrap_or(false);

    let health_root = get_json::<HealthResponse>(cli.port, "/health", Duration::from_secs(2))
        .await
        .ok()
        .and_then(|h| h.root)
        .map(PathBuf::from);
    let report_workspace_root = manifest.defaults.workspace.clone().or(health_root);

    let default_models = if !cli.web_model_candidates.is_empty() {
        cli.web_model_candidates.clone()
    } else if let Some(m) = manifest.defaults.web_model.clone() {
        parse_web_model_candidates(&m.into_vec())
    } else {
        Vec::new()
    };
    let default_review_models = manifest
        .defaults
        .review_model
        .clone()
        .map(|m| parse_web_model_candidates(&m.into_vec()))
        .unwrap_or_default();

    let mut items_out: Vec<BatchItemCompact> = Vec::with_capacity(manifest.tasks.len());
    let mut error_codes: Vec<i32> = Vec::new();
    let mut abort_reason: Option<String> = None;

    for (idx, (item, prompt)) in manifest.tasks.into_iter().zip(resolved_prompts).enumerate() {
        let item_id = item
            .id
            .clone()
            .unwrap_or_else(|| format!("item_{}", idx + 1));
        if let Some(ref reason) = abort_reason {
            items_out.push(BatchItemCompact {
                id: item_id,
                index: idx,
                task_id: None,
                status: "skipped".into(),
                exit_code: EXIT_LOCAL_ERROR,
                exit_reason: "skipped".into(),
                duration_ms: 0,
                report_path: None,
                summary: Some(reason.clone()),
            });
            continue;
        }

        let item_models = item
            .web_model
            .clone()
            .map(|m| parse_web_model_candidates(&m.into_vec()))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default_models.clone());
        let continue_chat = item.mode.as_deref() == Some("continue");
        let item_opts = DelegateOptions {
            prompt,
            constraints: item.constraint,
            acceptance_criteria: item.acceptance_note,
            acceptance_commands: item.acceptance,
            acceptance_cwd: item.acceptance_cwd,
            acceptance_timeout_sec: item
                .acceptance_timeout_sec
                .or(manifest.defaults.acceptance_timeout_sec)
                .unwrap_or(180),
            max_acceptance_retries: item
                .max_acceptance_retries
                .or(manifest.defaults.max_acceptance_retries)
                .unwrap_or(3),
            template: item.template,
            context_files: vec![],
            review_feedback: None,
            port: cli.port,
            cdp_port: cli.cdp_port,
            mention: cli
                .mention
                .clone()
                .or_else(|| manifest.defaults.mention.clone()),
            ui_mode: item
                .ui_mode
                .or_else(|| cli.ui_mode.clone())
                .or_else(|| manifest.defaults.ui_mode.clone()),
            web_model_candidates: item_models,
            continue_chat,
            force: false,
            timeout_sec: item
                .timeout_sec
                .or(manifest.defaults.timeout_sec)
                .unwrap_or(600),
            approval_timeout_sec: manifest.defaults.approval_timeout_sec.unwrap_or(180),
            max_auto_relays: crate::relay::DEFAULT_MAX_AUTO_RELAYS,
            nudge_once: true,
            format: cli.format,
            selectors_path: cli.selectors_path.clone(),
            workspace: item
                .workspace
                .or_else(|| manifest.defaults.workspace.clone()),
            report_path: None,
            max_stdout_bytes: cli.max_stdout_bytes,
            cross_review: item
                .cross_review
                .or(manifest.defaults.cross_review)
                .unwrap_or(false),
            review_model_candidates: default_review_models.clone(),
            review_timeout_sec: manifest.defaults.review_timeout_sec.unwrap_or(300),
            fail_on_review_blocker: item
                .fail_on_review_blocker
                .or(manifest.defaults.fail_on_review_blocker)
                .unwrap_or(false),
            persist_session: true,
            batch_id: Some(batch_id.clone()),
            batch_index: Some(idx),
        };

        let item_started = Instant::now();
        match Box::pin(execute_delegate_internal(item_opts)).await {
            Ok(rep) => {
                let code = rep.exit_code;
                let reason = rep.exit_reason.clone();
                if code != EXIT_COMPLETED {
                    error_codes.push(code);
                    let should_stop = is_blocking_batch_exit(code)
                        || item.continue_on_error == Some(false)
                        || (item.continue_on_error.is_none() && global_stop_on_error);
                    if should_stop {
                        abort_reason = Some(format!(
                            "Aborted after '{item_id}' exited with {code} ({reason})"
                        ));
                    }
                }
                items_out.push(BatchItemCompact {
                    id: item_id,
                    index: idx,
                    task_id: Some(rep.task_id),
                    status: reason.clone(),
                    exit_code: code,
                    exit_reason: reason,
                    duration_ms: rep.duration_ms,
                    report_path: rep.report_path,
                    summary: Some(truncate_utf8(&rep.summary, 200, "…")),
                });
            }
            Err(err) => {
                let code = err.kind.exit_code();
                let reason = err.kind.reason().to_owned();
                error_codes.push(code);
                let should_stop = is_blocking_batch_exit(code)
                    || item.continue_on_error == Some(false)
                    || (item.continue_on_error.is_none() && global_stop_on_error);
                if should_stop {
                    abort_reason = Some(format!(
                        "Aborted after '{item_id}' failed with {code} ({reason})"
                    ));
                }
                items_out.push(BatchItemCompact {
                    id: item_id,
                    index: idx,
                    task_id: None,
                    status: reason.clone(),
                    exit_code: code,
                    exit_reason: reason,
                    duration_ms: item_started.elapsed().as_millis() as u64,
                    report_path: None,
                    summary: Some(truncate_utf8(&err.message, 200, "…")),
                });
            }
        }
    }

    let total = items_out.len();
    let succeeded = items_out
        .iter()
        .filter(|i| i.exit_code == EXIT_COMPLETED && i.status != "skipped")
        .count();
    let skipped = items_out.iter().filter(|i| i.status == "skipped").count();
    let failed = total.saturating_sub(succeeded + skipped);
    let batch_exit_code = aggregate_batch_exit_code(&error_codes);
    let batch_exit_reason = exit_reason_for_code(batch_exit_code).to_owned();
    let batch_status = if batch_exit_code == EXIT_COMPLETED {
        "completed".to_owned()
    } else if skipped > 0 {
        "aborted".to_owned()
    } else {
        "failed".to_owned()
    };

    let mut report = BatchDelegateReport {
        batch_id,
        status: batch_status,
        exit_code: batch_exit_code,
        exit_reason: batch_exit_reason,
        total,
        succeeded,
        failed,
        skipped,
        duration_ms: started.elapsed().as_millis() as u64,
        report_path: None,
        items: items_out,
    };
    write_batch_report(
        &mut report,
        report_workspace_root.as_deref(),
        cli.report_path.as_deref(),
    );

    match cli.format {
        OutputFormat::Json => {
            println!(
                "{}",
                serialize_bounded_batch_json(&report, cli.max_stdout_bytes)
            );
        }
        OutputFormat::Markdown => {
            let mut out = format!(
                "## GemLatch Batch Report (`{}`)\n- **Status**: `{}` (exit={} `{}`)\n- **Counts**: {}/{} succeeded, {} failed, {} skipped\n",
                report.batch_id,
                report.status,
                report.exit_code,
                report.exit_reason,
                report.succeeded,
                report.total,
                report.failed,
                report.skipped
            );
            if let Some(ref path) = report.report_path {
                out.push_str(&format!("- **Full Report**: `{path}`\n"));
            }
            for item in &report.items {
                out.push_str(&format!(
                    "- **{}** (`{}`): exit={} `{}` ({}ms)\n",
                    item.id, item.index, item.exit_code, item.exit_reason, item.duration_ms
                ));
            }
            println!(
                "{}",
                truncate_utf8(&out, cli.max_stdout_bytes, "\n[truncated]")
            );
        }
    }

    batch_exit_code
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
            true,
            Some(dir.path()),
            &mut session,
            &mut last_saved,
            "https://gemini.google.com/app?hl=en",
        );
        assert_eq!(session.chat_url, "https://gemini.google.com/app");
        assert!(last_saved.is_empty());

        // Redirect to specific /app/<id> updates disk and memory.
        let specific = "https://gemini.google.com/app/9f3eb000901ad530";
        maybe_update_session_chat_url(
            true,
            Some(dir.path()),
            &mut session,
            &mut last_saved,
            specific,
        );
        assert_eq!(session.chat_url, specific);
        assert_eq!(last_saved, specific);
        let reloaded = load_session(dir.path()).unwrap();
        assert_eq!(reloaded.chat_url, specific);

        // Subsequent bare /app never regresses saved specific URL.
        maybe_update_session_chat_url(
            true,
            Some(dir.path()),
            &mut session,
            &mut last_saved,
            "https://gemini.google.com/app",
        );
        assert_eq!(session.chat_url, specific);
        assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);

        // persist_session = false updates in-memory only, never overwrites disk.
        let other = "https://gemini.google.com/app/1111111111111111";
        maybe_update_session_chat_url(
            false,
            Some(dir.path()),
            &mut session,
            &mut last_saved,
            other,
        );
        assert_eq!(load_session(dir.path()).unwrap().chat_url, specific);
    }

    #[test]
    fn refined_exit_codes_and_reasons_cover_all_states() {
        assert_eq!(exit_code_for_status(TaskStatus::Completed), 0);
        assert_eq!(exit_code_for_status(TaskStatus::Failed), 2);
        assert_eq!(exit_code_for_status(TaskStatus::NeedsInput), 3);
        assert_eq!(exit_code_for_status(TaskStatus::NeedsHuman), 4);
        assert_eq!(exit_code_for_status(TaskStatus::TimedOut), 5);
        assert_eq!(exit_code_for_status(TaskStatus::Cancelled), 6);
        assert_eq!(exit_code_for_status(TaskStatus::CompletedUnreported), 7);

        assert_eq!(DelegateErrorKind::LocalError.exit_code(), 1);
        assert_eq!(DelegateErrorKind::GatewayUnreachable.exit_code(), 10);
        assert_eq!(DelegateErrorKind::WorkspaceConflict.exit_code(), 11);
        assert_eq!(DelegateErrorKind::CdpUnavailable.exit_code(), 12);
        assert_eq!(DelegateErrorKind::GateMismatch.exit_code(), 13);
        assert_eq!(exit_reason_for_code(14), "review_rejected");
    }

    #[test]
    fn parses_candidate_models_review_findings_and_batch_priority() {
        let parsed = parse_web_model_candidates(&[
            "Hydrogen, Pro".into(),
            "pro".into(),
            " , Thinking ".into(),
        ]);
        assert_eq!(parsed, vec!["Hydrogen", "Pro", "Thinking"]);

        let (v1, b1, w1) = parse_review_findings(
            "[BLOCKER] Race condition\n[WARNING] Missing doc\nVERDICT: CHANGES_REQUESTED",
        );
        assert_eq!(v1.as_deref(), Some("CHANGES_REQUESTED"));
        assert_eq!(b1, 1);
        assert_eq!(w1, 1);

        let (v2, b2, w2) = parse_review_findings("[NIT] Minor naming\nVERDICT: APPROVE");
        assert_eq!(v2.as_deref(), Some("APPROVE"));
        assert_eq!(b2, 0);
        assert_eq!(w2, 0);

        let (v3, _, _) = parse_review_findings("**VERDICT: APPROVE**");
        assert_eq!(v3.as_deref(), Some("APPROVE"));

        let (v4, _, _) = parse_review_findings("### VERDICT: CHANGES_REQUESTED");
        assert_eq!(v4.as_deref(), Some("CHANGES_REQUESTED"));

        let (v5, _, _) =
            parse_review_findings("There are no CHANGES_REQUESTED and I cannot APPROVE yet.");
        assert_eq!(v5, None);

        let (v6, _, _) = parse_review_findings("Do not APPROVE; please address the nits.");
        assert_eq!(v6, None);

        let (v7, b7, w7) = parse_review_findings(
            "Findings:\n- No [BLOCKER] or [WARNING] issues found.\n- [NIT] Minor wording.\n```\n[BLOCKER] inside code block\n```\nVERDICT: APPROVE",
        );
        assert_eq!(v7.as_deref(), Some("APPROVE"));
        assert_eq!(b7, 0);
        assert_eq!(w7, 0);

        let (v8, b8, w8) = parse_review_findings(
            "1. **[BLOCKER]** Real issue\n- [WARNING] Minor risk\nVERDICT: CHANGES_REQUESTED",
        );
        assert_eq!(v8.as_deref(), Some("CHANGES_REQUESTED"));
        assert_eq!(b8, 1);
        assert_eq!(w8, 1);

        assert_eq!(aggregate_batch_exit_code(&[0, 0]), 0);
        assert_eq!(aggregate_batch_exit_code(&[0, 2, 14, 13, 4]), 4);
        assert_eq!(aggregate_batch_exit_code(&[6, 7, 3, 5, 2, 14]), 14);

        let huge_batch = BatchDelegateReport {
            batch_id: "batch_big".into(),
            status: "failed".into(),
            exit_code: 2,
            exit_reason: "failed".into(),
            total: 2,
            succeeded: 1,
            failed: 1,
            skipped: 0,
            duration_ms: 100,
            report_path: Some("D:/ws/.mcp-trash/reports/batch_big.json".into()),
            items: (0..10)
                .map(|idx| BatchItemCompact {
                    id: format!("item_{idx}"),
                    index: idx,
                    task_id: Some(format!("task_{idx}")),
                    status: "completed".into(),
                    exit_code: 0,
                    exit_reason: "completed".into(),
                    duration_ms: 10,
                    report_path: Some(format!("D:/ws/.mcp-trash/reports/task_{idx}.json")),
                    summary: Some("S".repeat(1000)),
                })
                .collect(),
        };
        let encoded = serialize_bounded_batch_json(&huge_batch, 3072);
        assert!(encoded.len() <= 3072, "len={}", encoded.len());
        let val: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(val["batch_id"], "batch_big");
        assert_eq!(val["exit_code"], 2);
    }
}

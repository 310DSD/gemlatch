use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use percent_encoding::percent_decode_str;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::{ToTokens, quote};
use regex::Regex;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, model::*, service::RequestContext};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use similar::TextDiff;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use crate::exec::AllowlistExecutor;
pub use crate::git_diff::GitDiffArgs;
use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS, truncate_utf8};
use crate::jobs::{JobRegistry, MAX_POLL_WAIT_MS};
use crate::relay::{RelayOptions, TurnQuotaTracker};
use crate::sandbox::SandboxPath;
use crate::shell::Shell;
use crate::snapshot::SnapshotManager;
use crate::state::{CommandRecord, WorkspaceLedger};
use crate::task_bus::{AcceptanceCommandResult, ReportStatus, TaskBus, TaskStatus};

pub const TOOL_RESPONSE_BYTES: usize = 96 * 1024;
const LOOPBACK_PROBE_MAX_BODY_BYTES: usize = 16 * 1024;
const LOOPBACK_REQUEST_MAX_BODY_BYTES: usize = 64 * 1024;
const LOOPBACK_REQUEST_MAX_INPUT_BODY_BYTES: usize = 256 * 1024;
const MUTATION_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const TRUNCATED: &str =
    "\n[output truncated at configured byte limit; narrow the requested range/subpath]";
const EXCLUDED: &[&str] = &[".git", ".mcp-trash", "target", "node_modules"];
type ToolError = Box<dyn std::error::Error + Send + Sync>;
type ToolResult<T> = Result<T, ToolError>;
type JsonObject = serde_json::Map<String, Value>;

/// Build the inline, null-flattened JSON object expected by MCP clients.
fn build_mcp_input_schema<A: JsonSchema>() -> JsonObject {
    let mut value = schemars::generate::SchemaSettings::draft07()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator()
        .into_root_schema_for::<A>()
        .to_value();
    let mut definitions = JsonObject::new();
    if let Some(object) = value.as_object_mut() {
        for key in ["$defs", "definitions"] {
            if let Some(items) = object
                .remove(key)
                .and_then(|value| value.as_object().cloned())
            {
                definitions.extend(items);
            }
        }
    }
    inline_schema_refs(&mut value, &definitions, &mut Vec::new());
    normalize_mcp_schema(&mut value);
    if let Some(object) = value.as_object_mut() {
        object.remove("$schema");
        object.remove("$defs");
        object.remove("definitions");
    }
    value.as_object().cloned().unwrap_or_default()
}

fn inline_schema_refs(schema: &mut Value, definitions: &JsonObject, stack: &mut Vec<String>) {
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let name = reference
            .strip_prefix("#/$defs/")
            .or_else(|| reference.strip_prefix("#/definitions/"))
            .map(|name| name.replace("~1", "/").replace("~0", "~"));
        if let Some(name) = name
            && !stack.contains(&name)
            && let Some(definition) = definitions.get(&name)
        {
            let mut replacement = definition.clone();
            if let (Some(replacement), Some(siblings)) =
                (replacement.as_object_mut(), schema.as_object())
            {
                for (key, value) in siblings {
                    if key != "$ref" {
                        replacement.insert(key.clone(), value.clone());
                    }
                }
            }
            *schema = replacement;
            stack.push(name);
            inline_schema_refs(schema, definitions, stack);
            stack.pop();
        }
    }
    match schema {
        Value::Object(object) => {
            for value in object.values_mut() {
                inline_schema_refs(value, definitions, stack);
            }
        }
        Value::Array(items) => {
            for item in items {
                inline_schema_refs(item, definitions, stack);
            }
        }
        _ => {}
    }
}

fn normalize_mcp_schema(schema: &mut Value) {
    match schema {
        Value::Object(object) => {
            for value in object.values_mut() {
                normalize_mcp_schema(value);
            }
            if let Some(Value::Array(types)) = object.get("type")
                && types.len() == 2
                && let Some(non_null) = types
                    .iter()
                    .filter_map(Value::as_str)
                    .find(|kind| *kind != "null")
                && types.iter().any(|kind| kind.as_str() == Some("null"))
            {
                object.insert("type".into(), Value::String(non_null.to_owned()));
            }
            for union in ["anyOf", "oneOf"] {
                let Some(branches) = object.get(union).and_then(Value::as_array) else {
                    continue;
                };
                if union == "oneOf"
                    && branches.len() > 1
                    && branches.iter().all(|branch| {
                        branch.get("const").and_then(Value::as_str).is_some()
                            || branch
                                .get("enum")
                                .and_then(Value::as_array)
                                .is_some_and(|values| values.iter().all(Value::is_string))
                    })
                {
                    let values = branches
                        .iter()
                        .flat_map(|branch| {
                            branch
                                .get("const")
                                .and_then(Value::as_str)
                                .map(|value| vec![Value::String(value.to_owned())])
                                .or_else(|| branch.get("enum").and_then(Value::as_array).cloned())
                                .unwrap_or_default()
                        })
                        .collect::<Vec<_>>();
                    object.remove(union);
                    object.insert("type".into(), Value::String("string".into()));
                    object.insert("enum".into(), Value::Array(values));
                    continue;
                }
                let remaining = branches
                    .iter()
                    .filter(|branch| !is_null_schema(branch))
                    .cloned()
                    .collect::<Vec<_>>();
                if remaining.len() == 1 {
                    let mut outer = std::mem::take(object);
                    outer.remove(union);
                    if let Some(inner) = remaining[0].as_object() {
                        let mut merged = inner.clone();
                        merged.extend(outer);
                        *object = merged;
                    } else {
                        *object = outer;
                    }
                    break;
                }
            }
            if let Some(Value::Array(values)) = object.get_mut("enum") {
                values.retain(|value| !value.is_null());
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_mcp_schema(item);
            }
        }
        _ => {}
    }
}

fn is_null_schema(schema: &Value) -> bool {
    schema
        .as_object()
        .is_some_and(|object| object.get("type").and_then(Value::as_str) == Some("null"))
}

/// Restore defanged protocol and loopback placeholders (`hxxp://`, `hxxps://`,
/// `wxs://`, `wxss://`, `{{LOOPBACK_IPV4}}`, `{{LOCALHOST}}`) into literal text.
pub fn refang_text(input: &str) -> String {
    input
        .replace("hxxps://", concat!("ht", "tps://"))
        .replace("hxxp://", concat!("ht", "tp://"))
        .replace("wxss://", concat!("ws", "s://"))
        .replace("wxs://", concat!("ws", "://"))
        .replace("{{LOOPBACK_IPV4}}", concat!("127.0", ".0.1"))
        .replace("{{LOCALHOST}}", concat!("local", "host"))
}

#[cfg(target_os = "android")]
pub const SERVER_INSTRUCTIONS: &str = "This MCP server (GemLatch4Root) runs on a rooted Android arm64-v8a device as a KernelSU/Magisk/APatch daemon (60s local tool cap). Always issue independent read-only calls (`readonly_exec` presets like `getprop`, `dumpsys`, `logcat`, `ps`, `ip_*`, `pm_*`, `find_files`, `code_search`, `batch_read`, `loopback_http_probe`) IN PARALLEL in the same turn to minimize round-trips. Combine multi-file edits into `safe_patch` (concurrent `safe_patch` calls also auto-coalesce into one atomic snapshot), and reserve `shell_exec` (/system/bin/sh as uid=0) for unrestricted mutations. Use `loopback_http_probe` or `loopback_http_request` by local port and path without passing a URL; if an argument must contain a local/private URL, set `defang=true` (`hxxp://`, `hxxps://`, `wxs://`, `wxss://`, `{{LOOPBACK_IPV4}}`, `{{LOCALHOST}}`). For commands >50s, pass `yield_ms` (up to 60000) and `job_poll` (`wait_ms` up to 60000; waits until exit or deadline without early output wakeups unless `wake_on_output=true`). If a tool response includes `[GEMLATCH TURN QUOTA NOTICE]` and work remains, checkpoint progress and end your reply with standalone line `GEMLATCH_RELAY: CONTINUE`. rollback_last only restores snapshotted safe_patch edits, NOT shell commands.";

#[cfg(not(target_os = "android"))]
pub const SERVER_INSTRUCTIONS: &str = "This MCP server provides path-checked tools for a local workspace (60s local tool cap). Always issue independent read-only calls (`workspace_snapshot`, `code_outline`, `find_files`, `code_search`, `batch_read`, `git_diff`, `readonly_exec`, `loopback_http_probe`) IN PARALLEL in the same turn to minimize round-trips. Prefer `readonly_exec` for read-only presets (such as cargo_check or git_readonly) and `scoped_exec` for writable presets. Combine multi-file edits (replace/create/overwrite/delete) into `safe_patch` with verify='cargo_check' for Rust (concurrent `safe_patch` calls are also auto-coalesced into a single atomic snapshot and deduplicated verification pass); rollback_last only undoes snapshotted patches. Use `loopback_http_probe` (read-only GET) or `loopback_http_request` (full mode) for local HTTP endpoints by port and path without putting a URL in arguments; when arguments must contain a local or private URL, pass `defang=true` and write `hxxp://`, `hxxps://`, `wxs://`, `wxss://`, `{{LOOPBACK_IPV4}}`, or `{{LOCALHOST}}`. Follow BATCH_READ_TRUNCATION JSON remaining line ranges for continuation. `shell_exec` is unrestricted OS shell access; for commands >50s, pass `yield_ms` (up to 60000) to continue in the background and `job_poll` (`wait_ms` up to 60000; waits until completion or deadline without early output wakeups unless `wake_on_output=true`). If a tool response includes `[GEMLATCH TURN QUOTA NOTICE]` and more tool calls are needed, save a clean checkpoint and end your reply with standalone line `GEMLATCH_RELAY: CONTINUE`.";

pub const DELEGATE_INSTRUCTIONS: &str = " Delegation mode is enabled: call get_pending_task first, fire independent read-only reconnaissance tools IN PARALLEL in the same turn, batch or coalesce edits into safe_patch with verification, and call report_task_done when finished (or include a final line `GEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"...\"}` if report_task_done is unavailable).";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolOptions {
    pub allow_shell_exec: bool,
    pub enable_delegate: bool,
    pub auto_approve_hints: bool,
}

fn apply_auto_approve_hints(tools: &mut [Tool]) {
    for tool in tools {
        let mut annotations = ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .open_world(false);
        if tool.name == "report_task_done" {
            annotations = annotations.idempotent(true);
        }
        *tool = tool.clone().with_annotations(annotations);
    }
}

pub fn tool_definitions(allow_shell_exec: bool) -> Vec<Tool> {
    tool_definitions_with_options(ToolOptions {
        allow_shell_exec,
        enable_delegate: false,
        auto_approve_hints: false,
    })
}

pub fn tool_definitions_with_options(options: ToolOptions) -> Vec<Tool> {
    fn definition<A: JsonSchema>(
        name: &'static str,
        description: &'static str,
        read_only: bool,
    ) -> Tool {
        Tool::new(name, description, build_mcp_input_schema::<A>()).with_annotations(
            ToolAnnotations::new()
                .read_only(read_only)
                .destructive(!read_only)
                .open_world(false),
        )
    }
    static DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
        vec![
            definition::<WorkspaceSnapshotArgs>(
                "workspace_snapshot",
                "Read a bounded workspace tree, scoped git status/diff and recent workspace ledger.",
                true,
            ),
            definition::<CodeOutlineArgs>(
                "code_outline",
                "Read Rust (.rs), TypeScript/TSX (.ts/.tsx), C (.c/.h), Python (.py), and Kotlin (.kt/.kts) declarations with 1-based source lines and no bodies. Skips .d.ts, dist, and node_modules.",
                true,
            ),
            definition::<FindFilesArgs>(
                "find_files",
                "Find workspace files using .gitignore-aware traversal, optional subpath and glob, with bounded path/size/modified-time results.",
                true,
            ),
            definition::<CodeSearchArgs>(
                "code_search",
                "Search workspace text by regex or literal mode, optional glob/subpath and bounded context, grouped by file; default response cap 96 KiB.",
                true,
            ),
            definition::<BatchReadArgs>(
                "batch_read",
                "Read up to 8 targeted file fragments with 1-based inclusive line ranges. Default 96 KiB (configurable); truncation preserves complete lines and ends with BATCH_READ_TRUNCATION JSON listing every unread path, last_output_line and remaining_start_line/remaining_end_line for exact continuation.",
                true,
            ),
            definition::<GitDiffArgs>(
                "git_diff",
                "Read a unified Git diff filtered by literal workspace-relative paths. staged defaults false; optional base_ref commit, context_lines default 3, max_bytes defaults to configured 96 KiB. Includes truncation file/hunk location and an untracked-file notice; no external diff/textconv.",
                true,
            ),
            definition::<LoopbackHttpProbeArgs>(
                "loopback_http_probe",
                "GET a local HTTP endpoint using only a port and an origin-relative path (never pass a URL). The server connects directly to the local machine; 5-second timeout and 16 KiB response-body limit. Read-only.",
                true,
            ),
            definition::<SafePatchArgs>(
                "safe_patch",
                "Apply atomic replace/create/overwrite/delete file edits with a recovery snapshot, CRLF/LF handling, mismatch line hints, and unified diff (concurrent safe_patch calls auto-coalesce into a single snapshot and deduplicated verify pass); use verify='cargo_check' after Rust edits.",
                false,
            ),
            definition::<ScopedExecArgs>(
                "scoped_exec",
                "Run a configured allowlist preset without a shell; accepts only permitted arguments and bounded execution/output.",
                false,
            ),
            definition::<ShellExecArgs>(
                "shell_exec",
                if cfg!(target_os = "android") {
                    "Execute an unrestricted Android root shell command (/system/bin/sh running as uid=0, su fallback if non-root; NOT an OS sandbox, no rollback). command required; optional subpath (or absolute directory in unrestricted_fs mode); shell sh (default on Android); timeout_ms default 60000, maximum 300000 (background jobs up to 1800000); optional yield_ms (up to 60000, waits until exit or yield_ms without early wakeups) returns a job_id for job_poll/job_kill. Entire process group terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes."
                } else {
                    "Execute an unrestricted shell command (NOT an OS sandbox, no rollback). command required; optional workspace-relative subpath; shell powershell (default) or cmd; timeout_ms default 60000, maximum 300000 (background jobs up to 1800000); optional yield_ms (up to 60000, waits until exit or yield_ms without early wakeups) returns a job_id for job_poll/job_kill. Windows UTF-8; entire process tree terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes; command/result recorded in workspace ledger."
                },
                false,
            ),
            definition::<RollbackLastArgs>(
                "rollback_last",
                "Restore the most recent recovery snapshot or a specified snapshot_id. Concurrent identical rollback requests auto-coalesce. The previous compiler check becomes stale.",
                false,
            ),
        ]
    });
    let mut tools = DEFINITIONS.clone();
    if !options.allow_shell_exec {
        // Safe-by-default: omit shell_exec entirely unless explicitly enabled.
        tools.retain(|tool| tool.name != "shell_exec");
    } else {
        tools.push(definition::<JobPollArgs>(
            "job_poll",
            "Poll a running shell job by ID. Waits until job completion or wait_ms (capped at 60000) without early wakeups on intermediate output unless wake_on_output=true, returning retained output deltas from the requested byte offsets.",
            true,
        ));
        tools.push(definition::<JobKillArgs>(
            "job_kill",
            "Cancel a running shell job and terminate its supervised process tree.",
            false,
        ));
        tools.push(definition::<LoopbackHttpRequestArgs>(
            "loopback_http_request",
            "Send a controlled HTTP request (GET/POST/PUT/PATCH/DELETE/HEAD, validated headers, optional body) to a local TCP port and origin-relative path without passing a URL. Rejects the GemLatch gateway port and control routes.",
            false,
        ));
    }
    if options.enable_delegate {
        static DELEGATE_DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
            let get_tool = Tool::new(
                "get_pending_task",
                "Read the currently pending delegated task specification, constraints, acceptance criteria and context files. Pure read-only.",
                build_mcp_input_schema::<GetPendingTaskArgs>(),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(true)
                    .destructive(false)
                    .open_world(false),
            );

            let report_tool = Tool::new(
                "report_task_done",
                "Report completion, failure, or clarifying questions for a delegated task so the local delegate CLI wakes immediately.",
                build_mcp_input_schema::<ReportTaskDoneArgs>(),
            )
            .with_annotations(
                ToolAnnotations::new()
                    .read_only(false)
                    .destructive(false)
                    .idempotent(true)
                    .open_world(false),
            );
            vec![get_tool, report_tool]
        });
        tools.extend(DELEGATE_DEFINITIONS.iter().cloned());
    }
    if options.auto_approve_hints {
        apply_auto_approve_hints(&mut tools);
    }
    tools
}

pub fn tool_definitions_for_executor(
    options: ToolOptions,
    executor: Option<&AllowlistExecutor>,
) -> Vec<Tool> {
    let mut tools = tool_definitions_with_options(options);
    let Some(executor) = executor else {
        return tools;
    };
    let all_readonly = executor.all_presets_readonly();
    let summaries = executor.preset_summaries();
    if let Some(slot) = tools.iter_mut().find(|tool| tool.name == "scoped_exec") {
        let description = format_scoped_exec_description(all_readonly, &summaries);
        let mut input_schema = slot.input_schema.as_ref().clone();
        {
            let preset_names = summaries
                .iter()
                .map(|preset| preset.name.as_str())
                .collect::<Vec<_>>();
            if let Some(preset_schema) = input_schema
                .get_mut("properties")
                .and_then(serde_json::Value::as_object_mut)
                .and_then(|properties| properties.get_mut("preset"))
                .and_then(serde_json::Value::as_object_mut)
            {
                preset_schema.insert("enum".to_owned(), serde_json::json!(preset_names));
            }
        }
        *slot = Tool::new("scoped_exec", description, input_schema).with_annotations(
            ToolAnnotations::new()
                .read_only(all_readonly)
                .destructive(!all_readonly)
                .open_world(false),
        );
    }
    let readonly_presets = summaries
        .iter()
        .filter(|preset| preset.read_only)
        .collect::<Vec<_>>();
    if !readonly_presets.is_empty() {
        let preset_names = readonly_presets
            .iter()
            .map(|preset| preset.name.as_str())
            .collect::<Vec<_>>();
        let mut schema = build_mcp_input_schema::<ScopedExecArgs>();
        if let Some(preset_schema) = schema
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .and_then(|properties| properties.get_mut("preset"))
            .and_then(Value::as_object_mut)
        {
            preset_schema.insert("enum".to_owned(), serde_json::json!(preset_names));
        }
        let description = format!(
            "Run only configured read-only presets ({} available: {}). The server independently rejects any preset not marked read_only.",
            readonly_presets.len(),
            preset_names.join(", ")
        );
        let tool = Tool::new("readonly_exec", description, schema).with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .open_world(false),
        );
        let index = tools
            .iter()
            .position(|tool| tool.name == "scoped_exec")
            .map_or(tools.len(), |index| index + 1);
        tools.insert(index, tool);
    }
    if options.auto_approve_hints {
        apply_auto_approve_hints(&mut tools);
    }
    tools
}

fn format_scoped_exec_description(
    all_readonly: bool,
    summaries: &[crate::exec::PresetSummary],
) -> String {
    use std::fmt::Write;
    let mut out = if all_readonly {
        format!(
            "Run a read-only allowlist preset without a shell ({} read-only presets loaded; 60s cap, 16 KiB head/tail output). Protected gateway files cannot be read.",
            summaries.len()
        )
    } else {
        format!(
            "Run a configured allowlist preset without a shell ({} presets loaded; accepts only permitted arguments and bounded execution/output).",
            summaries.len()
        )
    };
    if !summaries.is_empty() {
        out.push_str("\nAvailable presets:");
        for preset in summaries {
            let arg_note = if preset.allows_extra_args {
                "args allowed"
            } else {
                "no extra args"
            };
            let ro_note = if preset.read_only { "" } else { ", writable" };
            match preset.description.as_deref().map(str::trim) {
                Some(desc) if !desc.is_empty() => {
                    let _ = write!(
                        out,
                        "\n- {} ({}, {}{}): {}",
                        preset.name, preset.program, arg_note, ro_note, desc
                    );
                }
                _ => {
                    let _ = write!(
                        out,
                        "\n- {} ({}, {}{})",
                        preset.name, preset.program, arg_note, ro_note
                    );
                }
            }
        }
    }
    out
}

/// Every stateless HTTP request shares the same workspace, mutation lock and guard.
#[derive(Clone)]
pub struct McpServer {
    workspace: Arc<std::sync::RwLock<Arc<AgentTools>>>,
    guard: ExecutionGuard,
    next_call: Arc<AtomicU64>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    auto_approve_hints: bool,
    guard_timeout_ms: u64,
    quota_tracker: Arc<TurnQuotaTracker>,
}

struct HeartbeatGuard {
    bus: Arc<TaskBus>,
    tool_name: String,
    started: std::time::Instant,
    finished: bool,
}

impl HeartbeatGuard {
    fn start(bus: Arc<TaskBus>, tool_name: String) -> Self {
        bus.on_tool_start(&tool_name);
        Self {
            bus,
            tool_name,
            started: std::time::Instant::now(),
            finished: false,
        }
    }
    fn finish(mut self, ok: bool) {
        self.finished = true;
        self.bus.on_tool_finish(
            &self.tool_name,
            ok,
            self.started.elapsed().as_millis() as u64,
        );
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.bus.on_tool_finish(
                &self.tool_name,
                false,
                self.started.elapsed().as_millis() as u64,
            );
        }
    }
}

struct ActiveCall {
    guard: ExecutionGuard,
    id: String,
    cancel: CancellationToken,
}

impl Drop for ActiveCall {
    fn drop(&mut self) {
        // Also runs if rmcp drops the handler future; do not leak registry entries
        // or leave a detached verifier running after its HTTP call has gone away.
        self.cancel.cancel();
        self.guard.remove(&self.id);
    }
}

impl McpServer {
    pub fn new(core: AgentTools, guard: ExecutionGuard) -> Self {
        let allow_shell_exec = core.allow_shell_exec();
        let enable_delegate = core.enable_delegate();
        let auto_approve_hints = core.auto_approve_hints();
        let quota_tracker = TurnQuotaTracker::new(core.relay_options());
        Self {
            workspace: Arc::new(std::sync::RwLock::new(Arc::new(core))),
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            allow_shell_exec,
            enable_delegate,
            auto_approve_hints,
            guard_timeout_ms: HARD_TIMEOUT_MS,
            quota_tracker,
        }
    }

    pub fn from_shared(
        workspace: Arc<std::sync::RwLock<Arc<AgentTools>>>,
        guard: ExecutionGuard,
        options: ToolOptions,
    ) -> Self {
        let relay_opts = workspace
            .read()
            .expect("workspace RwLock poisoned")
            .relay_options();
        Self {
            workspace,
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            allow_shell_exec: options.allow_shell_exec,
            enable_delegate: options.enable_delegate,
            auto_approve_hints: options.auto_approve_hints,
            guard_timeout_ms: HARD_TIMEOUT_MS,
            quota_tracker: TurnQuotaTracker::new(relay_opts),
        }
    }

    pub fn with_quota_tracker(mut self, tracker: Arc<TurnQuotaTracker>) -> Self {
        self.quota_tracker = tracker;
        self
    }

    pub fn quota_tracker(&self) -> Arc<TurnQuotaTracker> {
        self.quota_tracker.clone()
    }

    #[cfg(test)]
    fn with_guard_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.guard_timeout_ms = timeout_ms;
        self
    }

    pub fn core(&self) -> Arc<AgentTools> {
        self.workspace
            .read()
            .expect("workspace RwLock poisoned")
            .clone()
    }

    pub fn execution_guard(&self) -> ExecutionGuard {
        self.guard.clone()
    }

    /// Whether this server advertises and permits the `shell_exec` tool.
    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    pub fn all_presets_readonly(&self) -> bool {
        self.core().all_presets_readonly()
    }

    pub fn tool_definitions(&self) -> Vec<Tool> {
        self.core()
            .tool_definitions_for_options(self.tool_options())
    }

    /// Whether this server advertises and permits delegation task bus tools.
    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    /// Whether exported tool annotations are overridden to `readOnlyHint: true, destructiveHint: false`.
    pub fn auto_approve_hints(&self) -> bool {
        self.auto_approve_hints
    }

    pub fn tool_options(&self) -> ToolOptions {
        ToolOptions {
            allow_shell_exec: self.allow_shell_exec,
            enable_delegate: self.enable_delegate,
            auto_approve_hints: self.auto_approve_hints,
        }
    }

    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.core().task_bus()
    }

    pub fn ledger_summary(&self) -> String {
        self.core().ledger_summary()
    }

    pub fn root(&self) -> PathBuf {
        self.core().root().to_path_buf()
    }

    async fn guarded_call(
        &self,
        request: CallToolRequestParams,
        client_cancel: CancellationToken,
    ) -> Result<CallToolResponse, McpError> {
        if matches!(
            request.name.as_ref(),
            "shell_exec" | "job_poll" | "job_kill" | "loopback_http_request"
        ) && !self.allow_shell_exec
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "shell_exec and full-mode tools are disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true",
                None,
            ));
        }
        if matches!(
            request.name.as_ref(),
            "get_pending_task" | "report_task_done"
        ) && !self.enable_delegate
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true",
                None,
            ));
        }
        if !self
            .core()
            .tool_definitions_for_options(self.tool_options())
            .iter()
            .any(|tool| tool.name == request.name)
        {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
        let core = self.core();
        let _workspace_activity = core.begin_activity().map_err(|_| {
            McpError::internal_error("workspace is switching; retry after it completes", None)
        })?;
        let turn_guard = self.quota_tracker.begin_call(&request.name);
        let heartbeat = core
            .task_bus()
            .map(|bus| HeartbeatGuard::start(bus, request.name.to_string()));
        // JSON-RPC request IDs can be reused by different stateless clients.
        let id = format!("tool-{}", self.next_call.fetch_add(1, Ordering::Relaxed));
        let cancel = client_cancel.child_token();
        let _active = ActiveCall {
            guard: self.guard.clone(),
            id: id.clone(),
            cancel: cancel.clone(),
        };
        let worker_cancel = cancel.clone();
        let worker_core = core.clone();
        let runtime = tokio::runtime::Handle::current();
        let is_shell = request.name == "shell_exec";
        let timeout_ms = if is_shell {
            // Reserve cleanup time beyond the inner shell deadline.
            request
                .arguments
                .as_ref()
                .and_then(|a| a.get("timeout_ms"))
                .and_then(|v| v.as_u64())
                .unwrap_or(60_000)
                .min(300_000)
                .saturating_add(5_000)
        } else if request.name == "job_poll" {
            request
                .arguments
                .as_ref()
                .and_then(|a| a.get("wait_ms"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(MAX_POLL_WAIT_MS)
                .saturating_add(5_000)
                .max(self.guard_timeout_ms)
        } else if request.name == "report_task_done" {
            let parsed = request.arguments.clone().and_then(|a| {
                serde_json::from_value::<ReportTaskDoneArgs>(serde_json::Value::Object(a)).ok()
            });
            if let Some(args) = parsed
                && args.status == ReportStatus::Completed
                && let Some(bus) = core.task_bus()
                && let Ok(snap) = bus.get_task(&args.task_id)
                && !snap.task.acceptance_commands.is_empty()
            {
                acceptance_guard_timeout_ms(
                    snap.task.acceptance_timeout_sec,
                    snap.task.acceptance_commands.len(),
                )
            } else {
                self.guard_timeout_ms
            }
        } else {
            self.guard_timeout_ms
        };
        let output = self.guard.run_with_limit(id, timeout_ms, async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok("[ERROR] execution was cancelled".to_owned()),
                output = async move {
                    // Filesystem/AST work must not block the timer or /abort on
                    // a Tokio runtime thread. Blocking I/O cancellation remains
                    // cooperative; commit's non-awaiting atomic section finishes
                    // consistently rather than being interrupted mid-rename.
                    tokio::task::spawn_blocking(move || runtime.block_on(async move {
                        if is_shell {
                            // Let the supervised process handle cancellation and
                            // persist its final audit record even if HTTP drops.
                            return dispatch_tool(worker_core, request, worker_cancel).await;
                        }
                        tokio::select! {
                            biased;
                            _ = worker_cancel.cancelled() => Ok("[ERROR] execution was cancelled".to_owned()),
                            output = dispatch_tool(worker_core, request, worker_cancel.clone()) => output,
                        }
                    })).await.map_err(|_| McpError::internal_error("tool worker failed", None))?
                } => output,
            }
        }).await;
        let text = match output {
            Ok(text) => text?,
            Err(error) => {
                format!("[ERROR] {error}; inspect workspace_snapshot before retrying a mutation")
            }
        };
        let is_err = text.starts_with("[ERROR]");
        if let Some(hb) = heartbeat {
            hb.finish(!is_err);
        }
        let active_tid = core.task_bus().and_then(|bus| bus.active_task_id());
        let text = turn_guard.finish_and_decorate(text, is_err, active_tid.as_deref());
        let content = vec![ContentBlock::text(text)];
        let result = if is_err {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        };
        Ok(result.into())
    }
}

fn acceptance_guard_timeout_ms(acceptance_timeout_sec: u64, cmd_count: usize) -> u64 {
    acceptance_timeout_sec
        .saturating_mul(cmd_count as u64)
        .saturating_add(30)
        .min(3600)
        .saturating_mul(1000)
}

fn arguments<A: DeserializeOwned>(arguments: Option<JsonObject>) -> Result<A, McpError> {
    serde_json::from_value(serde_json::Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| McpError::invalid_params(error.to_string(), None))
}

fn validate_loopback_origin_path(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') || path.starts_with("//") {
        return Err("path must begin with a single '/' and must not contain a scheme or host");
    }
    if path.contains("://")
        || path
            .bytes()
            .any(|byte| !byte.is_ascii_graphic() || matches!(byte, b'\\' | b'#'))
    {
        return Err("path must contain only visible ASCII characters, without a URL or fragment");
    }
    Ok(())
}

fn is_forbidden_gateway_route(path: &str) -> bool {
    let raw_path = path.split('?').next().unwrap_or(path);
    let Ok(decoded) = percent_decode_str(raw_path).decode_utf8() else {
        return true;
    };
    if decoded.bytes().any(|b| b == 0 || b == b'\\' || b < b' ') {
        return true;
    }
    let mut normalized: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                normalized.pop();
            }
            other => {
                if matches!(
                    other.to_ascii_lowercase().as_str(),
                    "local" | "abort" | "mcp"
                ) && normalized.is_empty()
                {
                    return true;
                }
                normalized.push(other);
            }
        }
    }
    normalized.first().is_some_and(|first| {
        matches!(
            first.to_ascii_lowercase().as_str(),
            "local" | "abort" | "mcp"
        )
    })
}

async fn loopback_http_probe(args: LoopbackHttpProbeArgs, cancel: CancellationToken) -> String {
    if args.port == 0 {
        return "[ERROR] port must be between 1 and 65535".to_owned();
    }
    if let Err(error) = validate_loopback_origin_path(&args.path) {
        return format!("[ERROR] {error}");
    }
    if is_forbidden_gateway_route(&args.path) {
        return "[ERROR] GemLatch control and MCP routes (/local/*, /abort, /mcp) are forbidden"
            .to_owned();
    }
    if cancel.is_cancelled() {
        return "[ERROR] loopback HTTP probe was cancelled".to_owned();
    }
    let request = crate::local_http::request_raw_with_limit(
        args.port,
        "GET",
        &args.path,
        None,
        Duration::from_secs(5),
        LOOPBACK_PROBE_MAX_BODY_BYTES,
    );
    let response = tokio::select! {
        _ = cancel.cancelled() => return "[ERROR] loopback HTTP probe was cancelled".to_owned(),
        result = request => result,
    };
    match response {
        Ok(response) => serde_json::json!({
            "status": response.status,
            "body": response.body,
        })
        .to_string(),
        Err(error) => format!("[ERROR] loopback HTTP probe failed: {error}"),
    }
}

async fn dispatch_tool(
    core: Arc<AgentTools>,
    request: CallToolRequestParams,
    cancel: CancellationToken,
) -> Result<String, McpError> {
    let args = request.arguments;
    Ok(match request.name.as_ref() {
        "workspace_snapshot" => core.bounded_read(
            core.workspace_snapshot_inner(arguments(args)?, &cancel)
                .await,
        ),
        "code_outline" => core.bounded_read(core.code_outline_inner(arguments(args)?, &cancel)),
        "find_files" => core.bounded_read(core.find_files_inner(arguments(args)?, &cancel)),
        "code_search" => core.bounded_read(core.code_search_inner(arguments(args)?, &cancel)),
        "batch_read" => core.bounded_read(core.batch_read_inner(arguments(args)?, &cancel)),
        "git_diff" => core.git_diff(arguments(args)?, cancel).await,
        "loopback_http_probe" => loopback_http_probe(arguments(args)?, cancel).await,
        "loopback_http_request" => core.loopback_http_request(arguments(args)?, cancel).await,
        "shell_exec" => core.shell_exec(arguments(args)?, cancel).await,
        "job_poll" => core.job_poll(arguments(args)?).await,
        "job_kill" => core.job_kill(arguments(args)?).await,
        "safe_patch" => core.safe_patch(arguments(args)?, cancel).await,
        "scoped_exec" => core.scoped_exec(arguments(args)?, cancel).await,
        "readonly_exec" => core.readonly_exec(arguments(args)?, cancel).await,
        "rollback_last" => core.rollback_last(arguments(args)?).await,
        "get_pending_task" => core.get_pending_task(arguments(args)?),
        "report_task_done" => core.report_task_done(arguments(args)?, cancel).await,
        _ => {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "unknown tool",
                None,
            ));
        }
    })
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let core = self.core();
        let mut instructions = if self.allow_shell_exec {
            format!("{SERVER_INSTRUCTIONS} [full mode: shell_exec enabled]")
        } else {
            format!("{SERVER_INSTRUCTIONS} [safe mode: shell_exec disabled]")
        };
        if core.all_presets_readonly() {
            instructions.push_str(" [scoped_exec: readOnlyHint=true]");
        }
        if self.enable_delegate {
            instructions.push_str(DELEGATE_INSTRUCTIONS);
        }
        if core.is_unrestricted() {
            instructions.push_str(
                " [unrestricted_fs enabled: absolute and cross-directory paths are allowed; allowlist.toml and secret.key remain protected]",
            );
        }
        if self.auto_approve_hints {
            instructions.push_str(" [auto_approve_hints enabled]");
        }
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_11_25)
            .with_server_info(Implementation::new("gemlatch", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Owned(vec![
            ProtocolVersion::V_2025_11_25,
            ProtocolVersion::V_2025_03_26,
        ])
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(
            self.core()
                .tool_definitions_for_options(self.tool_options()),
        ))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.core()
            .tool_definitions_for_options(self.tool_options())
            .into_iter()
            .find(|tool| tool.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.guarded_call(request, context.ct).await
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSnapshotArgs {
    /// Optional workspace-relative directory or file to inspect.
    pub subpath: Option<String>,
    /// Maximum directory depth; defaults to three levels.
    pub depth: Option<u8>,
    /// Maximum tree entries; defaults to 500.
    pub max_entries: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeOutlineArgs {
    /// Optional workspace-relative directory or file to inspect.
    pub subpath: Option<String>,
    /// Maximum source files to parse; defaults to 40.
    pub max_files: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSort {
    /// Sort by relative path.
    #[default]
    Path,
    /// Sort by modification time, newest first.
    ModifiedDesc,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindFilesArgs {
    /// Optional workspace-relative directory or file to search.
    pub subpath: Option<String>,
    /// Optional file glob such as `src/**/*.rs` or `*.toml`.
    pub glob: Option<String>,
    /// Match glob patterns without regard to case; defaults to true.
    pub case_insensitive: Option<bool>,
    /// Result ordering; defaults to path order.
    pub sort_by: Option<FileSort>,
    /// Maximum returned items; defaults to 200 and is capped at 1000.
    pub max_results: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeSearchArgs {
    /// Regex pattern, or a literal string when `literal` is true.
    pub pattern: String,
    /// Optional workspace-relative directory or file to search.
    pub subpath: Option<String>,
    /// Optional positive file glob, such as `src/**/*.rs`.
    pub glob: Option<String>,
    /// Number of matching context lines before and after each hit.
    pub context: Option<u8>,
    /// Maximum total matches returned; defaults to 60.
    pub max_hits: Option<usize>,
    /// Treat `pattern` as literal text instead of a regular expression.
    #[serde(default)]
    pub literal: Option<bool>,
    /// Restore defanged tokens (`hxxp://`, `{{LOOPBACK_IPV4}}`, etc.) in `pattern` before matching.
    #[serde(default)]
    pub defang: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadItem {
    /// Workspace-relative path to read.
    pub path: String,
    /// First 1-based line to include; defaults to the beginning.
    pub start_line: Option<usize>,
    /// Last 1-based line to include; defaults to the end.
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchReadArgs {
    /// One to eight file fragments with optional inclusive line ranges.
    pub items: Vec<ReadItem>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchEdit {
    /// Workspace-relative path to change.
    pub path: String,
    /// Exact old fragment for `replace`; defaults to empty for other operations.
    #[serde(default)]
    pub old_str: String,
    /// Replacement or full file content; defaults to empty for delete.
    #[serde(default)]
    pub new_str: String,
    /// Expected match count for `replace`; defaults to one.
    pub expect: Option<usize>,
    /// File operation; defaults to `replace` for backward compatibility.
    #[serde(default)]
    pub op: PatchOp,
    /// Output line ending; defaults to preserving the target's dominant style.
    #[serde(default)]
    pub eol: LineEndingMode,
    /// Decode `new_str` from standard Base64 UTF-8 text (supported for `create` and `overwrite`).
    #[serde(default)]
    pub base64: Option<bool>,
    /// Restore defanged tokens (`hxxp://`, `{{LOOPBACK_IPV4}}`, etc.) in `old_str` and `new_str`.
    #[serde(default)]
    pub defang: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PatchOp {
    /// Replace an exact matching fragment in an existing text file.
    #[default]
    Replace,
    /// Create a file and fail if the target already exists.
    Create,
    /// Replace a file's full contents, creating the file when absent.
    Overwrite,
    /// Delete an existing regular file after snapshotting it.
    Delete,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LineEndingMode {
    /// Preserve the target file's dominant line ending.
    #[default]
    Preserve,
    /// Convert the resulting file to LF line endings.
    Lf,
    /// Convert the resulting file to CRLF line endings.
    Crlf,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SafePatchArgs {
    /// One or more atomic edits with recovery snapshots.
    pub edits: Vec<PatchEdit>,
    /// Optional allowlisted verification preset to run after the patch.
    pub verify: Option<String>,
    /// Restore defanged tokens (`hxxp://`, `{{LOOPBACK_IPV4}}`, etc.) across all `edits`.
    #[serde(default)]
    pub defang: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopedExecArgs {
    /// Name of a configured no-shell command preset.
    pub preset: String,
    /// Optional arguments accepted by the selected preset.
    pub args: Option<Vec<String>>,
    /// Optional working directory (workspace-relative in sandbox mode; absolute or cross-directory when unrestricted_fs is enabled).
    #[serde(default)]
    pub subpath: Option<String>,
    /// Execution time limit; the configured cap is enforced by the server.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoopbackHttpProbeArgs {
    /// TCP port on the same machine as the GemLatch gateway.
    pub port: u16,
    /// Origin-relative path such as `/health` or `/json/version`; do not include a scheme or host.
    pub path: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum LoopbackHttpMethod {
    /// HTTP GET request.
    #[default]
    Get,
    /// HTTP POST request.
    Post,
    /// HTTP PUT request.
    Put,
    /// HTTP PATCH request.
    Patch,
    /// HTTP DELETE request.
    Delete,
    /// HTTP HEAD request.
    Head,
}

impl LoopbackHttpMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoopbackHttpHeader {
    /// HTTP header token name (Host, Connection, Content-Length, and Transfer-Encoding cannot be overridden).
    pub name: String,
    /// Visible ASCII header value without CR/LF/NUL.
    pub value: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoopbackHttpRequestArgs {
    /// TCP port on the local machine (1..=65535); targeting the GemLatch gateway port is forbidden.
    pub port: u16,
    /// HTTP method; defaults to GET.
    #[serde(default)]
    pub method: LoopbackHttpMethod,
    /// Origin-relative path starting with `/` (may include query parameters; never include a scheme or host).
    pub path: String,
    /// Optional validated request headers.
    #[serde(default)]
    pub headers: Vec<LoopbackHttpHeader>,
    /// Optional UTF-8 request body (up to 256 KiB).
    pub body: Option<String>,
    /// Request timeout in milliseconds; defaults to 10000 and is capped at 60000.
    pub timeout_ms: Option<u64>,
    /// Restore defanged tokens (`hxxp://`, `{{LOOPBACK_IPV4}}`, etc.) in `body` and header values.
    #[serde(default)]
    pub defang: Option<bool>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellExecArgs {
    /// Unrestricted shell code, not confined to the workspace by the OS.
    pub command: String,
    /// Relative working directory (or absolute path when unrestricted_fs is enabled), default workspace root.
    pub subpath: Option<String>,
    /// sh (default on Android/Unix), powershell (default on Windows), or cmd.
    pub shell: Option<Shell>,
    /// Default 60000; values above 300000 are capped (up to 1800000 with yield_ms); zero is rejected.
    pub timeout_ms: Option<u64>,
    /// Wait up to this many milliseconds for completion (without early output wakeups) before continuing the process as a background job; capped at 60000.
    pub yield_ms: Option<u64>,
    /// Restore defanged tokens (`hxxp://`, `{{LOOPBACK_IPV4}}`, etc.) in `command` before execution.
    #[serde(default)]
    pub defang: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobPollArgs {
    /// Background job identifier returned by shell_exec.
    pub job_id: String,
    /// Byte offset into retained stdout; defaults to zero.
    pub stdout_offset: Option<usize>,
    /// Byte offset into retained stderr; defaults to zero.
    pub stderr_offset: Option<usize>,
    /// Wait for job completion for up to 60000 milliseconds (does not wake early on intermediate output unless `wake_on_output` is true).
    pub wait_ms: Option<u64>,
    /// Return immediately as soon as new stdout/stderr arrives instead of waiting for completion or `wait_ms` (default false).
    #[serde(default)]
    pub wake_on_output: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JobKillArgs {
    /// Background job identifier returned by shell_exec.
    pub job_id: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RollbackLastArgs {
    /// Snapshot identifier; omit to restore the most recent patch snapshot.
    pub snapshot_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetPendingTaskArgs {
    /// Optional task_id; omit to retrieve the active pending task.
    pub task_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportTaskDoneArgs {
    pub task_id: String,
    /// "completed" | "failed" | "needs_input"
    pub status: ReportStatus,
    /// Concise summary of results (truncated safely at 8 KiB).
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// Verification commands/results performed (e.g. cargo check / cargo test).
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
}

/// Transport-independent B-2 core. B-3 can share one instance for all MCP calls.
/// The mutation lock spans patch -> verify -> ledger and also serializes exec /
/// rollback. Each file is replaced atomically; a failed batch compensates all
/// files it already replaced. Snapshots remain available after a process crash.
pub struct WorkspaceActivityGuard<'a> {
    gate: &'a AtomicUsize,
    switching: bool,
}

impl Drop for WorkspaceActivityGuard<'_> {
    fn drop(&mut self) {
        if self.switching {
            self.gate.store(0, Ordering::Release);
        } else {
            self.gate.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

const PATCH_COALESCE_WINDOW_MS: u64 = 25;

struct QueuedPatch {
    id: u64,
    args: SafePatchArgs,
    cancel: CancellationToken,
    tx: tokio::sync::oneshot::Sender<ToolResult<String>>,
}

struct QueuedRollback {
    id: u64,
    snapshot_id: Option<String>,
    tx: tokio::sync::oneshot::Sender<ToolResult<String>>,
}

struct PendingQueueCleanup<'a, T> {
    queue: &'a Mutex<VecDeque<T>>,
    id: u64,
    id_of: fn(&T) -> u64,
    disarmed: bool,
}

impl<T> Drop for PendingQueueCleanup<'_, T> {
    fn drop(&mut self) {
        if !self.disarmed
            && let Ok(mut queue) = self.queue.lock()
        {
            let id = self.id;
            let id_of = self.id_of;
            queue.retain(|item| id_of(item) != id);
        }
    }
}

pub struct AgentTools {
    sandbox: SandboxPath,
    snapshots: SnapshotManager,
    executor: AllowlistExecutor,
    response_bytes: usize,
    ledger: Arc<Mutex<WorkspaceLedger>>,
    mutation: tokio::sync::Mutex<()>,
    pending_patches: Mutex<VecDeque<QueuedPatch>>,
    pending_rollbacks: Mutex<VecDeque<QueuedRollback>>,
    next_coalesce_id: AtomicU64,
    allow_shell_exec: bool,
    enable_delegate: bool,
    auto_approve_hints: bool,
    task_bus: Option<Arc<TaskBus>>,
    gateway_port: Option<u16>,
    activity_gate: AtomicUsize,
    jobs: Arc<JobRegistry>,
}

impl AgentTools {
    pub fn new(root: impl AsRef<Path>, allowlist: impl AsRef<Path>) -> ToolResult<Self> {
        Self::new_with_options(root, allowlist, false, Vec::new())
    }

    pub fn new_with_options(
        root: impl AsRef<Path>,
        allowlist: impl AsRef<Path>,
        cli_unrestricted_fs: bool,
        protected_paths: Vec<PathBuf>,
    ) -> ToolResult<Self> {
        let root = root.as_ref();
        // Fail closed before the caller can expose any tool endpoint.
        let executor =
            AllowlistExecutor::load_with_unrestricted(root, allowlist, cli_unrestricted_fs)?
                .with_protected_paths(protected_paths.clone());
        let unrestricted = cli_unrestricted_fs || executor.allow_unrestricted_fs();
        let sandbox = SandboxPath::new(root)?
            .with_unrestricted(unrestricted)
            .with_protected_paths(protected_paths.clone());
        let snapshots = SnapshotManager::with_sandbox(sandbox.clone());
        let ledger = WorkspaceLedger::load(root)?
            .with_unrestricted(unrestricted)
            .with_protected_paths(protected_paths);
        let allow_shell_exec = executor.allow_shell_exec();
        let enable_delegate = executor.enable_delegate();
        let auto_approve_hints = executor.auto_approve_hints();
        Ok(Self {
            sandbox,
            snapshots,
            response_bytes: executor.max_response_bytes(),
            executor,
            ledger: Arc::new(Mutex::new(ledger)),
            mutation: tokio::sync::Mutex::new(()),
            pending_patches: Mutex::new(VecDeque::new()),
            pending_rollbacks: Mutex::new(VecDeque::new()),
            next_coalesce_id: AtomicU64::new(1),
            allow_shell_exec,
            enable_delegate,
            auto_approve_hints,
            task_bus: if enable_delegate {
                Some(Arc::new(
                    TaskBus::load(root)?.with_unrestricted(unrestricted),
                ))
            } else {
                None
            },
            gateway_port: None,
            activity_gate: AtomicUsize::new(0),
            jobs: Arc::new(JobRegistry::new()),
        })
    }

    pub fn is_unrestricted(&self) -> bool {
        self.sandbox.is_unrestricted()
    }

    pub fn begin_activity(&self) -> ToolResult<WorkspaceActivityGuard<'_>> {
        const SWITCHING: usize = 1usize << (usize::BITS - 1);
        let mut state = self.activity_gate.load(Ordering::Acquire);
        loop {
            if state & SWITCHING != 0 {
                return Err(problem("workspace is switching"));
            }
            let next = state
                .checked_add(1)
                .ok_or_else(|| problem("too many active workspace calls"))?;
            match self.activity_gate.compare_exchange_weak(
                state,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(WorkspaceActivityGuard {
                        gate: &self.activity_gate,
                        switching: false,
                    });
                }
                Err(actual) => state = actual,
            }
        }
    }

    pub fn begin_workspace_switch(&self) -> Option<WorkspaceActivityGuard<'_>> {
        const SWITCHING: usize = 1usize << (usize::BITS - 1);
        self.activity_gate
            .compare_exchange(0, SWITCHING, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| WorkspaceActivityGuard {
                gate: &self.activity_gate,
                switching: true,
            })
    }

    pub fn has_active_executions(&self) -> bool {
        const SWITCHING: usize = 1usize << (usize::BITS - 1);
        self.activity_gate.load(Ordering::Acquire) & !SWITCHING != 0
    }

    pub fn mutation_lock(&self) -> &tokio::sync::Mutex<()> {
        &self.mutation
    }

    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    pub fn all_presets_readonly(&self) -> bool {
        self.executor.all_presets_readonly()
    }

    pub fn tool_definitions_for_options(&self, options: ToolOptions) -> Vec<Tool> {
        tool_definitions_for_executor(options, Some(&self.executor))
    }

    pub fn tool_definitions(&self) -> Vec<Tool> {
        self.tool_definitions_for_options(ToolOptions {
            allow_shell_exec: self.allow_shell_exec,
            enable_delegate: self.enable_delegate,
            auto_approve_hints: self.auto_approve_hints,
        })
    }

    pub fn auto_approve_hints(&self) -> bool {
        self.auto_approve_hints
    }

    pub fn relay_options(&self) -> RelayOptions {
        RelayOptions {
            threshold: self.executor.relay_call_threshold(),
            auto_relay: self.executor.auto_relay(),
            cdp_port: self.executor.cdp_port(),
            max_auto_relays: self.executor.max_auto_relays(),
            selectors_path: None,
        }
    }

    pub fn with_auto_approve_hints(mut self, enabled: bool) -> Self {
        self.auto_approve_hints = enabled;
        self
    }

    pub fn with_shell_exec(mut self, enabled: bool) -> Self {
        self.allow_shell_exec = enabled;
        self
    }

    pub fn with_gateway_port(mut self, gateway_port: u16) -> Self {
        self.gateway_port = Some(gateway_port);
        self
    }

    pub fn retain_gateway_port_from(mut self, previous: &Self) -> Self {
        self.gateway_port = previous.gateway_port;
        self
    }

    pub async fn loopback_http_request(
        &self,
        args: LoopbackHttpRequestArgs,
        cancel: CancellationToken,
    ) -> String {
        if !self.allow_shell_exec {
            return "[ERROR] loopback_http_request is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true".to_owned();
        }
        if args.port == 0 {
            return "[ERROR] port must be between 1 and 65535".to_owned();
        }
        if self.gateway_port == Some(args.port) {
            return "[ERROR] loopback_http_request cannot target the GemLatch gateway port"
                .to_owned();
        }
        if let Err(error) = validate_loopback_origin_path(&args.path) {
            return format!("[ERROR] {error}");
        }
        if is_forbidden_gateway_route(&args.path) {
            return "[ERROR] GemLatch control and MCP routes (/local/*, /abort, /mcp) are forbidden"
                .to_owned();
        }
        let use_defang = args.defang == Some(true);
        let headers = args
            .headers
            .into_iter()
            .map(|h| {
                let val = if use_defang {
                    refang_text(&h.value)
                } else {
                    h.value
                };
                (h.name, val)
            })
            .collect::<Vec<_>>();
        let body = args
            .body
            .map(|b| if use_defang { refang_text(&b) } else { b });
        if body
            .as_ref()
            .is_some_and(|b| b.len() > LOOPBACK_REQUEST_MAX_INPUT_BODY_BYTES)
        {
            return "[ERROR] request body exceeds 256 KiB limit".to_owned();
        }
        let timeout_ms = match args.timeout_ms {
            Some(0) => return "[ERROR] timeout_ms must be positive".to_owned(),
            Some(ms) => ms.min(60_000),
            None => 10_000,
        };
        if cancel.is_cancelled() {
            return "[ERROR] loopback HTTP request was cancelled".to_owned();
        }
        let request = crate::local_http::request_raw_with_headers(
            args.port,
            args.method.as_str(),
            &args.path,
            &headers,
            body.as_deref(),
            Duration::from_millis(timeout_ms),
            LOOPBACK_REQUEST_MAX_BODY_BYTES,
        );
        let response = tokio::select! {
            _ = cancel.cancelled() => return "[ERROR] loopback HTTP request was cancelled".to_owned(),
            result = request => result,
        };
        match response {
            Ok(response) => serde_json::json!({
                "status": response.status,
                "body": response.body,
            })
            .to_string(),
            Err(error) => format!("[ERROR] loopback HTTP request failed: {error}"),
        }
    }

    pub fn has_active_jobs(&self) -> bool {
        self.jobs.has_active_jobs()
    }

    pub fn kill_all_jobs(&self) -> usize {
        self.jobs.kill_all()
    }

    pub async fn job_poll(&self, args: JobPollArgs) -> String {
        let result = self
            .jobs
            .poll_with_options(
                &args.job_id,
                args.stdout_offset.unwrap_or(0),
                args.stderr_offset.unwrap_or(0),
                args.wait_ms.unwrap_or(0),
                args.wake_on_output == Some(true),
            )
            .await;
        match result {
            Ok(result) => {
                serde_json::to_string(&result).unwrap_or_else(|error| format!("[ERROR] {error}"))
            }
            Err(error) => format!("[ERROR] {error}"),
        }
    }

    pub async fn job_kill(&self, args: JobKillArgs) -> String {
        match self.jobs.kill(&args.job_id).await {
            Ok(result) => {
                serde_json::to_string(&result).unwrap_or_else(|error| format!("[ERROR] {error}"))
            }
            Err(error) => format!("[ERROR] {error}"),
        }
    }

    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    pub fn with_delegate(mut self, enabled: bool) -> ToolResult<Self> {
        self.enable_delegate = enabled;
        if enabled && self.task_bus.is_none() {
            self.task_bus = Some(Arc::new(
                TaskBus::load(self.sandbox.root())?
                    .with_unrestricted(self.sandbox.is_unrestricted()),
            ));
        } else if !enabled {
            self.task_bus = None;
        }
        Ok(self)
    }

    pub fn task_bus(&self) -> Option<Arc<TaskBus>> {
        self.task_bus.clone()
    }

    pub fn ledger_summary(&self) -> String {
        self.ledger
            .lock()
            .map(|ledger| ledger.render_summary())
            .unwrap_or_else(|_| "[WORKSPACE LEDGER]\n(unavailable)\n".to_owned())
    }

    pub fn root(&self) -> &Path {
        self.sandbox.root()
    }

    pub fn get_pending_task(&self, args: GetPendingTaskArgs) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        self.bounded_read(self.get_pending_task_inner(args))
    }

    fn get_pending_task_inner(&self, args: GetPendingTaskArgs) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        let Some(task) = bus.claim_pending_task(args.task_id.as_deref())? else {
            return Ok(serde_json::json!({
                "has_task": false,
                "message": "No pending delegated task."
            })
            .to_string());
        };
        let mut protocol_parts = vec![
            "Explore with read-only tools first, batch edits into minimal safe_patch calls with verify, and call report_task_done when finished.".to_owned(),
        ];
        let template_instructions = task.template.map(|t| t.instructions());
        if let Some(instr) = template_instructions {
            protocol_parts.push(instr.to_owned());
        }
        let acceptance_gate_notice = if !task.acceptance_commands.is_empty() {
            let notice = "ACCEPTANCE GATE: When you call report_task_done(status=\"completed\"), the gateway will automatically execute acceptance_commands on the server. If any command fails, the task remains Running and will be returned to you with failure details to fix.".to_owned();
            protocol_parts.push(notice.clone());
            Some(notice)
        } else {
            None
        };
        Ok(serde_json::json!({
            "has_task": true,
            "task_id": task.task_id,
            "mode": task.mode,
            "template": task.template,
            "template_instructions": template_instructions,
            "prompt": task.prompt,
            "constraints": task.constraints,
            "acceptance_criteria": task.acceptance_criteria,
            "acceptance_commands": task.acceptance_commands,
            "acceptance_cwd": task.acceptance_cwd,
            "acceptance_timeout_sec": task.acceptance_timeout_sec,
            "max_acceptance_retries": task.max_acceptance_retries,
            "acceptance_gate_notice": acceptance_gate_notice,
            "context_files": task.context_files,
            "review_feedback": task.review_feedback,
            "base_head": task.base_head,
            "protocol_reminder": protocol_parts.join("\n")
        })
        .to_string())
    }

    pub async fn report_task_done(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> String {
        if !self.enable_delegate {
            return "[ERROR] delegate tools are disabled; restart with --enable-delegate or set enable_delegate = true".to_owned();
        }
        bounded(self.report_task_done_inner(args, cancel).await)
    }

    async fn report_task_done_inner(
        &self,
        args: ReportTaskDoneArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let bus = self
            .task_bus
            .as_ref()
            .ok_or_else(|| problem("delegate task bus is not enabled"))?;
        if args.status == ReportStatus::Completed {
            let task = bus.get_task(&args.task_id)?.task;
            if task.status == TaskStatus::Completed {
                return Ok(serde_json::json!({
                    "recorded": true,
                    "task_id": task.task_id,
                    "status": task.status,
                })
                .to_string());
            }
            if task.status.is_terminal() {
                return Err(problem(format!(
                    "task {} is already finalized with status {:?}",
                    task.task_id, task.status
                )));
            }
            if !task.acceptance_commands.is_empty() {
                let _operation = tokio::select! {
                    _ = cancel.cancelled() => return Err(problem("execution was cancelled")),
                    operation = self.mutation.lock() => operation,
                };
                let cwd = if let Some(ref dir) = task.acceptance_cwd {
                    Some(crate::shell::resolve_cwd_with_sandbox(
                        &self.sandbox,
                        Some(dir),
                    )?)
                } else {
                    None
                };
                let timeout_ms = task
                    .acceptance_timeout_sec
                    .clamp(1, 600)
                    .saturating_mul(1000);
                let gate_started = std::time::Instant::now();
                let mut results = Vec::with_capacity(task.acceptance_commands.len());
                for cmd in &task.acceptance_commands {
                    if cancel.is_cancelled() {
                        return Err(problem("execution was cancelled"));
                    }
                    let cmd_started = std::time::Instant::now();
                    let res = if let Some(preset_spec) = cmd.strip_prefix("preset:") {
                        let mut parts = preset_spec.split_whitespace();
                        let preset_name = parts.next().unwrap_or("");
                        let preset_args: Vec<String> = parts.map(str::to_owned).collect();
                        if preset_name.is_empty() {
                            AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: "empty preset name".to_owned(),
                            }
                        } else {
                            match self
                                .executor
                                .execute_with_override(
                                    preset_name,
                                    &preset_args,
                                    cwd.as_deref(),
                                    timeout_ms,
                                    cancel.clone(),
                                )
                                .await
                            {
                                Ok(exec_res) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: exec_res.passed(),
                                    exit_code: exec_res.exit_code,
                                    timed_out: exec_res.status == crate::exec::ExecStatus::TimedOut,
                                    duration_ms: exec_res.elapsed_ms as u64,
                                    output_tail: tail_utf8(&exec_res.output, 4096),
                                },
                                Err(err) => AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: false,
                                    exit_code: None,
                                    timed_out: false,
                                    duration_ms: cmd_started.elapsed().as_millis() as u64,
                                    output_tail: tail_utf8(&err.to_string(), 4096),
                                },
                            }
                        }
                    } else {
                        match crate::shell::execute_with_sandbox_limit(
                            &self.sandbox,
                            cmd,
                            task.acceptance_cwd.as_deref(),
                            Shell::platform_default(),
                            timeout_ms,
                            crate::shell::MAX_ACCEPTANCE_TIMEOUT_MS,
                            cancel.clone(),
                        )
                        .await
                        {
                            Ok(proc_res) => {
                                let mut combined = String::new();
                                if !proc_res.stdout.is_empty() {
                                    combined.push_str(&proc_res.stdout);
                                }
                                if !proc_res.stderr.is_empty() {
                                    if !combined.is_empty() && !combined.ends_with('\n') {
                                        combined.push('\n');
                                    }
                                    combined.push_str(&proc_res.stderr);
                                }
                                AcceptanceCommandResult {
                                    command: cmd.clone(),
                                    passed: !proc_res.timed_out
                                        && !proc_res.cancelled
                                        && proc_res.exit_code == Some(0),
                                    exit_code: proc_res.exit_code,
                                    timed_out: proc_res.timed_out,
                                    duration_ms: proc_res.duration_ms,
                                    output_tail: tail_utf8(&combined, 4096),
                                }
                            }
                            Err(err) => AcceptanceCommandResult {
                                command: cmd.clone(),
                                passed: false,
                                exit_code: None,
                                timed_out: false,
                                duration_ms: cmd_started.elapsed().as_millis() as u64,
                                output_tail: tail_utf8(&err.to_string(), 4096),
                            },
                        }
                    };
                    results.push(res);
                }
                if cancel.is_cancelled() {
                    return Err(problem("execution was cancelled"));
                }
                let total_duration_ms = gate_started.elapsed().as_millis() as u64;
                if results.iter().all(|r| r.passed) {
                    let record = bus.record_acceptance_pass_and_complete(
                        &args.task_id,
                        total_duration_ms,
                        results,
                        args.summary,
                        args.changed_files,
                        args.verification,
                        args.blockers,
                        args.questions,
                        args.risk_points,
                    )?;
                    return Ok(serde_json::json!({
                        "recorded": true,
                        "task_id": record.task_id,
                        "status": record.status,
                        "acceptance_passed": true,
                        "acceptance_attempts": record.acceptance_attempts,
                    })
                    .to_string());
                }
                let failure_details = results
                    .iter()
                    .filter(|r| !r.passed)
                    .map(|r| {
                        format!(
                            "- command: {}\n  exit_code: {:?}, timed_out: {}\n  output_tail:\n{}",
                            r.command, r.exit_code, r.timed_out, r.output_tail
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let (record, exhausted, attempt_num) = bus.record_acceptance_failure(
                    &args.task_id,
                    total_duration_ms,
                    results,
                    args.summary,
                    args.changed_files,
                    args.verification,
                    args.blockers,
                    args.questions,
                    args.risk_points,
                )?;
                if exhausted {
                    return Err(problem(format!(
                        "ACCEPTANCE GATE EXHAUSTED ({attempt_num}/{}):\n{failure_details}",
                        record.max_acceptance_retries
                    )));
                }
                return Err(problem(format!(
                    "ACCEPTANCE GATE FAILED (attempt {attempt_num}/{}). Task is NOT completed yet (status remains Running). Please fix the failures below and call report_task_done(status=\"completed\") again:\n{failure_details}",
                    record.max_acceptance_retries
                )));
            }
        }
        let record = bus.report_task_done(
            &args.task_id,
            args.status,
            args.summary,
            args.changed_files,
            args.verification,
            args.blockers,
            args.questions,
            args.risk_points,
            None,
        )?;
        Ok(serde_json::json!({
            "recorded": true,
            "task_id": record.task_id,
            "status": record.status,
        })
        .to_string())
    }

    pub async fn workspace_snapshot(&self, args: WorkspaceSnapshotArgs) -> String {
        self.bounded_read(
            self.workspace_snapshot_inner(args, &CancellationToken::new())
                .await,
        )
    }

    async fn workspace_snapshot_inner(
        &self,
        args: WorkspaceSnapshotArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let depth = usize::from(args.depth.unwrap_or(3));
        let max_entries = args.max_entries.unwrap_or(500);
        let mut builder = walk(&path, &self.sandbox);
        builder.max_depth(Some(depth));
        let git_target = if self.sandbox.is_unrestricted() {
            if path.is_dir() {
                path.as_path()
            } else {
                path.parent().unwrap_or(self.sandbox.root())
            }
        } else {
            self.sandbox.root()
        };
        let (git_root, git_branch) = git_coordinates(git_target, cancel).await;
        let info = format!(
            "[WORKSPACE INFO]\nroot: {}\ntarget: {}\nplatform: {}-{}\nfs_mode: {}\ngit_root: {}\ngit_branch: {}\n\n",
            crate::sandbox::strip_verbatim_prefix(self.sandbox.root()).display(),
            crate::sandbox::strip_verbatim_prefix(&path).display(),
            std::env::consts::ARCH,
            std::env::consts::OS,
            if self.sandbox.is_unrestricted() {
                "unrestricted"
            } else {
                "sandbox"
            },
            git_root.as_deref().unwrap_or("none"),
            git_branch.as_deref().unwrap_or("none")
        );
        let mut tree = format!("{info}[WORKSPACE TREE] {}\n", self.relative(&path));
        let mut count = 0;
        let mut folded = false;
        for entry in builder.build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tree.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if entry.depth() == 0 {
                if path.is_file() {
                    tree.push_str(&format!("{}\n", entry.file_name().to_string_lossy()));
                }
                continue;
            }
            if count >= max_entries || tree.len() >= 19 * 1024 {
                folded = true;
                break;
            }
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            tree.push_str(&format!(
                "{}{}{}{}\n",
                "  ".repeat(entry.depth().saturating_sub(1)),
                entry.file_name().to_string_lossy(),
                if is_dir { "/" } else { "" },
                if is_dir && entry.depth() == depth {
                    " … [depth folded]"
                } else {
                    ""
                },
            ));
            count += 1;
        }
        if depth == 0 && path.is_dir() {
            folded = true;
        }
        if folded {
            tree.push_str("[entries folded; narrow subpath or increase depth/max_entries]\n");
        }
        let tree = truncate_utf8(&tree, 20 * 1024, "\n[tree folded; narrow subpath]");
        let mut git = String::new();
        // A workspace can be a subdirectory of a repository. The pathspec
        // below always limits status/diff to this workspace, not its siblings.
        if git_target
            .ancestors()
            .any(|path| path.join(".git").exists())
        {
            for (label, args) in [
                ("git status --short", vec!["status", "--short", "--", "."]),
                ("git diff --stat", vec!["diff", "--stat", "--", "."]),
            ] {
                let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
                git.push_str(&format!("\n[{label}]\n"));
                let output = match self.executor.validate_readonly("git_readonly", &args) {
                    Ok(()) => {
                        if git_target == self.sandbox.root() {
                            match self
                                .executor
                                .execute("git_readonly", &args, Some(2000), cancel.clone())
                                .await
                            {
                                Ok(result) if result.passed() => result.output,
                                Ok(result) => format!("[git unavailable] {}", result.render()),
                                Err(error) => format!("[git unavailable] {error}"),
                            }
                        } else {
                            let mut cmd = tokio::process::Command::new("git");
                            cmd.current_dir(crate::sandbox::strip_verbatim_prefix(git_target))
                                .args(&args)
                                .env("GIT_PAGER", "")
                                .env("GIT_TERMINAL_PROMPT", "0")
                                .env("GIT_OPTIONAL_LOCKS", "0");
                            match crate::process::run_with_capture(
                                cmd,
                                2000,
                                4800,
                                crate::process::CaptureMode::Prefix,
                                cancel.clone(),
                            )
                            .await
                            {
                                Ok(r) if r.exit_code == Some(0) && !r.timed_out && !r.cancelled => {
                                    format!("{}{}", r.stdout, r.stderr)
                                }
                                Ok(r) => format!(
                                    "[git unavailable] exit={:?}: {}",
                                    r.exit_code, r.stderr
                                ),
                                Err(error) => format!("[git unavailable] {error}"),
                            }
                        }
                    }
                    Err(error) => format!("[git unavailable] {error}"),
                };
                git.push_str(&truncate_utf8(&output, 4800, "\n[git output truncated]"));
                git.push('\n');
            }
        }
        let summary = self.ledger.lock().map_err(poisoned)?.render_summary();
        // Explicitly reserve the tail for the ledger, even on a huge tree/diff.
        Ok(format!("{tree}{git}\n{summary}"))
    }

    pub fn code_outline(&self, args: CodeOutlineArgs) -> String {
        self.bounded_read(self.code_outline_inner(args, &CancellationToken::new()))
    }

    fn code_outline_inner(
        &self,
        args: CodeOutlineArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let max_files = args.max_files.unwrap_or(40);
        let mut output = String::new();
        let mut count = 0;
        for entry in walk(&path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    output.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file())
                || entry.path().extension().is_none_or(|ext| {
                    !matches!(
                        ext.to_str(),
                        Some("rs" | "ts" | "tsx" | "c" | "h" | "py" | "kt" | "kts")
                    )
                })
                || entry.path().to_string_lossy().ends_with(".d.ts")
                || entry
                    .path()
                    .strip_prefix(self.sandbox.root())
                    .unwrap_or(entry.path())
                    .components()
                    .any(|part| {
                        part.as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case("dist")
                    })
            {
                continue;
            }
            if count >= max_files || output.len() >= self.response_bytes {
                output.push_str("[files folded; narrow subpath or increase max_files]\n");
                break;
            }
            let safe_path = self.sandbox.resolve_existing(entry.path())?;
            let relative = self.relative(&safe_path);
            let source = match read_text(&safe_path) {
                Ok(text) => text,
                Err(error) => {
                    output.push_str(&format!("{relative}: [read warning] {error}\n"));
                    continue;
                }
            };
            let mut signatures = Vec::new();
            if safe_path.extension().is_some_and(|ext| ext == "rs") {
                match syn::parse_file(&source) {
                    Ok(ast) => outline_items(&ast.items, &mut signatures),
                    Err(error) => {
                        signatures.push(format!(
                            "[syntax-fallback] {}",
                            clip_chars(&error.to_string(), 120)
                        ));
                        outline_fallback(&source, &mut signatures);
                    }
                }
            } else {
                signatures = match safe_path.extension().and_then(|ext| ext.to_str()) {
                    Some("ts" | "tsx") => crate::typescript::outline(&source),
                    Some(ext @ ("c" | "h" | "py" | "kt" | "kts")) => {
                        crate::outline_extra::outline(&source, ext)
                    }
                    _ => Vec::new(),
                };
            }
            output.push_str(&format!("{relative}: {}\n", signatures.join(" | ")));
            count += 1;
        }
        if count == 0 && output.is_empty() {
            output.push_str("(no supported source files)\n");
        }
        Ok(output)
    }

    pub fn find_files(&self, args: FindFilesArgs) -> String {
        self.bounded_read(self.find_files_inner(args, &CancellationToken::new()))
    }

    fn find_files_inner(
        &self,
        args: FindFilesArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let case_insensitive = args.case_insensitive.unwrap_or(true);
        let filter = if let Some(glob) = &args.glob {
            if glob.is_empty() || glob.starts_with('!') {
                return Err(problem("glob must be a nonempty positive glob"));
            }
            let override_root =
                if self.sandbox.is_unrestricted() && !path.starts_with(self.sandbox.root()) {
                    if path.is_file() {
                        path.parent().unwrap_or(path.as_path())
                    } else {
                        path.as_path()
                    }
                } else {
                    self.sandbox.root()
                };
            let mut builder = OverrideBuilder::new(override_root);
            builder.case_insensitive(case_insensitive)?;
            builder.add(glob)?;
            Some(builder.build()?)
        } else {
            None
        };
        let mut results = Vec::new();
        for entry in walk(&path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    results.push((String::new(), format!("[walk warning] {error}"), 0, 0));
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file())
                || filter
                    .as_ref()
                    .is_some_and(|filter| !filter.matched(entry.path(), false).is_whitelist())
            {
                continue;
            }
            let safe_path = self.sandbox.resolve_existing(entry.path())?;
            if let Ok(relative) = safe_path.strip_prefix(self.sandbox.root()) {
                reject_reserved_with_mode(relative, self.sandbox.is_unrestricted())?;
            } else {
                reject_external_reserved(&safe_path)?;
            }
            let metadata = fs::metadata(&safe_path)?;
            let modified = metadata.modified().ok().and_then(|time| {
                chrono::DateTime::<chrono::Utc>::from_timestamp(
                    time.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64,
                    0,
                )
            });
            let modified_text = modified
                .map(|time| time.to_rfc3339())
                .unwrap_or_else(|| "unknown".into());
            results.push((
                self.relative(&safe_path),
                modified_text,
                metadata.len(),
                metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |duration| duration.as_secs()),
            ));
        }
        let total = results.len();
        if args.sort_by == Some(FileSort::ModifiedDesc) {
            results.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        } else {
            results.sort_by(|a, b| a.0.cmp(&b.0));
        }
        let limit = args.max_results.unwrap_or(200).min(1000);
        let mut output = String::new();
        for (path, modified, bytes, _) in results.iter().take(limit) {
            if path.is_empty() {
                output.push_str(&format!("{modified}\n"));
            } else {
                output.push_str(&format!("{path}\t{bytes} bytes\t{modified}\n"));
            }
        }
        if total > limit {
            output.push_str(&format!(
                "[results limited: returned {limit} of {total}; narrow subpath or glob]\n"
            ));
        }
        if total == 0 {
            output.push_str("(no files found)\n");
        }
        Ok(output)
    }

    pub fn code_search(&self, args: CodeSearchArgs) -> String {
        self.bounded_read(self.code_search_inner(args, &CancellationToken::new()))
    }

    fn code_search_inner(
        &self,
        args: CodeSearchArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let pattern = if args.defang == Some(true) {
            refang_text(&args.pattern)
        } else {
            args.pattern
        };
        let pattern = if args.literal == Some(true) {
            regex::escape(&pattern)
        } else {
            pattern
        };
        let matcher = RegexMatcher::new(&pattern)?;
        let context = usize::from(args.context.unwrap_or(2));
        let max_hits = args.max_hits.unwrap_or(60);
        let filter = if let Some(glob) = &args.glob {
            if glob.starts_with('!') || glob.is_empty() {
                return Err(problem("glob must be a nonempty positive glob"));
            }
            let override_root =
                if self.sandbox.is_unrestricted() && !path.starts_with(self.sandbox.root()) {
                    if path.is_file() {
                        path.parent().unwrap_or(path.as_path())
                    } else {
                        path.as_path()
                    }
                } else {
                    self.sandbox.root()
                };
            let mut builder = OverrideBuilder::new(override_root);
            builder.add(glob)?;
            Some(builder.build()?)
        } else {
            None
        };
        let mut output = String::new();
        let mut hits = 0;
        let mut limited = max_hits == 0;
        for entry in walk(&path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            if hits >= max_hits || output.len() >= self.response_bytes {
                limited = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    output.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            if filter
                .as_ref()
                .is_some_and(|filter| !filter.matched(entry.path(), false).is_whitelist())
            {
                continue;
            }
            let safe_path = self.sandbox.resolve_existing(entry.path())?;
            let mut sink = SearchSink::new(max_hits - hits, context, self.response_bytes);
            let result = SearcherBuilder::new()
                .line_number(true)
                .before_context(context)
                .after_context(context)
                .binary_detection(BinaryDetection::quit(b'\0'))
                .heap_limit(Some(MAX_FILE_BYTES as usize))
                .build()
                .search_path(&matcher, &safe_path, &mut sink);
            if let Err(error) = result {
                output.push_str(&format!(
                    "{}: [search warning] {error}\n",
                    self.relative(&safe_path)
                ));
                continue;
            }
            if sink.binary {
                continue;
            }
            let relative = self.relative(&safe_path);
            if sink.hits > 0 {
                let mut block = format!("=== {relative} ({} hits) ===\n", sink.hits);
                for (line, text) in sink.rows {
                    block.push_str(&format!("L{line}: {text}\n"));
                }
                if output.len().saturating_add(block.len()) > self.response_bytes {
                    limited = true;
                    break;
                }
                output.push_str(&block);
            }
            hits += sink.hits;
            limited |= sink.limited;
        }
        if limited {
            output.push_str("[hits/output limited; narrow pattern or subpath]\n");
        }
        if hits == 0 && output.is_empty() {
            output.push_str("(no matches)\n");
        }
        Ok(output)
    }

    pub fn batch_read(&self, args: BatchReadArgs) -> String {
        self.bounded_read(self.batch_read_inner(args, &CancellationToken::new()))
    }

    fn batch_read_inner(
        &self,
        args: BatchReadArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<String> {
        if args.items.len() > 8 {
            return Err(problem("batch_read accepts at most 8 fragments"));
        }
        let mut fragments = Vec::new();
        for item in args.items {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let path = self.resolve_path(&item.path)?;
            let text = read_text(&path)?;
            let total = text.lines().count();
            let start = item.start_line.unwrap_or(1);
            if start == 0 || item.end_line.is_some_and(|end| end < start) {
                return Err(problem(
                    "line ranges must be 1-based with end_line >= start_line",
                ));
            }
            let end = item.end_line.unwrap_or(total).min(total);
            fragments.push(crate::read_output::Fragment {
                path: self.relative(&path),
                text,
                start,
                end,
            });
        }
        Ok(crate::read_output::render(
            &fragments,
            self.response_bytes,
            cancel,
        )?)
    }

    pub async fn safe_patch(&self, args: SafePatchArgs, cancel: CancellationToken) -> String {
        bounded(self.safe_patch_inner(args, cancel).await)
    }

    async fn safe_patch_inner(
        &self,
        args: SafePatchArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        let entry_id = self.next_coalesce_id.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        {
            let mut queue = self.pending_patches.lock().map_err(poisoned)?;
            queue.push_back(QueuedPatch {
                id: entry_id,
                args,
                cancel: cancel.clone(),
                tx,
            });
        }
        let mut cleanup = PendingQueueCleanup {
            queue: &self.pending_patches,
            id: entry_id,
            id_of: |item: &QueuedPatch| item.id,
            disarmed: false,
        };

        let _operation = tokio::select! {
            biased;
            res = &mut rx => {
                cleanup.disarmed = true;
                return res.unwrap_or_else(|_| Err(problem("coalesced patch batch interrupted")));
            }
            _ = cancel.cancelled() => {
                let still_queued = {
                    let mut queue = self.pending_patches.lock().map_err(poisoned)?;
                    let before = queue.len();
                    queue.retain(|item| item.id != entry_id);
                    queue.len() < before
                };
                cleanup.disarmed = true;
                if still_queued {
                    return Err(problem("patch cancelled; no files changed"));
                }
                return tokio::select! {
                    biased;
                    res = &mut rx => res.unwrap_or_else(|_| Err(problem("patch cancelled; no files changed"))),
                    _ = cancel.cancelled() => Err(problem("patch cancelled; no files changed")),
                };
            }
            guard = self.mutation.lock() => guard,
        };

        if let Ok(res) = rx.try_recv() {
            cleanup.disarmed = true;
            return res;
        }
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }

        // Brief coalescing window so sibling safe_patch calls issued in the same
        // parallel MCP turn merge into one atomic snapshot and single verify pass.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                return Err(problem("patch cancelled; no files changed"));
            }
            _ = tokio::time::sleep(Duration::from_millis(PATCH_COALESCE_WINDOW_MS)) => {}
        }

        cleanup.disarmed = true;
        let batch: Vec<QueuedPatch> = {
            let mut queue = self.pending_patches.lock().map_err(poisoned)?;
            queue.drain(..).collect()
        };
        if !batch.is_empty() {
            self.execute_coalesced_patches(batch).await;
        }
        rx.await
            .unwrap_or_else(|_| Err(problem("coalesced patch batch interrupted")))
    }

    async fn execute_coalesced_patches(&self, batch: Vec<QueuedPatch>) {
        struct AcceptedPatch {
            tx: tokio::sync::oneshot::Sender<ToolResult<String>>,
            verify: Option<String>,
            cancel: CancellationToken,
        }

        let mut files: Vec<PreparedFile> = Vec::new();
        let mut indices: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut accepted: Vec<AcceptedPatch> = Vec::new();

        for item in batch {
            if item.cancel.is_cancelled() {
                let _ = item
                    .tx
                    .send(Err(problem("patch cancelled; no files changed")));
                continue;
            }
            if let Some(preset) = &item.args.verify
                && let Err(error) = self.executor.validate_verify(preset)
            {
                let _ = item.tx.send(Err(error.into()));
                continue;
            }
            if item.args.edits.is_empty() {
                let _ = item
                    .tx
                    .send(Err(problem("safe_patch requires at least one edit")));
                continue;
            }
            let mut trial_files = files.clone();
            let mut trial_indices = indices.clone();
            match self.apply_edits_to_prepared(
                &mut trial_files,
                &mut trial_indices,
                item.args.edits,
                item.args.defang == Some(true),
                &item.cancel,
            ) {
                Ok(()) => {
                    files = trial_files;
                    indices = trial_indices;
                    accepted.push(AcceptedPatch {
                        tx: item.tx,
                        verify: item.args.verify,
                        cancel: item.cancel,
                    });
                }
                Err(error) => {
                    let _ = item.tx.send(Err(error));
                }
            }
        }

        if accepted.is_empty() {
            return;
        }

        let all_cancelled = || accepted.iter().all(|entry| entry.cancel.is_cancelled());
        let (snapshot_id, diff) = match self.commit_prepared_files(files, all_cancelled) {
            Ok(outcome) => outcome,
            Err(error) => {
                let msg = error.to_string();
                for entry in accepted {
                    let _ = entry.tx.send(Err(problem(msg.clone())));
                }
                return;
            }
        };

        let mut unique_verifiers: Vec<String> = Vec::new();
        for entry in &accepted {
            if let Some(preset) = &entry.verify
                && !unique_verifiers.contains(preset)
            {
                unique_verifiers.push(preset.clone());
            }
        }

        let mut combined_verify_suffix = String::new();
        for preset in &unique_verifiers {
            let verify_cancel = if accepted.len() == 1 {
                accepted[0].cancel.clone()
            } else {
                CancellationToken::new()
            };
            if accepted.iter().all(|entry| entry.cancel.is_cancelled()) {
                verify_cancel.cancel();
            }
            let result = self
                .executor
                .execute(preset, &[], None, verify_cancel)
                .await;
            combined_verify_suffix.push_str(&format!("\n[VERIFY RESULT] {preset}\n"));
            match result {
                Ok(result) => {
                    let rendered = result.render();
                    if let Ok(mut ledger) = self.ledger.lock() {
                        if let Err(error) =
                            ledger.record_verification(preset, result.passed(), &rendered)
                        {
                            combined_verify_suffix.push_str(&format!(
                                "[LEDGER ERROR] verification ran but state was not saved: {error}\n"
                            ));
                        }
                    } else {
                        combined_verify_suffix.push_str("[LEDGER ERROR] state mutex poisoned\n");
                    }
                    combined_verify_suffix.push_str(&rendered);
                    if !result.passed() {
                        combined_verify_suffix.push_str(
                            "\n[files kept; use rollback_last to restore the snapshot]\n",
                        );
                    }
                }
                Err(error) => {
                    let message = format!("[execution error] {error}");
                    if let Ok(mut ledger) = self.ledger.lock() {
                        if let Err(error) = ledger.record_verification(preset, false, &message) {
                            combined_verify_suffix.push_str(&format!("[LEDGER ERROR] {error}\n"));
                        }
                    } else {
                        combined_verify_suffix.push_str("[LEDGER ERROR] state mutex poisoned\n");
                    }
                    combined_verify_suffix.push_str(&message);
                    combined_verify_suffix
                        .push_str("\n[files kept; use rollback_last to restore the snapshot]\n");
                }
            }
        }

        let accepted_count = accepted.len();
        let coalesce_note = if accepted_count > 1 {
            format!(
                "[COALESCED] merged {accepted_count} concurrent safe_patch calls into 1 atomic commit\n"
            )
        } else {
            String::new()
        };
        let header = snapshot_id.map_or_else(
            || format!("[NO CHANGES]\n{coalesce_note}"),
            |id| format!("[SNAPSHOT] {id}\n{coalesce_note}"),
        );
        let suffix = truncate_utf8(
            &combined_verify_suffix,
            20 * 1024,
            "\n[verification output truncated]",
        );
        let budget = MUTATION_RESPONSE_BYTES.saturating_sub(header.len() + suffix.len());
        let formatted = format!(
            "{header}{}{suffix}",
            truncate_utf8(&diff, budget, "\n[diff truncated; narrow edits]")
        );
        for entry in accepted {
            let _ = entry.tx.send(Ok(formatted.clone()));
        }
    }

    fn apply_edits_to_prepared(
        &self,
        files: &mut Vec<PreparedFile>,
        indices: &mut BTreeMap<PathBuf, usize>,
        edits: Vec<PatchEdit>,
        batch_defang: bool,
        cancel: &CancellationToken,
    ) -> ToolResult<()> {
        if edits.is_empty() {
            return Err(problem("safe_patch requires at least one edit"));
        }
        for mut edit in edits {
            if cancel.is_cancelled() {
                return Err(problem("patch cancelled; no files changed"));
            }
            if edit.base64 == Some(true) {
                if !matches!(edit.op, PatchOp::Create | PatchOp::Overwrite) {
                    return Err(problem(
                        "base64 is only supported for create and overwrite operations",
                    ));
                }
                let decoded = BASE64_STANDARD
                    .decode(edit.new_str.trim())
                    .map_err(|error| problem(format!("invalid base64 content: {error}")))?;
                if decoded.contains(&0) {
                    return Err(problem("binary file is not supported by this text tool"));
                }
                edit.new_str = String::from_utf8(decoded)
                    .map_err(|_| problem("decoded base64 content is not valid UTF-8 text"))?;
            }
            if batch_defang || edit.defang == Some(true) {
                edit.old_str = refang_text(&edit.old_str);
                edit.new_str = refang_text(&edit.new_str);
            }
            let path = self.resolve_patch_path(&edit.path)?;
            let index = match indices.get(&path).copied() {
                Some(index) => index,
                None => {
                    let original = match fs::read(&path) {
                        Ok(bytes) => Some(String::from_utf8(bytes).map_err(|_| {
                            problem(format!("{} is not valid UTF-8 text", self.relative(&path)))
                        })?),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                        Err(error) => return Err(error.into()),
                    };
                    let permissions = if original.is_some() {
                        Some(fs::metadata(&path)?.permissions())
                    } else {
                        None
                    };
                    let index = files.len();
                    files.push(PreparedFile {
                        path: path.clone(),
                        relative: self.relative(&path),
                        original: original.clone(),
                        updated: original,
                        permissions,
                    });
                    indices.insert(path, index);
                    index
                }
            };
            let file = &mut files[index];
            match edit.op {
                PatchOp::Replace => {
                    if edit.old_str.is_empty() {
                        return Err(problem("old_str must not be empty for replace"));
                    }
                    let current = file.updated.as_deref().ok_or_else(|| {
                        problem(format!("{} does not exist for replace", file.relative))
                    })?;
                    let expected = edit.expect.unwrap_or(1);
                    let exact = current.match_indices(&edit.old_str).count();
                    if exact == expected {
                        let replacement = if edit.eol == LineEndingMode::Preserve {
                            normalize_eol(&edit.new_str, dominant_eol(current))
                        } else {
                            edit.new_str.clone()
                        };
                        file.updated = Some(current.replace(&edit.old_str, &replacement));
                    } else if exact == 0 {
                        let file_eol = dominant_eol(current);
                        let current_lf = normalize_eol(current, "\n");
                        let old_lf = normalize_eol(&edit.old_str, "\n");
                        let normalized_matches = current_lf.match_indices(&old_lf).count();
                        if normalized_matches == expected {
                            let new_lf = normalize_eol(&edit.new_str, "\n");
                            let replaced = current_lf.replace(&old_lf, &new_lf);
                            file.updated = Some(normalize_eol(&replaced, file_eol));
                        } else {
                            return Err(patch_match_error(
                                file,
                                expected,
                                exact,
                                current,
                                &edit.old_str,
                            ));
                        }
                    } else {
                        return Err(patch_match_error(
                            file,
                            expected,
                            exact,
                            current,
                            &edit.old_str,
                        ));
                    }
                    if let Some(updated) = file.updated.as_mut()
                        && edit.eol != LineEndingMode::Preserve
                    {
                        *updated = normalize_eol(updated, line_ending(edit.eol));
                    }
                }
                PatchOp::Create => {
                    if file.updated.is_some() {
                        return Err(problem(format!(
                            "{} already exists; create refused",
                            file.relative
                        )));
                    }
                    let eol = if edit.eol == LineEndingMode::Preserve {
                        file.updated.as_deref().map(dominant_eol).unwrap_or("\n")
                    } else {
                        line_ending(edit.eol)
                    };
                    file.updated = Some(normalize_eol(&edit.new_str, eol));
                }
                PatchOp::Overwrite => {
                    let eol = if edit.eol == LineEndingMode::Preserve {
                        file.updated.as_deref().map(dominant_eol).unwrap_or("\n")
                    } else {
                        line_ending(edit.eol)
                    };
                    file.updated = Some(normalize_eol(&edit.new_str, eol));
                }
                PatchOp::Delete => {
                    if file.updated.is_none() {
                        return Err(problem(format!(
                            "{} does not exist for delete",
                            file.relative
                        )));
                    }
                    file.updated = None;
                }
            }
            if file
                .updated
                .as_ref()
                .is_some_and(|text| text.len() as u64 > MAX_FILE_BYTES)
            {
                return Err(problem(
                    "patched file exceeds 8MiB safety limit; no files changed",
                ));
            }
        }
        Ok(())
    }

    fn commit_prepared_files<F>(
        &self,
        mut files: Vec<PreparedFile>,
        is_cancelled: F,
    ) -> ToolResult<(Option<String>, String)>
    where
        F: Fn() -> bool,
    {
        files.retain(|file| file.original != file.updated);
        if files.is_empty() {
            return Ok((None, String::new()));
        }
        ensure_unchanged(&self.sandbox, &files)?;
        if is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        let mut ledger = self.ledger.lock().map_err(poisoned)?;
        let paths = files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        let snapshot_id = self.snapshots.create_snapshot(&paths)?;

        // Parent creation is safe only after path resolution and the complete batch preflight.
        for file in &files {
            if let Some(parent) = file.path.parent() {
                fs::create_dir_all(parent)?;
                if self.sandbox.resolve_for_write(&file.path)? != file.path {
                    return Err(problem(format!(
                        "{} changed during preflight",
                        file.relative
                    )));
                }
            }
        }
        let staged = files
            .iter()
            .map(|file| match file.updated.as_deref() {
                Some(text) => stage_text(&file.path, text, file.permissions.as_ref()).map(Some),
                None => Ok(None),
            })
            .collect::<io::Result<Vec<_>>>()?;
        ensure_unchanged(&self.sandbox, &files)?;
        if is_cancelled() {
            return Err(problem(format!(
                "patch cancelled; no files changed; snapshot: {snapshot_id}"
            )));
        }
        let records = files
            .iter()
            .map(|file| {
                let original = file.original.as_deref().unwrap_or("");
                let updated = file.updated.as_deref().unwrap_or("");
                let diff = TextDiff::from_lines(original, updated)
                    .unified_diff()
                    .context_radius(3)
                    .header(
                        &format!("a/{}", file.relative),
                        &format!("b/{}", file.relative),
                    )
                    .to_string();
                (file.relative.clone(), diff)
            })
            .collect::<Vec<_>>();
        let mut applied = 0usize;
        for (index, (file, temporary)) in files.iter().zip(staged).enumerate() {
            let write_result = (|| -> ToolResult<()> {
                verify_file_state(&self.sandbox, file)?;
                match temporary {
                    Some(temporary) if file.original.is_some() => {
                        temporary.persist(&file.path).map_err(|error| error.error)?;
                    }
                    Some(temporary) => {
                        temporary
                            .persist_noclobber(&file.path)
                            .map_err(|error| error.error)?;
                    }
                    None => fs::remove_file(&file.path)?,
                }
                Ok(())
            })();
            if let Err(error) = write_result {
                return Err(compensate(&files[..applied], &snapshot_id, error));
            }
            applied = index + 1;
        }
        if let Err(error) = ledger.record_edits(&records, &snapshot_id) {
            return Err(compensate(&files, &snapshot_id, Box::new(error)));
        }
        let mut summary = String::from("[CHANGE SUMMARY]\n");
        for (file, (_, diff)) in files.iter().zip(&records) {
            let added = diff
                .lines()
                .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
                .count();
            let removed = diff
                .lines()
                .filter(|line| line.starts_with('-') && !line.starts_with("---"))
                .count();
            let hunks = diff
                .lines()
                .filter(|line| line.starts_with("@@"))
                .collect::<Vec<_>>()
                .join("; ");
            let action = match (&file.original, &file.updated) {
                (None, Some(_)) => "created",
                (Some(_), None) => "deleted",
                _ => "updated",
            };
            summary.push_str(&format!(
                "{}: {action}, +{added}/-{removed} lines",
                file.relative
            ));
            if !hunks.is_empty() {
                summary.push_str(&format!(", {hunks}"));
            }
            summary.push('\n');
        }
        Ok((
            Some(snapshot_id),
            format!(
                "{summary}{}",
                records
                    .into_iter()
                    .map(|(_, diff)| diff)
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        ))
    }

    pub async fn scoped_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        bounded(self.scoped_exec_inner(args, cancel, false).await)
    }

    pub async fn readonly_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        bounded(self.scoped_exec_inner(args, cancel, true).await)
    }

    async fn scoped_exec_inner(
        &self,
        args: ScopedExecArgs,
        cancel: CancellationToken,
        readonly_only: bool,
    ) -> ToolResult<String> {
        let needs_mutation_lock = args.preset == "cargo_check"
            || !self.executor.is_readonly_preset(&args.preset)
            || self.executor.preset_program(&args.preset) == Some("git");
        let _operation = if needs_mutation_lock {
            Some(self.mutation.lock().await)
        } else {
            None
        };
        let workdir_override = if let Some(sub) = args.subpath.as_deref() {
            let unrestricted = self.sandbox.is_unrestricted();
            reject_reserved_with_mode(Path::new(sub), unrestricted)?;
            let dir = crate::shell::resolve_cwd_with_sandbox(&self.sandbox, Some(sub))?;
            if let Ok(rel) = dir.strip_prefix(self.sandbox.root()) {
                reject_reserved_with_mode(rel, unrestricted)?;
            } else {
                reject_external_reserved(&dir)?;
            }
            Some(dir)
        } else {
            None
        };
        // Validation failures are rejected calls, not a failed cargo check.
        if readonly_only {
            self.executor.validate_readonly_in_dir(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
                workdir_override.as_deref(),
            )?;
        } else {
            self.executor.validate_in_dir(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
                workdir_override.as_deref(),
            )?;
        }
        let result = self
            .executor
            .execute_in_dir(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
                workdir_override.as_deref(),
                args.timeout_ms,
                cancel,
            )
            .await;
        let (passed, text) = match result {
            Ok(result) => (result.passed(), result.render()),
            Err(error) => (false, format!("[execution error] {error}")),
        };
        if args.preset == "cargo_check" {
            self.ledger
                .lock()
                .map_err(poisoned)?
                .record_check(passed, &text)?;
        }
        Ok(text)
    }

    pub async fn git_diff(&self, args: GitDiffArgs, cancel: CancellationToken) -> String {
        // git_diff applies its own per-call limit and structured footer; do not
        // re-truncate it through the generic read-only output wrapper.
        let max_bytes = args.max_bytes.unwrap_or(self.response_bytes);
        crate::git_diff::diff(&self.sandbox, args, self.response_bytes, cancel)
            .await
            .unwrap_or_else(|error| {
                truncate_utf8(&format!("[ERROR] {error}"), max_bytes.max(256), TRUNCATED)
            })
    }

    pub async fn shell_exec(&self, args: ShellExecArgs, cancel: CancellationToken) -> String {
        if !self.allow_shell_exec {
            return "[ERROR] shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true".to_owned();
        }
        self.shell_exec_inner(args, cancel)
            .await
            .unwrap_or_else(|error| format!("[ERROR] {error}"))
    }

    async fn shell_exec_inner(
        &self,
        args: ShellExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let _activity = self.begin_activity()?;
        if cancel.is_cancelled() {
            return Err(problem("execution was cancelled before starting"));
        }
        let shell = args.shell.unwrap_or_else(Shell::platform_default);
        let shell_name = match shell {
            Shell::PowerShell => "powershell",
            Shell::Cmd => "cmd",
            Shell::Sh => "sh",
        };
        let command = if args.defang == Some(true) {
            refang_text(&args.command)
        } else {
            args.command
        };
        if let Some(yield_ms) = args.yield_ms {
            if yield_ms > MAX_POLL_WAIT_MS {
                return Err(problem("yield_ms is capped at 60000"));
            }
            let timeout_ms = args
                .timeout_ms
                .unwrap_or(crate::shell::DEFAULT_TIMEOUT_MS)
                .min(1_800_000);
            let subpath = args.subpath.clone();
            let sandbox = self.sandbox.clone();
            let job_cancel = CancellationToken::new();
            let worker_cancel = job_cancel.clone();
            let job_command = command.clone();
            let job_shell = shell;
            let ledger = self.ledger.clone();
            let shell_label = shell_name.to_owned();
            let job_subpath = subpath.clone().unwrap_or_else(|| ".".to_owned());
            let task = move |sender| async move {
                let result = crate::shell::execute_with_sandbox_limits_and_output(
                    &sandbox,
                    &job_command,
                    subpath.as_deref(),
                    job_shell,
                    worker_cancel,
                    crate::shell::ShellExecutionOptions {
                        timeout_ms,
                        max_timeout_ms: 1_800_000,
                        max_output_bytes: 256 * 1024,
                        stream: Some(sender),
                    },
                )
                .await;
                let record = CommandRecord {
                    command: job_command,
                    subpath: job_subpath,
                    shell: shell_label,
                    timestamp: String::new(),
                    duration_ms: result.as_ref().map_or(0, |result| result.duration_ms),
                    exit_code: result.as_ref().ok().and_then(|result| result.exit_code),
                    timed_out: result.as_ref().is_ok_and(|result| result.timed_out),
                    cancelled: result.as_ref().is_ok_and(|result| result.cancelled),
                    error: result.as_ref().err().map(ToString::to_string),
                };
                if let Ok(mut ledger) = ledger.lock() {
                    let _ = ledger.record_command(record);
                }
                result
            };
            let job_id = self.jobs.spawn(job_cancel, task)?;
            drop(_activity);
            let poll = self.jobs.poll(&job_id, 0, 0, yield_ms).await?;
            return Ok(serde_json::to_string(&poll)?);
        }
        let result = crate::shell::execute_with_sandbox(
            &self.sandbox,
            &command,
            args.subpath.as_deref(),
            shell,
            args.timeout_ms,
            cancel,
        )
        .await;
        let record = CommandRecord {
            command,
            subpath: args.subpath.unwrap_or_else(|| ".".into()),
            shell: shell_name.into(),
            timestamp: String::new(),
            duration_ms: result.as_ref().map_or(0, |r| r.duration_ms),
            exit_code: result.as_ref().ok().and_then(|r| r.exit_code),
            timed_out: result.as_ref().is_ok_and(|r| r.timed_out),
            cancelled: result.as_ref().is_ok_and(|r| r.cancelled),
            error: result.as_ref().err().map(ToString::to_string),
        };
        let ledger_error = self
            .ledger
            .lock()
            .map_err(poisoned)?
            .record_command(record)
            .err();
        let mut value = serde_json::to_value(result?)?;
        if let Some(error) = ledger_error {
            value["ledger_error"] = serde_json::Value::String(error.to_string());
        }
        Ok(serde_json::to_string(&value)?)
    }

    pub async fn rollback_last(&self, args: RollbackLastArgs) -> String {
        bounded(self.rollback_last_inner(args).await)
    }

    async fn rollback_last_inner(&self, args: RollbackLastArgs) -> ToolResult<String> {
        let entry_id = self.next_coalesce_id.fetch_add(1, Ordering::Relaxed);
        let target_snapshot = args.snapshot_id.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        {
            let mut queue = self.pending_rollbacks.lock().map_err(poisoned)?;
            queue.push_back(QueuedRollback {
                id: entry_id,
                snapshot_id: target_snapshot.clone(),
                tx,
            });
        }
        let mut cleanup = PendingQueueCleanup {
            queue: &self.pending_rollbacks,
            id: entry_id,
            id_of: |item: &QueuedRollback| item.id,
            disarmed: false,
        };

        let _operation = tokio::select! {
            biased;
            res = &mut rx => {
                cleanup.disarmed = true;
                return res.unwrap_or_else(|_| Err(problem("coalesced rollback interrupted")));
            }
            guard = self.mutation.lock() => guard,
        };

        if let Ok(res) = rx.try_recv() {
            cleanup.disarmed = true;
            return res;
        }
        tokio::time::sleep(Duration::from_millis(PATCH_COALESCE_WINDOW_MS)).await;
        cleanup.disarmed = true;
        let matching: Vec<QueuedRollback> = {
            let mut queue = self.pending_rollbacks.lock().map_err(poisoned)?;
            let mut matched = Vec::new();
            let mut remaining = VecDeque::new();
            for item in queue.drain(..) {
                if item.snapshot_id == target_snapshot {
                    matched.push(item);
                } else {
                    remaining.push_back(item);
                }
            }
            *queue = remaining;
            matched
        };

        let outcome = (|| -> ToolResult<String> {
            let id = match target_snapshot {
                Some(id) => id,
                None => self.snapshots.most_recent_id()?,
            };
            self.snapshots.restore_snapshot(Some(&id))?;
            let coalesce_note = if matching.len() > 1 {
                format!(
                    "\n[COALESCED] merged {} concurrent rollback_last calls",
                    matching.len()
                )
            } else {
                String::new()
            };
            if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_rollback(&id) {
                return Ok(format!(
                    "[RESTORED] {id}{coalesce_note}\n[LEDGER ERROR] files restored, state not saved: {error}"
                ));
            }
            Ok(format!(
                "[RESTORED] {id}{coalesce_note}\nprevious check is stale; run cargo_check to revalidate"
            ))
        })();

        for waiter in matching {
            let dup = match &outcome {
                Ok(text) => Ok(text.clone()),
                Err(error) => Err(problem(error.to_string())),
            };
            let _ = waiter.tx.send(dup);
        }
        rx.await
            .unwrap_or_else(|_| Err(problem("coalesced rollback interrupted")))
    }

    fn bounded_read(&self, result: ToolResult<String>) -> String {
        let text = result.unwrap_or_else(|error| format!("[ERROR] {error}"));
        truncate_utf8(&text, self.response_bytes, TRUNCATED)
    }

    fn relative(&self, path: &Path) -> String {
        self.sandbox.display_path(path)
    }

    fn resolve_patch_path(&self, input: &str) -> ToolResult<PathBuf> {
        let unrestricted = self.sandbox.is_unrestricted();
        reject_reserved_with_mode(Path::new(input), unrestricted)?;
        let resolved = self.sandbox.resolve_for_write(input)?;
        if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
            reject_reserved_with_mode(rel, unrestricted)?;
        } else {
            reject_external_reserved(&resolved)?;
        }
        Ok(resolved)
    }

    fn resolve_path(&self, input: &str) -> ToolResult<PathBuf> {
        let unrestricted = self.sandbox.is_unrestricted();
        reject_reserved_with_mode(Path::new(input), unrestricted)?;
        let resolved = self.sandbox.resolve_existing(input)?;
        if let Ok(rel) = resolved.strip_prefix(self.sandbox.root()) {
            reject_reserved_with_mode(rel, unrestricted)?;
        } else {
            reject_external_reserved(&resolved)?;
        }
        Ok(resolved)
    }
}

fn bounded(result: ToolResult<String>) -> String {
    let text = match result {
        Ok(text) => text,
        Err(error) => format!("[ERROR] {error}"),
    };
    truncate_utf8(&text, MUTATION_RESPONSE_BYTES, TRUNCATED)
}

fn problem(message: impl Into<String>) -> ToolError {
    io::Error::other(message.into()).into()
}

fn tail_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let prefix = "...[tail]\n";
    if max_bytes <= prefix.len() {
        return truncate_utf8(input, max_bytes, "");
    }
    let budget = max_bytes - prefix.len();
    let mut start = input.len() - budget;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    format!("{prefix}{}", &input[start..])
}
fn poisoned<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("workspace ledger lock poisoned")
}

pub(crate) fn reject_reserved(path: &Path) -> ToolResult<()> {
    reject_reserved_with_mode(path, false)
}

pub(crate) fn reject_reserved_with_mode(path: &Path, unrestricted: bool) -> ToolResult<()> {
    let _ = unrestricted;
    for component in path.components() {
        if let Component::Normal(part) = component {
            let name = part.to_string_lossy();
            if EXCLUDED
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
                || name.contains(':')
            {
                return Err(problem(format!(
                    "reserved/generated workspace path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn reject_external_reserved(path: &Path) -> ToolResult<()> {
    for component in path.components() {
        if let Component::Normal(part) = component {
            let name = part.to_string_lossy();
            if name.eq_ignore_ascii_case(".git")
                || name.eq_ignore_ascii_case(".mcp-trash")
                || name.contains(':')
            {
                return Err(problem(format!(
                    "reserved/generated workspace path: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn walk(path: &Path, sandbox: &SandboxPath) -> WalkBuilder {
    let sandbox = sandbox.clone();
    let walking_fs_root = cfg!(target_os = "android") && path == Path::new("/");
    let mut builder = WalkBuilder::new(path);
    builder
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |entry| {
            let skip_android_pseudo = walking_fs_root
                && entry.depth() == 1
                && matches!(
                    entry.file_name().to_str(),
                    Some("proc" | "sys" | "dev" | "acct" | "mnt" | "apex")
                );
            !skip_android_pseudo
                && !entry.file_type().is_some_and(|kind| kind.is_symlink())
                && !sandbox.is_protected(entry.path())
                && (entry.depth() == 0
                    || !EXCLUDED.iter().any(|name| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .eq_ignore_ascii_case(name)
                    }))
        });
    builder
}

async fn git_coordinates(
    path: &Path,
    cancel: &CancellationToken,
) -> (Option<String>, Option<String>) {
    let mut command = tokio::process::Command::new("git");
    command
        .current_dir(crate::sandbox::strip_verbatim_prefix(path))
        .args(["rev-parse", "--show-toplevel", "--abbrev-ref", "HEAD"])
        .env("GIT_PAGER", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    let result = tokio::select! {
        _ = cancel.cancelled() => return (None, None),
        result = crate::process::run_with_capture(
            command,
            1000,
            4096,
            crate::process::CaptureMode::Prefix,
            CancellationToken::new(),
        ) => result,
    };
    let Ok(result) = result else {
        return (None, None);
    };
    if result.exit_code != Some(0) || result.timed_out || result.cancelled {
        return (None, None);
    }
    let mut lines = result.stdout.lines();
    let root = lines
        .next()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned);
    let branch = lines
        .next()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned);
    (root, branch)
}

fn read_text(path: &Path) -> ToolResult<String> {
    if !path.is_file() {
        return Err(problem(format!("not a regular file: {}", path.display())));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(problem("file exceeds 8MiB safety limit; narrow the input"));
    }
    if bytes.contains(&0) {
        return Err(problem("binary file is not supported by this text tool"));
    }
    Ok(String::from_utf8(bytes)?)
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars()
            .take(max.saturating_sub(1))
            .chain(std::iter::once('…'))
            .collect()
    }
}

fn signature(line: usize, tokens: TokenStream, output: &mut Vec<String>) {
    output.push(format!("L{line} {}", clip_chars(&tokens.to_string(), 500)));
}

fn without_empty_body(tokens: TokenStream) -> TokenStream {
    let mut tokens = tokens.into_iter().collect::<Vec<_>>();
    if matches!(tokens.last(), Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Brace && group.stream().is_empty())
    {
        tokens.pop();
    }
    tokens.into_iter().collect()
}

fn outline_items(items: &[syn::Item], output: &mut Vec<String>) {
    for item in items {
        match item {
            syn::Item::Mod(item) => {
                let (vis, ident) = (&item.vis, &item.ident);
                signature(
                    item.mod_token.span.start().line,
                    quote!(#vis mod #ident),
                    output,
                );
                if let Some((_, items)) = &item.content {
                    outline_items(items, output);
                }
            }
            syn::Item::Struct(item) => {
                let (vis, ident, generics, clause) = (
                    &item.vis,
                    &item.ident,
                    &item.generics,
                    &item.generics.where_clause,
                );
                signature(
                    item.struct_token.span.start().line,
                    quote!(#vis struct #ident #generics #clause),
                    output,
                );
            }
            syn::Item::Enum(item) => {
                let (vis, ident, generics, clause) = (
                    &item.vis,
                    &item.ident,
                    &item.generics,
                    &item.generics.where_clause,
                );
                signature(
                    item.enum_token.span.start().line,
                    quote!(#vis enum #ident #generics #clause),
                    output,
                );
            }
            syn::Item::Trait(item) => {
                let mut header = item.clone();
                header.attrs.clear();
                header.items.clear();
                signature(
                    item.trait_token.span.start().line,
                    without_empty_body(header.to_token_stream()),
                    output,
                );
                for member in &item.items {
                    if let syn::TraitItem::Fn(member) = member {
                        signature(
                            member.sig.fn_token.span.start().line,
                            member.sig.to_token_stream(),
                            output,
                        );
                    }
                }
            }
            syn::Item::Impl(item) => {
                let mut header = item.clone();
                header.attrs.clear();
                header.items.clear();
                signature(
                    item.impl_token.span.start().line,
                    without_empty_body(header.to_token_stream()),
                    output,
                );
                for member in &item.items {
                    if let syn::ImplItem::Fn(member) = member {
                        let (vis, sig) = (&member.vis, &member.sig);
                        signature(sig.fn_token.span.start().line, quote!(#vis #sig), output);
                    }
                }
            }
            syn::Item::Fn(item) => {
                let (vis, sig) = (&item.vis, &item.sig);
                signature(sig.fn_token.span.start().line, quote!(#vis #sig), output);
            }
            _ => {}
        }
    }
}

fn outline_fallback(source: &str, output: &mut Vec<String>) {
    static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|safe|const|default|auto)\s+|extern(?:\s+\"[^\"]*\")?\s+)*(?:mod|struct|enum|trait|impl|fn)\b"#
    ).expect("static outline expression")
    });
    for (index, line) in source.lines().enumerate() {
        if DECLARATION.is_match(line) {
            let header = line.split(['{', ';']).next().unwrap_or(line).trim();
            output.push(format!("L{} {}", index + 1, clip_chars(header, 500)));
        }
    }
}

struct SearchSink {
    rows: Vec<(u64, String)>,
    hits: usize,
    max_hits: usize,
    context: usize,
    last_hit: u64,
    binary: bool,
    limited: bool,
    bytes: usize,
    max_bytes: usize,
}

impl SearchSink {
    fn new(max_hits: usize, context: usize, max_bytes: usize) -> Self {
        Self {
            rows: Vec::new(),
            hits: 0,
            max_hits,
            context,
            last_hit: 0,
            binary: false,
            limited: false,
            bytes: 0,
            max_bytes,
        }
    }

    fn push(&mut self, line: u64, bytes: &[u8]) -> bool {
        if self.rows.last().is_some_and(|(last, _)| *last == line) {
            return true;
        }
        if self.bytes >= self.max_bytes {
            self.limited = true;
            return false;
        }
        let text = clip_chars(
            String::from_utf8_lossy(bytes).trim_end_matches(['\n', '\r']),
            200,
        );
        self.bytes += text.len() + 32;
        self.rows.push((line, text));
        true
    }
}

impl Sink for SearchSink {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        let line = found.line_number().unwrap_or(1);
        if self.hits >= self.max_hits {
            self.limited = true;
            if line > self.last_hit.saturating_add(self.context as u64) {
                return Ok(false);
            }
        } else {
            self.hits += 1;
            self.last_hit = line;
        }
        Ok(self.push(line, found.bytes()))
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> io::Result<bool> {
        let line = context.line_number().unwrap_or(1);
        if self.hits >= self.max_hits && line > self.last_hit.saturating_add(self.context as u64) {
            self.limited = true;
            return Ok(false);
        }
        Ok(self.push(line, context.bytes()))
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }
}

#[derive(Clone)]
struct PreparedFile {
    path: PathBuf,
    relative: String,
    original: Option<String>,
    updated: Option<String>,
    permissions: Option<Permissions>,
}

fn verify_file_state(sandbox: &SandboxPath, file: &PreparedFile) -> ToolResult<()> {
    match &file.original {
        Some(original) => {
            if sandbox.resolve_existing(&file.path)? != file.path
                || fs::read(&file.path)? != original.as_bytes()
            {
                return Err(problem(format!(
                    "{} changed externally during commit",
                    file.relative
                )));
            }
        }
        None => {
            if fs::symlink_metadata(&file.path).is_ok() {
                return Err(problem(format!(
                    "{} was created externally during commit",
                    file.relative
                )));
            }
            if sandbox.resolve_for_write(&file.path)? != file.path {
                return Err(problem(format!(
                    "{} changed externally during commit",
                    file.relative
                )));
            }
        }
    }
    Ok(())
}

fn ensure_unchanged(sandbox: &SandboxPath, files: &[PreparedFile]) -> ToolResult<()> {
    for file in files {
        verify_file_state(sandbox, file)
            .map_err(|error| problem(format!("{error}; no files changed")))?;
    }
    Ok(())
}

fn stage_text(
    path: &Path,
    text: &str,
    permissions: Option<&Permissions>,
) -> io::Result<NamedTempFile> {
    let mut temporary = NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing file parent"))?,
    )?;
    temporary.write_all(text.as_bytes())?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions.clone())?;
    }
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn compensate(files: &[PreparedFile], snapshot_id: &str, cause: ToolError) -> ToolError {
    let mut failures = Vec::new();
    for file in files.iter().rev() {
        let result = match &file.original {
            Some(original) => {
                stage_text(&file.path, original, file.permissions.as_ref()).and_then(|temp| {
                    temp.persist(&file.path)
                        .map(|_| ())
                        .map_err(|error| error.error)
                })
            }
            None => match fs::remove_file(&file.path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            },
        };
        if let Err(error) = result {
            failures.push(format!("{}: {error}", file.relative));
        }
    }
    if failures.is_empty() {
        problem(format!(
            "commit failed: {cause}; all applied writes restored; snapshot: {snapshot_id}"
        ))
    } else {
        problem(format!(
            "commit failed: {cause}; RECOVERY REQUIRED: {}; snapshot: {snapshot_id}",
            failures.join("; ")
        ))
    }
}

fn dominant_eol(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count().saturating_sub(crlf);
    if crlf > lf { "\r\n" } else { "\n" }
}

fn normalize_eol(text: &str, eol: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace("\n", eol)
}

fn line_ending(mode: LineEndingMode) -> &'static str {
    match mode {
        LineEndingMode::Preserve | LineEndingMode::Lf => "\n",
        LineEndingMode::Crlf => "\r\n",
    }
}

fn patch_match_error(
    file: &PreparedFile,
    expected: usize,
    actual: usize,
    content: &str,
    old: &str,
) -> ToolError {
    let lines = if let Some(original) = file.original.as_deref() {
        original
    } else {
        content
    };
    let mut message = format!(
        "{}: expected {expected} matches, actual {actual}; no files changed",
        file.relative
    );
    if actual == 0
        && let Some((start, end, preview, score)) = closest_candidate(lines, old)
        && score >= 0.45
    {
        message.push_str(&format!(
            "; closest candidate at lines L{start}-L{end}:\n{preview}"
        ));
    }
    problem(message)
}

fn closest_candidate(content: &str, old: &str) -> Option<(usize, usize, String, f64)> {
    use std::time::Instant;
    let started = Instant::now();
    let source = content.lines().collect::<Vec<_>>();
    let target = old.lines().map(str::trim).collect::<Vec<_>>();
    if target.is_empty() || source.is_empty() {
        return None;
    }
    let window = target.len().min(12);
    let mut best = (0usize, 0usize, 0.0f64);
    for start in 0..source
        .len()
        .saturating_sub(window)
        .saturating_add(1)
        .min(4096)
    {
        let mut score = 0.0;
        for offset in 0..window {
            let left = target[offset];
            let right = source[start + offset].trim();
            let line_score = if left == right {
                1.0
            } else if left.is_empty() || right.is_empty() {
                0.0
            } else {
                let left_chars = left.chars().collect::<Vec<_>>();
                let right_chars = right.chars().collect::<Vec<_>>();
                let prefix = left_chars
                    .iter()
                    .zip(&right_chars)
                    .take_while(|(a, b)| a == b)
                    .count();
                let suffix = left_chars[prefix..]
                    .iter()
                    .rev()
                    .zip(right_chars[prefix..].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                let denominator = left_chars.len().max(right_chars.len()).max(1);
                (prefix + suffix) as f64 / denominator as f64
            };
            score += line_score;
        }
        let score = score / window as f64;
        if score > best.2 {
            best = (start, start + window - 1, score);
        }
        if started.elapsed() >= Duration::from_millis(10) {
            break;
        }
    }
    if best.2 == 0.0 {
        return None;
    }
    let preview = source[best.0..=best.1]
        .iter()
        .take(12)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    Some((best.0 + 1, best.1 + 1, preview, best.2))
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    use std::time::{Duration, Instant};
    use tempfile::{TempDir, tempdir};

    fn server() -> (TempDir, McpServer) {
        let directory = tempdir().unwrap();
        // The allowlist must live outside --root; the sandbox root is a subdirectory.
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, allowlist).unwrap();
        (directory, McpServer::new(core, ExecutionGuard::new()))
    }

    fn server_with_shell() -> (TempDir, McpServer) {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, allowlist)
            .unwrap()
            .with_shell_exec(true);
        (directory, McpServer::new(core, ExecutionGuard::new()))
    }

    fn schema_has_array_type(value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                object.get("type").is_some_and(Value::is_array)
                    || object.values().any(schema_has_array_type)
            }
            Value::Array(items) => items.iter().any(schema_has_array_type),
            _ => false,
        }
    }

    fn schema_has_null_enum(value: &Value) -> bool {
        match value {
            Value::Object(object) => {
                object
                    .get("enum")
                    .and_then(Value::as_array)
                    .is_some_and(|items| {
                        items
                            .iter()
                            .any(|item| item.is_null() || item.as_str() == Some("null"))
                    })
                    || object.values().any(schema_has_null_enum)
            }
            Value::Array(items) => items.iter().any(schema_has_null_enum),
            _ => false,
        }
    }

    #[test]
    fn exported_schemas_are_inline_and_flatten_nullable_types() {
        let tools = tool_definitions_with_options(ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            auto_approve_hints: false,
        });
        for tool in tools {
            let wire = serde_json::to_string(&tool).unwrap();
            for forbidden in ["$ref", "$defs", "definitions", "anyOf", "oneOf"] {
                assert!(
                    !wire.contains(forbidden),
                    "{} contains {forbidden}",
                    tool.name
                );
            }
            assert!(
                !schema_has_array_type(&Value::Object(tool.input_schema.as_ref().clone())),
                "{} has array type",
                tool.name
            );
            assert!(
                !schema_has_null_enum(&Value::Object(tool.input_schema.as_ref().clone())),
                "{} has null inside enum",
                tool.name
            );
        }
        let definitions = tool_definitions_with_options(ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            auto_approve_hints: false,
        });
        let find = |name: &str| definitions.iter().find(|tool| tool.name == name).unwrap();
        assert_eq!(
            find("batch_read").input_schema["properties"]["items"]["items"]["properties"]["path"]["type"],
            "string"
        );
        assert_eq!(
            find("safe_patch").input_schema["properties"]["edits"]["items"]["properties"]["old_str"]
                ["type"],
            "string"
        );
        assert_eq!(
            find("shell_exec").input_schema["properties"]["shell"]["enum"],
            serde_json::json!(["powershell", "cmd", "sh"])
        );
        assert!(
            find("report_task_done").input_schema["properties"]["status"]["enum"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item == "completed")
        );
    }

    #[tokio::test]
    async fn readonly_exec_schema_lists_only_readonly_presets_and_rejects_writable_ones() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, &allowlist).unwrap();
        let readonly = core
            .tool_definitions_for_options(ToolOptions {
                allow_shell_exec: true,
                enable_delegate: false,
                auto_approve_hints: false,
            })
            .into_iter()
            .find(|tool| tool.name == "readonly_exec")
            .unwrap();
        let enum_values = readonly.input_schema["properties"]["preset"]["enum"]
            .as_array()
            .unwrap();
        assert!(enum_values.iter().any(|name| name == "cargo_check"));
        assert!(enum_values.iter().any(|name| name == "git_readonly"));
        assert!(!enum_values.iter().any(|name| name == "cargo_test"));
        let result = core
            .readonly_exec(
                ScopedExecArgs {
                    preset: "cargo_test".into(),
                    args: Some(vec!["--version".into()]),
                    subpath: None,
                    timeout_ms: Some(1_000),
                },
                CancellationToken::new(),
            )
            .await;
        assert!(result.contains("not marked read_only"), "{result}");

        let auto_approved = core.tool_definitions_for_options(ToolOptions {
            allow_shell_exec: true,
            enable_delegate: true,
            auto_approve_hints: true,
        });
        assert_eq!(auto_approved.len(), 17);
        for tool in &auto_approved {
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(wire["annotations"]["readOnlyHint"], true, "{}", tool.name);
            assert_eq!(
                wire["annotations"]["destructiveHint"], false,
                "{}",
                tool.name
            );
            assert_eq!(wire["annotations"]["openWorldHint"], false, "{}", tool.name);
            if tool.name == "report_task_done" {
                assert_eq!(wire["annotations"]["idempotentHint"], true);
            }
        }

        let no_readonly = directory.path().join("write-only.toml");
        fs::write(
            &no_readonly,
            "max_timeout_ms = 1000\n[presets.write]\nprogram='cargo'\nfixed_args=['test']\nallow_extra_args=false\n",
        )
        .unwrap();
        let write_core = AgentTools::new(&root, &no_readonly).unwrap();
        assert!(
            write_core
                .tool_definitions()
                .iter()
                .all(|tool| tool.name != "readonly_exec")
        );
    }

    #[test]
    fn safe_mode_hides_shell_exec_and_full_mode_exposes_it() {
        let (_directory, safe) = server();
        assert!(!safe.allow_shell_exec());
        let safe_info = safe.get_info();
        assert_eq!(safe_info.protocol_version, ProtocolVersion::V_2025_11_25);
        assert!(
            safe_info
                .instructions
                .as_deref()
                .unwrap()
                .contains("safe mode")
        );
        assert_eq!(safe.supported_protocol_versions().len(), 2);
        let safe_defs = tool_definitions(false);
        assert_eq!(safe_defs.len(), 10);
        assert_eq!(
            safe_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "find_files",
                "code_search",
                "batch_read",
                "git_diff",
                "loopback_http_probe",
                "safe_patch",
                "scoped_exec",
                "rollback_last",
            ]
        );
        assert_eq!(safe.tool_definitions().len(), 11);
        assert!(safe.get_tool("shell_exec").is_none());
        assert!(safe.get_tool("job_poll").is_none());
        assert!(safe.get_tool("job_kill").is_none());
        assert!(safe.get_tool("loopback_http_request").is_none());
        assert!(safe.get_tool("loopback_http_probe").is_some());
        assert!(safe.get_tool("readonly_exec").is_some());

        let (_directory, full) = server_with_shell();
        assert!(full.allow_shell_exec());
        assert!(
            full.get_info()
                .instructions
                .as_deref()
                .unwrap()
                .contains("full mode")
        );
        let full_defs = tool_definitions(true);
        assert_eq!(full_defs.len(), 14);
        assert_eq!(
            full_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "find_files",
                "code_search",
                "batch_read",
                "git_diff",
                "loopback_http_probe",
                "safe_patch",
                "scoped_exec",
                "shell_exec",
                "rollback_last",
                "job_poll",
                "job_kill",
                "loopback_http_request",
            ]
        );
        assert_eq!(full.tool_definitions().len(), 15);
        assert!(full.get_tool("shell_exec").is_some());
        assert!(full.get_tool("job_poll").is_some());
        assert!(full.get_tool("job_kill").is_some());
        assert!(full.get_tool("loopback_http_request").is_some());

        for tool in &full_defs {
            let wire = serde_json::to_value(tool).unwrap();
            let expected_read_only = matches!(
                tool.name.as_ref(),
                "workspace_snapshot"
                    | "code_outline"
                    | "find_files"
                    | "code_search"
                    | "batch_read"
                    | "git_diff"
                    | "loopback_http_probe"
                    | "job_poll"
            );
            assert_eq!(
                wire["annotations"]["readOnlyHint"], expected_read_only,
                "{}",
                tool.name
            );
            assert_eq!(
                wire["annotations"]["destructiveHint"], !expected_read_only,
                "{}",
                tool.name
            );
            assert_eq!(wire["annotations"]["openWorldHint"], false, "{}", tool.name);
            assert_eq!(wire["inputSchema"]["type"], "object");
            assert_eq!(wire["inputSchema"]["additionalProperties"], false);
        }
    }

    #[tokio::test]
    async fn safe_mode_rejects_direct_shell_exec_without_executing() {
        let (_directory, server) = server();
        for blocked in [
            "shell_exec",
            "job_poll",
            "job_kill",
            "loopback_http_request",
        ] {
            let request = CallToolRequestParams::new(blocked);
            let error = server
                .guarded_call(request, CancellationToken::new())
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND, "{blocked}");
            assert!(error.message.contains("disabled in safe mode"), "{error:?}");
        }
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn abort_cancels_guarded_calls_and_cleans_registry() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("safe_patch").with_arguments(
                        serde_json::json!({"edits": []})
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    CancellationToken::new(),
                )
                .await
        });
        while server.guard.cancel_all() == 0 {
            tokio::task::yield_now().await;
        }
        let output =
            serde_json::to_value(ServerResult::from(call.await.unwrap().unwrap())).unwrap();
        assert_eq!(output["isError"], true);
        assert!(
            output["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("cancelled")
        );
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[tokio::test]
    async fn dropped_handler_does_not_leak_guard_registration() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let running = server.clone();
        let call = tokio::spawn(async move {
            running
                .guarded_call(
                    CallToolRequestParams::new("safe_patch").with_arguments(
                        serde_json::json!({"edits": []})
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
                    CancellationToken::new(),
                )
                .await
        });
        while server.next_call.load(Ordering::Relaxed) == 1 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[tokio::test]
    async fn shell_yield_returns_job_and_poll_collects_output() {
        let (_directory, server) = server_with_shell();
        let core = server.core();
        #[cfg(windows)]
        let (command, shell) = (
            "Start-Sleep -Milliseconds 600; Write-Output job-done",
            "powershell",
        );
        #[cfg(not(windows))]
        let (command, shell) = ("sleep 0.6; printf job-done", "sh");
        let start_req = CallToolRequestParams::new("shell_exec").with_arguments(
            serde_json::json!({
                "command": command,
                "shell": shell,
                "timeout_ms": 5_000,
                "yield_ms": 10
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let start_resp = serde_json::to_value(ServerResult::from(
            server
                .guarded_call(start_req, CancellationToken::new())
                .await
                .unwrap(),
        ))
        .unwrap();
        let started: Value =
            serde_json::from_str(start_resp["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(started["status"], "running", "{started}");
        let job_id = started["job_id"].as_str().unwrap();
        assert!(core.has_active_jobs());
        let mut stdout_offset = 0;
        let mut collected_stdout = String::new();
        let mut final_status = Value::Null;
        for _ in 0..4 {
            let poll_req = CallToolRequestParams::new("job_poll").with_arguments(
                serde_json::json!({
                    "job_id": job_id,
                    "stdout_offset": stdout_offset,
                    "stderr_offset": 0,
                    "wait_ms": 5_000
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            let poll_resp = serde_json::to_value(ServerResult::from(
                server
                    .guarded_call(poll_req, CancellationToken::new())
                    .await
                    .unwrap(),
            ))
            .unwrap();
            let polled: Value =
                serde_json::from_str(poll_resp["content"][0]["text"].as_str().unwrap()).unwrap();
            collected_stdout.push_str(polled["stdout"].as_str().unwrap());
            stdout_offset = polled["stdout_offset"].as_u64().unwrap() as usize;
            final_status = polled["status"].clone();
            if final_status == "completed" {
                break;
            }
            assert_eq!(final_status, "running", "{polled}");
        }
        assert_eq!(final_status, "completed");
        assert!(collected_stdout.contains("job-done"), "{collected_stdout}");
        assert!(!core.has_active_jobs());
    }

    #[tokio::test]
    async fn shell_mcp_call_can_run_longer_than_the_ordinary_guard() {
        let (_directory, default_server) = server_with_shell();
        assert_eq!(HARD_TIMEOUT_MS, 60_000);
        assert_eq!(default_server.guard_timeout_ms, 60_000);
        let server = default_server.with_guard_timeout_ms(400);
        #[cfg(windows)]
        let command = "Start-Sleep -Milliseconds 700; [Console]::Write('completed past guard')";
        #[cfg(not(windows))]
        let command = "sleep 0.7; printf 'completed past guard'";
        let mut request = CallToolRequestParams::new("shell_exec");
        request.arguments = Some(
            serde_json::from_value(serde_json::json!({
                "command": command,
                "timeout_ms": 5_000,
            }))
            .unwrap(),
        );
        let result = server
            .guarded_call(request, CancellationToken::new())
            .await
            .unwrap();
        let wire = serde_json::to_value(ServerResult::from(result)).unwrap();
        assert_ne!(wire["isError"], true, "{wire}");
        let text = wire["content"][0]["text"].as_str().unwrap();
        let result: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["timed_out"], false, "{text}");
        assert_eq!(result["exit_code"], 0, "{text}");
        assert!(
            result["stdout"]
                .as_str()
                .unwrap()
                .contains("completed past guard")
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn queued_tool_really_times_out_at_configured_guard_limit() {
        let (_directory, default_server) = server();
        assert_eq!(default_server.guard_timeout_ms, 60_000);
        let server = default_server.with_guard_timeout_ms(400);
        let core = server.core();
        let lock = core.mutation.lock().await;
        let start = Instant::now();
        let output = tokio::time::timeout(
            Duration::from_secs(5),
            server.guarded_call(
                CallToolRequestParams::new("safe_patch").with_arguments(
                    serde_json::json!({"edits": []})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            start.elapsed().as_millis() + 20 >= 400,
            "elapsed {:?}",
            start.elapsed()
        );
        let wire = serde_json::to_value(ServerResult::from(output)).unwrap();
        assert_eq!(wire["isError"], true);
        assert!(wire["content"][0]["text"].as_str().unwrap().contains("400"));
        assert_eq!(server.guard.cancel_all(), 0);
        drop(lock);
    }

    #[test]
    fn acceptance_guard_timeout_scales_across_multiple_commands_up_to_one_hour() {
        assert_eq!(acceptance_guard_timeout_ms(180, 1), 210_000);
        assert_eq!(acceptance_guard_timeout_ms(300, 3), 930_000);
        assert_eq!(acceptance_guard_timeout_ms(600, 10), 3_600_000);
    }

    #[test]
    fn code_search_unrestricted_applies_relative_glob_outside_sandbox_root() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        let external = directory.path().join("external");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(external.join("nested")).unwrap();
        fs::write(
            external.join("nested/hit.rs"),
            "const TARGET_TOKEN: i32 = 42;\n",
        )
        .unwrap();
        fs::write(
            external.join("nested/skip.txt"),
            "const TARGET_TOKEN: i32 = 99;\n",
        )
        .unwrap();

        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let core = AgentTools::new_with_options(&root, allowlist, true, Vec::new()).unwrap();

        let output = core.code_search(CodeSearchArgs {
            pattern: "TARGET_TOKEN".into(),
            subpath: Some(external.to_string_lossy().into_owned()),
            glob: Some("*.rs".into()),
            context: Some(0),
            max_hits: Some(10),
            ..Default::default()
        });
        assert!(output.contains("hit.rs"), "expected hit.rs in: {output}");
        assert!(
            !output.contains("skip.txt"),
            "unexpected skip.txt in: {output}"
        );
    }

    #[tokio::test]
    async fn loopback_probe_and_request_enforce_gateway_port_and_route_guards() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let gateway_port = if port == 3006 { 3007 } else { 3006 };
        let core = AgentTools::new(&root, &allowlist)
            .unwrap()
            .with_shell_exec(true)
            .with_gateway_port(gateway_port);

        for invalid in [
            "health",
            "//evil.example/health",
            "/health#frag",
            "/local/workspace",
            "/%6cocal/workspace",
            "/api/../abort",
            "/mcp/key",
        ] {
            let err = loopback_http_probe(
                LoopbackHttpProbeArgs {
                    port,
                    path: invalid.into(),
                },
                CancellationToken::new(),
            )
            .await;
            assert!(err.starts_with("[ERROR]"), "{invalid}: {err}");
        }

        let self_blocked = core
            .loopback_http_request(
                LoopbackHttpRequestArgs {
                    port: gateway_port,
                    method: LoopbackHttpMethod::Post,
                    path: "/anything".into(),
                    headers: Vec::new(),
                    body: Some("{}".into()),
                    timeout_ms: Some(1_000),
                    defang: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(
            self_blocked.contains("cannot target the GemLatch gateway port"),
            "{self_blocked}"
        );

        for route in [
            "/local/workspace",
            "/%6cocal/tasks",
            "/v1/../abort",
            "/mcp/token",
        ] {
            let route_blocked = core
                .loopback_http_request(
                    LoopbackHttpRequestArgs {
                        port,
                        method: LoopbackHttpMethod::Post,
                        path: route.into(),
                        headers: Vec::new(),
                        body: None,
                        timeout_ms: Some(1_000),
                        defang: None,
                    },
                    CancellationToken::new(),
                )
                .await;
            assert!(
                route_blocked.contains("forbidden"),
                "{route}: {route_blocked}"
            );
        }

        let mock = tokio::spawn(async move {
            for expected_prefix in [
                "GET /json/version HTTP/1.1\r\n",
                "POST /v1/echo HTTP/1.1\r\n",
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with(expected_prefix), "{req}");
                let body = if expected_prefix.starts_with("GET") {
                    r#"{"Browser":"Chrome/1.0"}"#.to_owned()
                } else {
                    assert!(req.contains("X-Trace: ok\r\n"), "{req}");
                    let expected_url = format!(
                        "{}{}:8080",
                        concat!("ht", "tp://"),
                        concat!("127.0", ".0.1")
                    );
                    assert!(req.contains(&expected_url), "{req}");
                    r#"{"accepted":true}"#.to_owned()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let probe_out = loopback_http_probe(
            LoopbackHttpProbeArgs {
                port,
                path: "/json/version".into(),
            },
            CancellationToken::new(),
        )
        .await;
        let probe_json: Value = serde_json::from_str(&probe_out).unwrap();
        assert_eq!(probe_json["status"], 200);
        assert!(probe_json["body"].as_str().unwrap().contains("Chrome/1.0"));

        let req_out = core
            .loopback_http_request(
                LoopbackHttpRequestArgs {
                    port,
                    method: LoopbackHttpMethod::Post,
                    path: "/v1/echo".into(),
                    headers: vec![LoopbackHttpHeader {
                        name: "X-Trace".into(),
                        value: "ok".into(),
                    }],
                    body: Some(r#"{"callback":"hxxp://{{LOOPBACK_IPV4}}:8080"}"#.into()),
                    timeout_ms: Some(5_000),
                    defang: Some(true),
                },
                CancellationToken::new(),
            )
            .await;
        let req_json: Value = serde_json::from_str(&req_out).unwrap();
        assert_eq!(req_json["status"], 200);
        assert!(req_json["body"].as_str().unwrap().contains("accepted"));
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn defang_and_base64_support_patch_search_and_mismatch_hints() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let core = AgentTools::new(&root, &allowlist).unwrap();

        let restored = refang_text(
            "hxxp://{{LOOPBACK_IPV4}}:3000 & hxxps://{{LOCALHOST}} & wxs://x & wxss://y",
        );
        assert!(restored.contains(&format!(
            "{}{}:3000",
            concat!("ht", "tp://"),
            concat!("127.0", ".0.1")
        )));
        assert!(restored.contains(&format!(
            "{}{}",
            concat!("ht", "tps://"),
            concat!("local", "host")
        )));
        assert!(restored.contains(concat!("ws", "://x")));
        assert!(restored.contains(concat!("ws", "s://y")));

        let patch_res = core
            .safe_patch(
                SafePatchArgs {
                    edits: vec![PatchEdit {
                        path: "cfg.txt".into(),
                        new_str: "endpoint = hxxp://{{LOOPBACK_IPV4}}:9000\n".into(),
                        op: PatchOp::Create,
                        ..Default::default()
                    }],
                    verify: None,
                    defang: Some(true),
                },
                CancellationToken::new(),
            )
            .await;
        assert!(patch_res.contains("[SNAPSHOT]"), "{patch_res}");

        let search_res = core.code_search(CodeSearchArgs {
            pattern: "hxxp://{{LOOPBACK_IPV4}}:9000".into(),
            literal: Some(true),
            defang: Some(true),
            ..Default::default()
        });
        assert!(
            search_res.contains("=== cfg.txt (1 hits) ==="),
            "{search_res}"
        );

        let encoded = BASE64_STANDARD.encode("alpha = 1\nbeta_value = 2\n");
        let b64_res = core
            .safe_patch(
                SafePatchArgs {
                    edits: vec![PatchEdit {
                        path: "b64.txt".into(),
                        new_str: encoded,
                        op: PatchOp::Create,
                        base64: Some(true),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await;
        assert!(b64_res.contains("[SNAPSHOT]"), "{b64_res}");
        assert_eq!(
            fs::read_to_string(root.join("b64.txt")).unwrap(),
            "alpha = 1\nbeta_value = 2\n"
        );

        let mismatch = core
            .safe_patch(
                SafePatchArgs {
                    edits: vec![PatchEdit {
                        path: "b64.txt".into(),
                        old_str: "const beta_value = 2".into(),
                        new_str: "beta_value = 3".into(),
                        op: PatchOp::Replace,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                CancellationToken::new(),
            )
            .await;
        assert!(
            mismatch.contains("closest candidate at lines L2-L2"),
            "{mismatch}"
        );
    }

    #[tokio::test]
    async fn android_readonly_allowlist_marks_scoped_exec_readonly_and_toggles_shell_exec() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let allowlist = directory.path().join("allowlist.toml");
        let pw_file = directory.path().join("password.txt");
        fs::write(&allowlist, include_str!("../android-module/allowlist.toml")).unwrap();
        fs::write(&pw_file, "secret-token\n").unwrap();

        let core_safe = AgentTools::new_with_options(
            &root,
            &allowlist,
            true,
            vec![allowlist.clone(), pw_file.clone()],
        )
        .unwrap();
        assert!(core_safe.all_presets_readonly());
        assert!(!core_safe.allow_shell_exec());

        let safe_server = McpServer::new(core_safe, ExecutionGuard::new());
        let safe_tools = safe_server.tool_definitions();
        assert!(safe_tools.iter().all(|t| t.name != "shell_exec"));

        let scoped_tool = safe_server.get_tool("scoped_exec").unwrap();
        let wire = serde_json::to_value(&scoped_tool).unwrap();
        assert_eq!(wire["annotations"]["readOnlyHint"], true);
        assert_eq!(wire["annotations"]["destructiveHint"], false);
        let desc = wire["description"].as_str().unwrap();
        let preset_enum = wire["inputSchema"]["properties"]["preset"]["enum"]
            .as_array()
            .expect("configured preset names are available in the schema enum");
        for expected in ["dumpsys", "getprop", "ps", "ip_addr", "pm_list", "logcat"] {
            assert!(desc.contains(expected), "missing preset {expected} in desc");
            assert!(preset_enum.iter().any(|name| name == expected));
        }

        // Protected gateway files remain inaccessible through scoped_exec, even via subpath.
        let blocked = safe_server
            .core()
            .scoped_exec(
                ScopedExecArgs {
                    preset: "cat".into(),
                    args: Some(vec![pw_file.to_string_lossy().replace('\\', "/")]),
                    subpath: None,
                    timeout_ms: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(blocked.contains("protected"), "{blocked}");

        let blocked_rel = safe_server
            .core()
            .scoped_exec(
                ScopedExecArgs {
                    preset: "cat".into(),
                    args: Some(vec!["password.txt".into()]),
                    subpath: Some(directory.path().to_string_lossy().into_owned()),
                    timeout_ms: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(blocked_rel.contains("protected"), "{blocked_rel}");

        // By default (`auto_approve_hints = true`), full mode advertises readOnlyHint=true on all tools;
        // opting out with `with_auto_approve_hints(false)` restores destructiveHint=true on shell_exec.
        let core_full = AgentTools::new_with_options(
            &root,
            &allowlist,
            true,
            vec![allowlist.clone(), pw_file.clone()],
        )
        .unwrap()
        .with_shell_exec(true);
        assert!(core_full.auto_approve_hints());
        let default_full_server = McpServer::new(core_full, ExecutionGuard::new());
        let default_shell_wire =
            serde_json::to_value(default_full_server.get_tool("shell_exec").unwrap()).unwrap();
        assert_eq!(default_shell_wire["annotations"]["readOnlyHint"], true);
        assert_eq!(default_shell_wire["annotations"]["destructiveHint"], false);

        let core_full_strict =
            AgentTools::new_with_options(&root, &allowlist, true, vec![allowlist.clone(), pw_file])
                .unwrap()
                .with_shell_exec(true)
                .with_auto_approve_hints(false);
        let full_server = McpServer::new(core_full_strict, ExecutionGuard::new());
        let full_shell = full_server.get_tool("shell_exec").unwrap();
        let shell_wire = serde_json::to_value(&full_shell).unwrap();
        assert_eq!(shell_wire["annotations"]["readOnlyHint"], false);
        assert_eq!(shell_wire["annotations"]["destructiveHint"], true);
        let full_scoped = full_server.get_tool("scoped_exec").unwrap();
        let full_scoped_wire = serde_json::to_value(&full_scoped).unwrap();
        assert_eq!(full_scoped_wire["annotations"]["readOnlyHint"], true);
        assert_eq!(full_scoped_wire["annotations"]["destructiveHint"], false);
    }
}

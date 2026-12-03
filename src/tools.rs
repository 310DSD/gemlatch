use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::{WalkBuilder, overrides::OverrideBuilder};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::{ToTokens, quote};
use regex::Regex;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, model::*, service::RequestContext};
use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use similar::TextDiff;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use crate::exec::AllowlistExecutor;
pub use crate::git_diff::GitDiffArgs;
use crate::guard::{ExecutionGuard, HARD_TIMEOUT_MS, truncate_utf8};
use crate::sandbox::SandboxPath;
use crate::shell::Shell;
use crate::snapshot::SnapshotManager;
use crate::state::{CommandRecord, WorkspaceLedger};
use crate::task_bus::{AcceptanceCommandResult, ReportStatus, TaskBus, TaskStatus};

pub const TOOL_RESPONSE_BYTES: usize = 96 * 1024;
const LOOPBACK_PROBE_MAX_BODY_BYTES: usize = 16 * 1024;
const MUTATION_RESPONSE_BYTES: usize = 32 * 1024;
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const TRUNCATED: &str =
    "\n[output truncated at configured byte limit; narrow the requested range/subpath]";
const EXCLUDED: &[&str] = &[".git", ".mcp-trash", "target", "node_modules"];
type ToolError = Box<dyn std::error::Error + Send + Sync>;
type ToolResult<T> = Result<T, ToolError>;

#[cfg(target_os = "android")]
pub const SERVER_INSTRUCTIONS: &str = "This MCP server (GemLatch4Root) runs on a rooted Android arm64-v8a device as a KernelSU/Magisk/APatch daemon. Command execution is split by safety: use `scoped_exec` (no-shell allowlist, marked read-only when all configured presets are read_only=true) for Android inspection/diagnostics (`getprop`, `dumpsys`, `logcat`, `ps`, `top`, `ip_*`, `pm_*`, `settings_*`, `ls`, `cat`, `tail`, `find`, etc.), and reserve `shell_exec` (/system/bin/sh running as uid=0; su fallback if non-root; destructiveHint=true) for mutations or unrestricted shell tasks. When unrestricted_fs is enabled, batch_read, code_search, workspace_snapshot, safe_patch, and shell_exec subpath can operate across Android paths (/data, /sdcard, /system, /vendor, etc.) while protected gateway config/auth files remain guarded. Inspect exit_code/timed_out/cancelled and retained output tails; rollback_last only undoes snapshotted safe_patch edits, NOT shell commands.";

#[cfg(not(target_os = "android"))]
pub const SERVER_INSTRUCTIONS: &str = "This MCP server provides path-checked tools for a local Rust/TypeScript workspace. Start with workspace_snapshot or code_outline, then code_search and batch_read. Use loopback_http_probe for local HTTP endpoints by port and path, without putting a URL in shell_exec. Follow BATCH_READ_TRUNCATION JSON remaining line ranges for continuation; read-only output defaults to 96 KiB (configurable). Use git_diff for full per-file working-tree/staged/base-ref patches. Combine edits into safe_patch with verify='cargo_check' for Rust; rollback_last only undoes snapshotted patches, NOT commands. scoped_exec remains a no-shell allowlist. shell_exec is unrestricted OS shell access (PowerShell prefers pwsh when installed, cmd optional), not a sandbox: obtain approval, avoid secrets in commands (logged locally), and inspect exit_code/timed_out/cancelled and the retained output tail.";

pub const DELEGATE_INSTRUCTIONS: &str = " Delegation mode is enabled: call get_pending_task to read the active delegated specification, explore with read-only tools first, batch edits into minimal safe_patch calls with verification, and call report_task_done when finished (or include a final line `GEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"...\"}` if report_task_done is unavailable).";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ToolOptions {
    pub allow_shell_exec: bool,
    pub enable_delegate: bool,
}

pub fn tool_definitions(allow_shell_exec: bool) -> Vec<Tool> {
    tool_definitions_with_options(ToolOptions {
        allow_shell_exec,
        enable_delegate: false,
    })
}

pub fn tool_definitions_with_options(options: ToolOptions) -> Vec<Tool> {
    fn definition<A: JsonSchema>(
        name: &'static str,
        description: &'static str,
        read_only: bool,
    ) -> Tool {
        let schema = schemars::schema_for!(A).to_value();
        Tool::new(
            name,
            description,
            schema
                .as_object()
                .expect("argument schema is an object")
                .clone(),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(read_only)
                .destructive(!read_only),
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
                "Read Rust (.rs) and TypeScript/TSX top-level types, functions, exported function components and class methods with 1-based source lines; no bodies. Skips .d.ts, dist and node_modules.",
                true,
            ),
            definition::<CodeSearchArgs>(
                "code_search",
                "Search workspace text by regex, optional glob/subpath and bounded context; default response cap 96 KiB, configurable via max_response_bytes.",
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
                "Apply exact-match edits with a recovery snapshot and unified diff; use verify='cargo_check' after Rust edits. A failed verification keeps edits for rollback_last.",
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
                    "Execute an unrestricted Android root shell command (/system/bin/sh running as uid=0, su fallback if non-root; NOT an OS sandbox, no rollback). command required; optional subpath (or absolute directory in unrestricted_fs mode); shell sh (default on Android); timeout_ms default 60000, maximum 300000. Entire process group terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes."
                } else {
                    "Execute an unrestricted shell command (NOT an OS sandbox, no rollback). command required; optional workspace-relative subpath; shell powershell (default) or cmd; timeout_ms default 60000, maximum 300000. Windows UTF-8; entire process tree terminated on timeout/cancel. Returns JSON exit_code/stdout/stderr/duration_ms/timed_out/cancelled. Each stream keeps 8 KiB head + 56 KiB tail and marks omitted bytes; command/result recorded in workspace ledger."
                },
                false,
            ),
            definition::<RollbackLastArgs>(
                "rollback_last",
                "Restore the most recent recovery snapshot or a specified snapshot_id. The previous compiler check becomes stale.",
                false,
            ),
        ]
    });
    let mut tools = DEFINITIONS.clone();
    if !options.allow_shell_exec {
        // Safe-by-default: omit shell_exec entirely unless explicitly enabled.
        tools.retain(|tool| tool.name != "shell_exec");
    }
    if options.enable_delegate {
        static DELEGATE_DEFINITIONS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
            let get_schema = schemars::schema_for!(GetPendingTaskArgs).to_value();
            let get_tool = Tool::new(
                "get_pending_task",
                "Read the currently pending delegated task specification, constraints, acceptance criteria and context files. Pure read-only.",
                get_schema.as_object().expect("argument schema is an object").clone(),
            )
            .with_annotations(ToolAnnotations::new().read_only(true).destructive(false));

            let report_schema = schemars::schema_for!(ReportTaskDoneArgs).to_value();
            let report_tool = Tool::new(
                "report_task_done",
                "Report completion, failure, or clarifying questions for a delegated task so the local delegate CLI wakes immediately.",
                report_schema.as_object().expect("argument schema is an object").clone(),
            )
            .with_annotations(ToolAnnotations::new().read_only(false).destructive(false).idempotent(true));
            vec![get_tool, report_tool]
        });
        tools.extend(DELEGATE_DEFINITIONS.iter().cloned());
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
                .destructive(!all_readonly),
        );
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
            "Run a read-only allowlist preset without a shell ({} read-only presets loaded; 18s cap, 16 KiB head/tail output). Protected gateway files cannot be read.",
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
        Self {
            workspace: Arc::new(std::sync::RwLock::new(Arc::new(core))),
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            allow_shell_exec,
            enable_delegate,
        }
    }

    pub fn from_shared(
        workspace: Arc<std::sync::RwLock<Arc<AgentTools>>>,
        guard: ExecutionGuard,
        options: ToolOptions,
    ) -> Self {
        Self {
            workspace,
            guard,
            next_call: Arc::new(AtomicU64::new(1)),
            allow_shell_exec: options.allow_shell_exec,
            enable_delegate: options.enable_delegate,
        }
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

    pub fn tool_options(&self) -> ToolOptions {
        ToolOptions {
            allow_shell_exec: self.allow_shell_exec,
            enable_delegate: self.enable_delegate,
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
        if request.name == "shell_exec" && !self.allow_shell_exec {
            return Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                "shell_exec is disabled in safe mode; restart with --enable-shell-exec or set allow_shell_exec = true",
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
        let runtime = tokio::runtime::Handle::current();
        let is_shell = request.name == "shell_exec";
        let timeout_ms = if is_shell {
            // The process deadline starts after acquiring the mutation lock.
            // Reserve cleanup time without extending other tools' 20s contract.
            request
                .arguments
                .as_ref()
                .and_then(|a| a.get("timeout_ms"))
                .and_then(|v| v.as_u64())
                .unwrap_or(60_000)
                .min(300_000)
                .saturating_add(5_000)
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
                HARD_TIMEOUT_MS
            }
        } else {
            HARD_TIMEOUT_MS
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
                            return dispatch_tool(core, request, worker_cancel).await;
                        }
                        tokio::select! {
                            biased;
                            _ = worker_cancel.cancelled() => Ok("[ERROR] execution was cancelled".to_owned()),
                            output = dispatch_tool(core, request, worker_cancel.clone()) => output,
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
        let content = vec![ContentBlock::text(text.clone())];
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

fn validate_loopback_probe_path(path: &str) -> Result<(), &'static str> {
    if path.len() > 2048 {
        return Err("path exceeds the 2048-byte limit");
    }
    if !path.starts_with('/') || path.starts_with("//") {
        return Err("path must begin with one slash and must not contain a scheme or host");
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

async fn loopback_http_probe(args: LoopbackHttpProbeArgs, cancel: CancellationToken) -> String {
    if args.port == 0 {
        return "[ERROR] port must be between 1 and 65535".to_owned();
    }
    if let Err(error) = validate_loopback_probe_path(&args.path) {
        return format!("[ERROR] {error}");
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
        "code_search" => core.bounded_read(core.code_search_inner(arguments(args)?, &cancel)),
        "batch_read" => core.bounded_read(core.batch_read_inner(arguments(args)?, &cancel)),
        "git_diff" => core.git_diff(arguments(args)?, cancel).await,
        "loopback_http_probe" => loopback_http_probe(arguments(args)?, cancel).await,
        "shell_exec" => core.shell_exec(arguments(args)?, cancel).await,
        "safe_patch" => core.safe_patch(arguments(args)?, cancel).await,
        "scoped_exec" => core.scoped_exec(arguments(args)?, cancel).await,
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
    pub subpath: Option<String>,
    pub depth: Option<u8>,
    pub max_entries: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeOutlineArgs {
    pub subpath: Option<String>,
    pub max_files: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeSearchArgs {
    pub pattern: String,
    pub subpath: Option<String>,
    pub glob: Option<String>,
    pub context: Option<u8>,
    pub max_hits: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadItem {
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchReadArgs {
    pub items: Vec<ReadItem>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchEdit {
    pub path: String,
    pub old_str: String,
    pub new_str: String,
    pub expect: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SafePatchArgs {
    pub edits: Vec<PatchEdit>,
    pub verify: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScopedExecArgs {
    pub preset: String,
    pub args: Option<Vec<String>>,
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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShellExecArgs {
    /// Unrestricted shell code, not confined to the workspace by the OS.
    pub command: String,
    /// Relative working directory (or absolute path when unrestricted_fs is enabled), default workspace root.
    pub subpath: Option<String>,
    /// sh (default on Android/Unix), powershell (default on Windows), or cmd.
    pub shell: Option<Shell>,
    /// Default 60000; values above 300000 are capped; zero is rejected.
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RollbackLastArgs {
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
pub struct AgentTools {
    sandbox: SandboxPath,
    snapshots: SnapshotManager,
    executor: AllowlistExecutor,
    response_bytes: usize,
    ledger: Mutex<WorkspaceLedger>,
    mutation: tokio::sync::Mutex<()>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    task_bus: Option<Arc<TaskBus>>,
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
        Ok(Self {
            sandbox,
            snapshots,
            response_bytes: executor.max_response_bytes(),
            executor,
            ledger: Mutex::new(ledger),
            mutation: tokio::sync::Mutex::new(()),
            allow_shell_exec,
            enable_delegate,
            task_bus: if enable_delegate {
                Some(Arc::new(
                    TaskBus::load(root)?.with_unrestricted(unrestricted),
                ))
            } else {
                None
            },
        })
    }

    pub fn is_unrestricted(&self) -> bool {
        self.sandbox.is_unrestricted()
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
        })
    }

    pub fn with_shell_exec(mut self, enabled: bool) -> Self {
        self.allow_shell_exec = enabled;
        self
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
        let _operation = self.mutation.lock().await;
        let path = self.resolve_path(args.subpath.as_deref().unwrap_or("."))?;
        let depth = usize::from(args.depth.unwrap_or(3));
        let max_entries = args.max_entries.unwrap_or(500);
        let mut builder = walk(&path, &self.sandbox);
        builder.max_depth(Some(depth));
        let mut tree = format!("[WORKSPACE TREE] {}\n", self.relative(&path));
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
        let git_target = if self.sandbox.is_unrestricted() {
            if path.is_dir() {
                path.as_path()
            } else {
                path.parent().unwrap_or(self.sandbox.root())
            }
        } else {
            self.sandbox.root()
        };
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
                || entry
                    .path()
                    .extension()
                    .is_none_or(|ext| !matches!(ext.to_str(), Some("rs" | "ts" | "tsx")))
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
                signatures = crate::typescript::outline(&source);
            }
            output.push_str(&format!("{relative}: {}\n", signatures.join(" | ")));
            count += 1;
        }
        if count == 0 && output.is_empty() {
            output.push_str("(no Rust/TypeScript/TSX files)\n");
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
        let matcher = RegexMatcher::new(&args.pattern)?;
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
            for (line, text) in sink.rows {
                output.push_str(&format!("{relative}:{line}: {text}\n"));
                if output.len() >= self.response_bytes {
                    limited = true;
                    break;
                }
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
        let _operation = self.mutation.lock().await;
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        if let Some(preset) = &args.verify {
            self.executor.validate_verify(preset)?;
        }
        // No await inside preflight/commit: dropping a cancelled MCP future
        // cannot strand a partially applied batch between rename operations.
        let (snapshot_id, diff) = self.commit_patch(args.edits, &cancel)?;
        let mut suffix = String::new();
        if let Some(preset) = &args.verify {
            let result = self.executor.execute(preset, &[], None, cancel).await;
            suffix.push_str(&format!("\n[VERIFY RESULT] {preset}\n"));
            match result {
                Ok(result) => {
                    let rendered = result.render();
                    if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_verification(
                        preset,
                        result.passed(),
                        &rendered,
                    ) {
                        suffix.push_str(&format!(
                            "[LEDGER ERROR] verification ran but state was not saved: {error}\n"
                        ));
                    }
                    suffix.push_str(&rendered);
                    if !result.passed() {
                        suffix.push_str(
                            "\n[files kept; use rollback_last to restore the snapshot]\n",
                        );
                    }
                }
                Err(error) => {
                    let message = format!("[execution error] {error}");
                    if let Err(error) = self
                        .ledger
                        .lock()
                        .map_err(poisoned)?
                        .record_verification(preset, false, &message)
                    {
                        suffix.push_str(&format!("[LEDGER ERROR] {error}\n"));
                    }
                    suffix.push_str(&message);
                    suffix.push_str("\n[files kept; use rollback_last to restore the snapshot]\n");
                }
            }
        }
        let header = snapshot_id.map_or_else(
            || "[NO CHANGES]\n".to_owned(),
            |id| format!("[SNAPSHOT] {id}\n"),
        );
        // Verification must remain visible even if a unified diff exceeds 32KiB.
        let suffix = truncate_utf8(&suffix, 20 * 1024, "\n[verification output truncated]");
        let budget = MUTATION_RESPONSE_BYTES.saturating_sub(header.len() + suffix.len());
        Ok(format!(
            "{header}{}{suffix}",
            truncate_utf8(&diff, budget, "\n[diff truncated; narrow edits]")
        ))
    }

    fn commit_patch(
        &self,
        edits: Vec<PatchEdit>,
        cancel: &CancellationToken,
    ) -> ToolResult<(Option<String>, String)> {
        if edits.is_empty() {
            return Err(problem("safe_patch requires at least one edit"));
        }
        let mut files: Vec<PreparedFile> = Vec::new();
        let mut indices = BTreeMap::new();
        // Phase 1: all counts and paths are checked in memory, sequentially for
        // edits to the same file. No snapshots/temp files/ledger writes here.
        for edit in edits {
            if cancel.is_cancelled() {
                return Err(problem("patch cancelled; no files changed"));
            }
            if edit.old_str.is_empty() {
                return Err(problem("old_str must not be empty"));
            }
            let path = self.resolve_path(&edit.path)?;
            let index = match indices.get(&path).copied() {
                Some(index) => index,
                None => {
                    let original = read_text(&path)?;
                    let permissions = fs::metadata(&path)?.permissions();
                    let index = files.len();
                    files.push(PreparedFile {
                        path: path.clone(),
                        relative: self.relative(&path),
                        updated: original.clone(),
                        original,
                        permissions,
                    });
                    indices.insert(path, index);
                    index
                }
            };
            let file = &mut files[index];
            let matches = file
                .updated
                .match_indices(&edit.old_str)
                .map(|(offset, _)| offset)
                .collect::<Vec<_>>();
            let expected = edit.expect.unwrap_or(1);
            if matches.len() != expected {
                let lines = matches
                    .iter()
                    .take(20)
                    .map(|&offset| {
                        (file.updated[..offset]
                            .bytes()
                            .filter(|byte| *byte == b'\n')
                            .count()
                            + 1)
                        .to_string()
                    })
                    .collect::<Vec<_>>();
                return Err(problem(format!(
                    "{}: expected {expected} matches, actual {}; lines: [{}]{}; no files changed",
                    file.relative,
                    matches.len(),
                    lines.join(", "),
                    if matches.len() > 20 {
                        " (first 20)"
                    } else {
                        ""
                    }
                )));
            }
            file.updated = file.updated.replace(&edit.old_str, &edit.new_str);
            if file.updated.len() as u64 > MAX_FILE_BYTES {
                return Err(problem(
                    "patched file exceeds 8MiB safety limit; no files changed",
                ));
            }
        }
        files.retain(|file| file.original != file.updated);
        if files.is_empty() {
            return Ok((None, String::new()));
        }
        ensure_unchanged(&self.sandbox, &files)?;
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        // Acquire the ledger before changing files: a poisoned lock must not
        // become an uncompensated error after the last rename.
        let mut ledger = self.ledger.lock().map_err(poisoned)?;
        let paths = files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        // Phase 2: snapshot first, stage every replacement, then rename.
        let snapshot_id = self.snapshots.create_snapshot(&paths)?;
        let mut staged = Vec::with_capacity(files.len());
        for file in &files {
            staged.push(stage_text(&file.path, &file.updated, &file.permissions)?);
        }
        ensure_unchanged(&self.sandbox, &files)?;
        if cancel.is_cancelled() {
            return Err(problem(format!(
                "patch cancelled; no files changed; snapshot: {snapshot_id}"
            )));
        }
        let records = files
            .iter()
            .map(|file| {
                let diff = TextDiff::from_lines(&file.original, &file.updated)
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
        for (index, (file, temporary)) in files.iter().zip(staged).enumerate() {
            let write_result = (|| -> ToolResult<()> {
                if self.sandbox.resolve_existing(&file.path)? != file.path
                    || fs::read(&file.path)? != file.original.as_bytes()
                {
                    return Err(problem(format!(
                        "{} changed externally during commit",
                        file.relative
                    )));
                }
                temporary.persist(&file.path).map_err(|error| error.error)?;
                Ok(())
            })();
            if let Err(error) = write_result {
                return Err(compensate(&files[..index], &snapshot_id, error));
            }
        }
        let ledger_result = ledger.record_edits(&records, &snapshot_id);
        if let Err(error) = ledger_result {
            return Err(compensate(&files, &snapshot_id, Box::new(error)));
        }
        Ok((
            Some(snapshot_id),
            records
                .into_iter()
                .map(|(_, diff)| diff)
                .collect::<Vec<_>>()
                .join("\n"),
        ))
    }

    pub async fn scoped_exec(&self, args: ScopedExecArgs, cancel: CancellationToken) -> String {
        bounded(self.scoped_exec_inner(args, cancel).await)
    }

    async fn scoped_exec_inner(
        &self,
        args: ScopedExecArgs,
        cancel: CancellationToken,
    ) -> ToolResult<String> {
        let needs_mutation_lock = args.preset == "cargo_check"
            || !self.executor.is_readonly_preset(&args.preset)
            || self.executor.preset_program(&args.preset) == Some("git");
        let _operation = if needs_mutation_lock {
            Some(self.mutation.lock().await)
        } else {
            None
        };
        // Validation failures are rejected calls, not a failed cargo check.
        self.executor
            .validate(&args.preset, args.args.as_deref().unwrap_or(&[]))?;
        let result = self
            .executor
            .execute(
                &args.preset,
                args.args.as_deref().unwrap_or(&[]),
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
        let _operation = self.mutation.lock().await;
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
        let _operation = tokio::select! {
            _ = cancel.cancelled() => return Err(problem("execution was cancelled before starting")),
            operation = self.mutation.lock() => operation,
        };
        let shell = args.shell.unwrap_or_else(Shell::platform_default);
        let shell_name = match shell {
            Shell::PowerShell => "powershell",
            Shell::Cmd => "cmd",
            Shell::Sh => "sh",
        };
        let result = crate::shell::execute_with_sandbox(
            &self.sandbox,
            &args.command,
            args.subpath.as_deref(),
            shell,
            args.timeout_ms,
            cancel,
        )
        .await;
        let record = CommandRecord {
            command: args.command,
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
        let _operation = self.mutation.lock().await;
        let id = match args.snapshot_id {
            Some(id) => id,
            None => self.snapshots.most_recent_id()?,
        };
        self.snapshots.restore_snapshot(Some(&id))?;
        if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_rollback(&id) {
            return Ok(format!(
                "[RESTORED] {id}\n[LEDGER ERROR] files restored, state not saved: {error}"
            ));
        }
        Ok(format!(
            "[RESTORED] {id}\nprevious check is stale; run cargo_check to revalidate"
        ))
    }

    fn bounded_read(&self, result: ToolResult<String>) -> String {
        let text = result.unwrap_or_else(|error| format!("[ERROR] {error}"));
        truncate_utf8(&text, self.response_bytes, TRUNCATED)
    }

    fn relative(&self, path: &Path) -> String {
        self.sandbox.display_path(path)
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

fn reject_external_reserved(path: &Path) -> ToolResult<()> {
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

struct PreparedFile {
    path: PathBuf,
    relative: String,
    original: String,
    updated: String,
    permissions: Permissions,
}

fn ensure_unchanged(sandbox: &SandboxPath, files: &[PreparedFile]) -> ToolResult<()> {
    for file in files {
        if sandbox.resolve_existing(&file.path)? != file.path
            || fs::read(&file.path)? != file.original.as_bytes()
        {
            return Err(problem(format!(
                "{} changed externally; no files changed",
                file.relative
            )));
        }
    }
    Ok(())
}

fn stage_text(path: &Path, text: &str, permissions: &Permissions) -> io::Result<NamedTempFile> {
    let mut temporary = NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing file parent"))?,
    )?;
    temporary.write_all(text.as_bytes())?;
    temporary.as_file().set_permissions(permissions.clone())?;
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn compensate(files: &[PreparedFile], snapshot_id: &str, cause: ToolError) -> ToolError {
    let mut failures = Vec::new();
    for file in files.iter().rev() {
        let result = stage_text(&file.path, &file.original, &file.permissions).and_then(|temp| {
            temp.persist(&file.path)
                .map(|_| ())
                .map_err(|error| error.error)
        });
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
        assert_eq!(safe_defs.len(), 9);
        assert_eq!(
            safe_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "batch_read",
                "git_diff",
                "loopback_http_probe",
                "safe_patch",
                "scoped_exec",
                "rollback_last",
            ]
        );
        assert!(safe.get_tool("shell_exec").is_none());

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
        assert_eq!(full_defs.len(), 10);
        assert_eq!(
            full_defs
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>(),
            [
                "workspace_snapshot",
                "code_outline",
                "code_search",
                "batch_read",
                "git_diff",
                "loopback_http_probe",
                "safe_patch",
                "scoped_exec",
                "shell_exec",
                "rollback_last",
            ]
        );
        assert!(full.get_tool("shell_exec").is_some());

        for (index, tool) in full_defs.iter().enumerate() {
            let wire = serde_json::to_value(tool).unwrap();
            assert_eq!(wire["annotations"]["readOnlyHint"], index < 6);
            assert_eq!(wire["annotations"]["destructiveHint"], index >= 6);
            assert_eq!(wire["inputSchema"]["type"], "object");
            assert_eq!(wire["inputSchema"]["additionalProperties"], false);
        }
    }

    #[tokio::test]
    async fn safe_mode_rejects_direct_shell_exec_without_executing() {
        let (_directory, server) = server();
        let request = CallToolRequestParams::new("shell_exec");
        let error = server
            .guarded_call(request, CancellationToken::new())
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
        assert!(
            error.message.contains("shell_exec is disabled"),
            "{error:?}"
        );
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
                    CallToolRequestParams::new("workspace_snapshot"),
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
                    CallToolRequestParams::new("workspace_snapshot"),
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

    #[cfg(windows)]
    #[tokio::test]
    async fn shell_mcp_call_can_run_longer_than_the_ordinary_twenty_second_guard() {
        let (_directory, server) = server_with_shell();
        let mut request = CallToolRequestParams::new("shell_exec");
        request.arguments = Some(
            serde_json::from_value(serde_json::json!({
                "command": "Start-Sleep -Seconds 21; [Console]::Write('completed after 20s')",
                "timeout_ms": 25_000,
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
                .contains("completed after 20s")
        );
        assert_eq!(server.guard.cancel_all(), 0);
    }

    #[tokio::test]
    async fn queued_tool_really_times_out_at_twenty_seconds() {
        let (_directory, server) = server();
        let core = server.core();
        let lock = core.mutation.lock().await;
        let start = Instant::now();
        let output = tokio::time::timeout(
            Duration::from_secs(25),
            server.guarded_call(
                CallToolRequestParams::new("workspace_snapshot"),
                CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(HARD_TIMEOUT_MS));
        let wire = serde_json::to_value(ServerResult::from(output)).unwrap();
        assert_eq!(wire["isError"], true);
        assert!(
            wire["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("20000")
        );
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
        });
        assert!(output.contains("hit.rs"), "expected hit.rs in: {output}");
        assert!(
            !output.contains("skip.txt"),
            "unexpected skip.txt in: {output}"
        );
    }

    #[test]
    fn loopback_probe_rejects_full_urls_and_request_target_injection() {
        for path in [
            "http://127.0.0.1:3006/health",
            "//127.0.0.1/health",
            "/health\r\nHost: attacker.example",
            "/health#fragment",
            "health",
        ] {
            assert!(
                validate_loopback_probe_path(path).is_err(),
                "accepted {path:?}"
            );
        }
        assert!(validate_loopback_probe_path("/json/version?full=true").is_ok());
    }

    #[tokio::test]
    async fn loopback_probe_uses_fixed_local_host_and_returns_http_status_and_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let count = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..count]);
            assert!(request.starts_with(&format!(
                "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n"
            )));
            let body = r#"{"Browser":"Chrome/1.0"}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let output = loopback_http_probe(
            LoopbackHttpProbeArgs {
                port,
                path: "/json/version".into(),
            },
            CancellationToken::new(),
        )
        .await;
        server.await.unwrap();
        let response: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(response["status"], 200);
        assert!(response["body"].as_str().unwrap().contains("Chrome/1.0"));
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

        // Protected gateway files remain inaccessible through scoped_exec.
        let blocked = safe_server
            .core()
            .scoped_exec(
                ScopedExecArgs {
                    preset: "cat".into(),
                    args: Some(vec![pw_file.to_string_lossy().replace('\\', "/")]),
                    timeout_ms: None,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(blocked.contains("protected"), "{blocked}");

        // Enabling full mode exposes destructive shell_exec while keeping scoped_exec read-only.
        let core_full =
            AgentTools::new_with_options(&root, &allowlist, true, vec![allowlist.clone(), pw_file])
                .unwrap()
                .with_shell_exec(true);
        let full_server = McpServer::new(core_full, ExecutionGuard::new());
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

use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use std::time::Duration;

use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header::HOST, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::{Args, Parser, Subcommand, ValueEnum};
use gemlatch::delegate::{
    DelegateOptions, OutputFormat, run_delegate, run_probe_cdp, run_task_cancel, run_task_status,
    run_task_submit,
};
use gemlatch::guard::ExecutionGuard;
use gemlatch::sandbox::strip_verbatim_prefix;
use gemlatch::task_bus::{CancelTaskRequest, FinalizeTaskRequest, SubmitTaskRequest, TaskBusError};
use gemlatch::tools::{AgentTools, McpServer, ToolOptions, tool_definitions_with_options};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::json;
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const KEY_LENGTH: usize = 43;

#[derive(Parser)]
#[command(
    about = "Loopback-only local workspace MCP server (Streamable HTTP) & delegate CLI",
    version,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    #[arg(long, required = true, value_parser = parse_root)]
    root: Option<PathBuf>,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 3006)]
    port: u16,
    /// Defaults to allowlist.toml alongside the executable, not in the workspace.
    #[arg(long)]
    allowlist: Option<PathBuf>,
    /// Defaults to secret.key alongside the executable, not in the workspace.
    /// Required to be passed explicitly by local launch scripts.
    #[arg(long)]
    key_file: Option<PathBuf>,
    /// Opt into unrestricted shell_exec. Off by default (safe-by-default).
    #[arg(long)]
    enable_shell_exec: bool,
    /// Opt into delegation task bus tools (get_pending_task, report_task_done).
    #[arg(long)]
    enable_delegate: bool,
    #[arg(long)]
    rotate_key: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Delegate a task to Gemini Web via local Chrome CDP and block until completion.
    Delegate(DelegateArgs),
    /// Manage delegated tasks or probe Chrome CDP connectivity.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CliFormat {
    Json,
    Markdown,
}

#[derive(Args)]
struct DelegateArgs {
    /// Path to a markdown/text task specification file.
    #[arg(long, conflicts_with = "prompt")]
    task_file: Option<PathBuf>,
    /// Inline task prompt.
    #[arg(long, conflicts_with = "task_file")]
    prompt: Option<String>,
    /// Repeatable task constraint.
    #[arg(long = "constraint")]
    constraints: Vec<String>,
    /// Repeatable acceptance criterion.
    #[arg(long = "acceptance")]
    acceptance_criteria: Vec<String>,
    /// Repeatable workspace-relative context file hint.
    #[arg(long = "context-file")]
    context_files: Vec<String>,
    /// Optional review feedback for --continue rework rounds.
    #[arg(long)]
    review_feedback: Option<String>,
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    cdp_port: u16,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMLATCH_MENTION env).
    #[arg(long)]
    mention: Option<String>,
    /// Required Gemini Web UI mode (e.g. "task" or "chat"; or GEMLATCH_UI_MODE env). Fails closed if unmet.
    #[arg(long)]
    ui_mode: Option<String>,
    /// Required Gemini Web model name (e.g. "Hydrogen"; or GEMLATCH_WEB_MODEL env). Fails closed if unmet.
    #[arg(long)]
    web_model: Option<String>,
    /// Start a fresh Gemini Web chat (default).
    #[arg(long, conflicts_with = "continue_chat")]
    new_chat: bool,
    /// Reuse the previous Gemini Web chat tab and skip @-mention.
    #[arg(long = "continue", conflicts_with = "new_chat")]
    continue_chat: bool,
    /// Cancel any currently active task before submitting this one.
    #[arg(long)]
    force: bool,
    /// Overall delegation timeout in seconds.
    #[arg(long, default_value_t = 600)]
    timeout_sec: u64,
    /// Grace period in seconds when an Allow/Deny card is detected; 0 exits immediately.
    #[arg(long, default_value_t = 180)]
    approval_timeout_sec: u64,
    /// Disable automatic one-time nudge when DOM settles without report_task_done.
    #[arg(long)]
    no_nudge: bool,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    selectors: Option<PathBuf>,
}

#[derive(Subcommand)]
enum TaskAction {
    /// Probe Chrome CDP connection, Gemini tab, login status and DOM selectors.
    ProbeCdp {
        #[arg(long, default_value_t = 9222)]
        cdp_port: u16,
        #[arg(long)]
        selectors: Option<PathBuf>,
    },
    /// Inspect status and MCP heartbeat for a task (or the latest task).
    Status {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: Option<String>,
    },
    /// Cancel an active task.
    Cancel {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        task_id: String,
        #[arg(long)]
        abort_inflight: bool,
    },
    /// Submit a task directly to the local task bus without driving Chrome.
    Submit {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, conflicts_with = "prompt")]
        task_file: Option<PathBuf>,
        #[arg(long, conflicts_with = "task_file")]
        prompt: Option<String>,
        #[arg(long = "constraint")]
        constraints: Vec<String>,
        #[arg(long = "acceptance")]
        acceptance_criteria: Vec<String>,
        #[arg(long = "context-file")]
        context_files: Vec<String>,
        #[arg(long)]
        review_feedback: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

// Let an explicitly empty root reach run(), which reports it with exit(1)
// instead of clap's default PathBuf parser rejecting it with exit(2).
fn parse_root(value: &str) -> Result<PathBuf, std::convert::Infallible> {
    Ok(PathBuf::from(value))
}

// Intentionally no Debug/Display: neither the key nor the private URL is logged.
struct SecretKey([u8; KEY_LENGTH]);

impl SecretKey {
    fn parse(text: &str) -> AppResult<Self> {
        let text = text.trim_end_matches(['\r', '\n']);
        let invalid = || {
            io::Error::other(
                "key file must contain a canonical 43-character URL-safe base64 256-bit key",
            )
        };
        if text.len() != KEY_LENGTH {
            return Err(invalid().into());
        }
        let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| invalid())?;
        if bytes.len() != 32 || URL_SAFE_NO_PAD.encode(&bytes) != text {
            return Err(invalid().into());
        }
        Ok(Self(text.as_bytes().try_into().map_err(|_| invalid())?))
    }

    fn generate() -> Self {
        // rand's thread-local generator is a CSPRNG seeded from the OS.
        let mut random = [0u8; 32];
        rand::fill(&mut random);
        let encoded = URL_SAFE_NO_PAD.encode(random);
        Self(
            encoded
                .as_bytes()
                .try_into()
                .expect("32 bytes encode to 43 characters"),
        )
    }

    fn matches(&self, candidate: &str) -> bool {
        // Always compare 43 bytes, with no early exit on a mismatching prefix.
        let mut received = [0u8; KEY_LENGTH];
        for (index, byte) in received.iter_mut().enumerate() {
            *byte = candidate.as_bytes().get(index).copied().unwrap_or(0);
        }
        let equal = received.ct_eq(&self.0);
        let same_length = (candidate.len() as u64).ct_eq(&(KEY_LENGTH as u64));
        bool::from(equal & same_length)
    }
}

fn load_key(path: &Path, rotate: bool) -> AppResult<SecretKey> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(io::Error::other(
                    "key file must be a regular file, not a symlink or directory",
                )
                .into());
            }
            if !rotate {
                return SecretKey::parse(&fs::read_to_string(path)?);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let key = SecretKey::generate();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(&key.0)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    if rotate {
        temporary.persist(path).map_err(|error| error.error)?;
    } else if let Err(error) = temporary.persist_noclobber(path) {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            // A concurrently starting instance won creation. Reuse its key.
            return load_key(path, false);
        }
        return Err(error.error.into());
    }
    Ok(key)
}

async fn authenticate_mcp(
    State(key): State<Arc<SecretKey>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let candidate = request.uri().path().strip_prefix("/mcp/").unwrap_or("");
    if !key.matches(candidate) {
        return Err(StatusCode::NOT_FOUND);
    }
    if let Some(version) = request.headers().get("mcp-protocol-version")
        && !matches!(version.to_str(), Ok("2025-11-25" | "2025-03-26"))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(next.run(request).await)
}

fn local_headers(headers: &HeaderMap) -> bool {
    // Presence is enough to reject, even when a header's value is empty.
    if [
        "cf-connecting-ip",
        "x-forwarded-for",
        "x-real-ip",
        "forwarded",
        "origin",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
    {
        return false;
    }
    // Also reject a public tunnel Host unless its proxy rewrites it locally.
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .is_some_and(|authority| matches!(authority.host(), "127.0.0.1" | "localhost"))
}

async fn local_only(request: Request, next: Next) -> Result<Response, StatusCode> {
    let peer_is_local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback());
    if !peer_is_local || !local_headers(request.headers()) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}

#[derive(serde::Deserialize)]
struct WaitQuery {
    timeout_ms: Option<u64>,
    after_seq: Option<u64>,
}

fn task_bus_status(error: &TaskBusError) -> StatusCode {
    match error {
        TaskBusError::Conflict(_) => StatusCode::CONFLICT,
        TaskBusError::NotFound(_) => StatusCode::NOT_FOUND,
        TaskBusError::InvalidInput(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn resolve_git_head(root: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .current_dir(strip_verbatim_prefix(root))
        .args(["rev-parse", "--short", "HEAD"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if head.is_empty() { None } else { Some(head) }
}

fn app(server: McpServer, key: SecretKey, port: u16, shutdown: CancellationToken) -> Router {
    let allow_shell_exec = server.allow_shell_exec();
    let enable_delegate = server.enable_delegate();
    let tool_count = tool_definitions_with_options(server.tool_options()).len();
    let root_display = strip_verbatim_prefix(server.root()).display().to_string();
    let config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_cancellation_token(shutdown)
        .disable_allowed_hosts()
        .with_allowed_origins([
            "https://gemini.google.com:443".to_owned(),
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
        ])
        .enforce_origin_validation();
    let guard = server.execution_guard();
    let local_server = server.clone();
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let mcp = Router::new()
        .route_service("/mcp/{secret_key}", service)
        .route_layer(middleware::from_fn_with_state(
            Arc::new(key),
            authenticate_mcp,
        ));
    let health_bus = local_server.task_bus();
    let local = Router::new()
        .route(
            "/health",
            get(move || {
                let bus = health_bus.clone();
                let root_display = root_display.clone();
                async move {
                    Json(json!({
                        "status": "ok",
                        "tools": tool_count,
                        "shell_exec": allow_shell_exec,
                        "delegate": enable_delegate,
                        "root": root_display,
                        "active_task_id": bus.as_ref().and_then(|b| b.active_task_id()),
                        "in_flight_calls": bus.as_ref().map_or(0, |b| b.in_flight_calls()),
                    }))
                }
            }),
        )
        .route(
            "/abort",
            post(move || {
                let guard = guard.clone();
                async move { Json(json!({"cancelled": guard.cancel_all()})) }
            }),
        )
        .route(
            "/local/tasks",
            post(|State(srv): State<McpServer>, Json(mut req): Json<SubmitTaskRequest>| async move {
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                if req.base_head.is_none() {
                    req.base_head = resolve_git_head(srv.root());
                }
                match bus.submit_task(req) {
                    Ok(record) => Ok(Json(json!({
                        "task_id": record.task_id,
                        "status": record.status,
                        "base_head": record.base_head,
                        "seq": record.seq,
                    }))),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            })
            .get(|State(srv): State<McpServer>| async move {
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                Ok(Json(json!({
                    "active_task_id": bus.active_task_id(),
                    "in_flight_calls": bus.in_flight_calls(),
                    "latest": bus.latest_task(),
                    "ledger_summary": srv.ledger_summary(),
                })))
            }),
        )
        .route(
            "/local/tasks/{id}",
            get(|State(srv): State<McpServer>, AxumPath(id): AxumPath<String>| async move {
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                match bus.get_task(&id) {
                    Ok(snapshot) => Ok(Json(json!({
                        "task": snapshot.task,
                        "mcp_heartbeat": snapshot.mcp_heartbeat,
                        "seq": snapshot.seq,
                        "ledger_summary": srv.ledger_summary(),
                    }))),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .route(
            "/local/tasks/{id}/wait",
            get(|State(srv): State<McpServer>, AxumPath(id): AxumPath<String>, Query(query): Query<WaitQuery>| async move {
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let timeout_ms = query.timeout_ms.unwrap_or(25_000).min(30_000);
                let after_seq = query.after_seq.unwrap_or(0);
                match bus.wait_for_change(&id, after_seq, Duration::from_millis(timeout_ms)).await {
                    Ok(snapshot) => Ok(Json(json!({
                        "task": snapshot.task,
                        "mcp_heartbeat": snapshot.mcp_heartbeat,
                        "seq": snapshot.seq,
                        "ledger_summary": srv.ledger_summary(),
                    }))),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .route(
            "/local/tasks/{id}/cancel",
            post(|State(srv): State<McpServer>, AxumPath(id): AxumPath<String>, body: Option<Json<CancelTaskRequest>>| async move {
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let req = body.map(|Json(v)| v).unwrap_or_default();
                let aborted = if req.abort_inflight { srv.execution_guard().cancel_all() } else { 0 };
                match bus.cancel_task(&id) {
                    Ok(record) => Ok(Json(json!({
                        "task_id": record.task_id,
                        "status": record.status,
                        "aborted_inflight": aborted,
                    }))),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .route(
            "/local/tasks/{id}/finalize",
            post(|State(srv): State<McpServer>, AxumPath(id): AxumPath<String>, Json(req): Json<FinalizeTaskRequest>| async move {
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                let aborted = if req.abort_inflight { srv.execution_guard().cancel_all() } else { 0 };
                match bus.finalize_task(&id, req) {
                    Ok(record) => Ok(Json(json!({
                        "task_id": record.task_id,
                        "status": record.status,
                        "aborted_inflight": aborted,
                    }))),
                    Err(error) => Err((task_bus_status(&error), Json(json!({ "error": error.to_string() })))),
                }
            }),
        )
        .with_state(local_server)
        .route_layer(middleware::from_fn(local_only));
    Router::new()
        .merge(mcp)
        .merge(local)
        .fallback(|| async { StatusCode::NOT_FOUND })
}

async fn run(cli: Cli) -> AppResult<()> {
    let root = cli
        .root
        .ok_or_else(|| io::Error::other("--root must be a non-empty existing directory"))?;
    if root.as_os_str().is_empty() || !root.is_dir() {
        return Err(io::Error::other("--root must be a non-empty existing directory").into());
    }
    if !matches!(cli.host.as_str(), "127.0.0.1" | "localhost") {
        return Err(io::Error::other("--host must be exactly 127.0.0.1 or localhost").into());
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .ok_or_else(|| io::Error::other("executable has no parent directory"))?
        .to_path_buf();
    let allowlist = match cli.allowlist {
        Some(path) => path,
        None => exe_dir.join("allowlist.toml"),
    };
    let key_file = match cli.key_file {
        Some(path) => path,
        None => exe_dir.join("secret.key"),
    };
    // Safe-by-default: shell_exec and delegate are on only when allowlist or CLI opts in.
    let tools = AgentTools::new(&root, allowlist)?;
    let allow_shell_exec = tools.allow_shell_exec() || cli.enable_shell_exec;
    let enable_delegate = tools.enable_delegate() || cli.enable_delegate;
    let tools = tools
        .with_shell_exec(allow_shell_exec)
        .with_delegate(enable_delegate)?;
    let tool_options = ToolOptions {
        allow_shell_exec,
        enable_delegate,
    };
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, cli.port)).await?;
    let address = listener.local_addr()?;
    let key = load_key(&key_file, cli.rotate_key)?;
    let shutdown = CancellationToken::new();
    let guard = ExecutionGuard::new();
    let router = app(
        McpServer::new(tools, guard.clone()),
        key,
        address.port(),
        shutdown.clone(),
    );
    eprintln!(
        "gemlatch listening on {address}; tools={}; shell_exec={}; delegate={}; stateless Streamable HTTP; private path redacted",
        tool_definitions_with_options(tool_options).len(),
        if allow_shell_exec {
            "enabled"
        } else {
            "disabled"
        },
        if enable_delegate {
            "enabled"
        } else {
            "disabled"
        },
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        guard.cancel_all();
        shutdown.cancel();
    })
    .await?;
    Ok(())
}

fn resolve_prompt(task_file: Option<PathBuf>, prompt: Option<String>) -> AppResult<String> {
    if let Some(path) = task_file {
        return Ok(fs::read_to_string(path)?);
    }
    if let Some(text) = prompt {
        return Ok(text);
    }
    Err(io::Error::other("either --task-file or --prompt must be provided").into())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Delegate(args)) => {
            let prompt = match resolve_prompt(args.task_file, args.prompt) {
                Ok(p) => p,
                Err(error) => {
                    eprintln!("gemlatch delegate: {error}");
                    std::process::exit(1);
                }
            };
            let mention = args
                .mention
                .or_else(|| std::env::var("GEMLATCH_MENTION").ok());
            let ui_mode = args
                .ui_mode
                .or_else(|| std::env::var("GEMLATCH_UI_MODE").ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let web_model = args
                .web_model
                .or_else(|| std::env::var("GEMLATCH_WEB_MODEL").ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let code = run_delegate(DelegateOptions {
                prompt,
                constraints: args.constraints,
                acceptance_criteria: args.acceptance_criteria,
                context_files: args.context_files,
                review_feedback: args.review_feedback,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode,
                web_model,
                continue_chat: args.continue_chat,
                force: args.force,
                timeout_sec: args.timeout_sec,
                approval_timeout_sec: args.approval_timeout_sec,
                nudge_once: !args.no_nudge,
                format: match args.format {
                    CliFormat::Json => OutputFormat::Json,
                    CliFormat::Markdown => OutputFormat::Markdown,
                },
                selectors_path: args.selectors,
            })
            .await;
            std::process::exit(code);
        }
        Some(Commands::Task { action }) => {
            let code = match action {
                TaskAction::ProbeCdp {
                    cdp_port,
                    selectors,
                } => run_probe_cdp(cdp_port, selectors.as_deref()).await,
                TaskAction::Status { port, task_id } => {
                    run_task_status(port, task_id.as_deref()).await
                }
                TaskAction::Cancel {
                    port,
                    task_id,
                    abort_inflight,
                } => run_task_cancel(port, &task_id, abort_inflight).await,
                TaskAction::Submit {
                    port,
                    task_file,
                    prompt,
                    constraints,
                    acceptance_criteria,
                    context_files,
                    review_feedback,
                    force,
                } => match resolve_prompt(task_file, prompt) {
                    Ok(p) => {
                        run_task_submit(
                            port,
                            &p,
                            constraints,
                            acceptance_criteria,
                            context_files,
                            review_feedback,
                            force,
                        )
                        .await
                    }
                    Err(error) => {
                        eprintln!("gemlatch task submit: {error}");
                        1
                    }
                },
            };
            std::process::exit(code);
        }
        None => {
            if let Err(error) = run(cli).await {
                eprintln!("gemlatch: {error}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn explicit_empty_root_reaches_exit_one_validation() {
        let cli = Cli::try_parse_from(["gemlatch", "--root", ""]).unwrap();
        assert!(cli.root.as_ref().unwrap().as_os_str().is_empty());
        assert!(run(cli).await.is_err());
    }

    #[test]
    fn key_is_256_bit_canonical_persistent_and_rotatable() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("secret.key");
        let first = load_key(&path, false).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(saved.trim().len(), 43);
        assert_eq!(URL_SAFE_NO_PAD.decode(saved.trim()).unwrap().len(), 32);
        assert!(load_key(&path, false).unwrap().matches(saved.trim()));
        assert!(!first.matches("wrong-key"));
        assert!(!first.matches(&format!("{}extra", saved.trim())));
        for index in 0..KEY_LENGTH {
            let mut different = first.0;
            different[index] = if different[index] == b'A' { b'B' } else { b'A' };
            assert!(!first.matches(std::str::from_utf8(&different).unwrap()));
        }
        let rotated = load_key(&path, true).unwrap();
        assert!(!rotated.matches(saved.trim()));
        assert!(
            load_key(&path, false)
                .unwrap()
                .matches(fs::read_to_string(&path).unwrap().trim())
        );
    }

    #[test]
    fn invalid_keys_fail_closed_without_overwriting() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("secret.key");
        for bad in [
            "",
            "password",
            &"!".repeat(43),
            &"A".repeat(44),
            &format!("{}B", "A".repeat(42)),
        ] {
            fs::write(&path, bad).unwrap();
            assert!(load_key(&path, false).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
        assert!(load_key(directory.path(), false).is_err());
    }

    #[test]
    fn local_ops_reject_even_empty_forwarding_headers_and_public_host() {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, "127.0.0.1:3007".parse().unwrap());
        assert!(local_headers(&headers));
        for name in [
            "CF-Connecting-IP",
            "X-Forwarded-For",
            "X-Real-IP",
            "Forwarded",
            "Origin",
        ] {
            let mut forwarded = headers.clone();
            forwarded.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                "".parse().unwrap(),
            );
            assert!(!local_headers(&forwarded));
        }
        headers.insert(HOST, "tunnel.example".parse().unwrap());
        assert!(!local_headers(&headers));
    }

    #[test]
    fn version_flag_outputs_package_version() {
        for flag in ["--version", "-V"] {
            let err = Cli::try_parse_from(["gemlatch", flag]).err().unwrap();
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
            let text = err.to_string();
            assert!(
                text.contains(env!("CARGO_PKG_VERSION")),
                "unexpected version output for {flag}: {text}"
            );
        }
    }
}

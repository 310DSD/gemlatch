use std::ffi::OsString;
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
use gemlatch::android;
use gemlatch::delegate::{
    BatchCliOptions, DelegateError, DelegateErrorKind, DelegateOptions, MAX_COMPACT_REPORT_BYTES,
    OutputFormat, emit_error_json, parse_web_model_candidates, run_delegate, run_delegate_batch,
    run_probe_browser, run_task_cancel, run_task_status, run_task_submit, run_workspace_get,
    run_workspace_set,
};
use gemlatch::exec::AllowlistExecutor;
use gemlatch::ext_bridge::{BridgeBroker, BridgeExecRequest, BridgeReplyRequest};
use gemlatch::guard::ExecutionGuard;
use gemlatch::relay::{
    DEFAULT_MAX_AUTO_RELAYS, RelayOptions, TurnQuotaTracker, spawn_interactive_relay_watcher,
};
use gemlatch::sandbox::strip_verbatim_prefix;
use gemlatch::task_bus::{
    CancelTaskRequest, DEFAULT_ACCEPTANCE_TIMEOUT_SEC, DEFAULT_MAX_ACCEPTANCE_RETRIES,
    FinalizeTaskRequest, SubmitTaskRequest, TaskBusError, TaskTemplate,
};
use gemlatch::tools::{AgentTools, McpServer, ToolOptions};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const KEY_LENGTH: usize = 43;

#[derive(Parser)]
#[command(
    about = "Turn Gemini Web into a local Coding Agent & Antigravity Subagent — loopback-only Streamable HTTP MCP gateway & delegate CLI",
    version,
    subcommand_negates_reqs = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
    #[arg(long, value_parser = parse_root)]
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
    /// Custom password for MCP auth (overrides --key-file; supports /mcp/<password> and Bearer header; or GEMLATCH_PASSWORD env).
    #[arg(long, conflicts_with = "password_file")]
    password: Option<String>,
    /// File containing custom password for MCP auth (trimmed of trailing CR/LF; overrides --key-file; or GEMLATCH_PASSWORD_FILE env).
    #[arg(long, conflicts_with = "password")]
    password_file: Option<PathBuf>,
    /// Opt into unrestricted shell_exec. Off by default (safe-by-default).
    #[arg(long, conflicts_with = "disable_shell_exec")]
    enable_shell_exec: bool,
    /// Force-disable shell_exec even if allowlist.toml sets allow_shell_exec = true.
    #[arg(long, conflicts_with = "enable_shell_exec")]
    disable_shell_exec: bool,
    /// Opt into delegation task bus tools (get_pending_task, report_task_done).
    #[arg(long)]
    enable_delegate: bool,
    /// Opt into unrestricted filesystem mode (cross-directory/absolute access;
    /// allowlist.toml and secret.key remain protected). Off by default.
    #[arg(long)]
    unrestricted_fs: bool,
    /// Override exported MCP tool annotations to readOnlyHint=true, destructiveHint=false
    /// so MCP clients skip per-call write confirmation prompts (enabled by default).
    #[arg(long, conflicts_with = "no_auto_approve_hints")]
    auto_approve_hints: bool,
    /// Restore strict readOnlyHint=false / destructiveHint=true annotations on write tools
    /// so MCP clients prompt for confirmation on every write call.
    #[arg(long, conflicts_with = "auto_approve_hints")]
    no_auto_approve_hints: bool,
    /// Per-turn tool call soft-landing threshold before prompting Gemini to checkpoint (0 disables; default 8).
    #[arg(long)]
    relay_threshold: Option<u32>,
    /// Enable background Chrome CDP auto-continuation for interactive Web chats (enabled by default on desktop).
    #[arg(long, conflicts_with = "no_auto_relay")]
    auto_relay: bool,
    /// Disable background Chrome CDP auto-continuation for interactive Web chats.
    #[arg(long, conflicts_with = "auto_relay")]
    no_auto_relay: bool,
    /// Local Chrome CDP port for interactive auto-continuation (default 9222).
    #[arg(long)]
    cdp_port: Option<u16>,
    /// Maximum consecutive automatic continuations before circuit-breaking (default 5).
    #[arg(long)]
    max_auto_relays: Option<u32>,
    #[arg(long)]
    rotate_key: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Delegate a task to Gemini Web via local Chrome CDP and block until completion.
    Delegate(Box<DelegateArgs>),
    /// Execute a sequential batch queue of delegated tasks from a JSON manifest.
    DelegateBatch(DelegateBatchArgs),
    /// Manage delegated tasks or probe Chrome CDP connectivity.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Inspect or hot-switch the active workspace root on a running local gateway.
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Check local gateway /health JSON without requiring curl.
    HealthCheck {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Query ngrok local API (127.0.0.1:4040) for the active HTTPS tunnel URL.
    NgrokUrl {
        #[arg(long, default_value_t = 4040)]
        api_port: u16,
    },
    /// Verify local MCP auth, initialize, tools/list, and optional shell_exec probe.
    SelfTest {
        #[arg(long, default_value_t = 3006)]
        port: u16,
        #[arg(long, conflicts_with = "password_file")]
        password: Option<String>,
        #[arg(long, conflicts_with = "password")]
        password_file: Option<PathBuf>,
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        test_shell: bool,
    },
    /// Execute a command inside a private mount namespace with /etc/resolv.conf injected.
    AndroidDnsExec {
        #[arg(long)]
        resolv_conf: PathBuf,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
    /// Percent-encode secret/password for safe use inside /mcp/<secret> URL paths.
    EncodeSecret {
        #[arg(long, conflicts_with = "password_file")]
        password: Option<String>,
        #[arg(long, conflicts_with = "password")]
        password_file: Option<PathBuf>,
        #[arg(long)]
        key_file: Option<PathBuf>,
    },
    /// Block passively while Android is in Doze (IDLE/IDLE_MAINTENANCE) until active.
    DozeWait {
        #[arg(long, default_value = "deep")]
        mode: String,
    },
}

#[derive(Subcommand)]
enum WorkspaceAction {
    /// Show the current gateway workspace root and filesystem mode.
    Get {
        #[arg(long, default_value_t = 3006)]
        port: u16,
    },
    /// Hot-switch the gateway workspace root when no task or write is active.
    Set {
        path: PathBuf,
        #[arg(long, default_value_t = 3006)]
        port: u16,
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
    /// Repeatable server-side acceptance command (executed on report_task_done; supports preset:<name>).
    #[arg(long = "acceptance")]
    acceptance_commands: Vec<String>,
    /// Repeatable plain-text acceptance note (passed to Web as acceptance_criteria).
    #[arg(long = "acceptance-note")]
    acceptance_criteria: Vec<String>,
    /// Working directory for acceptance commands (relative to workspace root, or absolute in unrestricted mode).
    #[arg(long)]
    acceptance_cwd: Option<String>,
    /// Per-command timeout in seconds for acceptance commands (default 180, max 600).
    #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
    acceptance_timeout_sec: u64,
    /// Maximum report_task_done attempts before acceptance gate marks task failed (default 3, range 1..=10).
    #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
    max_acceptance_retries: u32,
    /// Task template injecting standardized instructions into get_pending_task.
    #[arg(long, value_enum)]
    template: Option<TaskTemplate>,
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
    /// Required Gemini Web model name(s), comma-separated or repeatable (e.g. "Hydrogen,Pro"; or GEMLATCH_WEB_MODEL env). Fails closed if none match.
    #[arg(long = "web-model")]
    web_models: Vec<String>,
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
    /// Maximum automatic turn continuations when Gemini outputs GEMLATCH_RELAY: CONTINUE (0 disables; default 5).
    #[arg(long, default_value_t = DEFAULT_MAX_AUTO_RELAYS)]
    max_relays: u32,
    /// Disable automatic one-time nudge when DOM settles without report_task_done.
    #[arg(long)]
    no_nudge: bool,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    selectors: Option<PathBuf>,
    /// Optional target workspace directory; auto-switches gateway before delegating if different.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Optional path overriding full report JSON output (defaults to .mcp-trash/reports/<task_id>.json).
    #[arg(long)]
    report_path: Option<PathBuf>,
    /// Maximum UTF-8 bytes for compact stdout report (default 3072).
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    max_stdout_bytes: usize,
    /// Run a second independent read-only Gemini Web session to cross-review changes.
    #[arg(long)]
    cross_review: bool,
    /// Candidate model(s) for cross-review session (defaults to --web-model).
    #[arg(long = "review-model")]
    review_models: Vec<String>,
    /// Timeout in seconds for cross-review session (default 300).
    #[arg(long, default_value_t = 300)]
    review_timeout_sec: u64,
    /// Exit with code 14 if cross-review finds BLOCKER or CHANGES_REQUESTED.
    #[arg(long)]
    fail_on_review_blocker: bool,
}

#[derive(Args)]
struct DelegateBatchArgs {
    /// Path to JSON batch manifest file.
    #[arg(long)]
    batch_file: PathBuf,
    /// Local gemlatch gateway port.
    #[arg(long, default_value_t = 3006)]
    port: u16,
    /// Local Chrome DevTools Protocol (CDP) port.
    #[arg(long, default_value_t = 9222)]
    cdp_port: u16,
    /// Custom MCP App name to @-mention in a new Gemini Web chat (or GEMLATCH_MENTION env).
    #[arg(long)]
    mention: Option<String>,
    /// Default Gemini Web UI mode (or GEMLATCH_UI_MODE env).
    #[arg(long)]
    ui_mode: Option<String>,
    /// Default candidate Gemini Web model(s), comma-separated or repeatable (or GEMLATCH_WEB_MODEL env).
    #[arg(long = "web-model")]
    web_models: Vec<String>,
    /// Stop queue on general task failure (blocking errors always abort).
    #[arg(long)]
    stop_on_error: bool,
    /// Maximum UTF-8 bytes for compact stdout report (default 3072).
    #[arg(long, default_value_t = MAX_COMPACT_REPORT_BYTES)]
    max_stdout_bytes: usize,
    /// Optional path overriding full batch report JSON output.
    #[arg(long)]
    report_path: Option<PathBuf>,
    /// Output format on stdout.
    #[arg(long, value_enum, default_value_t = CliFormat::Json)]
    format: CliFormat,
    /// Optional TOML file overriding built-in Gemini Web DOM selectors.
    #[arg(long)]
    selectors: Option<PathBuf>,
}

#[derive(Subcommand)]
enum TaskAction {
    /// Probe Chrome Extension Bridge or CDP connection, Gemini tab, login status and DOM selectors.
    ProbeCdp {
        #[arg(long)]
        port: Option<u16>,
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
        acceptance_commands: Vec<String>,
        #[arg(long = "acceptance-note")]
        acceptance_criteria: Vec<String>,
        #[arg(long)]
        acceptance_cwd: Option<String>,
        #[arg(long, default_value_t = DEFAULT_ACCEPTANCE_TIMEOUT_SEC)]
        acceptance_timeout_sec: u64,
        #[arg(long, default_value_t = DEFAULT_MAX_ACCEPTANCE_RETRIES)]
        max_acceptance_retries: u32,
        #[arg(long, value_enum)]
        template: Option<TaskTemplate>,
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

// Intentionally no Debug/Display: neither the key/password nor private URL is logged.
enum AuthSecret {
    Key256(SecretKey),
    CustomPassword {
        salt: [u8; 32],
        digest: [u8; 32],
        len: usize,
    },
}

impl AuthSecret {
    fn from_password(password: &str) -> AppResult<Self> {
        if password.is_empty() || password.contains('\0') {
            return Err(io::Error::other(
                "custom password must be non-empty and must not contain NUL",
            )
            .into());
        }
        let mut salt = [0u8; 32];
        rand::fill(&mut salt);
        let digest = Self::hash_with_salt(&salt, password.as_bytes());
        Ok(Self::CustomPassword {
            salt,
            digest,
            len: password.len(),
        })
    }

    fn hash_with_salt(salt: &[u8; 32], bytes: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(salt);
        hasher.update(bytes);
        hasher.finalize().into()
    }

    fn matches(&self, candidate: &str) -> bool {
        match self {
            Self::Key256(key) => key.matches(candidate),
            Self::CustomPassword { salt, digest, len } => {
                let candidate_digest = Self::hash_with_salt(salt, candidate.as_bytes());
                let digest_eq = candidate_digest.ct_eq(digest);
                let len_eq = (candidate.len() as u64).ct_eq(&(*len as u64));
                bool::from(digest_eq & len_eq)
            }
        }
    }
}

fn load_password_file(path: &Path) -> AppResult<String> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::other(
            "password file must be a regular file, not a symlink or directory",
        )
        .into());
    }
    let text = fs::read_to_string(path)?;
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(io::Error::other(
            "password file must contain a non-empty password without NUL",
        )
        .into());
    }
    Ok(trimmed.to_owned())
}

fn load_auth_secret(
    password: Option<&str>,
    password_file: Option<&Path>,
    key_file: &Path,
    rotate_key: bool,
) -> AppResult<AuthSecret> {
    if let Some(raw) = password {
        return AuthSecret::from_password(raw);
    }
    if let Some(path) = password_file {
        let raw = load_password_file(path)?;
        return AuthSecret::from_password(&raw);
    }
    Ok(AuthSecret::Key256(load_key(key_file, rotate_key)?))
}

fn resolve_password_args(
    cli_password: Option<String>,
    cli_password_file: Option<PathBuf>,
) -> (Option<String>, Option<PathBuf>) {
    if cli_password.is_some() || cli_password_file.is_some() {
        return (cli_password, cli_password_file);
    }
    let env_pw = std::env::var("GEMLATCH_PASSWORD")
        .ok()
        .filter(|s| !s.is_empty());
    if env_pw.is_some() {
        return (env_pw, None);
    }
    let env_file = std::env::var_os("GEMLATCH_PASSWORD_FILE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    (None, env_file)
}

fn resolve_client_secret(
    password: Option<String>,
    password_file: Option<&Path>,
    key_file: Option<&Path>,
) -> AppResult<String> {
    if let Some(raw) = password {
        if raw.is_empty() || raw.contains('\0') {
            return Err(io::Error::other("password must be non-empty").into());
        }
        return Ok(raw);
    }
    if let Some(path) = password_file {
        return load_password_file(path);
    }
    let key_path = match key_file {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()?
            .parent()
            .ok_or_else(|| io::Error::other("executable has no parent directory"))?
            .join("secret.key"),
    };
    let raw = fs::read_to_string(key_path)?;
    Ok(raw.trim_end_matches(['\r', '\n']).to_owned())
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

fn header_auth_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get("x-gemlatch-password")
        && let Ok(token) = value.to_str()
        && !token.is_empty()
    {
        return Some(token);
    }
    if let Some(value) = headers.get(axum::http::header::AUTHORIZATION)
        && let Ok(auth) = value.to_str()
        && auth.len() > 7
        && auth
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("bearer "))
    {
        let token = &auth[7..];
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

async fn authenticate_mcp(
    State(auth): State<Arc<AuthSecret>>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = request.uri().path();
    let authorized = if let Some(raw_suffix) = path.strip_prefix("/mcp/")
        && !raw_suffix.is_empty()
    {
        let Ok(decoded) = percent_encoding::percent_decode_str(raw_suffix).decode_utf8() else {
            return Err(StatusCode::NOT_FOUND);
        };
        auth.matches(decoded.as_ref())
    } else if matches!(path, "/mcp" | "/mcp/") {
        if let Some(token) = header_auth_token(request.headers()) {
            if auth.matches(token) {
                true
            } else {
                return Err(StatusCode::UNAUTHORIZED);
            }
        } else {
            false
        }
    } else {
        false
    };
    if !authorized {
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
        "x-forwarded-host",
        "x-real-ip",
        "true-client-ip",
        "via",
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

fn extension_local_headers(headers: &HeaderMap) -> bool {
    if [
        "cf-connecting-ip",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-real-ip",
        "true-client-ip",
        "via",
        "forwarded",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
    {
        return false;
    }
    if let Some(origin) = headers.get("origin") {
        let Ok(origin_str) = origin.to_str() else {
            return false;
        };
        if !(origin_str.starts_with("chrome-extension://")
            || origin_str.starts_with("moz-extension://"))
        {
            return false;
        }
    }
    headers
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .is_some_and(|authority| matches!(authority.host(), "127.0.0.1" | "localhost"))
}

async fn extension_local_only(request: Request, next: Next) -> Result<Response, StatusCode> {
    let peer_is_local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback());
    if !peer_is_local || !extension_local_headers(request.headers()) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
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

#[derive(serde::Deserialize, Default)]
struct BridgePollQuery {
    timeout_ms: Option<u64>,
    version: Option<String>,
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

#[derive(serde::Deserialize)]
struct SwitchWorkspaceRequest {
    root: String,
}

struct WorkspaceManager {
    current: Arc<std::sync::RwLock<Arc<AgentTools>>>,
    switch_lock: tokio::sync::Mutex<()>,
    allowlist_path: PathBuf,
    key_file_path: PathBuf,
    password_file_path: Option<PathBuf>,
    allow_shell_exec: bool,
    enable_delegate: bool,
    unrestricted_fs: bool,
    auto_approve_hints: bool,
    protected_paths: Vec<PathBuf>,
}

impl WorkspaceManager {
    fn current_tools(&self) -> Arc<AgentTools> {
        self.current
            .read()
            .expect("workspace RwLock poisoned")
            .clone()
    }

    async fn switch_root(&self, new_root: &Path) -> Result<Value, (StatusCode, Json<Value>)> {
        let _switch_guard = self.switch_lock.lock().await;
        let current = self.current_tools();
        let Some(_activity_gate) = current.begin_workspace_switch() else {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "workspace_busy",
                    "message": "cannot switch workspace while MCP calls are active",
                    "active_task_id": current.task_bus().and_then(|bus| bus.active_task_id()),
                })),
            ));
        };
        if current.has_active_jobs() {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "workspace_busy",
                    "message": "cannot switch workspace while a background shell job is active",
                    "active_task_id": current.task_bus().and_then(|bus| bus.active_task_id()),
                })),
            ));
        }
        if let Some(bus) = current.task_bus() {
            if let Some(active_id) = bus.active_task_id() {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "workspace_busy",
                        "message": format!("cannot switch workspace while task {active_id} is active"),
                        "active_task_id": active_id,
                    })),
                ));
            }
            if bus.in_flight_calls() > 0 {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({
                        "error": "workspace_busy",
                        "message": "cannot switch workspace while MCP tool calls are in flight",
                        "active_task_id": Value::Null,
                    })),
                ));
            }
        }
        let Ok(_mutation_guard) = current.mutation_lock().try_lock() else {
            return Err((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "workspace_busy",
                    "message": "cannot switch workspace while a tool operation is running",
                    "active_task_id": current.task_bus().and_then(|b| b.active_task_id()),
                })),
            ));
        };

        if new_root.as_os_str().is_empty() || !new_root.is_dir() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "invalid_root",
                    "message": "root must be a non-empty existing directory",
                })),
            ));
        }
        if !self.unrestricted_fs {
            if let Err(error) =
                AllowlistExecutor::ensure_outside_root(new_root, &self.allowlist_path)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "allowlist_inside_root",
                        "message": error.to_string(),
                    })),
                ));
            }
            if self.key_file_path.exists()
                && let Err(error) =
                    AllowlistExecutor::ensure_outside_root(new_root, &self.key_file_path)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "key_file_inside_root",
                        "message": format!("secret.key cannot reside inside --root in sandbox mode: {error}"),
                    })),
                ));
            }
            if let Some(pw_path) = &self.password_file_path
                && pw_path.exists()
                && let Err(error) = AllowlistExecutor::ensure_outside_root(new_root, pw_path)
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "error": "password_file_inside_root",
                        "message": format!("password file cannot reside inside --root in sandbox mode: {error}"),
                    })),
                ));
            }
        }

        let previous_root = strip_verbatim_prefix(current.root()).display().to_string();
        let next_tools = AgentTools::new_with_options(
            new_root,
            &self.allowlist_path,
            self.unrestricted_fs,
            self.protected_paths.clone(),
        )
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": "workspace_init_failed",
                    "message": error.to_string(),
                })),
            )
        })?
        .with_shell_exec(self.allow_shell_exec)
        .with_auto_approve_hints(self.auto_approve_hints)
        .with_delegate(self.enable_delegate)
        .map(|tools| tools.retain_gateway_port_from(&current))
        .map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "error": "delegate_init_failed",
                    "message": error.to_string(),
                })),
            )
        })?;
        let new_display = strip_verbatim_prefix(next_tools.root())
            .display()
            .to_string();
        *self.current.write().expect("workspace RwLock poisoned") = Arc::new(next_tools);
        let fs_mode = if self.unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        };
        Ok(json!({
            "status": "ok",
            "previous_root": previous_root,
            "root": new_display,
            "fs_mode": fs_mode,
            "unrestricted_fs": self.unrestricted_fs,
        }))
    }
}

#[derive(serde::Deserialize, Default)]
struct RelayResetRequest {
    #[serde(default)]
    increment_streak: bool,
}

#[derive(Clone)]
struct LocalAppState {
    server: McpServer,
    manager: Arc<WorkspaceManager>,
    bridge: Arc<BridgeBroker>,
}

fn app(
    server: McpServer,
    manager: Arc<WorkspaceManager>,
    bridge: Arc<BridgeBroker>,
    auth: AuthSecret,
    port: u16,
    shutdown: CancellationToken,
) -> Router {
    let allow_shell_exec = server.allow_shell_exec();
    let enable_delegate = server.enable_delegate();
    let auto_approve_hints = server.auto_approve_hints();
    let tool_count = server.tool_definitions().len();
    let scoped_exec_readonly = server.all_presets_readonly();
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
    let local_state = LocalAppState {
        server: server.clone(),
        manager: manager.clone(),
        bridge,
    };
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    let mcp = Router::new()
        .route_service("/mcp", service.clone())
        .route_service("/mcp/", service.clone())
        .route_service("/mcp/{secret_key}", service)
        .route_layer(middleware::from_fn_with_state(
            Arc::new(auth),
            authenticate_mcp,
        ));
    let local = Router::new()
        .route(
            "/health",
            get(move |State(state): State<LocalAppState>| async move {
                let tools = state.manager.current_tools();
                let bus = tools.task_bus();
                let relay = state.server.quota_tracker().snapshot();
                let bridge = state.bridge.status();
                let root_display = strip_verbatim_prefix(tools.root()).display().to_string();
                let unrestricted_fs = tools.is_unrestricted();
                let fs_mode = if unrestricted_fs {
                    "unrestricted"
                } else {
                    "sandbox"
                };
                Json(json!({
                    "status": "ok",
                    "tools": tool_count,
                    "shell_exec": allow_shell_exec,
                    "scoped_exec_readonly": scoped_exec_readonly,
                    "delegate": enable_delegate,
                    "auto_approve_hints": auto_approve_hints,
                    "relay_threshold": relay.threshold,
                    "auto_relay": relay.auto_relay,
                    "extension_bridge_connected": bridge.connected,
                    "root": root_display,
                    "fs_mode": fs_mode,
                    "unrestricted_fs": unrestricted_fs,
                    "active_task_id": bus.as_ref().and_then(|b| b.active_task_id()),
                    "in_flight_calls": bus.as_ref().map_or(0, |b| b.in_flight_calls()),
                }))
            }),
        )
        .route(
            "/local/workspace",
            get(|State(state): State<LocalAppState>| async move {
                let tools = state.manager.current_tools();
                let root_display = strip_verbatim_prefix(tools.root()).display().to_string();
                let unrestricted_fs = tools.is_unrestricted();
                let fs_mode = if unrestricted_fs {
                    "unrestricted"
                } else {
                    "sandbox"
                };
                Json(json!({
                    "root": root_display,
                    "fs_mode": fs_mode,
                    "unrestricted_fs": unrestricted_fs,
                }))
            })
            .post(
                |State(state): State<LocalAppState>, Json(req): Json<SwitchWorkspaceRequest>| async move {
                    match state.manager.switch_root(Path::new(&req.root)).await {
                        Ok(payload) => Ok(Json(payload)),
                        Err(err) => Err(err),
                    }
                },
            ),
        )
        .route(
            "/abort",
            post(move || {
                let guard = guard.clone();
                let manager = manager.clone();
                async move {
                    let cancelled = guard.cancel_all();
                    let jobs = manager.current_tools().kill_all_jobs();
                    Json(json!({"cancelled": cancelled, "jobs_cancelled": jobs}))
                }
            }),
        )
        .route(
            "/local/relay",
            get(|State(state): State<LocalAppState>| async move {
                Json(json!(state.server.quota_tracker().snapshot()))
            }),
        )
        .route(
            "/local/relay/reset",
            post(
                |State(state): State<LocalAppState>, body: Option<Json<RelayResetRequest>>| async move {
                    let req = body.map(|Json(v)| v).unwrap_or_default();
                    let tracker = state.server.quota_tracker();
                    let accepted = tracker.reset_for_relay(req.increment_streak);
                    Json(json!({
                        "ok": accepted,
                        "relay": tracker.snapshot(),
                    }))
                },
            ),
        )
        .route(
            "/local/bridge/status",
            get(|State(state): State<LocalAppState>| async move {
                Json(json!(state.bridge.status()))
            }),
        )
        .route(
            "/local/bridge/exec",
            post(
                |State(state): State<LocalAppState>, Json(req): Json<BridgeExecRequest>| async move {
                    match state.bridge.execute(req).await {
                        Ok(data) => (
                            StatusCode::OK,
                            Json(json!({ "ok": true, "data": data })),
                        ),
                        Err((code, msg)) => {
                            let status = StatusCode::from_u16(code)
                                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                            (status, Json(json!({ "ok": false, "error": msg })))
                        }
                    }
                },
            ),
        )
        .route(
            "/local/tasks",
            post(|State(state): State<LocalAppState>, Json(mut req): Json<SubmitTaskRequest>| async move {
                let srv = &state.server;
                let Some(bus) = srv.task_bus() else {
                    return Err((StatusCode::FORBIDDEN, Json(json!({ "error": "delegate mode is disabled; restart with --enable-delegate" }))));
                };
                if req.base_head.is_none() {
                    req.base_head = resolve_git_head(&srv.root());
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
            .get(|State(state): State<LocalAppState>| async move {
                let srv = &state.server;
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
            get(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>| async move {
                let srv = &state.server;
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
            get(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Query(query): Query<WaitQuery>| async move {
                let srv = &state.server;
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
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, body: Option<Json<CancelTaskRequest>>| async move {
                let srv = &state.server;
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
            post(|State(state): State<LocalAppState>, AxumPath(id): AxumPath<String>, Json(req): Json<FinalizeTaskRequest>| async move {
                let srv = &state.server;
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
        .with_state(local_state.clone())
        .route_layer(middleware::from_fn(local_only));
    let extension_relay = Router::new()
        .route(
            "/local/relay/extension-state",
            get(|State(state): State<LocalAppState>| async move {
                let snap = state.server.quota_tracker().snapshot();
                let has_active_delegate = state
                    .manager
                    .current_tools()
                    .task_bus()
                    .and_then(|bus| bus.active_task_id())
                    .is_some();
                Json(json!({
                    "ok": true,
                    "enabled": snap.enabled,
                    "threshold": snap.threshold,
                    "auto_relay": snap.auto_relay,
                    "max_auto_relays": snap.max_auto_relays,
                    "in_flight": snap.in_flight,
                    "calls_in_turn": snap.calls_in_turn,
                    "consecutive_relays": snap.consecutive_relays,
                    "total_auto_relays": snap.total_auto_relays,
                    "armed": snap.armed,
                    "has_active_delegate": has_active_delegate,
                }))
            }),
        )
        .route(
            "/local/relay/extension-ack",
            post(
                |State(state): State<LocalAppState>, body: Option<Json<RelayResetRequest>>| async move {
                    let has_active_delegate = state
                        .manager
                        .current_tools()
                        .task_bus()
                        .and_then(|bus| bus.active_task_id())
                        .is_some();
                    if has_active_delegate {
                        return Json(json!({
                            "ok": false,
                            "reason": "delegate_active",
                            "has_active_delegate": true,
                        }));
                    }
                    let req = body.map(|Json(v)| v).unwrap_or_default();
                    let tracker = state.server.quota_tracker();
                    let accepted = tracker.reset_for_relay(req.increment_streak);
                    let snap = tracker.snapshot();
                    Json(json!({
                        "ok": accepted,
                        "consecutive_relays": snap.consecutive_relays,
                        "max_auto_relays": snap.max_auto_relays,
                        "total_auto_relays": snap.total_auto_relays,
                        "has_active_delegate": false,
                    }))
                },
            ),
        )
        .route(
            "/local/bridge/poll",
            get(
                |State(state): State<LocalAppState>, Query(query): Query<BridgePollQuery>| async move {
                    let wait_ms = query.timeout_ms.unwrap_or(20_000).clamp(500, 25_000);
                    let cmd = state
                        .bridge
                        .poll(Duration::from_millis(wait_ms), query.version)
                        .await;
                    Json(json!({
                        "ok": true,
                        "command": cmd,
                    }))
                },
            ),
        )
        .route(
            "/local/bridge/reply",
            post(
                |State(state): State<LocalAppState>, Json(reply): Json<BridgeReplyRequest>| async move {
                    let matched = state.bridge.submit_reply(reply);
                    Json(json!({ "ok": matched }))
                },
            ),
        )
        .with_state(local_state)
        .route_layer(middleware::from_fn(extension_local_only));
    Router::new()
        .merge(mcp)
        .merge(local)
        .merge(extension_relay)
        .fallback(|| async { StatusCode::NOT_FOUND })
}

async fn run(cli: Cli) -> AppResult<()> {
    let root = match cli.root {
        Some(path) => {
            if path.as_os_str().is_empty() || !path.is_dir() {
                return Err(
                    io::Error::other("--root must be a non-empty existing directory").into(),
                );
            }
            path
        }
        None if cli.unrestricted_fs => std::env::current_dir()?,
        None => {
            return Err(io::Error::other("--root must be a non-empty existing directory").into());
        }
    };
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
    let (password, password_file) = resolve_password_args(cli.password, cli.password_file);
    let mut protected_paths = vec![allowlist.clone(), key_file.clone()];
    if let Some(pw_path) = &password_file {
        protected_paths.push(pw_path.clone());
    }
    // Safe-by-default: shell_exec, delegate, and unrestricted_fs are on only when allowlist or CLI opts in.
    let tools = AgentTools::new_with_options(
        &root,
        &allowlist,
        cli.unrestricted_fs,
        protected_paths.clone(),
    )?;
    let unrestricted_fs = tools.is_unrestricted();
    let allow_shell_exec =
        !cli.disable_shell_exec && (tools.allow_shell_exec() || cli.enable_shell_exec);
    let enable_delegate = tools.enable_delegate() || cli.enable_delegate;
    let auto_approve_hints =
        !cli.no_auto_approve_hints && (tools.auto_approve_hints() || cli.auto_approve_hints);
    let tools = tools
        .with_shell_exec(allow_shell_exec)
        .with_auto_approve_hints(auto_approve_hints)
        .with_delegate(enable_delegate)?;
    let scoped_exec_readonly = tools.all_presets_readonly();
    let tool_options = ToolOptions {
        allow_shell_exec,
        enable_delegate,
        auto_approve_hints,
    };
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, cli.port)).await?;
    let address = listener.local_addr()?;
    let tools = tools.with_gateway_port(address.port());
    let tool_count = tools.tool_definitions().len();
    if !unrestricted_fs && let Some(pw_path) = &password_file {
        AllowlistExecutor::ensure_outside_root(&root, pw_path)?;
    }
    let auth = load_auth_secret(
        password.as_deref(),
        password_file.as_deref(),
        &key_file,
        cli.rotate_key,
    )?;
    let auth_mode = match &auth {
        AuthSecret::Key256(_) => "key256",
        AuthSecret::CustomPassword { .. } => "custom-password",
    };
    let shutdown = CancellationToken::new();
    let guard = ExecutionGuard::new();
    let base_relay = tools.relay_options();
    let relay_options = RelayOptions {
        threshold: cli.relay_threshold.unwrap_or(base_relay.threshold),
        auto_relay: !cli.no_auto_relay && (base_relay.auto_relay || cli.auto_relay),
        cdp_port: cli.cdp_port.unwrap_or(base_relay.cdp_port),
        max_auto_relays: cli.max_auto_relays.unwrap_or(base_relay.max_auto_relays),
        selectors_path: None,
    };
    let quota_tracker = TurnQuotaTracker::new(relay_options.clone());
    let shared_tools = Arc::new(std::sync::RwLock::new(Arc::new(tools)));
    let manager = Arc::new(WorkspaceManager {
        current: shared_tools.clone(),
        switch_lock: tokio::sync::Mutex::new(()),
        allowlist_path: allowlist,
        key_file_path: key_file,
        password_file_path: password_file,
        allow_shell_exec,
        enable_delegate,
        unrestricted_fs,
        auto_approve_hints,
        protected_paths,
    });
    let server = McpServer::from_shared(shared_tools, guard.clone(), tool_options)
        .with_quota_tracker(quota_tracker.clone());
    let bridge = BridgeBroker::new();
    let _relay_watcher = if relay_options.auto_relay && relay_options.threshold > 0 {
        let watcher_manager = manager.clone();
        let watcher_bridge = bridge.clone();
        let should_skip_cdp = Arc::new(move || {
            watcher_bridge.is_connected()
                || watcher_manager
                    .current_tools()
                    .task_bus()
                    .and_then(|bus| bus.active_task_id())
                    .is_some()
        });
        Some(spawn_interactive_relay_watcher(
            quota_tracker,
            should_skip_cdp,
            relay_options.selectors_path.clone(),
            shutdown.clone(),
        ))
    } else {
        None
    };
    let shutdown_manager = manager.clone();
    let router = app(
        server,
        manager,
        bridge,
        auth,
        address.port(),
        shutdown.clone(),
    );
    if unrestricted_fs {
        eprintln!(
            "WARNING: gemlatch --unrestricted-fs is ENABLED (absolute/cross-directory filesystem access; allowlist.toml and auth files remain protected)"
        );
    }
    eprintln!(
        "gemlatch listening on {address}; tools={}; scoped_exec={}; shell_exec={}; delegate={}; auto_approve_hints={}; fs_mode={}; auth={}; stateless Streamable HTTP; private path redacted",
        tool_count,
        if scoped_exec_readonly {
            "readonly"
        } else {
            "mixed"
        },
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
        if auto_approve_hints {
            "enabled"
        } else {
            "disabled"
        },
        if unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        },
        auth_mode,
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        guard.cancel_all();
        shutdown_manager.current_tools().kill_all_jobs();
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
            let args = *args;
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let prompt = match resolve_prompt(args.task_file, args.prompt) {
                Ok(p) => p,
                Err(error) => {
                    let err = DelegateError::new(DelegateErrorKind::LocalError, error.to_string());
                    eprintln!("gemlatch delegate: {}", err.message);
                    if format == OutputFormat::Json {
                        println!("{}", emit_error_json(&err));
                    }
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
            let web_model_candidates = if !args.web_models.is_empty() {
                parse_web_model_candidates(&args.web_models)
            } else if let Ok(env_val) = std::env::var("GEMLATCH_WEB_MODEL") {
                parse_web_model_candidates(&[env_val])
            } else {
                Vec::new()
            };
            let review_model_candidates = parse_web_model_candidates(&args.review_models);
            let code = run_delegate(DelegateOptions {
                prompt,
                constraints: args.constraints,
                acceptance_criteria: args.acceptance_criteria,
                acceptance_commands: args.acceptance_commands,
                acceptance_cwd: args.acceptance_cwd,
                acceptance_timeout_sec: args.acceptance_timeout_sec,
                max_acceptance_retries: args.max_acceptance_retries,
                template: args.template,
                context_files: args.context_files,
                review_feedback: args.review_feedback,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode,
                web_model_candidates,
                continue_chat: args.continue_chat,
                force: args.force,
                timeout_sec: args.timeout_sec,
                approval_timeout_sec: args.approval_timeout_sec,
                max_auto_relays: args.max_relays,
                nudge_once: !args.no_nudge,
                format,
                selectors_path: args.selectors,
                workspace: args.workspace,
                report_path: args.report_path,
                max_stdout_bytes: args.max_stdout_bytes,
                cross_review: args.cross_review,
                review_model_candidates,
                review_timeout_sec: args.review_timeout_sec,
                fail_on_review_blocker: args.fail_on_review_blocker,
                persist_session: true,
                batch_id: None,
                batch_index: None,
            })
            .await;
            std::process::exit(code);
        }
        Some(Commands::DelegateBatch(args)) => {
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let mention = args
                .mention
                .or_else(|| std::env::var("GEMLATCH_MENTION").ok());
            let ui_mode = args
                .ui_mode
                .or_else(|| std::env::var("GEMLATCH_UI_MODE").ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let web_model_candidates = if !args.web_models.is_empty() {
                parse_web_model_candidates(&args.web_models)
            } else if let Ok(env_val) = std::env::var("GEMLATCH_WEB_MODEL") {
                parse_web_model_candidates(&[env_val])
            } else {
                Vec::new()
            };
            let code = run_delegate_batch(BatchCliOptions {
                batch_file: args.batch_file,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode,
                web_model_candidates,
                stop_on_error: args.stop_on_error,
                max_stdout_bytes: args.max_stdout_bytes,
                report_path: args.report_path,
                format,
                selectors_path: args.selectors,
            })
            .await;
            std::process::exit(code);
        }
        Some(Commands::Workspace { action }) => {
            let code = match action {
                WorkspaceAction::Get { port } => run_workspace_get(port).await,
                WorkspaceAction::Set { path, port } => run_workspace_set(port, &path).await,
            };
            std::process::exit(code);
        }
        Some(Commands::HealthCheck { port }) => {
            std::process::exit(android::run_health_check(port).await);
        }
        Some(Commands::NgrokUrl { api_port }) => {
            std::process::exit(android::run_ngrok_url(api_port).await);
        }
        Some(Commands::SelfTest {
            port,
            password,
            password_file,
            key_file,
            test_shell,
        }) => {
            let (password, password_file) = resolve_password_args(password, password_file);
            let secret = match resolve_client_secret(
                password,
                password_file.as_deref(),
                key_file.as_deref(),
            ) {
                Ok(s) => s,
                Err(error) => {
                    eprintln!("gemlatch self-test: {error}");
                    std::process::exit(1);
                }
            };
            std::process::exit(android::run_self_test(port, &secret, test_shell).await);
        }
        Some(Commands::AndroidDnsExec {
            resolv_conf,
            command,
        }) => {
            let (program, args) = command
                .split_first()
                .expect("clap enforces non-empty command");
            if let Err(error) = android::run_android_dns_exec(&resolv_conf, program, args) {
                eprintln!("gemlatch android-dns-exec: {error}");
                std::process::exit(1);
            }
        }
        Some(Commands::EncodeSecret {
            password,
            password_file,
            key_file,
        }) => {
            let (password, password_file) = resolve_password_args(password, password_file);
            let secret = match resolve_client_secret(
                password,
                password_file.as_deref(),
                key_file.as_deref(),
            ) {
                Ok(s) => s,
                Err(error) => {
                    eprintln!("gemlatch encode-secret: {error}");
                    std::process::exit(1);
                }
            };
            println!("{}", android::encode_mcp_path_secret(&secret));
            std::process::exit(0);
        }
        Some(Commands::DozeWait { mode }) => {
            let Some(parsed) = android::DozeMode::parse(&mode) else {
                eprintln!(
                    "gemlatch doze-wait: invalid --mode {mode:?} (expected deep, light, or off)"
                );
                std::process::exit(2);
            };
            std::process::exit(android::run_doze_wait(parsed).await);
        }
        Some(Commands::Task { action }) => {
            let code = match action {
                TaskAction::ProbeCdp {
                    port,
                    cdp_port,
                    selectors,
                } => run_probe_browser(port, cdp_port, selectors.as_deref()).await,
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
                    acceptance_commands,
                    acceptance_criteria,
                    acceptance_cwd,
                    acceptance_timeout_sec,
                    max_acceptance_retries,
                    template,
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
                            acceptance_commands,
                            acceptance_cwd,
                            acceptance_timeout_sec,
                            max_acceptance_retries,
                            template,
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
            "X-Forwarded-Host",
            "X-Real-IP",
            "True-Client-IP",
            "Via",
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

        let mut ext_headers = HeaderMap::new();
        ext_headers.insert(HOST, "127.0.0.1:3006".parse().unwrap());
        assert!(extension_local_headers(&ext_headers));
        ext_headers.insert(
            "Origin",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                .parse()
                .unwrap(),
        );
        assert!(extension_local_headers(&ext_headers));
        ext_headers.insert("Origin", "https://gemini.google.com".parse().unwrap());
        assert!(!extension_local_headers(&ext_headers));
        ext_headers.insert(
            "Origin",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop"
                .parse()
                .unwrap(),
        );
        ext_headers.insert("X-Forwarded-For", "1.2.3.4".parse().unwrap());
        assert!(!extension_local_headers(&ext_headers));
    }

    #[test]
    fn custom_password_auth_supports_utf8_percent_encoding_and_rejects_mismatch() {
        let dir = tempdir().unwrap();
        let pw_file = dir.path().join("password.txt");
        fs::write(&pw_file, "p@ss word/中文#1\n").unwrap();
        let loaded = load_password_file(&pw_file).unwrap();
        assert_eq!(loaded, "p@ss word/中文#1");
        let auth = AuthSecret::from_password(&loaded).unwrap();
        assert!(auth.matches("p@ss word/中文#1"));
        assert!(!auth.matches("p@ss word/中文#2"));
        assert!(!auth.matches("p@ss word/中文#10"));
        assert!(!auth.matches(""));

        let encoded = android::encode_mcp_path_secret(&loaded);
        assert!(!encoded.contains(' ') && !encoded.contains('/'));
        let decoded = percent_encoding::percent_decode_str(&encoded)
            .decode_utf8()
            .unwrap();
        assert!(auth.matches(decoded.as_ref()));

        assert!(AuthSecret::from_password("").is_err());
        assert!(AuthSecret::from_password("bad\0pw").is_err());
    }

    #[tokio::test]
    async fn custom_password_router_authenticates_path_and_bearer_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        async fn send_init(port: u16, path: &str, extra_header: Option<(&str, &str)>) -> u16 {
            let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let mut req = format!(
                "POST {path} HTTP/1.1\r\n\
                 Host: 127.0.0.1:{port}\r\n\
                 Connection: close\r\n\
                 Content-Type: application/json\r\n\
                 Accept: application/json, text/event-stream\r\n"
            );
            if let Some((k, v)) = extra_header {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
            req.push_str(&format!(
                "Content-Length: {}\r\n\r\n{init_body}",
                init_body.len()
            ));
            stream.write_all(req.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf);
            head.lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap()
        }

        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let pw_file = dir.path().join("password.txt");
        fs::write(&pw_file, "my-custom-root-pass!2026\n").unwrap();

        let tools = AgentTools::new_with_options(
            &root,
            &allowlist,
            true,
            vec![allowlist.clone(), pw_file.clone()],
        )
        .unwrap()
        .with_shell_exec(true);
        let shared = Arc::new(std::sync::RwLock::new(Arc::new(tools)));
        let guard = ExecutionGuard::new();
        let manager = Arc::new(WorkspaceManager {
            current: shared.clone(),
            switch_lock: tokio::sync::Mutex::new(()),
            allowlist_path: allowlist,
            key_file_path: dir.path().join("secret.key"),
            password_file_path: Some(pw_file.clone()),
            allow_shell_exec: true,
            enable_delegate: false,
            unrestricted_fs: true,
            auto_approve_hints: false,
            protected_paths: vec![pw_file.clone()],
        });
        let server = McpServer::from_shared(
            shared,
            guard,
            ToolOptions {
                allow_shell_exec: true,
                enable_delegate: false,
                auto_approve_hints: false,
            },
        );
        let auth =
            load_auth_secret(None, Some(&pw_file), &dir.path().join("secret.key"), false).unwrap();
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = app(
            server,
            manager,
            BridgeBroker::new(),
            auth,
            port,
            CancellationToken::new(),
        );
        let task = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        assert_eq!(send_init(port, "/mcp", None).await, 404);
        assert_eq!(
            send_init(
                port,
                "/mcp",
                Some(("Authorization", "Bearer wrong-password"))
            )
            .await,
            401
        );
        assert_eq!(
            send_init(
                port,
                "/mcp",
                Some(("Authorization", "Bearer my-custom-root-pass!2026"))
            )
            .await,
            200
        );
        assert_eq!(
            send_init(
                port,
                "/mcp",
                Some(("X-Gemlatch-Password", "my-custom-root-pass!2026"))
            )
            .await,
            200
        );
        assert_eq!(
            send_init(port, "/mcp/my-custom-root-pass!2026", None).await,
            200
        );
        assert_eq!(send_init(port, "/mcp/wrong-pass", None).await, 404);
        task.abort();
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

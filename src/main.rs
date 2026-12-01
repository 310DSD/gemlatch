use std::fs;
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header::HOST, uri::Authority};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::Parser;
use gemlatch::guard::ExecutionGuard;
use gemlatch::tools::{AgentTools, McpServer, tool_definitions};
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
#[command(about = "Loopback-only local workspace MCP server (Streamable HTTP)")]
struct Cli {
    #[arg(long, required = true, value_parser = parse_root)]
    root: PathBuf,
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
    #[arg(long)]
    rotate_key: bool,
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

fn app(server: McpServer, key: SecretKey, port: u16, shutdown: CancellationToken) -> Router {
    let allow_shell_exec = server.allow_shell_exec();
    let tool_count = tool_definitions(allow_shell_exec).len();
    // Public tunnel Host values are accepted ONLY on the authenticated route.
    // Origin validation remains enabled, independently of Host rewriting.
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
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    // rmcp handles POST and returns 405 for GET/DELETE in stateless mode.
    let mcp = Router::new()
        .route_service("/mcp/{secret_key}", service)
        .route_layer(middleware::from_fn_with_state(
            Arc::new(key),
            authenticate_mcp,
        ));
    let local = Router::new()
        .route(
            "/health",
            get(move || async move {
                Json(json!({
                    "status": "ok",
                    "tools": tool_count,
                    "shell_exec": allow_shell_exec,
                }))
            }),
        )
        .route(
            "/abort",
            post(move || {
                let guard = guard.clone();
                async move { Json(json!({"cancelled": guard.cancel_all()})) }
            }),
        )
        .route_layer(middleware::from_fn(local_only));
    Router::new()
        .merge(mcp)
        .merge(local)
        .fallback(|| async { StatusCode::NOT_FOUND })
}

async fn run(cli: Cli) -> AppResult<()> {
    if cli.root.as_os_str().is_empty() || !cli.root.is_dir() {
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
    // Safe-by-default: shell_exec is on only when the allowlist or CLI opts in.
    let tools = AgentTools::new(&cli.root, allowlist)?;
    let allow_shell_exec = tools.allow_shell_exec() || cli.enable_shell_exec;
    let tools = tools.with_shell_exec(allow_shell_exec);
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
        "gemlatch listening on {address}; tools={}; shell_exec={}; stateless Streamable HTTP; private path redacted",
        tool_definitions(allow_shell_exec).len(),
        if allow_shell_exec {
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

#[tokio::main]
async fn main() {
    if let Err(error) = run(Cli::parse()).await {
        eprintln!("gemlatch: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn explicit_empty_root_reaches_exit_one_validation() {
        let cli = Cli::try_parse_from(["gemlatch", "--root", ""]).unwrap();
        assert!(cli.root.as_os_str().is_empty());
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
}

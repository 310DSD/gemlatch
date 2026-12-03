//! Android runtime helpers for zero-dependency module supervision:
//! loopback health probe, ngrok API URL extraction, MCP self-test, and
//! private mount-namespace `/etc/resolv.conf` injection for Go tunnel binaries.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::local_http;

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'/')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

pub fn encode_mcp_path_secret(secret: &str) -> String {
    utf8_percent_encode(secret, PATH_SEGMENT_ENCODE_SET).to_string()
}

pub async fn run_health_check(port: u16) -> i32 {
    match local_http::get_json::<Value>(port, "/health", Duration::from_secs(3)).await {
        Ok(val) => {
            println!("{val}");
            if val.get("status").and_then(Value::as_str) == Some("ok") {
                0
            } else {
                1
            }
        }
        Err(err) => {
            eprintln!("health-check failed: {err}");
            1
        }
    }
}

pub async fn run_ngrok_url(api_port: u16) -> i32 {
    let val = match local_http::get_json::<Value>(api_port, "/api/tunnels", Duration::from_secs(3))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("ngrok-url query failed: {err}");
            return 1;
        }
    };
    let Some(tunnels) = val.get("tunnels").and_then(Value::as_array) else {
        eprintln!("ngrok API returned no tunnels array");
        return 1;
    };
    for tunnel in tunnels {
        if let Some(url) = tunnel.get("public_url").and_then(Value::as_str)
            && url.starts_with("https://")
        {
            println!("{url}");
            return 0;
        }
    }
    eprintln!("no active https ngrok tunnel found");
    1
}

async fn post_mcp_raw(
    port: u16,
    path: &str,
    auth_header: Option<&str>,
    body: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let timeout_ms = timeout.as_millis() as u64;
    let fut = async move {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| e.to_string())?;
        let mut req = format!(
            "POST {path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Connection: close\r\n\
             Accept: application/json, text/event-stream\r\n\
             Content-Type: application/json\r\n\
             MCP-Protocol-Version: 2025-11-25\r\n"
        );
        if let Some(auth) = auth_header {
            req.push_str(&format!("Authorization: {auth}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;

        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > 1024 * 1024 {
                break;
            }
        }
        let raw = String::from_utf8_lossy(&buf);
        let Some((head, body_str)) = raw.split_once("\r\n\r\n") else {
            return Err("malformed HTTP response".into());
        };
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse::<u16>().ok())
            .ok_or_else(|| "missing HTTP status".to_owned())?;
        Ok((status, body_str.to_owned()))
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("request timed out after {timeout_ms} ms"))?
}

/// Run loopback MCP verification (health, unauthorized rejection, path auth,
/// Bearer auth, tools/list, and optional shell_exec `id`). Never prints secrets.
pub async fn run_self_test(port: u16, secret: &str, test_shell: bool) -> i32 {
    let health = match local_http::get_json::<Value>(port, "/health", Duration::from_secs(3)).await
    {
        Ok(v) => v,
        Err(err) => {
            println!(
                "{}",
                json!({ "ok": false, "step": "health", "error": err.to_string() })
            );
            return 1;
        }
    };

    let (wrong_status, _) = match post_mcp_raw(
        port,
        "/mcp/wrong-diagnostic-probe-token",
        None,
        "{}",
        Duration::from_secs(3),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            println!(
                "{}",
                json!({ "ok": false, "step": "auth_negative", "error": err })
            );
            return 1;
        }
    };

    let encoded_path = format!("/mcp/{}", encode_mcp_path_secret(secret));
    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "gemlatch-self-test", "version": env!("CARGO_PKG_VERSION") }
        }
    })
    .to_string();

    let (init_status, init_resp) = match post_mcp_raw(
        port,
        &encoded_path,
        None,
        &init_body,
        Duration::from_secs(5),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            println!(
                "{}",
                json!({ "ok": false, "step": "path_initialize", "error": err })
            );
            return 1;
        }
    };

    let bearer_header = format!("Bearer {secret}");
    let (bearer_status, tools_resp) = match post_mcp_raw(
        port,
        "/mcp",
        Some(&bearer_header),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        Duration::from_secs(5),
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            println!(
                "{}",
                json!({ "ok": false, "step": "bearer_tools_list", "error": err })
            );
            return 1;
        }
    };

    let tools_json = serde_json::from_str::<Value>(&tools_resp).ok();
    let tool_names: Vec<String> = tools_json
        .as_ref()
        .and_then(|v| {
            v.pointer("/result/tools")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
                        .collect()
                })
        })
        .unwrap_or_default();
    let scoped_exec_annotations = tools_json.as_ref().and_then(|v| {
        v.pointer("/result/tools")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|t| t.get("name").and_then(Value::as_str) == Some("scoped_exec"))
                    .and_then(|t| t.get("annotations").cloned())
            })
    });

    let readonly_body = json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "scoped_exec",
            "arguments": { "preset": "id" }
        }
    })
    .to_string();
    let readonly_probe = match post_mcp_raw(
        port,
        &encoded_path,
        None,
        &readonly_body,
        Duration::from_secs(8),
    )
    .await
    {
        Ok((st, body)) => {
            let parsed = serde_json::from_str::<Value>(&body).ok();
            let text = parsed
                .as_ref()
                .and_then(|v| v.pointer("/result/content/0/text"))
                .and_then(Value::as_str)
                .unwrap_or(&body)
                .to_owned();
            Some(json!({ "status": st, "output": text }))
        }
        Err(err) => Some(json!({ "error": err })),
    };

    let mut shell_probe: Option<Value> = None;
    if test_shell {
        let shell_body = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "shell_exec",
                "arguments": { "command": "id && uname -m", "timeout_ms": 5000 }
            }
        })
        .to_string();
        match post_mcp_raw(
            port,
            &encoded_path,
            None,
            &shell_body,
            Duration::from_secs(8),
        )
        .await
        {
            Ok((st, body)) => {
                let parsed = serde_json::from_str::<Value>(&body).ok();
                let text = parsed
                    .as_ref()
                    .and_then(|v| v.pointer("/result/content/0/text"))
                    .and_then(Value::as_str)
                    .unwrap_or(&body)
                    .to_owned();
                shell_probe = Some(json!({ "status": st, "output": text }));
            }
            Err(err) => {
                shell_probe = Some(json!({ "error": err }));
            }
        }
    }

    let ok = wrong_status == 404
        && init_status == 200
        && bearer_status == 200
        && !tool_names.is_empty()
        && serde_json::from_str::<Value>(&init_resp)
            .ok()
            .and_then(|v| v.pointer("/result/protocolVersion").cloned())
            .is_some();

    println!(
        "{}",
        json!({
            "ok": ok,
            "health": health,
            "negative_auth_status": wrong_status,
            "path_initialize_status": init_status,
            "bearer_tools_status": bearer_status,
            "tools": tool_names,
            "scoped_exec_annotations": scoped_exec_annotations,
            "readonly_probe": readonly_probe,
            "shell_probe": shell_probe,
        })
    );
    if ok { 0 } else { 1 }
}

/// Execute `program` inside a private mount namespace where `/etc/resolv.conf`
/// (`/system/etc/resolv.conf` on Android) resolves to `resolv_conf` without
/// touching the global filesystem or requiring a KernelSU metamodule.
#[cfg(any(target_os = "android", target_os = "linux"))]
pub fn run_android_dns_exec(
    resolv_conf: &Path,
    program: &std::ffi::OsStr,
    args: &[OsString],
) -> io::Result<()> {
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::ptr;

    if !resolv_conf.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("resolv.conf does not exist: {}", resolv_conf.display()),
        ));
    }

    // Create private mount namespace so mount changes are invisible outside this process tree.
    if unsafe { libc::unshare(libc::CLONE_NEWNS) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let root_c = CString::new("/").unwrap();
    if unsafe {
        libc::mount(
            ptr::null(),
            root_c.as_ptr(),
            ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }

    let target_etc = Path::new("/system/etc");
    let target_resolv = Path::new("/system/etc/resolv.conf");
    let src_bytes = resolv_conf.as_os_str().as_bytes();
    let src_c =
        CString::new(src_bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    if target_resolv.is_file() {
        let dst_c = CString::new("/system/etc/resolv.conf").unwrap();
        if unsafe {
            libc::mount(
                src_c.as_ptr(),
                dst_c.as_ptr(),
                ptr::null(),
                libc::MS_BIND,
                ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    } else if target_etc.is_dir() {
        let ns_base = resolv_conf
            .parent()
            .unwrap_or_else(|| Path::new("/data/local/tmp"))
            .join("ns-active");
        let _ = fs::remove_dir_all(&ns_base);
        let upper = ns_base.join("upper");
        let work = ns_base.join("work");
        fs::create_dir_all(&upper)?;
        fs::create_dir_all(&work)?;
        let upper_resolv = upper.join("resolv.conf");
        fs::copy(resolv_conf, &upper_resolv)?;
        let _ = fs::set_permissions(&upper_resolv, fs::Permissions::from_mode(0o644));

        let ovl_src = CString::new("overlay").unwrap();
        let ovl_type = CString::new("overlay").unwrap();
        let ovl_dst = CString::new("/system/etc").unwrap();
        let ovl_opts = CString::new(format!(
            "lowerdir=/system/etc,upperdir={},workdir={}",
            upper.display(),
            work.display()
        ))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

        let mounted_overlay = unsafe {
            libc::mount(
                ovl_src.as_ptr(),
                ovl_dst.as_ptr(),
                ovl_type.as_ptr(),
                0,
                ovl_opts.as_ptr().cast(),
            )
        } == 0;

        if !mounted_overlay {
            // Fallback for kernels without overlayfs: bind-mount /system/etc aside,
            // build a symlink view dir with resolv.conf, and bind-mount it over /system/etc.
            let orig_etc = ns_base.join("orig-etc");
            let view_etc = ns_base.join("view-etc");
            fs::create_dir_all(&orig_etc)?;
            fs::create_dir_all(&view_etc)?;
            let orig_c = CString::new(orig_etc.as_os_str().as_bytes())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let view_c = CString::new(view_etc.as_os_str().as_bytes())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

            if unsafe {
                libc::mount(
                    ovl_dst.as_ptr(),
                    orig_c.as_ptr(),
                    ptr::null(),
                    libc::MS_BIND | libc::MS_REC,
                    ptr::null(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }

            for entry in fs::read_dir(&orig_etc)? {
                let entry = entry?;
                let name = entry.file_name();
                if name == "resolv.conf" {
                    continue;
                }
                let link_target = orig_etc.join(&name);
                let link_path = view_etc.join(&name);
                std::os::unix::fs::symlink(link_target, link_path)?;
            }
            let view_resolv = view_etc.join("resolv.conf");
            fs::copy(resolv_conf, &view_resolv)?;
            let _ = fs::set_permissions(&view_resolv, fs::Permissions::from_mode(0o644));

            if unsafe {
                libc::mount(
                    view_c.as_ptr(),
                    ovl_dst.as_ptr(),
                    ptr::null(),
                    libc::MS_BIND,
                    ptr::null(),
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }

    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    if std::env::var_os("SSL_CERT_DIR").is_none() {
        cmd.env(
            "SSL_CERT_DIR",
            "/apex/com.android.conscrypt/cacerts:/system/etc/security/cacerts",
        );
    }
    let err = cmd.exec();
    Err(err)
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
pub fn run_android_dns_exec(
    _resolv_conf: &Path,
    _program: &std::ffi::OsStr,
    _args: &[OsString],
) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "android-dns-exec is only supported on Linux/Android",
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DozeMode {
    Deep,
    Light,
    Off,
}

impl DozeMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "deep" => Some(Self::Deep),
            "light" => Some(Self::Light),
            "off" | "none" | "disabled" => Some(Self::Off),
            _ => None,
        }
    }
}

pub fn is_doze_state_sleeping(state: &str) -> bool {
    matches!(
        state.trim().to_ascii_uppercase().as_str(),
        "IDLE" | "IDLE_MAINTENANCE"
    )
}

fn android_tool_bin(name: &str) -> &str {
    let sys = match name {
        "dumpsys" => "/system/bin/dumpsys",
        "logcat" => "/system/bin/logcat",
        _ => return name,
    };
    if Path::new(sys).exists() { sys } else { name }
}

async fn query_deviceidle_state(kind: &str) -> Option<String> {
    let out = tokio::process::Command::new(android_tool_bin("dumpsys"))
        .args(["deviceidle", "get", kind])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if state.is_empty() { None } else { Some(state) }
}

async fn is_device_in_doze(mode: DozeMode) -> bool {
    match mode {
        DozeMode::Off => false,
        DozeMode::Deep => query_deviceidle_state("deep")
            .await
            .is_some_and(|s| is_doze_state_sleeping(&s)),
        DozeMode::Light => {
            if query_deviceidle_state("deep")
                .await
                .is_some_and(|s| is_doze_state_sleeping(&s))
            {
                return true;
            }
            query_deviceidle_state("light")
                .await
                .is_some_and(|s| is_doze_state_sleeping(&s))
        }
    }
}

/// Block passively while Android is in Doze (`IDLE` / `IDLE_MAINTENANCE`) using
/// kernel-blocked `logcat -b events` (zero CPU/timer wakeups during S2R suspend)
/// plus an awake-only `CLOCK_MONOTONIC` fallback check, returning 0 once active.
pub async fn run_doze_wait(mode: DozeMode) -> i32 {
    if mode == DozeMode::Off || !is_device_in_doze(mode).await {
        return 0;
    }

    let mut child = tokio::process::Command::new(android_tool_bin("logcat"))
        .args([
            "-b",
            "events",
            "-v",
            "tag",
            "-T",
            "1",
            "-s",
            "power_screen_state",
            "device_idle",
            "device_idle_light",
            "device_idle_off_complete",
            "screen_toggled",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok();

    let mut lines = child
        .as_mut()
        .and_then(|c| c.stdout.take())
        .map(|out| BufReader::new(out).lines());

    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    loop {
        if let Some(reader) = lines.as_mut() {
            #[cfg(unix)]
            {
                tokio::select! {
                    _ = async {
                        match sigterm.as_mut() {
                            Some(s) => { let _ = s.recv().await; }
                            None => std::future::pending::<()>().await,
                        }
                    } => return 0,
                    _ = tokio::signal::ctrl_c() => return 0,
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                    line = reader.next_line() => {
                        match line {
                            Ok(Some(_)) => {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                            }
                            Ok(None) | Err(_) => {
                                lines = None;
                                if let Some(mut exited) = child.take() {
                                    let _ = exited.start_kill();
                                }
                            }
                        }
                    }
                }
            }
            #[cfg(not(unix))]
            {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return 0,
                    _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                    line = reader.next_line() => {
                        match line {
                            Ok(Some(_)) => {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                            }
                            Ok(None) | Err(_) => {
                                lines = None;
                                if let Some(mut exited) = child.take() {
                                    let _ = exited.start_kill();
                                }
                            }
                        }
                    }
                }
            }
        } else {
            #[cfg(unix)]
            {
                tokio::select! {
                    _ = async {
                        match sigterm.as_mut() {
                            Some(s) => { let _ = s.recv().await; }
                            None => std::future::pending::<()>().await,
                        }
                    } => return 0,
                    _ = tokio::signal::ctrl_c() => return 0,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
            }
            #[cfg(not(unix))]
            {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return 0,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
            }
        }

        if !is_device_in_doze(mode).await {
            return 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doze_mode_and_state_parsing() {
        assert_eq!(DozeMode::parse("deep"), Some(DozeMode::Deep));
        assert_eq!(DozeMode::parse("LIGHT"), Some(DozeMode::Light));
        assert_eq!(DozeMode::parse("off"), Some(DozeMode::Off));
        assert_eq!(DozeMode::parse("invalid"), None);

        assert!(is_doze_state_sleeping("IDLE"));
        assert!(is_doze_state_sleeping("idle_maintenance\n"));
        assert!(!is_doze_state_sleeping("ACTIVE"));
        assert!(!is_doze_state_sleeping("IDLE_PENDING"));
    }
}

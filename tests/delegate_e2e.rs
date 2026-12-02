use std::fs;
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use gemlatch::delegate::{DelegateReport, serialize_bounded_json};
use gemlatch::local_http::get_json;
use gemlatch::task_bus::TaskStatus;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener as TokioListener;
use tokio_tungstenite::tungstenite::Message;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn mcp_post(port: u16, key: &str, body: &str) {
    if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
        let req = format!(
            "POST /mcp/{key} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(req.as_bytes()).await;
        let mut sink = Vec::new();
        let _ = stream.read_to_end(&mut sink).await;
    }
}

struct GatewayGuard {
    _dir: TempDir,
    child: Child,
    port: u16,
    key: String,
}

impl GatewayGuard {
    async fn spawn(enable_delegate: bool) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = dir.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
        let key_file = dir.path().join("secret.key");
        let port = free_port();

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gemlatch"));
        cmd.args([
            "--root",
            root.to_str().unwrap(),
            "--host",
            "127.0.0.1",
            "--port",
            &port.to_string(),
            "--allowlist",
            allowlist.to_str().unwrap(),
            "--key-file",
            key_file.to_str().unwrap(),
        ]);
        if enable_delegate {
            cmd.arg("--enable-delegate");
        }
        let mut child = cmd
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("gateway exited early: {status}");
            }
            if get_json::<Value>(port, "/health", Duration::from_secs(1))
                .await
                .is_ok()
            {
                break;
            }
            assert!(Instant::now() < deadline, "gateway not ready");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let key = fs::read_to_string(&key_file).unwrap().trim().to_owned();
        Self {
            _dir: dir,
            child,
            port,
            key,
        }
    }

    async fn active_task_id(&self) -> Option<String> {
        let health: Value = get_json(self.port, "/health", Duration::from_secs(2))
            .await
            .unwrap();
        health["active_task_id"].as_str().map(str::to_owned)
    }
}

impl Drop for GatewayGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone)]
enum MockMode {
    NormalMcp,
    NormalTaskHydrogen,
    RedirectToSpecificChat,
    WrongModeChatNeon,
    LoginRedirect,
    ApprovalCard,
    TimeoutGenerating,
    FallbackReply(String),
}

async fn spawn_mock_chrome(
    gw_port: u16,
    gw_key: String,
    mode: MockMode,
) -> (u16, Arc<Mutex<Vec<String>>>) {
    let http_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let ws_listener = TokioListener::bind("127.0.0.1:0").await.unwrap();
    let ws_port = ws_listener.local_addr().unwrap().port();
    let inserted_texts = Arc::new(Mutex::new(Vec::<String>::new()));
    let prompt_sent = Arc::new(Mutex::new(false));

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req_line = String::from_utf8_lossy(&buf[..n]);
            let tab = json!({
                "id": "TAB_1",
                "type": "page",
                "title": "Gemini",
                "url": "https://gemini.google.com/app/session123",
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/page/TAB_1")
            });
            let body = if req_line.contains("/json/new") {
                tab.to_string()
            } else {
                json!([tab]).to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let recorded = inserted_texts.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = ws_listener.accept().await else {
                break;
            };
            let recorded = recorded.clone();
            let prompt_sent = prompt_sent.clone();
            let gw_key = gw_key.clone();
            let mode = mode.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    let Message::Text(text) = msg else { continue };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let id = req["id"].as_u64().unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "Input.insertText" => {
                            let s = req["params"]["text"].as_str().unwrap_or("").to_owned();
                            recorded.lock().unwrap().push(s.clone());
                            if let Some(pos) = s.find("task_id=\"") {
                                *prompt_sent.lock().unwrap() = true;
                                if matches!(
                                    mode,
                                    MockMode::NormalMcp
                                        | MockMode::NormalTaskHydrogen
                                        | MockMode::RedirectToSpecificChat
                                ) {
                                    let rest = &s[pos + 9..];
                                    if let Some(end) = rest.find('"') {
                                        let tid = rest[..end].to_owned();
                                        let key = gw_key.clone();
                                        tokio::spawn(async move {
                                            tokio::time::sleep(Duration::from_millis(80)).await;
                                            let claim_body = json!({
                                                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                                "params": { "name": "get_pending_task", "arguments": { "task_id": tid } }
                                            }).to_string();
                                            mcp_post(gw_port, &key, &claim_body).await;
                                            tokio::time::sleep(Duration::from_millis(50)).await;
                                            let done_body = json!({
                                                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                                                "params": {
                                                    "name": "report_task_done",
                                                    "arguments": {
                                                        "task_id": tid,
                                                        "status": "completed",
                                                        "summary": "Mock Gemini completed the task.",
                                                        "changed_files": ["src/lib.rs"],
                                                        "verification": "cargo check ok"
                                                    }
                                                }
                                            }).to_string();
                                            mcp_post(gw_port, &key, &done_body).await;
                                        });
                                    }
                                }
                            }
                            json!({})
                        }
                        "Runtime.evaluate" => {
                            let expr = req["params"]["expression"].as_str().unwrap_or("");
                            let sent = *prompt_sent.lock().unwrap();
                            let val = if expr.contains("loginRedirect") {
                                let (login_redirect, approval, generating, reply_count, reply_len) =
                                    match &mode {
                                        MockMode::LoginRedirect => (true, false, false, 0, 0),
                                        MockMode::ApprovalCard => (false, sent, false, 0, 0),
                                        MockMode::TimeoutGenerating => (false, false, sent, 0, 0),
                                        MockMode::FallbackReply(r) => (
                                            false,
                                            false,
                                            false,
                                            if sent { 1 } else { 0 },
                                            if sent { r.len() } else { 0 },
                                        ),
                                        MockMode::NormalMcp
                                        | MockMode::NormalTaskHydrogen
                                        | MockMode::RedirectToSpecificChat
                                        | MockMode::WrongModeChatNeon => {
                                            (false, false, false, 0, 0)
                                        }
                                    };
                                let (ui_mode, web_model) = match &mode {
                                    MockMode::NormalTaskHydrogen => {
                                        (json!("task"), json!("Hydrogen"))
                                    }
                                    MockMode::WrongModeChatNeon => (json!("chat"), json!("Neon")),
                                    _ => (Value::Null, Value::Null),
                                };
                                let page_url = if login_redirect {
                                    "https://accounts.google.com/ServiceLogin"
                                } else if matches!(mode, MockMode::RedirectToSpecificChat) {
                                    if sent {
                                        "https://gemini.google.com/app/9f3eb000901ad530"
                                    } else {
                                        "https://gemini.google.com/app"
                                    }
                                } else {
                                    "https://gemini.google.com/app/session123"
                                };
                                json!({
                                    "url": page_url,
                                    "ready_state": "complete",
                                    "logged_in": !login_redirect,
                                    "login_redirect": login_redirect,
                                    "captcha_or_rate_limit": false,
                                    "input_ready": !login_redirect,
                                    "send_enabled": true,
                                    "generating": generating,
                                    "approval_card_visible": approval,
                                    "reply_count": reply_count,
                                    "last_reply_len": reply_len,
                                    "last_reply_preview": "",
                                    "ui_mode": ui_mode,
                                    "web_model": web_model
                                })
                            } else if expr.contains("assistant_message")
                                || expr.contains("model-response")
                            {
                                match &mode {
                                    MockMode::FallbackReply(r) => json!(r),
                                    _ => json!(""),
                                }
                            } else {
                                json!(true)
                            };
                            json!({ "result": { "value": val } })
                        }
                        _ => json!({}),
                    };
                    let resp = json!({ "id": id, "result": result }).to_string();
                    let _ = ws.send(Message::Text(resp.into())).await;
                }
            });
        }
    });

    (http_port, inserted_texts)
}
async fn run_cli(args: Vec<String>) -> std::process::Output {
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_gemlatch"))
            .args(&args)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn delegate_preflight_failures_return_exit_code_one() {
    let gw_no_delegate = GatewayGuard::spawn(false).await;
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "test".into(),
        "--port".into(),
        gw_no_delegate.port.to_string(),
        "--cdp-port".into(),
        free_port().to_string(),
    ])
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("delegate disabled"));

    let gw_ok = GatewayGuard::spawn(true).await;
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "test".into(),
        "--port".into(),
        gw_ok.port.to_string(),
        "--cdp-port".into(),
        free_port().to_string(),
    ])
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Chrome CDP"));
}

#[tokio::test]
async fn delegate_new_chat_continue_markdown_and_selectors_work() {
    let gw = GatewayGuard::spawn(true).await;
    let (cdp_port, inserted) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::NormalMcp).await;

    let sel_file = gw._dir.path().join("selectors.toml");
    fs::write(
        &sel_file,
        "input = ['div.ql-editor[contenteditable=\"true\"]']\n",
    )
    .unwrap();

    // 1. --new-chat with --mention, --constraint, --acceptance, --context-file, --selectors
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Implement X".into(),
        "--constraint".into(),
        "pure rust".into(),
        "--acceptance".into(),
        "tests pass".into(),
        "--context-file".into(),
        "src/lib.rs".into(),
        "--selectors".into(),
        sel_file.to_str().unwrap().into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port.to_string(),
        "--mention".into(),
        "gemlatch".into(),
        "--new-chat".into(),
        "--timeout-sec".into(),
        "15".into(),
        "--format".into(),
        "json".into(),
    ])
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["status"], "completed");
    assert!(gw.active_task_id().await.is_none());
    assert!(inserted.lock().unwrap().iter().any(|s| s == "@"));

    // 2. --continue with --format markdown skips @ mention
    inserted.lock().unwrap().clear();
    let out2 = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Follow up review".into(),
        "--review-feedback".into(),
        "Tighten error handling".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port.to_string(),
        "--mention".into(),
        "gemlatch".into(),
        "--continue".into(),
        "--timeout-sec".into(),
        "15".into(),
        "--format".into(),
        "markdown".into(),
    ])
    .await;
    assert_eq!(
        out2.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(String::from_utf8_lossy(&out2.stdout).contains("## GemLatch Delegate Report"));
    assert!(!inserted.lock().unwrap().iter().any(|s| s == "@"));
}

#[tokio::test]
async fn login_approval_and_timeout_exit_cleanly_without_leaking_active_task() {
    // 1. Login redirect -> exit 4, no ghost task
    let gw = GatewayGuard::spawn(true).await;
    let (cdp_port, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::LoginRedirect).await;
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Check".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port.to_string(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(out.status.code(), Some(4));
    assert!(
        gw.active_task_id().await.is_none(),
        "login redirect must finalize task"
    );

    // 2. Approval card with --approval-timeout-sec 0 -> exit 4, no ghost task
    let (cdp_port2, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::ApprovalCard).await;
    let out2 = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Needs approval".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port2.to_string(),
        "--approval-timeout-sec".into(),
        "0".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(out2.status.code(), Some(4));
    assert!(
        gw.active_task_id().await.is_none(),
        "approval timeout must finalize task"
    );

    // 3. Timeout (--timeout-sec 5) -> exit 5, no ghost task
    let (cdp_port3, _) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::TimeoutGenerating).await;
    let out3 = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Slow task".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port3.to_string(),
        "--timeout-sec".into(),
        "5".into(),
    ])
    .await;
    assert_eq!(out3.status.code(), Some(5));
    assert!(
        gw.active_task_id().await.is_none(),
        "timeout must finalize task"
    );
}

#[tokio::test]
async fn watchdog_fallback_sentinel_and_needs_input_finalize_cleanly() {
    let gw = GatewayGuard::spawn(true).await;
    let sentinel = "Done.\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Finished via sentinel\",\"changed_files\":[\"src/a.rs\"]}";
    let (cdp_port, _) = spawn_mock_chrome(
        gw.port,
        gw.key.clone(),
        MockMode::FallbackReply(sentinel.into()),
    )
    .await;
    let started = Instant::now();
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Sentinel test".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port.to_string(),
        "--no-nudge".into(),
        "--timeout-sec".into(),
        "20".into(),
    ])
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        started.elapsed() >= Duration::from_secs(4),
        "must not 0ms-spin"
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["summary"], "Finished via sentinel");
    assert!(
        gw.active_task_id().await.is_none(),
        "sentinel fallback must finalize task"
    );

    // Heuristic NeedsInput -> exit 3, no ghost task
    let (cdp_port2, _) = spawn_mock_chrome(
        gw.port,
        gw.key.clone(),
        MockMode::FallbackReply("Which target file should I edit?".into()),
    )
    .await;
    let out2 = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Ambiguous task".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port2.to_string(),
        "--no-nudge".into(),
        "--timeout-sec".into(),
        "20".into(),
    ])
    .await;
    assert_eq!(
        out2.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(
        gw.active_task_id().await.is_none(),
        "needs_input fallback must finalize task"
    );
}

#[tokio::test]
async fn task_subcommands_and_bounded_json_work() {
    let gw = GatewayGuard::spawn(true).await;
    let (cdp_port, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::NormalMcp).await;

    let probe = run_cli(vec![
        "task".into(),
        "probe-cdp".into(),
        "--cdp-port".into(),
        cdp_port.to_string(),
    ])
    .await;
    assert_eq!(probe.status.code(), Some(0));
    let probe_json: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(probe_json["gemini_tab_found"], true);

    let sub = run_cli(vec![
        "task".into(),
        "submit".into(),
        "--port".into(),
        gw.port.to_string(),
        "--prompt".into(),
        "CLI submit".into(),
    ])
    .await;
    assert_eq!(sub.status.code(), Some(0));
    let tid = serde_json::from_slice::<Value>(&sub.stdout).unwrap()["task_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let st = run_cli(vec![
        "task".into(),
        "status".into(),
        "--port".into(),
        gw.port.to_string(),
        tid.clone(),
    ])
    .await;
    assert_eq!(st.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<Value>(&st.stdout).unwrap()["task"]["status"],
        "pending"
    );

    let cancel = run_cli(vec![
        "task".into(),
        "cancel".into(),
        "--port".into(),
        gw.port.to_string(),
        tid,
    ])
    .await;
    assert_eq!(cancel.status.code(), Some(0));
    assert!(gw.active_task_id().await.is_none());

    // Oversized report must still serialize to valid JSON <= 16 KiB
    let huge = DelegateReport {
        task_id: "task_big".into(),
        status: TaskStatus::Completed,
        duration_ms: 100,
        mcp_tool_calls: 5,
        chat_url: Some("https://gemini.google.com/app/1".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        summary: "S".repeat(20_000),
        changed_files: vec!["a.rs".into()],
        verification: None,
        git_diff_stat: "D".repeat(20_000),
        ledger_summary: "L".repeat(20_000),
        questions: vec![],
        blockers: vec![],
        web_reply_excerpt: Some("W".repeat(20_000)),
        action_required: None,
    };
    let encoded = serialize_bounded_json(&huge, 16 * 1024);
    assert!(encoded.len() <= 16 * 1024);
    let parsed: Value =
        serde_json::from_str(&encoded).expect("bounded JSON must remain valid JSON");
    assert_eq!(parsed["task_id"], "task_big");
}

#[tokio::test]
async fn delegate_enforces_task_mode_and_hydrogen_model_fail_closed() {
    let gw = GatewayGuard::spawn(true).await;

    // 1. Wrong mode/model that refuses to switch MUST fail closed without sending any prompt.
    let (bad_cdp, bad_inserted) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::WrongModeChatNeon).await;
    let rejected = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "must not send to neon".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        bad_cdp.to_string(),
        "--ui-mode".into(),
        "task".into(),
        "--web-model".into(),
        "Hydrogen".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(rejected.status.code(), Some(1));
    assert!(
        bad_inserted.lock().unwrap().is_empty(),
        "must never insert prompt text when UI mode/model gate fails"
    );
    assert!(
        gw.active_task_id().await.is_none(),
        "rejected task must be cleanly cancelled on the task bus"
    );

    // 2. Matching Task + Hydrogen passes gate and records both in report.
    let (good_cdp, _good_inserted) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::NormalTaskHydrogen).await;
    let ok = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "run on task + hydrogen".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        good_cdp.to_string(),
        "--mention".into(),
        "gemlatch".into(),
        "--ui-mode".into(),
        "task".into(),
        "--web-model".into(),
        "Hydrogen".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let report: Value = serde_json::from_slice(&ok.stdout).expect("valid json report");
    assert_eq!(report["ui_mode"], "task");
    assert_eq!(report["web_model"], "Hydrogen");
}

#[tokio::test]
async fn cli_version_and_watchdog_session_url_update_work() {
    for flag in ["--version", "-V"] {
        let out = run_cli(vec![flag.into()]).await;
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(&format!("gemlatch {}", env!("CARGO_PKG_VERSION"))),
            "unexpected {flag} output: {stdout}"
        );
    }

    let gw = GatewayGuard::spawn(true).await;
    let (cdp_port, _) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::RedirectToSpecificChat).await;
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "verify session url writeback".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port.to_string(),
        "--mention".into(),
        "gemlatch".into(),
        "--new-chat".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("valid json report");
    assert_eq!(
        report["chat_url"],
        "https://gemini.google.com/app/9f3eb000901ad530"
    );
    let saved: Value = serde_json::from_slice(
        &fs::read(gw._dir.path().join("root/.mcp-trash/delegate-session.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        saved["chat_url"],
        "https://gemini.google.com/app/9f3eb000901ad530"
    );
}

#[tokio::test]
async fn delegate_with_workspace_flag_auto_switches_gateway_before_submit() {
    let gw = GatewayGuard::spawn(true).await;
    let target_ws = gw._dir.path().join("other_project");
    fs::create_dir_all(&target_ws).unwrap();

    let (cdp_port, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::NormalMcp).await;
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Run in switched workspace".into(),
        "--workspace".into(),
        target_ws.display().to_string(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        cdp_port.to_string(),
        "--mention".into(),
        "gemlatch".into(),
        "--new-chat".into(),
        "--timeout-sec".into(),
        "15".into(),
        "--format".into(),
        "json".into(),
    ])
    .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let health: Value = get_json(gw.port, "/health", Duration::from_secs(2))
        .await
        .unwrap();
    assert!(
        health["root"].as_str().unwrap().ends_with("other_project"),
        "{health}"
    );
    assert!(target_ws.join(".mcp-trash/delegate-session.json").is_file());
}

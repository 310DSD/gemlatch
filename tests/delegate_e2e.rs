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
    let _ = mcp_post_resp(port, key, body).await;
}

async fn mcp_post_resp(port: u16, key: &str, body: &str) -> String {
    if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
        let req = format!(
            "POST /mcp/{key} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(req.as_bytes()).await;
        let mut sink = Vec::new();
        let _ = stream.read_to_end(&mut sink).await;
        return String::from_utf8_lossy(&sink).into_owned();
    }
    String::new()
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
    FallbackModelPro,
    RedirectToSpecificChat,
    CrossReviewApprove,
    CrossReviewBlocker,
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
    let selected_model = Arc::new(Mutex::new(None::<String>));
    let tab_counter = Arc::new(Mutex::new(0usize));
    let ws_counter = Arc::new(Mutex::new(0usize));

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = http_listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req_line = String::from_utf8_lossy(&buf[..n]);
            let tab_num = if req_line.contains("/json/new") {
                let mut guard = tab_counter.lock().unwrap();
                *guard += 1;
                *guard
            } else {
                1
            };
            let tab = json!({
                "id": format!("TAB_{tab_num}"),
                "type": "page",
                "title": "Gemini",
                "url": format!("https://gemini.google.com/app/session{tab_num}"),
                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/page/TAB_{tab_num}")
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
            let prompt_sent = Arc::new(Mutex::new(false));
            let ws_id = {
                let mut guard = ws_counter.lock().unwrap();
                *guard += 1;
                *guard
            };
            let selected_model = selected_model.clone();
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
                                        | MockMode::FallbackModelPro
                                        | MockMode::RedirectToSpecificChat
                                        | MockMode::CrossReviewApprove
                                        | MockMode::CrossReviewBlocker
                                ) {
                                    let rest = &s[pos + 9..];
                                    if let Some(end) = rest.find('"') {
                                        let tid = rest[..end].to_owned();
                                        let key = gw_key.clone();
                                        let mode_clone = mode.clone();
                                        tokio::spawn(async move {
                                            tokio::time::sleep(Duration::from_millis(80)).await;
                                            let claim_body = json!({
                                                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                                "params": { "name": "get_pending_task", "arguments": { "task_id": tid } }
                                            }).to_string();
                                            let claim_resp =
                                                mcp_post_resp(gw_port, &key, &claim_body).await;
                                            let is_review = claim_resp
                                                .contains("TEMPLATE [review]")
                                                || claim_resp.contains("\"template\":\"review\"");
                                            tokio::time::sleep(Duration::from_millis(50)).await;
                                            let (summary, changed) = if is_review {
                                                match mode_clone {
                                                    MockMode::CrossReviewBlocker => (
                                                        "[BLOCKER] Unhandled edge case in src/lib.rs\nVERDICT: CHANGES_REQUESTED".to_owned(),
                                                        vec![],
                                                    ),
                                                    _ => (
                                                        "Looks clean.\nVERDICT: APPROVE".to_owned(),
                                                        vec![],
                                                    ),
                                                }
                                            } else if matches!(
                                                mode_clone,
                                                MockMode::CrossReviewApprove
                                                    | MockMode::CrossReviewBlocker
                                            ) {
                                                (
                                                    "Mock Gemini completed primary task."
                                                        .to_owned(),
                                                    vec!["src/lib.rs".to_owned()],
                                                )
                                            } else {
                                                (
                                                    "Mock Gemini completed the task.".to_owned(),
                                                    vec!["src/lib.rs".to_owned()],
                                                )
                                            };
                                            let done_body = json!({
                                                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                                                "params": {
                                                    "name": "report_task_done",
                                                    "arguments": {
                                                        "task_id": tid,
                                                        "status": "completed",
                                                        "summary": summary,
                                                        "changed_files": changed,
                                                        "verification": "cargo check ok"
                                                    }
                                                }
                                            })
                                            .to_string();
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
                                        | MockMode::FallbackModelPro
                                        | MockMode::RedirectToSpecificChat
                                        | MockMode::CrossReviewApprove
                                        | MockMode::CrossReviewBlocker
                                        | MockMode::WrongModeChatNeon => {
                                            (false, false, false, 0, 0)
                                        }
                                    };
                                let (ui_mode, web_model) = match &mode {
                                    MockMode::NormalTaskHydrogen => {
                                        (json!("task"), json!("Hydrogen"))
                                    }
                                    MockMode::FallbackModelPro => {
                                        let cur = selected_model
                                            .lock()
                                            .unwrap()
                                            .clone()
                                            .unwrap_or_else(|| "Neon".into());
                                        (json!("task"), json!(cur))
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
                                } else if matches!(
                                    mode,
                                    MockMode::CrossReviewApprove | MockMode::CrossReviewBlocker
                                ) {
                                    if ws_id > 1 {
                                        "https://gemini.google.com/app/review_session_999"
                                    } else {
                                        "https://gemini.google.com/app/primary_session_111"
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
                            } else if expr.contains("const out = [];")
                                && expr.contains("seen.add(label)")
                            {
                                match &mode {
                                    MockMode::FallbackModelPro => json!(["Neon", "Pro", "Flash"]),
                                    MockMode::WrongModeChatNeon => json!(["Neon", "Flash"]),
                                    _ => json!(["Hydrogen", "Pro"]),
                                }
                            } else if expr.contains("const needles =") {
                                if matches!(mode, MockMode::FallbackModelPro)
                                    && expr.contains("\"pro\"")
                                {
                                    *selected_model.lock().unwrap() = Some("Pro".into());
                                    json!({"x": 10.0, "y": 10.0, "w": 20.0, "h": 20.0})
                                } else {
                                    Value::Null
                                }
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
    assert_eq!(out.status.code(), Some(10));
    assert!(String::from_utf8_lossy(&out.stderr).contains("delegate disabled"));
    let err_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["exit_code"], 10);
    assert_eq!(err_json["reason"], "gateway_unreachable");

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
    assert_eq!(out.status.code(), Some(12));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Chrome CDP"));
    let err_json2: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err_json2["ok"], false);
    assert_eq!(err_json2["exit_code"], 12);
    assert_eq!(err_json2["reason"], "cdp_unavailable");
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
        "--acceptance-note".into(),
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
    assert!(
        out.stdout.len() <= 3072,
        "compact stdout exceeded 3072 bytes: {}",
        out.stdout.len()
    );
    let report_path = report["report_path"]
        .as_str()
        .expect("delegate must write report_path");
    assert!(report.get("ledger_summary").is_none());
    assert!(report.get("verification").is_none());
    let full_report: Value =
        serde_json::from_slice(&fs::read(report_path).expect("report_path file must exist"))
            .expect("full report must be valid JSON");
    assert_eq!(full_report["task_id"], report["task_id"]);
    assert!(full_report.get("ledger_summary").is_some());
    assert!(full_report.get("acceptance_history").is_some());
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

    // Oversized report must still serialize to valid JSON <= 3072 bytes
    let huge = DelegateReport {
        task_id: "task_big".into(),
        status: TaskStatus::Completed,
        exit_code: 0,
        exit_reason: "completed".into(),
        duration_ms: 100,
        mcp_tool_calls: 5,
        auto_relays: 0,
        chat_url: Some("https://gemini.google.com/app/1".into()),
        ui_mode: Some("task".into()),
        web_model: Some("Hydrogen".into()),
        requested_models: vec!["Hydrogen".into(), "Pro".into()],
        report_path: Some("D:/ws/.mcp-trash/reports/task_big.json".into()),
        acceptance_passed: Some(true),
        acceptance_attempts: 1,
        acceptance_summary: vec!["cargo test => PASS (exit=0, 120ms)".into()],
        summary: "S".repeat(20_000),
        changed_files: vec!["a.rs".into()],
        git_diff_stat: "D".repeat(20_000),
        risk_points: vec!["R".repeat(500)],
        questions: vec![],
        blockers: vec![],
        web_reply_excerpt: Some("W".repeat(20_000)),
        action_required: None,
        review: None,
    };
    let encoded = serialize_bounded_json(&huge, 3072);
    assert!(encoded.len() <= 3072, "len={}", encoded.len());
    let parsed: Value =
        serde_json::from_str(&encoded).expect("bounded JSON must remain valid JSON");
    assert_eq!(parsed["task_id"], "task_big");
    assert_eq!(parsed["exit_code"], 0);
    assert_eq!(parsed["acceptance_passed"], true);
    assert_eq!(
        parsed["report_path"],
        "D:/ws/.mcp-trash/reports/task_big.json"
    );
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
    assert_eq!(rejected.status.code(), Some(13));
    let rej_json: Value = serde_json::from_slice(&rejected.stdout).unwrap();
    assert_eq!(rej_json["ok"], false);
    assert_eq!(rej_json["exit_code"], 13);
    assert_eq!(rej_json["reason"], "gate_mismatch");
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

#[tokio::test]
async fn delegate_writes_full_report_to_custom_report_path() {
    let gw = GatewayGuard::spawn(true).await;
    let custom_report = gw._dir.path().join("custom/report.json");
    let (cdp_port, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::NormalMcp).await;
    let out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Custom report path test".into(),
        "--report-path".into(),
        custom_report.display().to_string(),
        "--max-stdout-bytes".into(),
        "2048".into(),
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
    assert!(out.stdout.len() <= 2048, "len={}", out.stdout.len());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(custom_report.is_file(), "custom report_path must exist");
    let full: Value = serde_json::from_slice(&fs::read(&custom_report).unwrap()).unwrap();
    assert_eq!(full["task_id"], report["task_id"]);
    assert_eq!(full["verification"], "cargo check ok");
}

#[tokio::test]
async fn candidate_model_fallback_cross_review_and_batch_queue_work() {
    let gw = GatewayGuard::spawn(true).await;

    // 1. Candidate model fallback: Hydrogen missing, Pro available -> falls back to Pro, exit 0.
    let (fb_cdp, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::FallbackModelPro).await;
    let fb_out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "fallback model test".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        fb_cdp.to_string(),
        "--ui-mode".into(),
        "task".into(),
        "--web-model".into(),
        "Hydrogen,Pro".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(
        fb_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&fb_out.stderr)
    );
    let fb_rep: Value = serde_json::from_slice(&fb_out.stdout).unwrap();
    assert_eq!(fb_rep["web_model"], "Pro");
    assert_eq!(fb_rep["requested_models"], json!(["Hydrogen", "Pro"]));

    // 2. Cross-review APPROVE: exit 0, primary session URL NOT overwritten by review session.
    let (rev_ok_cdp, _) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::CrossReviewApprove).await;
    let rev_ok_out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "cross review approve test".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        rev_ok_cdp.to_string(),
        "--cross-review".into(),
        "--fail-on-review-blocker".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(
        rev_ok_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&rev_ok_out.stderr)
    );
    assert!(rev_ok_out.stdout.len() <= 3072);
    let rev_ok_rep: Value = serde_json::from_slice(&rev_ok_out.stdout).unwrap();
    assert_eq!(rev_ok_rep["review"]["verdict"], "APPROVE");
    let saved_sess: Value = serde_json::from_slice(
        &fs::read(gw._dir.path().join("root/.mcp-trash/delegate-session.json")).unwrap(),
    )
    .unwrap();
    assert_ne!(
        saved_sess["chat_url"],
        "https://gemini.google.com/app/review_session_999"
    );

    // 3. Cross-review BLOCKER + --fail-on-review-blocker -> exit 14.
    let (rev_blk_cdp, _) =
        spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::CrossReviewBlocker).await;
    let rev_blk_out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "cross review blocker test".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        rev_blk_cdp.to_string(),
        "--cross-review".into(),
        "--fail-on-review-blocker".into(),
        "--timeout-sec".into(),
        "15".into(),
    ])
    .await;
    assert_eq!(rev_blk_out.status.code(), Some(14));
    assert!(rev_blk_out.stdout.len() <= 3072);
    let rev_blk_rep: Value = serde_json::from_slice(&rev_blk_out.stdout).unwrap();
    assert_eq!(rev_blk_rep["exit_code"], 14);
    assert_eq!(rev_blk_rep["exit_reason"], "review_rejected");
    assert_eq!(rev_blk_rep["review"]["verdict"], "CHANGES_REQUESTED");
    assert_eq!(rev_blk_rep["review"]["blocker_count"], 1);

    // 4. Batch queue: invalid manifest -> exit 1.
    let bad_manifest = gw._dir.path().join("bad_batch.json");
    fs::write(&bad_manifest, r#"{"tasks":[]}"#).unwrap();
    let bad_batch_out = run_cli(vec![
        "delegate-batch".into(),
        "--batch-file".into(),
        bad_manifest.to_str().unwrap().into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        rev_ok_cdp.to_string(),
    ])
    .await;
    assert_eq!(bad_batch_out.status.code(), Some(1));

    // 5. Batch queue: 2 tasks sequential success -> exit 0, report persisted, <= 3072B.
    let ok_manifest = gw._dir.path().join("ok_batch.json");
    fs::write(
        &ok_manifest,
        json!({
            "batch_id": "batch_e2e_ok",
            "tasks": [
                { "id": "step1", "prompt": "First batch task", "timeout_sec": 15 },
                { "id": "step2", "prompt": "Second batch task", "timeout_sec": 15 }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let (batch_cdp, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::NormalMcp).await;
    let ok_batch_out = run_cli(vec![
        "delegate-batch".into(),
        "--batch-file".into(),
        ok_manifest.to_str().unwrap().into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        batch_cdp.to_string(),
    ])
    .await;
    assert_eq!(
        ok_batch_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ok_batch_out.stderr)
    );
    assert!(ok_batch_out.stdout.len() <= 3072);
    let batch_rep: Value = serde_json::from_slice(&ok_batch_out.stdout).unwrap();
    assert_eq!(batch_rep["batch_id"], "batch_e2e_ok");
    assert_eq!(batch_rep["succeeded"], 2);
    assert_eq!(batch_rep["failed"], 0);
    assert_eq!(batch_rep["skipped"], 0);
    let batch_report_path = batch_rep["report_path"].as_str().unwrap();
    assert!(fs::metadata(batch_report_path).is_ok());

    // 6. Batch queue: blocking NeedsHuman(4) aborts remaining items as skipped.
    let (human_cdp, _) = spawn_mock_chrome(gw.port, gw.key.clone(), MockMode::LoginRedirect).await;
    let abort_manifest = gw._dir.path().join("abort_batch.json");
    fs::write(
        &abort_manifest,
        json!({
            "stop_on_error": false,
            "tasks": [
                { "id": "hit_login", "prompt": "Needs login", "timeout_sec": 15 },
                { "id": "should_skip", "prompt": "Never runs", "timeout_sec": 15 }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let abort_out = run_cli(vec![
        "delegate-batch".into(),
        "--batch-file".into(),
        abort_manifest.to_str().unwrap().into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        human_cdp.to_string(),
    ])
    .await;
    assert_eq!(abort_out.status.code(), Some(4));
    let abort_rep: Value = serde_json::from_slice(&abort_out.stdout).unwrap();
    assert_eq!(abort_rep["status"], "aborted");
    assert_eq!(abort_rep["skipped"], 1);
    assert_eq!(abort_rep["items"][1]["status"], "skipped");
}

#[tokio::test]
async fn extension_bridge_drives_delegate_and_auto_relay_without_cdp_port() {
    let gw = GatewayGuard::spawn(true).await;
    let closed_cdp_port = free_port();
    let gw_port = gw.port;
    let gw_key = gw.key.clone();

    type RecordedPrompt = (Option<String>, String);
    let sent_prompts: Arc<Mutex<Vec<RecordedPrompt>>> = Arc::new(Mutex::new(Vec::new()));
    let sent_ref = sent_prompts.clone();

    // Simulate the MV3 Chrome Extension Service Worker polling /local/bridge/poll on the gateway.
    let stop_bridge = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = stop_bridge.clone();
    let bridge_worker = tokio::spawn(async move {
        let state_reply = Arc::new(Mutex::new(String::new()));
        let reply_count = Arc::new(Mutex::new(0usize));
        let selected_model = Arc::new(Mutex::new("Neon".to_owned()));

        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            let poll_res: Result<Value, _> = get_json(
                gw_port,
                "/local/bridge/poll?timeout_ms=1500&version=0.5.2",
                Duration::from_secs(3),
            )
            .await;
            let Ok(body) = poll_res else {
                tokio::time::sleep(Duration::from_millis(30)).await;
                continue;
            };
            let Some(cmd) = body.get("command").filter(|v| !v.is_null()) else {
                continue;
            };
            let id = cmd["id"].as_u64().unwrap();
            let action = cmd["action"].as_str().unwrap_or("");
            let params = &cmd["params"];

            let data = match action {
                "list_tabs" => json!({
                    "tabs": [{
                        "id": "ext-tab-101",
                        "tab_id": 101,
                        "title": "Gemini",
                        "url": "https://gemini.google.com/app/ext_session_101",
                        "status": "complete"
                    }]
                }),
                "open_tab" => json!({
                    "id": "ext-tab-101",
                    "tab_id": 101,
                    "title": "Gemini",
                    "url": "https://gemini.google.com/app/ext_session_101",
                    "status": "complete"
                }),
                "activate_tab" => json!({ "ok": true }),
                "ensure_ui_mode" => json!({
                    "matched": true,
                    "observed": params["expected_mode"].as_str().unwrap_or("task")
                }),
                "ensure_web_model" => {
                    *selected_model.lock().unwrap() = "Pro".to_owned();
                    json!({ "matched": true, "observed": "Pro" })
                }
                "probe_page" => {
                    let r = state_reply.lock().unwrap().clone();
                    let rc = *reply_count.lock().unwrap();
                    let m = selected_model.lock().unwrap().clone();
                    json!({
                        "url": "https://gemini.google.com/app/ext_session_101",
                        "ready_state": "complete",
                        "logged_in": true,
                        "login_redirect": false,
                        "captcha_or_rate_limit": false,
                        "input_ready": true,
                        "send_enabled": true,
                        "generating": false,
                        "approval_card_visible": false,
                        "reply_count": rc,
                        "last_reply_len": r.len(),
                        "last_reply_preview": r,
                        "ui_mode": "task",
                        "web_model": m,
                    })
                }
                "read_last_reply" => {
                    let r = state_reply.lock().unwrap().clone();
                    json!({ "text": r })
                }
                "send_prompt" => {
                    let mention = params["mention"].as_str().map(str::to_owned);
                    let text = params["text"].as_str().unwrap_or("").to_owned();
                    sent_ref.lock().unwrap().push((mention, text.clone()));

                    if let Some(pos) = text.find("task_id=\"") {
                        let rest = &text[pos + 9..];
                        if let Some(end) = rest.find('"') {
                            let tid = rest[..end].to_owned();
                            let key = gw_key.clone();
                            let sr = state_reply.clone();
                            let rc = reply_count.clone();
                            tokio::spawn(async move {
                                let claim = json!({
                                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                                    "params": { "name": "get_pending_task", "arguments": { "task_id": tid } }
                                })
                                .to_string();
                                mcp_post(gw_port, &key, &claim).await;
                                // Emit checkpoint with GEMLATCH_RELAY: CONTINUE so watchdog auto-relays!
                                *sr.lock().unwrap() =
                                    "Phase 1 checkpoint saved.\nGEMLATCH_RELAY: CONTINUE"
                                        .to_owned();
                                *rc.lock().unwrap() = 1;
                            });
                        }
                    } else if text.contains("继续执行任务 ") {
                        let after = text.split("继续执行任务 ").nth(1).unwrap_or("");
                        let tid: String = after
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        let key = gw_key.clone();
                        let sr = state_reply.clone();
                        let rc = reply_count.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            *sr.lock().unwrap() = "All done via extension bridge!".to_owned();
                            *rc.lock().unwrap() = 2;
                            let done = json!({
                                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                                "params": {
                                    "name": "report_task_done",
                                    "arguments": {
                                        "task_id": tid,
                                        "status": "completed",
                                        "summary": "Completed via zero-9222 Extension Bridge after 1 auto-relay.",
                                        "changed_files": ["src/ext_bridge.rs"],
                                        "verification": "cargo test ok"
                                    }
                                }
                            })
                            .to_string();
                            mcp_post(gw_port, &key, &done).await;
                        });
                    }
                    json!({ "sent": true })
                }
                _ => json!({}),
            };

            let reply_body = json!({ "id": id, "ok": true, "data": data }).to_string();
            if let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", gw_port)).await {
                let req = format!(
                    "POST /local/bridge/reply HTTP/1.1\r\nHost: 127.0.0.1:{gw_port}\r\nOrigin: chrome-extension://abcdefghijklmnopabcdefghijklmnop\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{reply_body}",
                    reply_body.len()
                );
                let _ = stream.write_all(req.as_bytes()).await;
                let mut sink = Vec::new();
                let _ = stream.read_to_end(&mut sink).await;
            }
        }
    });

    // Wait until /health reports extension_bridge_connected = true
    let wait_bridge = Instant::now() + Duration::from_secs(3);
    loop {
        let h: Value = get_json(gw.port, "/health", Duration::from_secs(1))
            .await
            .unwrap();
        if h["extension_bridge_connected"] == true {
            break;
        }
        assert!(
            Instant::now() < wait_bridge,
            "extension bridge did not connect: {h}"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Also verify `task probe-cdp --port <gw.port> --cdp-port <closed_cdp_port>` succeeds via extension_bridge!
    let probe_out = run_cli(vec![
        "task".into(),
        "probe-cdp".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        closed_cdp_port.to_string(),
    ])
    .await;
    assert_eq!(probe_out.status.code(), Some(0));
    let probe_json: Value = serde_json::from_slice(&probe_out.stdout).unwrap();
    assert_eq!(probe_json["transport"], "extension_bridge");
    assert_eq!(probe_json["ok"], true);

    // Run `gemlatch delegate` with closed `--cdp-port` -> falls back to connected Extension Bridge,
    // enforces ui_mode="task" and web_model="Hydrogen,Pro" (-> Pro), auto-relays once, and completes!
    let del_out = run_cli(vec![
        "delegate".into(),
        "--prompt".into(),
        "Test zero-CDP delegation".into(),
        "--port".into(),
        gw.port.to_string(),
        "--cdp-port".into(),
        closed_cdp_port.to_string(),
        "--mention".into(),
        "gemlatch".into(),
        "--ui-mode".into(),
        "task".into(),
        "--web-model".into(),
        "Hydrogen,Pro".into(),
        "--timeout-sec".into(),
        "30".into(),
    ])
    .await;
    stop_bridge.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = bridge_worker.await;

    assert_eq!(
        del_out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&del_out.stderr)
    );
    let rep: Value = serde_json::from_slice(&del_out.stdout).unwrap();
    assert_eq!(rep["status"], "completed");
    assert_eq!(rep["ui_mode"], "task");
    assert_eq!(rep["web_model"], "Pro");
    assert_eq!(rep["auto_relays"], 1);
    assert_eq!(sent_prompts.lock().unwrap().len(), 2);
}

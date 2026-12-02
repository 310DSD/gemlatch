use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use gemlatch::cdp::{CdpClient, CdpError, validate_loopback_ws};
use gemlatch::local_http::validate_loopback_host;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

async fn spawn_mock_cdp() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        // Send an unsolicited CDP event before any responses to verify filtering.
        let _ = ws
            .send(Message::Text(
                json!({"method": "Page.loadEventFired", "params": {"timestamp": 1.0}})
                    .to_string()
                    .into(),
            ))
            .await;

        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else { continue };
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap_or("");
            match method {
                "Runtime.evaluate" => {
                    // Emit another noise event first.
                    let _ = ws
                        .send(Message::Text(
                            json!({"method": "Runtime.consoleAPICalled", "params": {}})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let resp = json!({
                        "id": id,
                        "result": { "result": { "type": "object", "value": { "echo": expr } } }
                    });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
                "Slow.method" => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                "Disconnect.now" => {
                    let _ = ws.close(None).await;
                    break;
                }
                _ => {
                    let resp = json!({ "id": id, "result": { "ok": true } });
                    let _ = ws.send(Message::Text(resp.to_string().into())).await;
                }
            }
        }
    });
    (format!("ws://127.0.0.1:{port}/devtools/page/mock"), handle)
}

#[tokio::test]
async fn cdp_correlates_ids_ignores_events_and_handles_timeout_and_disconnect() {
    let (ws_url, _server) = spawn_mock_cdp().await;
    let client = CdpClient::connect(&ws_url, Duration::from_secs(3))
        .await
        .unwrap();

    let val = client.eval_json("1 + 1").await.unwrap();
    assert_eq!(val["echo"], "1 + 1");

    // Concurrent calls should correlate cleanly.
    let (r1, r2) = tokio::join!(client.eval_json("first"), client.eval_json("second"));
    assert_eq!(r1.unwrap()["echo"], "first");
    assert_eq!(r2.unwrap()["echo"], "second");

    // Timeout works cleanly.
    let err = client
        .call("Slow.method", json!({}), Duration::from_millis(80))
        .await
        .unwrap_err();
    assert!(matches!(err, CdpError::Timeout { .. }), "{err:?}");

    // Disconnect fails pending call cleanly.
    let err = client
        .call("Disconnect.now", json!({}), Duration::from_secs(2))
        .await
        .unwrap_err();
    assert!(matches!(err, CdpError::Closed), "{err:?}");
}

#[test]
fn loopback_guards_reject_remote_hosts() {
    assert!(validate_loopback_host("127.0.0.1").is_ok());
    assert!(validate_loopback_host("localhost").is_ok());
    assert!(validate_loopback_host("example.com").is_err());

    assert!(validate_loopback_ws("ws://127.0.0.1:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("ws://localhost:9222/devtools/page/1").is_ok());
    assert!(validate_loopback_ws("wss://127.0.0.1:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://192.168.1.5:9222/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://127.0.0.1:9222@evil.com/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://127.0.0.1@evil.com/devtools/page/1").is_err());
    assert!(validate_loopback_ws("ws://user:pass@127.0.0.1:9222/devtools/page/1").is_err());
}

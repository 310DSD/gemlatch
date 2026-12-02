//! Minimal pure-Rust Chrome DevTools Protocol (CDP) loopback client (no TLS).
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::local_http::{LocalHttpError, get_json, put_json};

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("non-loopback WebSocket URL is forbidden: {0}")]
    NonLoopbackWs(String),
    #[error("HTTP discovery error: {0}")]
    Http(#[from] LocalHttpError),
    #[error("WebSocket error: {0}")]
    Ws(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("CDP connection closed")]
    Closed,
    #[error("CDP call '{method}' timed out after {timeout_ms} ms")]
    Timeout { method: String, timeout_ms: u64 },
    #[error("CDP protocol error: {0}")]
    Protocol(String),
    #[error("CDP JS exception: {0}")]
    JsException(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CdpTarget {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

pub async fn list_targets(cdp_port: u16, timeout: Duration) -> Result<Vec<CdpTarget>, CdpError> {
    Ok(get_json(cdp_port, "/json/list", timeout).await?)
}

pub async fn open_tab(cdp_port: u16, url: &str, timeout: Duration) -> Result<CdpTarget, CdpError> {
    let path = format!("/json/new?{url}");
    match put_json(cdp_port, &path, timeout).await {
        Ok(target) => Ok(target),
        Err(LocalHttpError::HttpStatus { status: 405, .. }) => {
            Ok(get_json(cdp_port, &path, timeout).await?)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn validate_loopback_ws(ws_url: &str) -> Result<(), CdpError> {
    let uri: axum::http::Uri = ws_url
        .parse()
        .map_err(|_| CdpError::NonLoopbackWs(ws_url.to_owned()))?;
    if uri.scheme_str() != Some("ws") {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    }
    let Some(authority) = uri.authority() else {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    };
    // Explicitly reject userinfo (e.g. ws://127.0.0.1:9222@evil.com/path).
    if authority.as_str().contains('@') {
        return Err(CdpError::NonLoopbackWs(ws_url.to_owned()));
    }
    if matches!(authority.host(), "127.0.0.1" | "localhost") {
        Ok(())
    } else {
        Err(CdpError::NonLoopbackWs(ws_url.to_owned()))
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CdpError>>>>>;

pub struct CdpClient {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    _reader: tokio::task::JoinHandle<()>,
    _writer: tokio::task::JoinHandle<()>,
}

impl CdpClient {
    pub async fn connect(ws_url: &str, connect_timeout: Duration) -> Result<Self, CdpError> {
        validate_loopback_ws(ws_url)?;
        let (ws_stream, _) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(ws_url))
                .await
                .map_err(|_| CdpError::Timeout {
                    method: "connect".into(),
                    timeout_ms: connect_timeout.as_millis() as u64,
                })??;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        let writer_pending = pending.clone();
        let writer = tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if ws_sink.send(Message::Text(text.into())).await.is_err() {
                    fail_all_pending(&writer_pending);
                    break;
                }
            }
        });

        let reader_pending = pending.clone();
        let reader = tokio::spawn(async move {
            while let Some(item) = ws_source.next().await {
                let Ok(msg) = item else {
                    break;
                };
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                // Ignore unsolicited CDP events (no numeric "id").
                let Some(id) = val.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let waiter = reader_pending
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(&id));
                if let Some(waiter) = waiter {
                    if let Some(err) = val.get("error") {
                        let _ = waiter.send(Err(CdpError::Protocol(err.to_string())));
                    } else {
                        let result = val.get("result").cloned().unwrap_or(Value::Null);
                        let _ = waiter.send(Ok(result));
                    }
                }
            }
            fail_all_pending(&reader_pending);
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            tx,
            pending,
            _reader: reader,
            _writer: writer,
        })
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().map_err(|_| CdpError::Closed)?;
            map.insert(id, resp_tx);
        }
        let payload = json!({ "id": id, "method": method, "params": params }).to_string();
        if self.tx.send(payload).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(CdpError::Closed);
        }
        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(CdpError::Timeout {
                    method: method.to_owned(),
                    timeout_ms: timeout.as_millis() as u64,
                })
            }
        }
    }

    pub async fn navigate(&self, url: &str) -> Result<Value, CdpError> {
        self.call(
            "Page.navigate",
            json!({ "url": url }),
            Duration::from_secs(10),
        )
        .await
    }

    pub async fn bring_to_front(&self) -> Result<(), CdpError> {
        let _ = self
            .call("Page.bringToFront", json!({}), Duration::from_secs(5))
            .await?;
        Ok(())
    }

    pub async fn eval_json(&self, expression: &str) -> Result<Value, CdpError> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
                Duration::from_secs(10),
            )
            .await?;
        if let Some(details) = res.get("exceptionDetails") {
            return Err(CdpError::JsException(details.to_string()));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub async fn insert_text(&self, text: &str) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Input.insertText",
                json!({ "text": text }),
                Duration::from_secs(10),
            )
            .await?;
        Ok(())
    }

    pub async fn press_key(&self, key: &str, code: &str, key_code: i64) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "rawKeyDown",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code,
                }),
                Duration::from_secs(5),
            )
            .await?;
        if key == "Enter" {
            let _ = self
                .call(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": "char",
                        "text": "\r",
                        "unmodifiedText": "\r",
                        "key": key,
                        "code": code,
                        "windowsVirtualKeyCode": key_code,
                        "nativeVirtualKeyCode": key_code,
                    }),
                    Duration::from_secs(5),
                )
                .await?;
        }
        let _ = self
            .call(
                "Input.dispatchKeyEvent",
                json!({
                    "type": "keyUp",
                    "key": key,
                    "code": code,
                    "windowsVirtualKeyCode": key_code,
                    "nativeVirtualKeyCode": key_code,
                }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    pub async fn mouse_click(&self, x: f64, y: f64) -> Result<(), CdpError> {
        let _ = self
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                }),
                Duration::from_secs(5),
            )
            .await?;
        let _ = self
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": 1,
                }),
                Duration::from_secs(5),
            )
            .await?;
        let _ = self
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": 1,
                }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        self._reader.abort();
        self._writer.abort();
    }
}

fn fail_all_pending(pending: &PendingMap) {
    if let Ok(mut map) = pending.lock() {
        for (_, waiter) in map.drain() {
            let _ = waiter.send(Err(CdpError::Closed));
        }
    }
}

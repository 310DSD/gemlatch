//! Zero-CDP loopback bridge between `gemlatch delegate` and the everyday Chrome MV3 extension.
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};

use crate::cdp::CdpError;
use crate::gemini_dom::{DomError, DomSelectors, PageProbe};
use crate::local_http::{LocalHttpError, get_json, post_json};

const STALE_BRIDGE_GRACE: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeCommand {
    pub id: u64,
    pub action: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeExecRequest {
    pub action: String,
    #[serde(default)]
    pub params: Value,
    pub timeout_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeReplyRequest {
    pub id: u64,
    pub ok: bool,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeStatusSnapshot {
    pub connected: bool,
    pub active_pollers: usize,
    pub pending_commands: usize,
    pub in_flight_commands: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms_ago: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BridgeTab {
    pub id: String,
    pub tab_id: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub status: String,
}

struct BrokerState {
    active_pollers: usize,
    last_seen_at: Option<Instant>,
    extension_version: Option<String>,
    pending: VecDeque<BridgeCommand>,
    waiters: HashMap<u64, oneshot::Sender<BridgeReplyRequest>>,
}

pub struct BridgeBroker {
    next_id: AtomicU64,
    state: Mutex<BrokerState>,
    cmd_notify: Notify,
    connect_notify: Notify,
}

struct PollerGuard<'a> {
    broker: &'a BridgeBroker,
}

impl Drop for PollerGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.broker.state.lock() {
            state.active_pollers = state.active_pollers.saturating_sub(1);
        }
    }
}

impl Default for BridgeBroker {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            state: Mutex::new(BrokerState {
                active_pollers: 0,
                last_seen_at: None,
                extension_version: None,
                pending: VecDeque::new(),
                waiters: HashMap::new(),
            }),
            cmd_notify: Notify::new(),
            connect_notify: Notify::new(),
        }
    }
}

impl BridgeBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_connected(&self) -> bool {
        let state = self.state.lock().expect("bridge broker mutex poisoned");
        state.active_pollers > 0
            || state
                .last_seen_at
                .is_some_and(|t| t.elapsed() < STALE_BRIDGE_GRACE)
    }

    pub fn status(&self) -> BridgeStatusSnapshot {
        let state = self.state.lock().expect("bridge broker mutex poisoned");
        let connected = state.active_pollers > 0
            || state
                .last_seen_at
                .is_some_and(|t| t.elapsed() < STALE_BRIDGE_GRACE);
        BridgeStatusSnapshot {
            connected,
            active_pollers: state.active_pollers,
            pending_commands: state.pending.len(),
            in_flight_commands: state.waiters.len(),
            extension_version: state.extension_version.clone(),
            last_seen_ms_ago: state.last_seen_at.map(|t| t.elapsed().as_millis() as u64),
        }
    }

    pub async fn poll(
        &self,
        wait_timeout: Duration,
        ext_version: Option<String>,
    ) -> Option<BridgeCommand> {
        {
            let mut state = self.state.lock().expect("bridge broker mutex poisoned");
            state.active_pollers = state.active_pollers.saturating_add(1);
            state.last_seen_at = Some(Instant::now());
            if let Some(v) = ext_version.filter(|s| !s.trim().is_empty()) {
                state.extension_version = Some(v);
            }
        }
        self.connect_notify.notify_waiters();
        let _guard = PollerGuard { broker: self };

        let deadline = Instant::now() + wait_timeout;
        loop {
            let notified = self.cmd_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            {
                let mut state = self.state.lock().expect("bridge broker mutex poisoned");
                if let Some(cmd) = state.pending.pop_front() {
                    state.last_seen_at = Some(Instant::now());
                    return Some(cmd);
                }
            }

            let now = Instant::now();
            if now >= deadline {
                if let Ok(mut state) = self.state.lock() {
                    state.last_seen_at = Some(Instant::now());
                }
                return None;
            }
            if tokio::time::timeout(deadline - now, notified)
                .await
                .is_err()
            {
                if let Ok(mut state) = self.state.lock() {
                    state.last_seen_at = Some(Instant::now());
                }
                return None;
            }
        }
    }

    pub fn submit_reply(&self, reply: BridgeReplyRequest) -> bool {
        let tx = {
            let mut state = self.state.lock().expect("bridge broker mutex poisoned");
            state.last_seen_at = Some(Instant::now());
            state.waiters.remove(&reply.id)
        };
        if let Some(tx) = tx {
            let _ = tx.send(reply);
            true
        } else {
            false
        }
    }

    pub async fn execute(&self, req: BridgeExecRequest) -> Result<Value, (u16, String)> {
        if !self.is_connected() {
            let connected_fut = async {
                loop {
                    let notified = self.connect_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.is_connected() {
                        break;
                    }
                    notified.await;
                }
            };
            if tokio::time::timeout(Duration::from_millis(3500), connected_fut)
                .await
                .is_err()
            {
                return Err((
                    503,
                    "GemLatch Chrome Extension Bridge is not connected".to_owned(),
                ));
            }
        }

        let timeout_ms = req.timeout_ms.unwrap_or(15_000).clamp(500, 60_000);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.state.lock().expect("bridge broker mutex poisoned");
            state.waiters.insert(id, tx);
            state.pending.push_back(BridgeCommand {
                id,
                action: req.action.clone(),
                params: req.params,
            });
        }
        self.cmd_notify.notify_one();

        match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
            Ok(Ok(reply)) => {
                if reply.ok {
                    Ok(reply.data)
                } else {
                    Err((
                        502,
                        reply
                            .error
                            .unwrap_or_else(|| format!("extension action '{}' failed", req.action)),
                    ))
                }
            }
            _ => {
                if let Ok(mut state) = self.state.lock() {
                    state.waiters.remove(&id);
                    state.pending.retain(|cmd| cmd.id != id);
                }
                Err((
                    504,
                    format!(
                        "extension bridge action '{}' timed out after {} ms",
                        req.action, timeout_ms
                    ),
                ))
            }
        }
    }
}

#[derive(Deserialize)]
struct ExecEnvelope {
    ok: bool,
    #[serde(default)]
    data: Value,
    #[serde(default)]
    error: Option<String>,
}

async fn call_bridge(
    port: u16,
    action: &str,
    params: Value,
    timeout_ms: u64,
) -> Result<Value, String> {
    let http_timeout = Duration::from_millis(timeout_ms.saturating_add(3_000));
    let resp: Result<ExecEnvelope, LocalHttpError> = post_json(
        port,
        "/local/bridge/exec",
        &json!({
            "action": action,
            "params": params,
            "timeout_ms": timeout_ms,
        }),
        http_timeout,
    )
    .await;
    match resp {
        Ok(env) if env.ok => Ok(env.data),
        Ok(env) => Err(env
            .error
            .unwrap_or_else(|| format!("extension bridge action '{action}' failed"))),
        Err(LocalHttpError::HttpStatus { body, .. }) => {
            if let Ok(parsed) = serde_json::from_str::<ExecEnvelope>(&body)
                && let Some(err) = parsed.error
            {
                return Err(err);
            }
            Err(body)
        }
        Err(err) => Err(err.to_string()),
    }
}

pub async fn client_status(port: u16) -> Option<BridgeStatusSnapshot> {
    get_json::<BridgeStatusSnapshot>(port, "/local/bridge/status", Duration::from_millis(1200))
        .await
        .ok()
}

pub async fn client_list_tabs(port: u16) -> Result<Vec<BridgeTab>, String> {
    let data = call_bridge(port, "list_tabs", json!({}), 6_000).await?;
    let tabs = data
        .get("tabs")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    serde_json::from_value(tabs).map_err(|e| format!("invalid list_tabs payload: {e}"))
}

pub async fn client_open_tab(port: u16, url: &str) -> Result<BridgeTab, String> {
    let data = call_bridge(port, "open_tab", json!({ "url": url }), 10_000).await?;
    serde_json::from_value(data).map_err(|e| format!("invalid open_tab payload: {e}"))
}

pub async fn client_activate_tab(port: u16, tab_id: i64) -> Result<(), String> {
    let _ = call_bridge(port, "activate_tab", json!({ "tab_id": tab_id }), 5_000).await?;
    Ok(())
}

pub async fn client_probe_page(
    port: u16,
    tab_id: i64,
    selectors: &DomSelectors,
) -> Result<PageProbe, DomError> {
    let data = call_bridge(
        port,
        "probe_page",
        json!({ "tab_id": tab_id, "selectors": selectors }),
        8_000,
    )
    .await
    .map_err(|e| DomError::Cdp(CdpError::Protocol(e)))?;
    Ok(serde_json::from_value(data).unwrap_or_default())
}

pub async fn client_read_last_reply(
    port: u16,
    tab_id: i64,
    selectors: &DomSelectors,
) -> Result<String, DomError> {
    let data = call_bridge(
        port,
        "read_last_reply",
        json!({ "tab_id": tab_id, "selectors": selectors }),
        8_000,
    )
    .await
    .map_err(|e| DomError::Cdp(CdpError::Protocol(e)))?;
    Ok(data
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned())
}

pub async fn client_ensure_ui_mode(
    port: u16,
    tab_id: i64,
    selectors: &DomSelectors,
    expected_mode: &str,
) -> Result<String, DomError> {
    let data = call_bridge(
        port,
        "ensure_ui_mode",
        json!({
            "tab_id": tab_id,
            "selectors": selectors,
            "expected_mode": expected_mode,
        }),
        12_000,
    )
    .await
    .map_err(|e| DomError::Cdp(CdpError::Protocol(e)))?;
    if data.get("matched").and_then(Value::as_bool) == Some(true) {
        let obs = data
            .get("observed")
            .and_then(Value::as_str)
            .unwrap_or(expected_mode)
            .to_owned();
        Ok(obs)
    } else {
        let observed = data
            .get("observed")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Err(DomError::UiModeMismatch {
            expected: expected_mode.to_owned(),
            observed,
        })
    }
}

pub async fn client_ensure_web_model_candidates(
    port: u16,
    tab_id: i64,
    selectors: &DomSelectors,
    candidates: &[String],
) -> Result<String, DomError> {
    if candidates.is_empty() {
        return Ok(String::new());
    }
    let data = call_bridge(
        port,
        "ensure_web_model",
        json!({
            "tab_id": tab_id,
            "selectors": selectors,
            "candidates": candidates,
        }),
        18_000,
    )
    .await
    .map_err(|e| DomError::Cdp(CdpError::Protocol(e)))?;
    if data.get("matched").and_then(Value::as_bool) == Some(true) {
        let obs = data
            .get("observed")
            .and_then(Value::as_str)
            .unwrap_or(&candidates[0])
            .to_owned();
        Ok(obs)
    } else {
        let available = data
            .get("available")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let observed = data
            .get("observed")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Err(DomError::ModelCandidatesMismatch {
            requested: candidates.to_vec(),
            available,
            observed,
        })
    }
}

pub async fn client_send_prompt(
    port: u16,
    tab_id: i64,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
    quiet: bool,
) -> Result<bool, DomError> {
    let data = call_bridge(
        port,
        "send_prompt",
        json!({
            "tab_id": tab_id,
            "selectors": selectors,
            "mention": mention,
            "text": text,
            "quiet": quiet,
        }),
        20_000,
    )
    .await
    .map_err(|e| DomError::Cdp(CdpError::Protocol(e)))?;
    if let Some(kind) = data.get("error_kind").and_then(Value::as_str) {
        return match kind {
            "input_not_found" => Err(DomError::InputNotFound),
            _ => Err(DomError::SendFailed),
        };
    }
    Ok(data.get("sent").and_then(Value::as_bool).unwrap_or(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn broker_dispatches_commands_correlates_replies_and_tracks_connection() {
        let broker = BridgeBroker::new();
        assert!(!broker.is_connected());

        let poll_broker = broker.clone();
        let poller = tokio::spawn(async move {
            let cmd = poll_broker
                .poll(Duration::from_secs(5), Some("0.5.1".into()))
                .await
                .expect("expected command");
            assert_eq!(cmd.action, "list_tabs");
            assert!(poll_broker.submit_reply(BridgeReplyRequest {
                id: cmd.id,
                ok: true,
                data: json!({ "tabs": [{ "id": "ext-tab-7", "tab_id": 7, "url": "https://gemini.google.com/app" }] }),
                error: None,
            }));
        });

        let res = broker
            .execute(BridgeExecRequest {
                action: "list_tabs".into(),
                params: json!({}),
                timeout_ms: Some(3_000),
            })
            .await
            .unwrap();
        poller.await.unwrap();
        assert_eq!(res["tabs"][0]["tab_id"], 7);
        assert!(broker.is_connected());
        assert_eq!(broker.status().extension_version.as_deref(), Some("0.5.1"));
    }
}

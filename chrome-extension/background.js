'use strict';

const EXTENSION_VERSION = chrome.runtime.getManifest().version || '0.5.2';
const KEEPALIVE_ALARM = 'gemlatch-bridge-keepalive';

const DEFAULT_CONFIG = {
  enabled: true,
  bridgeEnabled: true,
  continueText: '继续',
  maxRelays: 5,
  stableSeconds: 2.5,
  countdownSeconds: 1.5,
  gatewayPort: 3006
};

let bridgeLoopRunning = false;
let pollAbortController = null;
let bridgeConnected = false;
const scheduledTabWakes = new Map();

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function sanitizePort(port) {
  const n = Number(port);
  return Number.isInteger(n) && n >= 1 && n <= 65535 ? n : 3006;
}

async function getStoredConfig() {
  const stored = await chrome.storage.local.get(DEFAULT_CONFIG);
  return { ...DEFAULT_CONFIG, ...stored, gatewayPort: sanitizePort(stored.gatewayPort) };
}

async function updateGlobalBadge(enabled) {
  try {
    if (!enabled) {
      await chrome.action.setBadgeText({ text: 'OFF' });
      await chrome.action.setBadgeBackgroundColor({ color: '#6b7280' });
    } else {
      await chrome.action.setBadgeText({ text: '' });
      await chrome.action.setBadgeBackgroundColor({ color: '#10b981' });
    }
  } catch (_) {}
}

function setupKeepaliveAlarm() {
  try {
    chrome.alarms.create(KEEPALIVE_ALARM, { periodInMinutes: 0.4 });
  } catch (_) {}
}

async function fetchWithTimeout(url, options, timeoutMs) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const resp = await fetch(url, { ...options, signal: controller.signal, cache: 'no-store' });
    if (!resp.ok) {
      return { reachable: false, status: resp.status };
    }
    const data = await resp.json();
    return { reachable: true, data };
  } catch (_) {
    return { reachable: false };
  } finally {
    clearTimeout(timer);
  }
}

async function sendToContentWithAutoInject(tabId, payload) {
  try {
    return await chrome.tabs.sendMessage(tabId, payload);
  } catch (err) {
    const msg = String((err && err.message) || err || '');
    if (
      msg.includes('Receiving end does not exist') ||
      msg.includes('Could not establish connection')
    ) {
      await chrome.scripting.executeScript({
        target: { tabId },
        files: ['content.js']
      });
      await sleep(160);
      return await chrome.tabs.sendMessage(tabId, payload);
    }
    throw err;
  }
}

function emptyLoadingProbe(url, readyState, loginRedirect = false) {
  return {
    url: url || '',
    ready_state: readyState || 'loading',
    logged_in: false,
    login_redirect: Boolean(loginRedirect),
    captcha_or_rate_limit: false,
    input_ready: false,
    send_enabled: false,
    generating: false,
    approval_card_visible: false,
    reply_count: 0,
    last_reply_len: 0,
    last_reply_preview: '',
    ui_mode: null,
    web_model: null
  };
}

async function executeBridgeAction(action, params) {
  const p = params || {};

  if (action === 'list_tabs') {
    const allTabs = await chrome.tabs.query({});
    const tabs = allTabs
      .filter((t) => {
        const u = (t.url || '').toLowerCase();
        return u.includes('gemini.google.com') || u.includes('accounts.google.com');
      })
      .map((t) => ({
        id: `ext-tab-${t.id}`,
        tab_id: t.id,
        title: t.title || '',
        url: t.url || '',
        status: t.status || ''
      }));
    return { tabs };
  }

  if (action === 'reinject_tabs') {
    await injectOpenGeminiTabs();
    return { ok: true, version: EXTENSION_VERSION };
  }

  if (action === 'reload_extension') {
    setTimeout(() => {
      try {
        chrome.runtime.reload();
      } catch (_) {}
    }, 120);
    return { ok: true, version: EXTENSION_VERSION };
  }

  if (action === 'open_tab') {
    const targetUrl = p.url || 'https://gemini.google.com/app';
    const created = await chrome.tabs.create({ url: targetUrl, active: true });
    return {
      id: `ext-tab-${created.id}`,
      tab_id: created.id,
      title: created.title || '',
      url: created.url || created.pendingUrl || targetUrl,
      status: created.status || 'loading'
    };
  }

  const numTabId = Number(p.tab_id);
  if (!Number.isInteger(numTabId) || numTabId < 0) {
    throw new Error(`Invalid tab_id: ${p.tab_id}`);
  }

  if (action === 'activate_tab') {
    const updated = await chrome.tabs.update(numTabId, { active: true });
    return { ok: true, url: (updated && updated.url) || '' };
  }

  const tab = await chrome.tabs.get(numTabId);
  const tabUrl = tab.url || tab.pendingUrl || '';
  const lowerUrl = tabUrl.toLowerCase();
  const isLoginUrl = lowerUrl.includes('accounts.google.com') || lowerUrl.includes('servicelogin');

  if (action === 'probe_page') {
    if (isLoginUrl) {
      return emptyLoadingProbe(tabUrl, tab.status || 'complete', true);
    }
    if (tab.status !== 'complete' || !lowerUrl.startsWith('https://gemini.google.com')) {
      return emptyLoadingProbe(tabUrl, tab.status || 'loading', false);
    }
    try {
      const probe = await sendToContentWithAutoInject(numTabId, {
        type: 'GEMLATCH_BRIDGE_OP',
        op: 'probe_page',
        params: p
      });
      return probe || emptyLoadingProbe(tabUrl, tab.status || 'loading', false);
    } catch (_) {
      return emptyLoadingProbe(tabUrl, 'loading', false);
    }
  }

  if (isLoginUrl) {
    throw new Error('Tab redirected to Google login');
  }

  return await sendToContentWithAutoInject(numTabId, {
    type: 'GEMLATCH_BRIDGE_OP',
    op: action,
    params: p
  });
}

async function handleAndReplyCommand(port, cmd) {
  let payload;
  try {
    const data = await executeBridgeAction(cmd.action, cmd.params);
    payload = { id: cmd.id, ok: true, data: data ?? {} };
  } catch (err) {
    payload = {
      id: cmd.id,
      ok: false,
      data: {},
      error: String((err && err.message) || err || 'extension bridge error')
    };
  }
  await fetchWithTimeout(
    `http://127.0.0.1:${port}/local/bridge/reply`,
    {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(payload)
    },
    5000
  );
}

async function ensureBridgeLoop() {
  if (bridgeLoopRunning) return;
  bridgeLoopRunning = true;
  try {
    while (true) {
      // Calling a chrome.* API on each iteration resets Chromium's MV3 30s SW idle timer.
      try {
        await chrome.runtime.getPlatformInfo();
      } catch (_) {}

      const cfg = await getStoredConfig();
      if (cfg.bridgeEnabled === false) {
        bridgeConnected = false;
        break;
      }

      const port = cfg.gatewayPort;
      const pollUrl = `http://127.0.0.1:${port}/local/bridge/poll?timeout_ms=20000&version=${encodeURIComponent(EXTENSION_VERSION)}`;
      const controller = new AbortController();
      pollAbortController = controller;
      const timer = setTimeout(() => controller.abort(), 24000);

      let shouldBackoff = false;
      try {
        const resp = await fetch(pollUrl, {
          method: 'GET',
          signal: controller.signal,
          cache: 'no-store'
        });
        if (resp.ok) {
          bridgeConnected = true;
          const body = await resp.json();
          if (body && body.command && typeof body.command.id === 'number') {
            void handleAndReplyCommand(port, body.command);
          }
        } else {
          bridgeConnected = false;
          shouldBackoff = true;
        }
      } catch (_) {
        bridgeConnected = false;
        shouldBackoff = true;
      } finally {
        clearTimeout(timer);
        if (pollAbortController === controller) {
          pollAbortController = null;
        }
      }

      if (shouldBackoff) {
        await sleep(1200);
      }
    }
  } finally {
    bridgeLoopRunning = false;
    bridgeConnected = false;
  }
}

async function injectOpenGeminiTabs() {
  try {
    const tabs = await chrome.tabs.query({ url: 'https://gemini.google.com/*' });
    for (const tab of tabs) {
      if (tab && Number.isInteger(tab.id)) {
        try {
          await chrome.scripting.executeScript({
            target: { tabId: tab.id },
            files: ['content.js']
          });
        } catch (_) {}
      }
    }
  } catch (_) {}
}

function restartBridgeLoop() {
  if (pollAbortController) {
    try {
      pollAbortController.abort();
    } catch (_) {}
  }
  void ensureBridgeLoop();
}

chrome.runtime.onInstalled.addListener(async () => {
  const cfg = await getStoredConfig();
  await chrome.storage.local.set(cfg);
  await updateGlobalBadge(cfg.enabled);
  setupKeepaliveAlarm();
  await injectOpenGeminiTabs();
  void ensureBridgeLoop();
});

chrome.runtime.onStartup.addListener(async () => {
  const cfg = await getStoredConfig();
  await updateGlobalBadge(cfg.enabled);
  setupKeepaliveAlarm();
  await injectOpenGeminiTabs();
  void ensureBridgeLoop();
});

async function wakeOpenGeminiTabs() {
  try {
    const cfg = await getStoredConfig();
    if (!cfg.enabled) return;
    const tabs = await chrome.tabs.query({ url: 'https://gemini.google.com/*' });
    for (const tab of tabs) {
      if (tab && Number.isInteger(tab.id) && tab.status === 'complete') {
        try {
          await sendToContentWithAutoInject(tab.id, { type: 'GEMLATCH_WAKE_TICK' });
        } catch (_) {}
      }
    }
  } catch (_) {}
}

chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm && alarm.name === KEEPALIVE_ALARM) {
    void ensureBridgeLoop();
    void wakeOpenGeminiTabs();
  }
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area !== 'local') return;
  if (changes.enabled) {
    void updateGlobalBadge(Boolean(changes.enabled.newValue));
  }
  if (changes.gatewayPort || changes.bridgeEnabled) {
    restartBridgeLoop();
  }
});

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg.type !== 'string') {
    return false;
  }

  if (msg.type === 'GEMLATCH_SW_PING') {
    void ensureBridgeLoop();
    sendResponse({ ok: true, bridgeConnected });
    return false;
  }

  if (msg.type === 'GEMLATCH_SW_SLEEP') {
    const ms = Math.min(15000, Math.max(0, Number(msg.ms) || 0));
    setTimeout(() => {
      try {
        sendResponse({ ok: true });
      } catch (_) {}
    }, ms);
    return true;
  }

  if (msg.type === 'GEMLATCH_SCHEDULE_TICK' && sender.tab && sender.tab.id != null) {
    const tabId = sender.tab.id;
    const delayMs = Math.min(15000, Math.max(80, Number(msg.delayMs) || 1000));
    const prev = scheduledTabWakes.get(tabId);
    if (prev) clearTimeout(prev);
    const timer = setTimeout(async () => {
      scheduledTabWakes.delete(tabId);
      try {
        await chrome.tabs.sendMessage(tabId, { type: 'GEMLATCH_WAKE_TICK' });
      } catch (_) {}
    }, delayMs);
    scheduledTabWakes.set(tabId, timer);
    sendResponse({ ok: true });
    return false;
  }

  if (msg.type === 'GEMLATCH_BRIDGE_LOCAL_STATE') {
    void ensureBridgeLoop();
    sendResponse({ ok: true, bridgeConnected, version: EXTENSION_VERSION });
    return false;
  }

  if (msg.type === 'GEMLATCH_GATEWAY_STATE') {
    void ensureBridgeLoop();
    (async () => {
      const cfg = await getStoredConfig();
      const port = sanitizePort(msg.port || cfg.gatewayPort);
      const url = `http://127.0.0.1:${port}/local/relay/extension-state`;
      const res = await fetchWithTimeout(url, { method: 'GET' }, 450);
      sendResponse({ ...res, bridgeConnected });
    })();
    return true;
  }

  if (msg.type === 'GEMLATCH_GATEWAY_ACK') {
    (async () => {
      const cfg = await getStoredConfig();
      const port = sanitizePort(msg.port || cfg.gatewayPort);
      const url = `http://127.0.0.1:${port}/local/relay/extension-ack`;
      const res = await fetchWithTimeout(
        url,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ increment_streak: Boolean(msg.incrementStreak) })
        },
        550
      );
      sendResponse(res);
    })();
    return true;
  }

  if (msg.type === 'GEMLATCH_TAB_BADGE' && sender.tab && sender.tab.id != null) {
    (async () => {
      try {
        const text = msg.text ? String(msg.text) : '';
        await chrome.action.setBadgeText({ tabId: sender.tab.id, text });
        if (text) {
          await chrome.action.setBadgeBackgroundColor({
            tabId: sender.tab.id,
            color: msg.color || '#10b981'
          });
        }
      } catch (_) {}
      sendResponse({ ok: true });
    })();
    return true;
  }

  return false;
});

setupKeepaliveAlarm();
void ensureBridgeLoop();

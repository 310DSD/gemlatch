'use strict';

const DEFAULT_CONFIG = {
  enabled: true,
  continueText: '继续',
  maxRelays: 5,
  stableSeconds: 2.5,
  countdownSeconds: 1.5,
  gatewayPort: 3006
};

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

chrome.runtime.onInstalled.addListener(async () => {
  const cfg = await getStoredConfig();
  await chrome.storage.local.set(cfg);
  await updateGlobalBadge(cfg.enabled);
});

chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'local' && changes.enabled) {
    updateGlobalBadge(Boolean(changes.enabled.newValue));
  }
});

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

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg || typeof msg.type !== 'string') {
    return false;
  }

  if (msg.type === 'GEMLATCH_GATEWAY_STATE') {
    (async () => {
      const cfg = await getStoredConfig();
      const port = sanitizePort(msg.port || cfg.gatewayPort);
      const url = `http://127.0.0.1:${port}/local/relay/extension-state`;
      const res = await fetchWithTimeout(url, { method: 'GET' }, 450);
      sendResponse(res);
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

'use strict';

const DEFAULTS = {
  enabled: true,
  continueText: '继续',
  maxRelays: 5,
  stableSeconds: 2.5,
  countdownSeconds: 1.5,
  gatewayPort: 3006
};

const els = {
  enabled: document.getElementById('enabled'),
  continueText: document.getElementById('continueText'),
  maxRelays: document.getElementById('maxRelays'),
  stableSeconds: document.getElementById('stableSeconds'),
  countdownSeconds: document.getElementById('countdownSeconds'),
  gatewayPort: document.getElementById('gatewayPort'),
  gwStatus: document.getElementById('gwStatus'),
  tabStreak: document.getElementById('tabStreak'),
  resetStreak: document.getElementById('resetStreak')
};

async function refreshStatus(port, maxRelays) {
  try {
    const gw = await chrome.runtime.sendMessage({ type: 'GEMLATCH_GATEWAY_STATE', port });
    if (gw && gw.reachable && gw.data) {
      const d = gw.data;
      const modeNote = d.has_active_delegate ? 'delegate 运行中(避让)' : `本轮 ${d.calls_in_turn}/${d.threshold} 次`;
      els.gwStatus.innerHTML = `<span class="status-dot ok"></span>127.0.0.1:${port} (${modeNote})`;
    } else {
      els.gwStatus.innerHTML = '<span class="status-dot"></span>独立页面模式 (无本机网关)';
    }
  } catch (_) {
    els.gwStatus.innerHTML = '<span class="status-dot"></span>独立页面模式';
  }

  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab && tab.id != null) {
      const st = await chrome.tabs.sendMessage(tab.id, { type: 'GEMLATCH_TAB_STATUS' });
      if (st && st.ok) {
        els.tabStreak.textContent = `${st.consecutiveRelays} / ${maxRelays}`;
        return;
      }
    }
  } catch (_) {}
  els.tabStreak.textContent = `— / ${maxRelays}`;
}

async function saveSettings() {
  const next = {
    enabled: els.enabled.checked,
    continueText: els.continueText.value.trim() || '继续',
    maxRelays: Math.min(20, Math.max(1, Number(els.maxRelays.value) || 5)),
    stableSeconds: Math.min(15, Math.max(1, Number(els.stableSeconds.value) || 2.5)),
    countdownSeconds: Math.min(10, Math.max(0, Number(els.countdownSeconds.value) ?? 1.5)),
    gatewayPort: Math.min(65535, Math.max(1, Number(els.gatewayPort.value) || 3006))
  };
  await chrome.storage.local.set(next);
  await refreshStatus(next.gatewayPort, next.maxRelays);
}

chrome.storage.local.get(DEFAULTS, (cfg) => {
  els.enabled.checked = Boolean(cfg.enabled);
  els.continueText.value = cfg.continueText || '继续';
  els.maxRelays.value = cfg.maxRelays ?? 5;
  els.stableSeconds.value = cfg.stableSeconds ?? 2.5;
  els.countdownSeconds.value = cfg.countdownSeconds ?? 1.5;
  els.gatewayPort.value = cfg.gatewayPort ?? 3006;
  refreshStatus(cfg.gatewayPort ?? 3006, cfg.maxRelays ?? 5);
});

for (const key of ['enabled', 'continueText', 'maxRelays', 'stableSeconds', 'countdownSeconds', 'gatewayPort']) {
  els[key].addEventListener('change', saveSettings);
}

els.resetStreak.addEventListener('click', async () => {
  const port = Number(els.gatewayPort.value) || 3006;
  const maxRelays = Number(els.maxRelays.value) || 5;
  try {
    await chrome.runtime.sendMessage({
      type: 'GEMLATCH_GATEWAY_ACK',
      port,
      incrementStreak: false
    });
  } catch (_) {}
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    if (tab && tab.id != null) {
      await chrome.tabs.sendMessage(tab.id, { type: 'GEMLATCH_RESET_STREAK' });
    }
  } catch (_) {}
  await refreshStatus(port, maxRelays);
});

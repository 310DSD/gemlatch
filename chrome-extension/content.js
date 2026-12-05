(() => {
  'use strict';

  const RELAY_SENTINEL = 'GEMLATCH_RELAY: CONTINUE';
  const DONE_PREFIX = 'GEMLATCH_DONE:';

  const INPUT_SELECTORS = [
    'div.ql-editor[contenteditable="true"]',
    'rich-textarea [contenteditable="true"]',
    'div[role="textbox"][contenteditable="true"]'
  ];
  const SEND_SELECTORS = [
    'button[aria-label*="Send"]',
    'button[aria-label*="发送"]',
    'button[aria-label*="提交"]',
    'button[data-test-id="send-button"]',
    'button.send-button'
  ];
  const STOP_SELECTORS = [
    'button[aria-label*="Stop"]',
    'button[aria-label*="停止"]',
    'button[data-test-id="stop-button"]',
    'button.stop-button'
  ];
  const REPLY_CONTAINERS = [
    'model-response',
    'message-content',
    '[data-test-id*="model-response"]',
    '.model-response-text'
  ];
  const APPROVAL_SELECTORS = [
    'button[aria-label*="Allow"]',
    'button[aria-label*="允许"]',
    'button[data-test-id*="allow"]'
  ];
  const UI_ICON_NOISE = new Set([
    'content_copy',
    'thumb_up',
    'thumb_down',
    'refresh',
    'share',
    'more_vert',
    'volume_up',
    'google',
    'keep',
    'edit',
    'spark',
    'expand_more',
    'expand_less'
  ]);

  let config = {
    enabled: true,
    continueText: '继续',
    maxRelays: 5,
    stableSeconds: 2.5,
    countdownSeconds: 1.5,
    gatewayPort: 3006
  };

  let currentChatKey = location.pathname;
  let turnArmedBySendOrStream = false;
  let isComposing = false;
  let isAutoSending = false;
  let consecutiveRelays = 0;
  let totalRelaysInTab = 0;

  let candidateSig = null;
  let stableSinceMs = 0;
  let activeCountdown = null;
  const handledSignatures = new Set();

  let toastHost = null;
  let toastShadow = null;

  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

  function isVis(el) {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) return false;
    const s = getComputedStyle(el);
    return s.visibility !== 'hidden' && s.display !== 'none' && s.opacity !== '0';
  }

  function firstVis(selectors) {
    for (const q of selectors) {
      const nodes = document.querySelectorAll(q);
      for (const n of nodes) {
        if (isVis(n)) return n;
      }
    }
    return null;
  }

  function allVis(selectors) {
    for (const q of selectors) {
      const nodes = Array.from(document.querySelectorAll(q)).filter(isVis);
      if (nodes.length > 0) return nodes;
    }
    return [];
  }

  function isGenerating() {
    return Boolean(firstVis(STOP_SELECTORS));
  }

  function isApprovalOrCaptchaVisible() {
    if (firstVis(APPROVAL_SELECTORS)) return true;
    const visButtons = Array.from(document.querySelectorAll('button')).filter(isVis);
    const hasAllow = visButtons.some((b) =>
      /^(allow|allow once|always allow|允许|仅允许这一次|始终允许)$/i.test((b.innerText || '').trim())
    );
    const hasDeny = visButtons.some((b) =>
      /^(deny|decline|reject|拒绝|不允许)$/i.test((b.innerText || '').trim())
    );
    if (hasAllow && hasDeny) return true;

    if (
      document.querySelector(
        'iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]'
      )
    ) {
      return true;
    }
    return false;
  }

  function isInputEmpty(inputEl) {
    if (!inputEl || isComposing) return false;
    const txt = (inputEl.innerText || '').replace(/\u200B/g, '').trim();
    if (txt.length > 0) return false;
    const uploaderChip = document.querySelector(
      'uploader-file-preview, [data-test-id*="file-preview"], .file-preview-container'
    );
    if (uploaderChip && isVis(uploaderChip)) return false;
    return true;
  }

  function findEnabledSendButton() {
    for (const q of SEND_SELECTORS) {
      for (const btn of document.querySelectorAll(q)) {
        if (isVis(btn) && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true') {
          return btn;
        }
      }
    }
    return null;
  }

  function readLastReply() {
    const replies = allVis(REPLY_CONTAINERS);
    if (replies.length === 0) {
      return { count: 0, text: '' };
    }
    const last = replies[replies.length - 1];
    const markdownNode =
      last.querySelector('message-content .markdown') ||
      last.querySelector('message-content') ||
      last.querySelector('.markdown') ||
      last;
    const text = (markdownNode.innerText || '').trim();
    return { count: replies.length, text };
  }

  function hasDoneSentinel(replyText) {
    let fence = null;
    for (const rawLine of replyText.split(/\r?\n/)) {
      const trimmed = rawLine.trim();
      if (fence) {
        if (trimmed.startsWith(fence)) fence = null;
        continue;
      }
      if (trimmed.startsWith('```')) {
        fence = '```';
        continue;
      }
      if (trimmed.startsWith('~~~')) {
        fence = '~~~';
        continue;
      }
      if (trimmed.startsWith(DONE_PREFIX)) {
        return true;
      }
    }
    return false;
  }

  function hasRelayContinueSentinel(replyText) {
    let fence = null;
    let matched = false;
    for (const rawLine of replyText.split(/\r?\n/)) {
      const trimmed = rawLine.trim();
      if (fence) {
        if (trimmed.startsWith(fence)) fence = null;
        continue;
      }
      if (trimmed.startsWith('```')) {
        fence = '```';
        continue;
      }
      if (trimmed.startsWith('~~~')) {
        fence = '~~~';
        continue;
      }
      const cleaned = trimmed.replace(/^[*`_~>\s]+|[*`_~\s]+$/g, '');
      if (!cleaned) continue;
      if (cleaned.toUpperCase() === RELAY_SENTINEL) {
        matched = true;
      } else if (!UI_ICON_NOISE.has(cleaned.toLowerCase())) {
        matched = false;
      }
    }
    return matched;
  }

  function setTabBadge(text, color) {
    try {
      chrome.runtime.sendMessage({ type: 'GEMLATCH_TAB_BADGE', text, color });
    } catch (_) {}
  }

  function ensureToastRoot() {
    if (toastHost && document.body.contains(toastHost)) {
      return toastShadow;
    }
    toastHost = document.createElement('div');
    toastHost.id = 'gemlatch-auto-relay-host';
    toastHost.style.cssText = 'position:fixed;right:22px;bottom:24px;z-index:2147483646;pointer-events:none;';
    toastShadow = toastHost.attachShadow({ mode: 'open' });
    const style = document.createElement('style');
    style.textContent = `
      .pill {
        pointer-events: auto;
        display: flex;
        align-items: center;
        gap: 10px;
        padding: 9px 14px;
        border-radius: 999px;
        background: rgba(17, 24, 39, 0.94);
        color: #f9fafb;
        border: 1px solid rgba(16, 185, 129, 0.45);
        box-shadow: 0 8px 24px rgba(0, 0, 0, 0.32);
        font: 500 12.5px/1.3 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
        backdrop-filter: blur(8px);
        transition: opacity 0.2s ease, transform 0.2s ease;
      }
      .pill.warn { border-color: rgba(245, 158, 11, 0.6); }
      .dot {
        width: 8px;
        height: 8px;
        border-radius: 50%;
        background: #10b981;
        box-shadow: 0 0 8px #10b981;
        flex-shrink: 0;
      }
      .pill.warn .dot { background: #f59e0b; box-shadow: 0 0 8px #f59e0b; }
      button {
        cursor: pointer;
        border: 1px solid rgba(255, 255, 255, 0.2);
        background: rgba(255, 255, 255, 0.1);
        color: #f9fafb;
        border-radius: 999px;
        padding: 3px 9px;
        font-size: 11.5px;
        line-height: 1.2;
      }
      button:hover { background: rgba(255, 255, 255, 0.2); }
      button.primary {
        border-color: rgba(16, 185, 129, 0.6);
        background: rgba(16, 185, 129, 0.22);
        color: #a7f3d0;
      }
    `;
    toastShadow.appendChild(style);
    const container = document.createElement('div');
    container.id = 'box';
    toastShadow.appendChild(container);
    document.body.appendChild(toastHost);
    return toastShadow;
  }

  function hideToast() {
    if (!toastShadow) return;
    const box = toastShadow.getElementById('box');
    if (box) box.replaceChildren();
  }

  function showInfoToast(message, isWarn = false, durationMs = 2600) {
    const root = ensureToastRoot();
    const box = root.getElementById('box');
    if (!box) return;
    box.replaceChildren();
    const pill = document.createElement('div');
    pill.className = isWarn ? 'pill warn' : 'pill';
    const dot = document.createElement('span');
    dot.className = 'dot';
    const span = document.createElement('span');
    span.textContent = message;
    pill.append(dot, span);
    box.appendChild(pill);
    if (durationMs > 0) {
      setTimeout(() => {
        if (box.contains(pill)) pill.remove();
      }, durationMs);
    }
  }

  function cancelPendingCountdown(markSkipped) {
    if (!activeCountdown) return;
    clearInterval(activeCountdown.intervalId);
    if (markSkipped && activeCountdown.sig) {
      handledSignatures.add(activeCountdown.sig);
      turnArmedBySendOrStream = false;
    }
    activeCountdown = null;
    hideToast();
  }

  async function submitContinuation(text) {
    const inputEl = firstVis(INPUT_SELECTORS);
    if (!inputEl || !isInputEmpty(inputEl) || isGenerating() || isApprovalOrCaptchaVisible()) {
      return false;
    }
    isAutoSending = true;
    try {
      inputEl.focus();
      const sel = window.getSelection();
      if (sel) {
        sel.selectAllChildren(inputEl);
        sel.collapseToEnd();
      }
      let inserted = false;
      try {
        inserted = document.execCommand('insertText', false, text);
      } catch (_) {
        inserted = false;
      }
      if (!inserted || (inputEl.innerText || '').trim().length === 0) {
        const target = inputEl.querySelector('p') || inputEl;
        target.textContent = text;
        inputEl.classList.remove('ql-blank');
        inputEl.dispatchEvent(
          new InputEvent('beforeinput', {
            bubbles: true,
            cancelable: true,
            inputType: 'insertText',
            data: text
          })
        );
        inputEl.dispatchEvent(
          new InputEvent('input', {
            bubbles: true,
            composed: true,
            inputType: 'insertText',
            data: text
          })
        );
        inputEl.dispatchEvent(new Event('change', { bubbles: true }));
      }

      await sleep(220);

      for (let attempt = 0; attempt < 2; attempt++) {
        const sendBtn = findEnabledSendButton();
        if (sendBtn) {
          sendBtn.click();
        } else {
          inputEl.dispatchEvent(
            new KeyboardEvent('keydown', {
              key: 'Enter',
              code: 'Enter',
              keyCode: 13,
              which: 13,
              bubbles: true,
              cancelable: true
            })
          );
        }

        const deadline = Date.now() + 3000;
        while (Date.now() < deadline) {
          await sleep(220);
          const curInput = firstVis(INPUT_SELECTORS);
          if ((curInput && isInputEmpty(curInput)) || isGenerating()) {
            turnArmedBySendOrStream = true;
            return true;
          }
        }
        if (attempt === 0) {
          inputEl.focus();
        }
      }
      return false;
    } finally {
      isAutoSending = false;
    }
  }

  async function fireRelayNow(sig) {
    cancelPendingCountdown(false);
    const inputEl = firstVis(INPUT_SELECTORS);
    if (!config.enabled || !inputEl || !isInputEmpty(inputEl) || isGenerating() || isApprovalOrCaptchaVisible()) {
      return;
    }

    let gatewayState = null;
    try {
      gatewayState = await chrome.runtime.sendMessage({
        type: 'GEMLATCH_GATEWAY_STATE',
        port: config.gatewayPort
      });
    } catch (_) {}

    if (gatewayState && gatewayState.reachable && gatewayState.data) {
      if (gatewayState.data.has_active_delegate) {
        handledSignatures.add(sig);
        turnArmedBySendOrStream = false;
        return;
      }
    }

    const maxRelays = Math.max(1, Number(config.maxRelays) || 5);
    if (consecutiveRelays >= maxRelays) {
      handledSignatures.add(sig);
      turnArmedBySendOrStream = false;
      showInfoToast(`GemLatch 已达单次自动续杯上限 (${consecutiveRelays}/${maxRelays})，请核对后手动继续`, true, 5000);
      return;
    }

    try {
      await chrome.runtime.sendMessage({
        type: 'GEMLATCH_GATEWAY_ACK',
        port: config.gatewayPort,
        incrementStreak: true
      });
    } catch (_) {}

    const promptText = (config.continueText || '继续').trim() || '继续';
    const sent = await submitContinuation(promptText);
    if (sent) {
      handledSignatures.add(sig);
      consecutiveRelays += 1;
      totalRelaysInTab += 1;
      setTabBadge(String(consecutiveRelays), '#10b981');
      showInfoToast(`⚡ GemLatch 已自动发送「${promptText}」(${consecutiveRelays}/${maxRelays})`, false, 2400);
    } else {
      showInfoToast('GemLatch 自动发送未成功（输入框状态已变化）', true, 3200);
    }
  }

  function startCountdown(sig) {
    if (activeCountdown && activeCountdown.sig === sig) return;
    cancelPendingCountdown(false);

    const maxRelays = Math.max(1, Number(config.maxRelays) || 5);
    if (consecutiveRelays >= maxRelays) {
      handledSignatures.add(sig);
      turnArmedBySendOrStream = false;
      showInfoToast(`GemLatch 已达自动续杯上限 (${consecutiveRelays}/${maxRelays})，请手动发送继续`, true, 5000);
      return;
    }

    const waitMs = Math.max(0, (Number(config.countdownSeconds) ?? 1.5) * 1000);
    if (waitMs === 0) {
      fireRelayNow(sig);
      return;
    }

    const fireAt = Date.now() + waitMs;
    const root = ensureToastRoot();
    const box = root.getElementById('box');
    box.replaceChildren();

    const pill = document.createElement('div');
    pill.className = 'pill';
    const dot = document.createElement('span');
    dot.className = 'dot';
    const label = document.createElement('span');
    const sendNowBtn = document.createElement('button');
    sendNowBtn.className = 'primary';
    sendNowBtn.textContent = '立即发送';
    const cancelBtn = document.createElement('button');
    cancelBtn.textContent = '取消';

    const updateLabel = () => {
      const rem = Math.max(0, (fireAt - Date.now()) / 1000).toFixed(1);
      label.textContent = `检测到断点，${rem}s 后自动续杯 (${consecutiveRelays + 1}/${maxRelays})`;
    };
    updateLabel();

    sendNowBtn.addEventListener('click', () => fireRelayNow(sig));
    cancelBtn.addEventListener('click', () => {
      cancelPendingCountdown(true);
      showInfoToast('已取消本轮自动续杯', true, 1800);
    });

    pill.append(dot, label, sendNowBtn, cancelBtn);
    box.appendChild(pill);

    const intervalId = setInterval(() => {
      const inputEl = firstVis(INPUT_SELECTORS);
      if (!config.enabled || isGenerating() || isApprovalOrCaptchaVisible() || !inputEl || !isInputEmpty(inputEl)) {
        cancelPendingCountdown(false);
        return;
      }
      if (Date.now() >= fireAt) {
        fireRelayNow(sig);
        return;
      }
      updateLabel();
    }, 150);

    activeCountdown = { sig, intervalId };
  }

  function resetForManualUserSend() {
    if (isAutoSending) return;
    cancelPendingCountdown(false);
    consecutiveRelays = 0;
    turnArmedBySendOrStream = true;
    candidateSig = null;
    stableSinceMs = 0;
    setTabBadge(config.enabled ? '' : 'OFF', config.enabled ? '#10b981' : '#6b7280');
    try {
      chrome.runtime.sendMessage({
        type: 'GEMLATCH_GATEWAY_ACK',
        port: config.gatewayPort,
        incrementStreak: false
      });
    } catch (_) {}
  }

  function checkNavigation() {
    if (location.pathname === currentChatKey) return;
    const prevWasBlankNewChat = currentChatKey === '/app' || /^\/u\/\d+\/app\/?$/.test(currentChatKey);
    currentChatKey = location.pathname;
    cancelPendingCountdown(false);
    candidateSig = null;
    stableSinceMs = 0;
    if (!isGenerating() && !prevWasBlankNewChat) {
      turnArmedBySendOrStream = false;
      consecutiveRelays = 0;
      setTabBadge(config.enabled ? '' : 'OFF', config.enabled ? '#10b981' : '#6b7280');
    }
  }

  function tick() {
    checkNavigation();

    if (!config.enabled) {
      cancelPendingCountdown(false);
      return;
    }

    if (isGenerating()) {
      turnArmedBySendOrStream = true;
      candidateSig = null;
      stableSinceMs = 0;
      cancelPendingCountdown(false);
      return;
    }

    if (!turnArmedBySendOrStream || isApprovalOrCaptchaVisible()) {
      candidateSig = null;
      stableSinceMs = 0;
      return;
    }

    const inputEl = firstVis(INPUT_SELECTORS);
    if (!inputEl || !isInputEmpty(inputEl)) {
      candidateSig = null;
      stableSinceMs = 0;
      return;
    }

    const { count, text } = readLastReply();
    if (count === 0 || text.length === 0) {
      return;
    }

    const sig = `${currentChatKey}#${count}:${text.length}`;
    if (handledSignatures.has(sig)) {
      return;
    }

    if (candidateSig !== sig) {
      candidateSig = sig;
      stableSinceMs = Date.now();
      return;
    }

    const requiredStableMs = Math.max(800, (Number(config.stableSeconds) || 2.5) * 1000);
    if (Date.now() - stableSinceMs < requiredStableMs) {
      return;
    }

    if (hasDoneSentinel(text) || !hasRelayContinueSentinel(text)) {
      handledSignatures.add(sig);
      turnArmedBySendOrStream = false;
      return;
    }

    startCountdown(sig);
  }

  document.addEventListener('compositionstart', () => {
    isComposing = true;
    cancelPendingCountdown(false);
  }, true);

  document.addEventListener('compositionend', () => {
    isComposing = false;
  }, true);

  document.addEventListener('keydown', (e) => {
    if (isAutoSending) return;
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && !isComposing) {
      const active = document.activeElement;
      if (active && (active.isContentEditable || active.closest('rich-textarea'))) {
        resetForManualUserSend();
      }
    } else if (activeCountdown) {
      const active = document.activeElement;
      if (active && (active.isContentEditable || active.closest('rich-textarea'))) {
        cancelPendingCountdown(true);
      }
    }
  }, true);

  document.addEventListener('click', (e) => {
    if (isAutoSending) return;
    const target = e.target instanceof Element ? e.target : null;
    if (!target) return;
    for (const q of SEND_SELECTORS) {
      if (target.closest(q)) {
        resetForManualUserSend();
        break;
      }
    }
  }, true);

  chrome.storage.local.get(config, (stored) => {
    config = { ...config, ...stored };
    if (isGenerating()) {
      turnArmedBySendOrStream = true;
    }
  });

  chrome.storage.onChanged.addListener((changes, area) => {
    if (area !== 'local') return;
    for (const [k, v] of Object.entries(changes)) {
      config[k] = v.newValue;
    }
    if (!config.enabled) {
      cancelPendingCountdown(false);
    }
  });

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || typeof msg.type !== 'string') return false;
    if (msg.type === 'GEMLATCH_TAB_STATUS') {
      sendResponse({
        ok: true,
        chatKey: currentChatKey,
        generating: isGenerating(),
        armed: turnArmedBySendOrStream,
        consecutiveRelays,
        totalRelaysInTab,
        maxRelays: config.maxRelays
      });
      return false;
    }
    if (msg.type === 'GEMLATCH_RESET_STREAK') {
      consecutiveRelays = 0;
      setTabBadge(config.enabled ? '' : 'OFF', config.enabled ? '#10b981' : '#6b7280');
      sendResponse({ ok: true, consecutiveRelays: 0 });
      return false;
    }
    return false;
  });

  let mutationScheduled = false;
  const observer = new MutationObserver(() => {
    if (mutationScheduled) return;
    mutationScheduled = true;
    setTimeout(() => {
      mutationScheduled = false;
      if (isGenerating()) {
        turnArmedBySendOrStream = true;
      }
    }, 200);
  });
  if (document.body) {
    observer.observe(document.body, { childList: true, subtree: true });
  }

  setInterval(tick, 750);
})();

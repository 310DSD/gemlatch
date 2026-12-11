(() => {
  'use strict';

  if (typeof window.__GEMLATCH_CLEANUP__ === 'function') {
    try {
      window.__GEMLATCH_CLEANUP__();
    } catch (_) {}
  }

  const RELAY_SENTINEL = 'GEMLATCH_RELAY: CONTINUE';
  const DONE_PREFIX = 'GEMLATCH_DONE:';
  const THOUGHT_CONTAINERS =
    'model-thoughts, thought-view, .model-thoughts, .thought-container, [data-test-id*="thought"]';
  const TRAILING_WIDGET_CONTAINERS =
    'followup-component, follow-up, .followup-container, elicitations-group, suggestion-chip, .suggestion-chips, sources-carousel, citation-list, [data-test-id*="followup"], [data-test-id*="elicitation"], [data-test-id*="suggestion"]';
  const EXCLUDED_REPLY_SUBTREES = `${THOUGHT_CONTAINERS}, ${TRAILING_WIDGET_CONTAINERS}`;
  const NON_CHAT_CHROME = 'bard-sidenav, side-navigation-content, user-query';

  const DEFAULT_SELECTORS = {
    input: [
      'div.ql-editor[contenteditable="true"]',
      'rich-textarea [contenteditable="true"]',
      'div[role="textbox"][contenteditable="true"]'
    ],
    send_button: [
      'button[aria-label*="Send"]',
      'button[aria-label*="发送"]',
      'button[aria-label*="提交"]',
      'button[data-test-id="send-button"]',
      'button.send-button:not(.stop)'
    ],
    stop_button: [
      'button[aria-label*="Stop"]',
      'button[aria-label*="停止"]',
      'button[aria-label*="中断"]',
      'button[data-test-id="stop-button"]',
      'button.stop-button',
      'button.send-button.stop'
    ],
    assistant_message: [
      'model-response',
      'message-content',
      '[data-test-id*="model-response"]',
      '.model-response-text'
    ],
    mention_option: [
      '[role="option"]',
      '[role="menuitem"]',
      'mat-option',
      '.mention-item'
    ],
    approval_button: [
      'button[aria-label*="Allow"]',
      'button[aria-label*="允许"]',
      'button[data-test-id*="allow"]'
    ],
    mode_button: [
      'gem-segmented-button button',
      'button[aria-pressed]'
    ],
    model_picker: [
      'button[data-test-id="bard-mode-menu-button"]',
      'button[aria-label*="mode picker"]'
    ],
    model_option: [
      '[role="menuitemradio"]',
      'gem-menu-item',
      '[data-test-id^="bard-mode-option-"]',
      '[role="menuitem"]'
    ]
  };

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
    'expand_less',
    'copy',
    'regenerate',
    'sources',
    'show drafts',
    '复制',
    '分享',
    '重试',
    '重新生成',
    '更多',
    '朗读',
    '编辑',
    '显示思路',
    '隐藏思路',
    '来源'
  ]);

  const NON_TYPING_KEYS = new Set([
    'Shift',
    'Control',
    'Alt',
    'Meta',
    'CapsLock',
    'NumLock',
    'ScrollLock',
    'Tab',
    'ArrowUp',
    'ArrowDown',
    'ArrowLeft',
    'ArrowRight',
    'PageUp',
    'PageDown',
    'Home',
    'End',
    'Insert',
    'ContextMenu',
    'Pause',
    'PrintScreen',
    'F1',
    'F2',
    'F3',
    'F4',
    'F5',
    'F6',
    'F7',
    'F8',
    'F9',
    'F10',
    'F11',
    'F12'
  ]);

  let config = {
    enabled: true,
    bridgeEnabled: true,
    continueText: '继续',
    maxRelays: 5,
    stableSeconds: 2.5,
    countdownSeconds: 1.5,
    gatewayPort: 3006
  };

  function isBlankNewChatPath(pathname) {
    return pathname === '/app' || pathname === '/app/' || /^\/u\/\d+\/app\/?$/.test(pathname || '');
  }

  const replyNodeIds = new WeakMap();
  let nextReplyNodeId = 1;

  function getReplyNodeId(el) {
    if (!el || typeof el !== 'object') return 0;
    let id = replyNodeIds.get(el);
    if (!id) {
      id = nextReplyNodeId++;
      replyNodeIds.set(el, id);
    }
    return id;
  }

  function hashTextFnv1a(str) {
    let h = 0x811c9dc5;
    for (let i = 0; i < str.length; i++) {
      h ^= str.charCodeAt(i);
      h = Math.imul(h, 0x01000193);
    }
    return (h >>> 0).toString(36);
  }

  function createChatState(seeded = false, armed = false) {
    return {
      armed,
      everArmed: armed,
      baselineSeeded: seeded,
      baselineLastNodeId: 0,
      lastSettledSig: null,
      lastSettledContentKey: null,
      consecutiveRelays: 0,
      candidateSig: null,
      stableSinceMs: 0
    };
  }

  const chatStates = new Map();
  let currentChatKey = location.pathname;

  function getChatState(chatKey = currentChatKey) {
    let st = chatStates.get(chatKey);
    if (!st) {
      st = createChatState(false, false);
      chatStates.set(chatKey, st);
    }
    return st;
  }

  getChatState(currentChatKey);

  let isComposing = false;
  let compositionStartedAt = 0;
  let isAutoSending = false;
  let totalRelaysInTab = 0;
  let wasGenerating = false;

  let activeCountdown = null;
  const handledSignatures = new Set();

  let toastHost = null;
  let toastShadow = null;
  let destroyed = false;

  function isContextValid() {
    try {
      return Boolean(typeof chrome !== 'undefined' && chrome.runtime && chrome.runtime.id);
    } catch (_) {
      return false;
    }
  }

  // In hidden background tabs Chrome throttles window.setTimeout / setInterval to 1/min;
  // delegating sleeps to the MV3 Service Worker keeps background auto-relays real-time.
  function sleep(ms) {
    const waitMs = Math.max(0, Number(ms) || 0);
    if (waitMs === 0) return Promise.resolve();
    if (document.hidden && isContextValid()) {
      return new Promise((resolve) => {
        let settled = false;
        const fallback = setTimeout(() => {
          if (!settled) {
            settled = true;
            resolve();
          }
        }, waitMs + 1500);
        try {
          chrome.runtime.sendMessage({ type: 'GEMLATCH_SW_SLEEP', ms: waitMs }, () => {
            void chrome.runtime?.lastError;
            if (!settled) {
              settled = true;
              clearTimeout(fallback);
              resolve();
            }
          });
        } catch (_) {
          clearTimeout(fallback);
          setTimeout(resolve, waitMs);
        }
      });
    }
    return new Promise((resolve) => setTimeout(resolve, waitMs));
  }

  function scheduleBackgroundWake(delayMs) {
    if (!isContextValid()) return;
    try {
      chrome.runtime.sendMessage({
        type: 'GEMLATCH_SCHEDULE_TICK',
        delayMs: Math.max(100, Number(delayMs) || 1000)
      });
    } catch (_) {}
  }

  function mergeSelectors(custom) {
    if (!custom || typeof custom !== 'object') return DEFAULT_SELECTORS;
    const out = {};
    for (const k of Object.keys(DEFAULT_SELECTORS)) {
      out[k] = Array.isArray(custom[k]) && custom[k].length > 0 ? custom[k] : DEFAULT_SELECTORS[k];
    }
    return out;
  }

  function isVis(el) {
    if (!el) return false;
    const s = getComputedStyle(el);
    if (s.visibility === 'hidden' || s.display === 'none' || s.opacity === '0') {
      return false;
    }
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }

  function firstVis(selectors, excludeChrome = false) {
    for (const q of selectors || []) {
      const nodes = document.querySelectorAll(q);
      for (const n of nodes) {
        if (excludeChrome && n.closest(NON_CHAT_CHROME)) continue;
        if (isVis(n)) return n;
      }
    }
    return null;
  }

  function allVis(selectors) {
    for (const q of selectors || []) {
      const nodes = Array.from(document.querySelectorAll(q)).filter(
        (n) => isVis(n) && !n.closest(THOUGHT_CONTAINERS)
      );
      if (nodes.length > 0) return nodes;
    }
    return [];
  }

  function realisticClick(el) {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const opts = {
      bubbles: true,
      cancelable: true,
      composed: true,
      view: window,
      clientX: r.left + r.width / 2,
      clientY: r.top + r.height / 2,
      button: 0,
      buttons: 1
    };
    try {
      el.dispatchEvent(new PointerEvent('pointerdown', opts));
      el.dispatchEvent(new MouseEvent('mousedown', opts));
      el.dispatchEvent(new PointerEvent('pointerup', { ...opts, buttons: 0 }));
      el.dispatchEvent(new MouseEvent('mouseup', { ...opts, buttons: 0 }));
    } catch (_) {}
    el.click();
    return true;
  }

  function pressEscape(target) {
    const el = target || document.activeElement || document.body;
    if (!el) return;
    const init = { key: 'Escape', code: 'Escape', keyCode: 27, which: 27, bubbles: true, cancelable: true };
    el.dispatchEvent(new KeyboardEvent('keydown', init));
    el.dispatchEvent(new KeyboardEvent('keyup', init));
  }

  function isGenerating(stopSelectors = DEFAULT_SELECTORS.stop_button) {
    return Boolean(firstVis(stopSelectors, true));
  }

  function isApprovalCardVisible(approvalSelectors = DEFAULT_SELECTORS.approval_button) {
    if (firstVis(['button[data-test-id*="allow"]'], true)) return true;
    const visButtons = Array.from(document.querySelectorAll('button')).filter(
      (b) => isVis(b) && !b.closest(NON_CHAT_CHROME)
    );
    const hasAllow =
      visButtons.some((b) =>
        /^(allow|allow once|always allow|允许|仅允许这一次|始终允许)$/i.test((b.innerText || '').trim())
      ) || Boolean(firstVis(approvalSelectors, true));
    const hasDeny = visButtons.some((b) =>
      /^(deny|decline|reject|cancel|拒绝|不允许|取消)$/i.test((b.innerText || '').trim())
    );
    return hasAllow && hasDeny;
  }

  function isCaptchaOrRateLimitVisible() {
    const lowerUrl = (location.href || '').toLowerCase();
    if (lowerUrl.includes('/sorry/')) return true;
    const captchaFrames = Array.from(
      document.querySelectorAll(
        'iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]'
      )
    );
    const hasBlockingFrame = captchaFrames.some((f) => {
      if (!isVis(f) || f.closest('.grecaptcha-badge')) return false;
      const src = (f.getAttribute('src') || '').toLowerCase();
      if (src.includes('/anchor')) return false;
      const r = f.getBoundingClientRect();
      return r.width >= 120 && r.height >= 120;
    });
    if (hasBlockingFrame) {
      return true;
    }
    const alertNodes = Array.from(
      document.querySelectorAll('[role="alert"],[role="dialog"],snack-bar-container,.captcha-container')
    ).filter((n) => isVis(n) && !n.closest('model-response,message-content,user-query'));
    const alertText = alertNodes.map((n) => (n.innerText || '').toLowerCase()).join(' ');
    return (
      alertText.includes('unusual traffic') ||
      alertText.includes('verify you are human') ||
      alertText.includes('too many requests') ||
      alertText.includes('rate limit') ||
      alertText.includes('请求过于频繁') ||
      alertText.includes('人机验证')
    );
  }

  function isApprovalOrCaptchaVisible() {
    return isApprovalCardVisible() || isCaptchaOrRateLimitVisible();
  }

  function isInputEmpty(inputEl) {
    if (!inputEl) return false;
    const txt = (inputEl.innerText || '').replace(/\u200B/g, '').trim();
    if (isComposing) {
      const active = document.activeElement;
      const inputFocused = Boolean(active && (active === inputEl || inputEl.contains(active)));
      if (!inputFocused || (txt.length === 0 && Date.now() - compositionStartedAt > 4000)) {
        isComposing = false;
      } else {
        return false;
      }
    }
    if (txt.length > 0) return false;
    const uploaderChip = document.querySelector(
      'uploader-file-preview, [data-test-id*="file-preview"], .file-preview-container'
    );
    if (uploaderChip && isVis(uploaderChip)) return false;
    return true;
  }

  function findEnabledSendButton(sendSelectors = DEFAULT_SELECTORS.send_button) {
    for (const q of sendSelectors) {
      for (const btn of document.querySelectorAll(q)) {
        if (
          !btn.closest(NON_CHAT_CHROME) &&
          isVis(btn) &&
          !btn.disabled &&
          btn.getAttribute('aria-disabled') !== 'true' &&
          !btn.classList.contains('stop')
        ) {
          return btn;
        }
      }
    }
    return null;
  }

  function readCleanNodeText(root) {
    if (!root) return '';
    const nested = typeof root.querySelectorAll === 'function'
      ? root.querySelectorAll(EXCLUDED_REPLY_SUBTREES)
      : [];
    if (!nested || nested.length === 0 || typeof root.cloneNode !== 'function') {
      return (root.innerText || '').trim();
    }
    const clone = root.cloneNode(true);
    for (const bad of clone.querySelectorAll(EXCLUDED_REPLY_SUBTREES)) {
      bad.remove();
    }
    for (const br of clone.querySelectorAll('br')) {
      if (typeof br.replaceWith === 'function') br.replaceWith('\n');
    }
    for (const blk of clone.querySelectorAll(
      'p,div,li,pre,h1,h2,h3,h4,h5,h6,tr,blockquote,section,article,hr'
    )) {
      if (typeof blk.prepend === 'function') blk.prepend('\n');
      if (typeof blk.append === 'function') blk.append('\n');
    }
    return (clone.textContent || clone.innerText || '').replace(/\n{3,}/g, '\n\n').trim();
  }

  // Exclude collapsed/expanded <model-thoughts> and trailing suggestion/followup widgets
  // (whether sibling or nested inside .markdown) so querySelector never grabs hidden thought
  // markdown or FollowUp chips after the sentinel.
  function extractCleanReplyText(replyNode) {
    if (!replyNode) return '';
    const mdCandidates = Array.from(
      replyNode.querySelectorAll('message-content .markdown, .model-response-text .markdown, .markdown')
    ).filter(
      (el) =>
        !el.closest(THOUGHT_CONTAINERS) &&
        !el.closest(TRAILING_WIDGET_CONTAINERS) &&
        isVis(el)
    );

    if (mdCandidates.length > 0) {
      const topLevel = mdCandidates.filter(
        (el) => !mdCandidates.some((other) => other !== el && other.contains(el))
      );
      const parts = topLevel.map(readCleanNodeText).filter(Boolean);
      if (parts.length > 0) {
        return parts.join('\n');
      }
    }

    const msgCandidates = Array.from(replyNode.querySelectorAll('message-content')).filter(
      (el) =>
        !el.closest(THOUGHT_CONTAINERS) &&
        !el.closest(TRAILING_WIDGET_CONTAINERS) &&
        isVis(el)
    );
    if (msgCandidates.length > 0) {
      const parts = msgCandidates.map(readCleanNodeText).filter(Boolean);
      if (parts.length > 0) {
        return parts.join('\n');
      }
    }

    if (!replyNode.closest(THOUGHT_CONTAINERS) && isVis(replyNode)) {
      return readCleanNodeText(replyNode);
    }
    return '';
  }

  function readLastReply(replySelectors = DEFAULT_SELECTORS.assistant_message) {
    const replies = allVis(replySelectors);
    if (replies.length === 0) {
      return { count: 0, nodeId: 0, text: '', textHash: '' };
    }
    const lastNode = replies[replies.length - 1];
    const nodeId = getReplyNodeId(lastNode);
    const text = extractCleanReplyText(lastNode);
    const textHash = text.length > 0 ? hashTextFnv1a(text) : '';
    return { count: replies.length, nodeId, text, textHash };
  }

  function probePageDom(rawSelectors) {
    const sel = mergeSelectors(rawSelectors);
    const url = location.href || '';
    const lowerUrl = url.toLowerCase();
    const loginRedirect = lowerUrl.includes('accounts.google.com') || lowerUrl.includes('servicelogin');
    const captcha = isCaptchaOrRateLimitVisible();
    const input = firstVis(sel.input);
    const sendBtn = findEnabledSendButton(sel.send_button);
    const stopBtn = firstVis(sel.stop_button, true);
    const approvalVisible = isApprovalCardVisible(sel.approval_button);
    const { count, text } = readLastReply(sel.assistant_message);

    let uiMode = null;
    for (const q of sel.mode_button) {
      for (const b of document.querySelectorAll(q)) {
        if (!isVis(b) || b.closest('bard-sidenav,side-navigation-content')) continue;
        const t = (b.innerText || '').trim().toLowerCase();
        if (t !== 'chat' && t !== 'task') continue;
        const pressed =
          b.getAttribute('aria-pressed') === 'true' ||
          Boolean(b.parentElement && String(b.parentElement.className || '').includes('selected'));
        if (pressed) {
          uiMode = t;
          break;
        }
      }
      if (uiMode) break;
    }

    let webModel = null;
    const picker = firstVis(sel.model_picker);
    if (picker) {
      const txt = (picker.innerText || '').trim().replace(/\s+/g, ' ');
      if (txt) {
        webModel = txt;
      } else {
        const aria = picker.getAttribute('aria-label') || '';
        const m = aria.match(/currently\s+(.+)$/i);
        if (m && m[1]) webModel = m[1].trim();
      }
    }

    return {
      url,
      ready_state: document.readyState || '',
      logged_in: !loginRedirect && Boolean(input),
      login_redirect: loginRedirect,
      captcha_or_rate_limit: captcha,
      input_ready: Boolean(input),
      send_enabled: Boolean(sendBtn),
      generating: Boolean(stopBtn),
      approval_card_visible: approvalVisible,
      reply_count: count,
      last_reply_len: text.length,
      last_reply_preview: text.slice(-240),
      ui_mode: uiMode,
      web_model: webModel
    };
  }

  function tokenizeModelLabel(s) {
    return String(s || '')
      .toLowerCase()
      .split(/[^\p{L}\p{N}]+/u)
      .filter(Boolean);
  }

  function uiModeMatches(observed, expected) {
    const exp = String(expected || '').trim().toLowerCase();
    if (!exp) return true;
    return Boolean(observed && String(observed).trim().toLowerCase() === exp);
  }

  function webModelMatches(observed, expected) {
    const expToks = tokenizeModelLabel(expected);
    if (expToks.length === 0) return true;
    if (!observed) return false;
    const obsToks = tokenizeModelLabel(observed);
    return expToks.every((needle) => obsToks.includes(needle));
  }

  async function bridgeEnsureUiMode(params) {
    const sel = mergeSelectors(params && params.selectors);
    const expected = String((params && params.expected_mode) || '').trim();
    const initial = probePageDom(sel);
    if (uiModeMatches(initial.ui_mode, expected)) {
      return { matched: true, observed: initial.ui_mode || expected };
    }

    const targetLower = expected.toLowerCase();
    for (let attempt = 0; attempt < 2; attempt++) {
      let clicked = false;
      for (const q of sel.mode_button) {
        for (const b of document.querySelectorAll(q)) {
          if (!isVis(b) || b.closest('bard-sidenav,side-navigation-content')) continue;
          if ((b.innerText || '').trim().toLowerCase() === targetLower) {
            realisticClick(b);
            clicked = true;
            break;
          }
        }
        if (clicked) break;
      }
      const deadline = Date.now() + 1800;
      while (Date.now() < deadline) {
        await sleep(200);
        const probe = probePageDom(sel);
        if (uiModeMatches(probe.ui_mode, expected)) {
          await sleep(220);
          return { matched: true, observed: probe.ui_mode || expected };
        }
      }
    }
    const finalProbe = probePageDom(sel);
    return { matched: false, observed: finalProbe.ui_mode };
  }

  function listVisibleModelOptionsDom(sel) {
    const out = [];
    const seen = new Set();
    for (const q of sel.model_option) {
      for (const el of document.querySelectorAll(q)) {
        if (!isVis(el)) continue;
        const label = (el.innerText || el.getAttribute('aria-label') || '')
          .trim()
          .replace(/\s+/g, ' ');
        if (label && !seen.has(label)) {
          seen.add(label);
          out.push({ el, label, toks: tokenizeModelLabel(label) });
        }
      }
    }
    return out;
  }

  async function bridgeEnsureWebModel(params) {
    const sel = mergeSelectors(params && params.selectors);
    const candidates = Array.isArray(params && params.candidates) ? params.candidates : [];
    if (candidates.length === 0) {
      return { matched: true, observed: '' };
    }
    const initial = probePageDom(sel);
    if (webModelMatches(initial.web_model, candidates[0])) {
      return { matched: true, observed: initial.web_model || candidates[0] };
    }

    let lastAvailable = [];
    for (let attempt = 0; attempt < 2; attempt++) {
      const picker = firstVis(sel.model_picker);
      if (picker) {
        realisticClick(picker);
      }

      let options = [];
      const optDeadline = Date.now() + 2500;
      while (Date.now() < optDeadline) {
        await sleep(150);
        options = listVisibleModelOptionsDom(sel);
        if (options.length > 0) break;
      }
      if (options.length > 0) {
        lastAvailable = options.map((o) => o.label);
      }

      let chosenCandidate = null;
      let matchedOption = null;
      for (const cand of candidates) {
        const needles = tokenizeModelLabel(cand);
        if (needles.length === 0) continue;
        const exact = options.find(
          (o) => o.toks.length === needles.length && needles.every((n, idx) => o.toks[idx] === n)
        );
        const subset =
          exact || options.find((o) => needles.every((n) => o.toks.includes(n)));
        if (subset) {
          chosenCandidate = cand;
          matchedOption = subset;
          break;
        }
      }

      if (chosenCandidate && matchedOption) {
        if (webModelMatches(initial.web_model, chosenCandidate)) {
          pressEscape();
          await sleep(220);
          return { matched: true, observed: initial.web_model || chosenCandidate };
        }
        realisticClick(matchedOption.el);
        const verifyDeadline = Date.now() + 3000;
        while (Date.now() < verifyDeadline) {
          await sleep(200);
          const probe = probePageDom(sel);
          if (webModelMatches(probe.web_model, chosenCandidate)) {
            await sleep(220);
            return { matched: true, observed: probe.web_model || chosenCandidate };
          }
        }
      }

      pressEscape();
      await sleep(350);
    }

    const finalProbe = probePageDom(sel);
    return {
      matched: false,
      observed: finalProbe.web_model,
      available: lastAvailable
    };
  }

  function moveCursorToEnd(inputEl) {
    inputEl.focus();
    const selection = window.getSelection();
    if (!selection) return;
    const range = document.createRange();
    range.selectNodeContents(inputEl);
    range.collapse(false);
    selection.removeAllRanges();
    selection.addRange(range);
  }

  function insertTextChunk(inputEl, chunk) {
    moveCursorToEnd(inputEl);
    const beforeLen = (inputEl.innerText || '').replace(/\u200B/g, '').length;
    let ok = false;
    try {
      ok = document.execCommand('insertText', false, chunk);
    } catch (_) {
      ok = false;
    }
    const afterLen = (inputEl.innerText || '').replace(/\u200B/g, '').length;
    if (!ok || (chunk.length > 0 && afterLen === beforeLen)) {
      const target = inputEl.querySelector('p') || inputEl;
      target.textContent = (target.textContent || '') + chunk;
      inputEl.classList.remove('ql-blank');
      inputEl.dispatchEvent(
        new InputEvent('beforeinput', {
          bubbles: true,
          cancelable: true,
          inputType: 'insertText',
          data: chunk
        })
      );
      inputEl.dispatchEvent(
        new InputEvent('input', {
          bubbles: true,
          composed: true,
          inputType: 'insertText',
          data: chunk
        })
      );
      inputEl.dispatchEvent(new Event('change', { bubbles: true }));
    }
  }

  function insertTextChunked(inputEl, text) {
    const str = String(text || '');
    let i = 0;
    while (i < str.length) {
      let end = Math.min(i + 2048, str.length);
      if (end < str.length) {
        const code = str.charCodeAt(end - 1);
        if (code >= 0xd800 && code <= 0xdbff) {
          end -= 1;
        }
      }
      insertTextChunk(inputEl, str.slice(i, end));
      i = end;
    }
  }

  async function bridgeSendPrompt(params) {
    const sel = mergeSelectors(params && params.selectors);
    const text = String((params && params.text) || '');
    const mention = params && typeof params.mention === 'string' ? params.mention.trim() : '';
    const quiet = Boolean(params && params.quiet);

    cancelPendingCountdown(false);
    const inputEl = firstVis(sel.input);
    if (!inputEl) {
      return { sent: false, error_kind: 'input_not_found' };
    }
    if (quiet && (!isInputEmpty(inputEl) || isGenerating(sel.stop_button) || isApprovalOrCaptchaVisible())) {
      return { sent: false };
    }

    const preSendReply = readLastReply(sel.assistant_message);
    isAutoSending = true;
    try {
      realisticClick(inputEl);
      moveCursorToEnd(inputEl);
      if (quiet && !isInputEmpty(inputEl)) {
        return { sent: false };
      }

      if (mention) {
        const appName = mention.replace(/^@+/, '').trim();
        if (appName) {
          insertTextChunk(inputEl, '@');
          inputEl.dispatchEvent(new KeyboardEvent('keyup', { key: '@', bubbles: true }));
          await sleep(140);
          insertTextChunk(inputEl, appName);
          inputEl.dispatchEvent(new KeyboardEvent('keyup', { key: appName.slice(-1), bubbles: true }));

          let clickedMention = false;
          const needle = appName.toLowerCase();
          const mentionDeadline = Date.now() + 2200;
          while (Date.now() < mentionDeadline) {
            for (const q of sel.mention_option) {
              const items = Array.from(document.querySelectorAll(q)).filter(isVis);
              const match = items.find((el) => (el.innerText || '').toLowerCase().includes(needle));
              if (match) {
                realisticClick(match);
                clickedMention = true;
                break;
              }
            }
            if (clickedMention) break;
            await sleep(150);
          }
          if (!clickedMention) {
            pressEscape(inputEl);
          }
          await sleep(160);
          insertTextChunk(inputEl, ' ');
          await sleep(80);
        }
      }

      const activeInput = firstVis(sel.input) || inputEl;
      insertTextChunked(activeInput, text);
      await sleep(220);

      for (let attempt = 0; attempt < 2; attempt++) {
        const sendBtn = findEnabledSendButton(sel.send_button);
        if (sendBtn) {
          realisticClick(sendBtn);
        } else {
          const cur = firstVis(sel.input) || activeInput;
          cur.dispatchEvent(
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

        const confirmDeadline = Date.now() + 3000;
        while (Date.now() < confirmDeadline) {
          await sleep(220);
          const curInput = firstVis(sel.input);
          if ((curInput && isInputEmpty(curInput)) || isGenerating(sel.stop_button)) {
            checkNavigation();
            const st = getChatState(currentChatKey);
            if (preSendReply.nodeId > 0 && preSendReply.text.length > 0) {
              const preSig = `${currentChatKey}#n${preSendReply.nodeId}:${preSendReply.text.length}:${preSendReply.textHash}`;
              const preContentKey = `${currentChatKey}#h${preSendReply.text.length}:${preSendReply.textHash}`;
              handledSignatures.add(preSig);
              st.lastSettledSig = preSig;
              st.lastSettledContentKey = preContentKey;
            }
            st.baselineLastNodeId = Math.max(st.baselineLastNodeId, preSendReply.nodeId);
            st.armed = true;
            st.everArmed = true;
            st.baselineSeeded = true;
            st.candidateSig = null;
            st.stableSinceMs = 0;
            return { sent: true };
          }
        }
        if (attempt === 0) {
          const cur = firstVis(sel.input);
          if (cur) cur.focus();
        }
      }

      return { sent: false, error_kind: 'send_failed' };
    } finally {
      isAutoSending = false;
    }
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

  function isRelayContinueLine(trimmed) {
    const stripped = trimmed
      .replace(/^[*`_~>\-+[(\s]+/, '')
      .replace(/[*`_~\])。.!！;；\s]+$/, '');
    const m = stripped.match(/^([^:：]+)[:：](.+)$/);
    if (!m) return false;
    return (
      m[1].trim().toUpperCase() === 'GEMLATCH_RELAY' &&
      m[2].trim().toUpperCase() === 'CONTINUE'
    );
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
      if (isRelayContinueLine(trimmed)) {
        matched = true;
      } else if (!UI_ICON_NOISE.has(cleaned.toLowerCase())) {
        matched = false;
      }
    }
    return matched;
  }

  function setTabBadge(text, color) {
    if (!isContextValid()) return;
    try {
      chrome.runtime.sendMessage({ type: 'GEMLATCH_TAB_BADGE', text, color });
    } catch (_) {}
  }

  function syncActiveChatBadge() {
    const st = getChatState(currentChatKey);
    if (!config.enabled) {
      setTabBadge('OFF', '#6b7280');
    } else if (st.consecutiveRelays > 0) {
      setTabBadge(String(st.consecutiveRelays), '#10b981');
    } else {
      setTabBadge('', '#10b981');
    }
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

  function markReplySettled(st, sig, contentKey, disarm = true) {
    if (sig) {
      handledSignatures.add(sig);
      st.lastSettledSig = sig;
    }
    if (contentKey) {
      st.lastSettledContentKey = contentKey;
    }
    if (disarm) {
      st.armed = false;
    }
  }

  function cancelPendingCountdown(markSkipped) {
    if (!activeCountdown) return;
    const prev = activeCountdown;
    prev.cancelled = true;
    if (prev.intervalId != null) {
      clearInterval(prev.intervalId);
    }
    if (markSkipped && prev.sig) {
      const st = getChatState(prev.chatKey || currentChatKey);
      markReplySettled(st, prev.sig, prev.contentKey, true);
    }
    activeCountdown = null;
    hideToast();
  }

  async function fireRelayNow(sig, contentKey = null, chatKey = currentChatKey) {
    cancelPendingCountdown(false);
    if (chatKey !== currentChatKey) return;
    const st = getChatState(chatKey);
    const inputEl = firstVis(DEFAULT_SELECTORS.input);
    if (!config.enabled || !inputEl || !isInputEmpty(inputEl) || isGenerating() || isApprovalOrCaptchaVisible()) {
      return;
    }

    let gatewayState = null;
    if (isContextValid()) {
      try {
        gatewayState = await chrome.runtime.sendMessage({
          type: 'GEMLATCH_GATEWAY_STATE',
          port: config.gatewayPort
        });
      } catch (_) {}
    }

    if (gatewayState && gatewayState.reachable && gatewayState.data) {
      if (gatewayState.data.has_active_delegate) {
        markReplySettled(st, sig, contentKey, true);
        return;
      }
      if (Number(gatewayState.data.in_flight) > 0) {
        st.candidateSig = null;
        st.stableSinceMs = 0;
        scheduleBackgroundWake(1500);
        return;
      }
    }

    const maxRelays = Math.max(1, Number(config.maxRelays) || 5);
    if (st.consecutiveRelays >= maxRelays) {
      markReplySettled(st, sig, contentKey, true);
      showInfoToast(`GemLatch 已达单次自动续杯上限 (${st.consecutiveRelays}/${maxRelays})，请核对后手动继续`, true, 5000);
      return;
    }

    const promptText = (config.continueText || '继续').trim() || '继续';
    const res = await bridgeSendPrompt({ text: promptText, quiet: true });
    if (res && res.sent) {
      markReplySettled(st, sig, contentKey, false);
      st.consecutiveRelays += 1;
      totalRelaysInTab += 1;
      if (isContextValid()) {
        try {
          await chrome.runtime.sendMessage({
            type: 'GEMLATCH_GATEWAY_ACK',
            port: config.gatewayPort,
            incrementStreak: true
          });
        } catch (_) {}
      }
      syncActiveChatBadge();
      showInfoToast(`⚡ GemLatch 已自动发送「${promptText}」(${st.consecutiveRelays}/${maxRelays})`, false, 2400);
    } else {
      showInfoToast('GemLatch 自动发送未成功（输入框状态已变化）', true, 3200);
    }
  }

  function startCountdown(sig, contentKey) {
    if (activeCountdown && activeCountdown.sig === sig) return;
    cancelPendingCountdown(false);

    const chatKey = currentChatKey;
    const st = getChatState(chatKey);
    const maxRelays = Math.max(1, Number(config.maxRelays) || 5);
    if (st.consecutiveRelays >= maxRelays) {
      markReplySettled(st, sig, contentKey, true);
      showInfoToast(`GemLatch 已达自动续杯上限 (${st.consecutiveRelays}/${maxRelays})，请手动发送继续`, true, 5000);
      return;
    }

    const waitMs = Math.max(0, (Number(config.countdownSeconds) ?? 1.5) * 1000);
    if (waitMs === 0) {
      void fireRelayNow(sig, contentKey, chatKey);
      return;
    }

    // In hidden background tabs, bypass throttled DOM setInterval using SW-backed sleep.
    if (document.hidden) {
      const token = { sig, contentKey, chatKey, intervalId: null, cancelled: false };
      activeCountdown = token;
      (async () => {
        await sleep(waitMs);
        if (destroyed || token.cancelled || activeCountdown !== token) return;
        const inputEl = firstVis(DEFAULT_SELECTORS.input);
        if (!config.enabled || chatKey !== currentChatKey || isGenerating() || isApprovalOrCaptchaVisible() || !inputEl || !isInputEmpty(inputEl)) {
          cancelPendingCountdown(false);
          return;
        }
        await fireRelayNow(sig, contentKey, chatKey);
      })();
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
      label.textContent = `检测到断点，${rem}s 后自动续杯 (${st.consecutiveRelays + 1}/${maxRelays})`;
    };
    updateLabel();

    sendNowBtn.addEventListener('click', () => void fireRelayNow(sig, contentKey, chatKey));
    cancelBtn.addEventListener('click', () => {
      cancelPendingCountdown(true);
      showInfoToast('已取消本轮自动续杯', true, 1800);
    });

    pill.append(dot, label, sendNowBtn, cancelBtn);
    box.appendChild(pill);

    const token = { sig, contentKey, chatKey, intervalId: null, cancelled: false };
    token.intervalId = setInterval(() => {
      if (destroyed || token.cancelled) {
        clearInterval(token.intervalId);
        return;
      }
      const inputEl = firstVis(DEFAULT_SELECTORS.input);
      if (!config.enabled || chatKey !== currentChatKey || isGenerating() || isApprovalOrCaptchaVisible()) {
        cancelPendingCountdown(false);
        return;
      }
      if (!inputEl || !isInputEmpty(inputEl)) {
        cancelPendingCountdown(true);
        showInfoToast('检测到手动输入，已取消本轮自动续杯', true, 2200);
        return;
      }
      if (Date.now() >= fireAt) {
        void fireRelayNow(sig, contentKey, chatKey);
        return;
      }
      updateLabel();
    }, 150);

    activeCountdown = token;
  }

  function resetForManualUserSend() {
    if (isAutoSending) return;
    isComposing = false;
    cancelPendingCountdown(false);
    checkNavigation();
    const st = getChatState(currentChatKey);
    const cur = readLastReply();
    if (cur.nodeId > 0 && cur.text.length > 0) {
      const curSig = `${currentChatKey}#n${cur.nodeId}:${cur.text.length}:${cur.textHash}`;
      const curContentKey = `${currentChatKey}#h${cur.text.length}:${cur.textHash}`;
      markReplySettled(st, curSig, curContentKey, false);
    }
    st.baselineLastNodeId = Math.max(st.baselineLastNodeId, cur.nodeId);
    st.consecutiveRelays = 0;
    st.armed = true;
    st.everArmed = true;
    st.baselineSeeded = true;
    st.candidateSig = null;
    st.stableSinceMs = 0;
    syncActiveChatBadge();
    if (isContextValid()) {
      try {
        chrome.runtime.sendMessage({
          type: 'GEMLATCH_GATEWAY_ACK',
          port: config.gatewayPort,
          incrementStreak: false
        });
      } catch (_) {}
    }
  }

  function checkNavigation() {
    if (location.pathname === currentChatKey) return;
    const prevKey = currentChatKey;
    const prevState = getChatState(prevKey);
    const prevWasBlankNewChat = isBlankNewChatPath(prevKey);

    currentChatKey = location.pathname;
    isComposing = false;
    cancelPendingCountdown(false);

    const alreadyTracked = chatStates.has(currentChatKey);
    const nextState = getChatState(currentChatKey);
    nextState.candidateSig = null;
    nextState.stableSinceMs = 0;

    if (prevWasBlankNewChat && !alreadyTracked && (prevState.armed || prevState.everArmed || isGenerating())) {
      nextState.armed = true;
      nextState.everArmed = true;
      nextState.baselineSeeded = true;
      nextState.baselineLastNodeId = 0;
      chatStates.set(prevKey, createChatState(false, false));
    } else if (isGenerating()) {
      nextState.armed = true;
      nextState.everArmed = true;
      nextState.baselineSeeded = true;
    }

    syncActiveChatBadge();
  }

  function tick() {
    if (destroyed) return;
    if (!isContextValid()) {
      cleanup();
      return;
    }

    checkNavigation();
    const st = getChatState(currentChatKey);

    if (!config.enabled) {
      cancelPendingCountdown(false);
      return;
    }

    const generatingNow = isGenerating();
    if (generatingNow) {
      wasGenerating = true;
      st.armed = true;
      st.everArmed = true;
      st.baselineSeeded = true;
      st.candidateSig = null;
      st.stableSinceMs = 0;
      cancelPendingCountdown(false);
      return;
    }
    wasGenerating = false;

    const { nodeId, text, textHash } = readLastReply();
    const sig = nodeId > 0 && text.length > 0 ? `${currentChatKey}#n${nodeId}:${text.length}:${textHash}` : null;
    const contentKey = text.length > 0 ? `${currentChatKey}#h${text.length}:${textHash}` : null;

    // Untouched historical chats (!st.everArmed) continuously seed their rendered bottom reply
    // without any arbitrary time cutoff, so slow network hydration or virtual scrolling never false-fires.
    if (!st.everArmed) {
      if (sig) {
        markReplySettled(st, sig, contentKey, true);
        st.baselineLastNodeId = Math.max(st.baselineLastNodeId, nodeId);
        st.baselineSeeded = true;
      }
      return;
    }

    // In an active chat (st.everArmed), re-arm whenever a brand-new bottom reply node appears
    // OR the bottom reply's clean content changes after a mid-turn tool-call pause
    // (while ignoring virtual-scroll top prepends where contentKey is unchanged).
    if (!st.armed && sig && !handledSignatures.has(sig) && contentKey !== st.lastSettledContentKey) {
      if (nodeId > st.baselineLastNodeId || sig !== st.lastSettledSig) {
        st.armed = true;
      }
    }

    if (!st.armed || isApprovalOrCaptchaVisible()) {
      st.candidateSig = null;
      st.stableSinceMs = 0;
      return;
    }

    const inputEl = firstVis(DEFAULT_SELECTORS.input);
    if (!inputEl || !isInputEmpty(inputEl)) {
      st.candidateSig = null;
      st.stableSinceMs = 0;
      return;
    }

    if (!sig || handledSignatures.has(sig)) {
      return;
    }

    const requiredStableMs = Math.max(800, (Number(config.stableSeconds) || 2.5) * 1000);
    if (st.candidateSig !== sig) {
      st.candidateSig = sig;
      st.stableSinceMs = Date.now();
      if (document.hidden) {
        scheduleBackgroundWake(requiredStableMs + 120);
      }
      return;
    }

    const elapsedMs = Date.now() - st.stableSinceMs;
    if (elapsedMs < requiredStableMs) {
      if (document.hidden) {
        scheduleBackgroundWake(requiredStableMs - elapsedMs + 100);
      }
      return;
    }

    st.baselineLastNodeId = Math.max(st.baselineLastNodeId, nodeId);
    if (hasDoneSentinel(text) || !hasRelayContinueSentinel(text)) {
      markReplySettled(st, sig, contentKey, true);
      return;
    }

    startCountdown(sig, contentKey);
  }

  const onCompositionStart = () => {
    isComposing = true;
    compositionStartedAt = Date.now();
  };
  const onCompositionEnd = () => {
    isComposing = false;
  };
  const onFocusOut = () => {
    isComposing = false;
  };
  const onKeyDown = (e) => {
    if (isAutoSending) return;
    if (e.key === 'Escape' && activeCountdown) {
      cancelPendingCountdown(true);
      showInfoToast('已按 Esc 取消本轮自动续杯', true, 1800);
      return;
    }
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing && !isComposing) {
      const active = document.activeElement;
      if (active && (active.isContentEditable || active.closest('rich-textarea'))) {
        resetForManualUserSend();
      }
      return;
    }
    if (activeCountdown) {
      if (NON_TYPING_KEYS.has(e.key)) return;
      if ((e.ctrlKey || e.metaKey || e.altKey) && String(e.key || '').toLowerCase() !== 'v') return;
      const active = document.activeElement;
      if (active && (active.isContentEditable || active.closest('rich-textarea'))) {
        cancelPendingCountdown(true);
        showInfoToast('检测到手动输入，已取消本轮自动续杯', true, 2200);
      }
    }
  };
  const onClick = (e) => {
    if (isAutoSending) return;
    const target = e.target instanceof Element ? e.target : null;
    if (!target || (toastHost && toastHost.contains(target))) return;
    for (const q of DEFAULT_SELECTORS.send_button) {
      const btn = target.closest(q);
      if (btn && !btn.closest(NON_CHAT_CHROME)) {
        resetForManualUserSend();
        return;
      }
    }
    const chipBtn = target.closest(
      'suggestion-chip, .suggestion-chip, [data-test-id*="suggestion"], followup-component button, follow-up button, elicitations-group button, [data-test-id*="followup"] button, [data-test-id*="elicitation"] button, button[aria-label*="Retry"], button[aria-label*="Regenerate"], button[aria-label*="重试"], button[aria-label*="重新生成"], user-query button[aria-label*="Update"], user-query button[aria-label*="更新"]'
    );
    if (chipBtn) {
      resetForManualUserSend();
    }
  };
  const onVisibilityChange = () => {
    isComposing = false;
    if (!document.hidden) {
      tick();
    }
  };

  document.addEventListener('compositionstart', onCompositionStart, true);
  document.addEventListener('compositionend', onCompositionEnd, true);
  document.addEventListener('focusout', onFocusOut, true);
  document.addEventListener('keydown', onKeyDown, true);
  document.addEventListener('click', onClick, true);
  document.addEventListener('visibilitychange', onVisibilityChange);

  if (isContextValid()) {
    chrome.storage.local.get(config, (stored) => {
      if (destroyed) return;
      config = { ...config, ...stored };
      if (isGenerating()) {
        const st = getChatState(currentChatKey);
        st.armed = true;
        st.everArmed = true;
        st.baselineSeeded = true;
      }
      syncActiveChatBadge();
    });

    chrome.storage.onChanged.addListener((changes, area) => {
      if (destroyed || area !== 'local') return;
      for (const [k, v] of Object.entries(changes)) {
        config[k] = v.newValue;
      }
      if (!config.enabled) {
        cancelPendingCountdown(false);
      }
      syncActiveChatBadge();
    });

    chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
      if (destroyed || !msg || typeof msg.type !== 'string') return false;

      if (msg.type === 'GEMLATCH_WAKE_TICK') {
        tick();
        sendResponse({ ok: true });
        return false;
      }

      if (msg.type === 'GEMLATCH_BRIDGE_OP') {
        (async () => {
          try {
            switch (msg.op) {
              case 'probe_page':
                sendResponse(probePageDom(msg.params && msg.params.selectors));
                break;
              case 'read_last_reply': {
                const sel = mergeSelectors(msg.params && msg.params.selectors);
                const { text } = readLastReply(sel.assistant_message);
                sendResponse({ text });
                break;
              }
              case 'ensure_ui_mode':
                sendResponse(await bridgeEnsureUiMode(msg.params));
                break;
              case 'ensure_web_model':
                sendResponse(await bridgeEnsureWebModel(msg.params));
                break;
              case 'send_prompt':
                sendResponse(await bridgeSendPrompt(msg.params));
                break;
              default:
                sendResponse({ error_kind: 'unknown_op' });
                break;
            }
          } catch (err) {
            sendResponse({ error_kind: String((err && err.message) || err || 'dom_error') });
          }
        })();
        return true;
      }

      if (msg.type === 'GEMLATCH_TAB_STATUS') {
        const st = getChatState(currentChatKey);
        sendResponse({
          ok: true,
          chatKey: currentChatKey,
          generating: isGenerating(),
          armed: st.armed,
          consecutiveRelays: st.consecutiveRelays,
          totalRelaysInTab,
          maxRelays: config.maxRelays
        });
        return false;
      }

      if (msg.type === 'GEMLATCH_RESET_STREAK') {
        for (const st of chatStates.values()) {
          st.consecutiveRelays = 0;
        }
        syncActiveChatBadge();
        sendResponse({ ok: true, consecutiveRelays: 0 });
        return false;
      }

      return false;
    });
  }

  const observer = new MutationObserver(() => {
    if (destroyed) return;
    checkNavigation();
    const st = getChatState(currentChatKey);
    const gen = isGenerating();
    if (gen) {
      wasGenerating = true;
      st.armed = true;
      st.everArmed = true;
      st.baselineSeeded = true;
    } else if (wasGenerating || (document.hidden && (st.armed || st.everArmed))) {
      wasGenerating = false;
      tick();
    }
  });
  if (document.body) {
    observer.observe(document.body, { childList: true, subtree: true, characterData: true });
  }

  const tickIntervalId = setInterval(tick, 750);
  const swPingIntervalId = setInterval(() => {
    if (!isContextValid()) {
      cleanup();
      return;
    }
    try {
      chrome.runtime.sendMessage({ type: 'GEMLATCH_SW_PING' });
    } catch (_) {}
  }, 20000);

  function cleanup() {
    if (destroyed) return;
    destroyed = true;
    cancelPendingCountdown(false);
    clearInterval(tickIntervalId);
    clearInterval(swPingIntervalId);
    observer.disconnect();
    document.removeEventListener('compositionstart', onCompositionStart, true);
    document.removeEventListener('compositionend', onCompositionEnd, true);
    document.removeEventListener('focusout', onFocusOut, true);
    document.removeEventListener('keydown', onKeyDown, true);
    document.removeEventListener('click', onClick, true);
    document.removeEventListener('visibilitychange', onVisibilityChange);
  }

  window.__GEMLATCH_CLEANUP__ = cleanup;
})();

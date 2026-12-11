import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const CONTENT_JS_PATH = path.resolve(__dirname, '../chrome-extension/content.js');
const CONTENT_JS_CODE = fs.readFileSync(CONTENT_JS_PATH, 'utf8');

function createHarness(initialPath = '/app/flowstation', extraConfig = {}) {
  let nowMs = 1_000_000;
  let hidden = false;
  let throttleDomTimers = false;
  let mutationCb = null;

  const domTimers = new Map();
  let nextTimerId = 1;
  const swWakeTimers = [];
  const docListeners = new Map();
  const runtimeListeners = [];
  const sentPrompts = [];
  const gatewayAcks = [];
  let gatewayInFlight = 0;
  let hasActiveDelegate = false;

  const makeEl = (tag, props = {}) => {
    const { ancestors: rawAncestors, classes: rawClasses, visible: rawVisible, rect: rawRect, ...restProps } = props;
    const el = {
      tagName: tag.toUpperCase(),
      innerText: '',
      textContent: '',
      disabled: false,
      isContentEditable: false,
      style: {},
      attrs: new Map(),
      classes: new Set(rawClasses || []),
      children: [],
      parentElement: null,
      visible: rawVisible !== false,
      rect: rawRect || { left: 10, top: 10, width: 200, height: 40 },
      ancestors: new Set(rawAncestors || []),
      listeners: new Map(),
      ...restProps,
      classList: {
        contains: (c) => el.classes.has(c),
        remove: (c) => el.classes.delete(c),
        add: (c) => el.classes.add(c)
      },
      getAttribute: (k) => (el.attrs.has(k) ? el.attrs.get(k) : null),
      setAttribute: (k, v) => el.attrs.set(k, String(v)),
      getBoundingClientRect: () => el.rect,
      closest: (sel) => {
        for (const token of sel.split(',').map((s) => s.trim())) {
          if (el.ancestors.has(token)) return { tagName: token };
        }
        return null;
      },
      contains: (other) => other === el || el.children.includes(other),
      querySelector: (sel) => el.querySelectorAll(sel)[0] || null,
      querySelectorAll: (sel) => (el._query ? el._query(sel) : []),
      append: (...kids) => {
        for (const k of kids) {
          if (k && typeof k === 'object') {
            k.parentElement = el;
            el.children.push(k);
          }
        }
      },
      appendChild: (k) => {
        if (k && typeof k === 'object') {
          k.parentElement = el;
          el.children.push(k);
        }
        return k;
      },
      replaceChildren: () => {
        el.children = [];
      },
      remove: () => {
        if (el.parentElement) {
          el.parentElement.children = el.parentElement.children.filter((c) => c !== el);
        }
      },
      attachShadow: () => {
        const shadow = makeEl('shadow-root');
        shadow.getElementById = (id) => shadow.children.find((c) => c.id === id) || null;
        el.shadowRoot = shadow;
        return shadow;
      },
      focus: () => {
        document.activeElement = el;
      },
      click: () => {
        const cbs = el.listeners.get('click') || [];
        for (const cb of cbs) cb({ target: el });
        if (el.onClickAction) el.onClickAction();
      },
      addEventListener: (ev, cb) => {
        if (!el.listeners.has(ev)) el.listeners.set(ev, []);
        el.listeners.get(ev).push(cb);
      },
      dispatchEvent: () => true
    };
    return el;
  };

  const inputP = makeEl('p');
  const inputEl = makeEl('div', {
    isContentEditable: true,
    ancestors: ['rich-textarea'],
    _query: (sel) => (sel === 'p' ? [inputP] : [])
  });
  Object.defineProperty(inputEl, 'innerText', {
    get: () => inputP.textContent || '',
    set: (v) => {
      inputP.textContent = v;
    }
  });

  let generating = false;
  const sendBtn = makeEl('button', {
    onClickAction: () => {
      const txt = (inputEl.innerText || '').trim();
      if (txt) {
        sentPrompts.push(txt);
        inputEl.innerText = '';
        generating = true;
      }
    }
  });
  const stopBtn = makeEl('button');

  let replies = [];
  const extraStopButtons = [];
  const extraButtons = [];
  const captchaIframes = [];

  function makeReply(markdownText, opts = {}) {
    const nestedFollowup = opts.nestedFollowupText
      ? makeEl('followup-component', { innerText: opts.nestedFollowupText })
      : null;
    const mdNode = opts.noMarkdown
      ? null
      : makeEl('div', {
          innerText: nestedFollowup ? `${markdownText}\n${opts.nestedFollowupText}` : markdownText,
          textContent: nestedFollowup ? `${markdownText}\n${opts.nestedFollowupText}` : markdownText,
          _query: (sel) => (nestedFollowup && sel.includes('followup-component') ? [nestedFollowup] : []),
          cloneNode: () => {
            let removed = false;
            const clonedFollowup = {
              remove: () => {
                removed = true;
              }
            };
            return {
              querySelectorAll: (sel) =>
                !removed && nestedFollowup && sel.includes('followup-component') ? [clonedFollowup] : [],
              get textContent() {
                return removed ? markdownText : `${markdownText}\n${opts.nestedFollowupText}`;
              }
            };
          }
        });
    const thoughtMd = opts.thoughtText
      ? makeEl('div', { innerText: opts.thoughtText, ancestors: ['model-thoughts'] })
      : null;
    const followupMd = opts.followupText
      ? makeEl('div', { innerText: opts.followupText, ancestors: ['followup-component'] })
      : null;
    const replyEl = makeEl('model-response', {
      innerText: opts.rawInnerText ?? markdownText,
      _query: (sel) => {
        if (sel.includes('.markdown')) {
          return [thoughtMd, mdNode, followupMd].filter(Boolean);
        }
        return [];
      }
    });
    return replyEl;
  }

  const location = {
    pathname: initialPath,
    get href() {
      return `https://gemini.google.com${this.pathname}`;
    }
  };

  const body = makeEl('body');
  const document = {
    readyState: 'complete',
    body,
    activeElement: inputEl,
    get hidden() {
      return hidden;
    },
    createElement: (tag) => makeEl(tag),
    createRange: () => ({
      selectNodeContents: () => {},
      collapse: () => {}
    }),
    execCommand: (cmd, _ui, val) => {
      if (cmd === 'insertText') {
        inputEl.innerText = (inputEl.innerText || '') + val;
        return true;
      }
      return false;
    },
    addEventListener: (ev, cb) => {
      if (!docListeners.has(ev)) docListeners.set(ev, []);
      docListeners.get(ev).push(cb);
    },
    removeEventListener: (ev, cb) => {
      const arr = docListeners.get(ev) || [];
      docListeners.set(
        ev,
        arr.filter((x) => x !== cb)
      );
    },
    querySelector: (sel) => document.querySelectorAll(sel)[0] || null,
    querySelectorAll: (sel) => {
      if (sel.includes('ql-editor') || sel.includes('rich-textarea')) return [inputEl];
      if (sel.includes('stop-button') || sel.includes('Stop') || sel.includes('停止') || sel.includes('中断') || sel.includes('send-button.stop')) {
        return [...extraStopButtons, ...(generating ? [stopBtn] : [])];
      }
      if (sel.includes('send-button') || sel.includes('Send') || sel.includes('发送') || sel.includes('提交')) {
        sendBtn.disabled = (inputEl.innerText || '').trim().length === 0;
        return [sendBtn];
      }
      if (sel === 'model-response') return replies;
      if (sel.includes('recaptcha')) return captchaIframes;
      if (sel === 'button') return [...extraButtons, sendBtn, ...(generating ? [stopBtn] : [])];
      if (sel.includes('Allow') || sel.includes('允许') || sel.includes('allow')) {
        return extraButtons.filter((b) => (b.getAttribute('aria-label') || '').includes('允许') || (b.getAttribute('data-test-id') || '').includes('allow'));
      }
      return [];
    }
  };

  function scheduleTimer(fn, ms, repeat) {
    const id = nextTimerId++;
    const effectiveDelay = throttleDomTimers && hidden ? Math.max(60_000, ms) : Math.max(1, ms);
    domTimers.set(id, { fn, due: nowMs + effectiveDelay, interval: effectiveDelay, repeat });
    return id;
  }

  const storedConfig = {
    enabled: true,
    bridgeEnabled: true,
    continueText: '继续',
    maxRelays: 5,
    stableSeconds: 1.0,
    countdownSeconds: 1.0,
    gatewayPort: 3006,
    ...extraConfig
  };

  const chrome = {
    runtime: {
      id: 'mock-ext-id',
      lastError: null,
      onMessage: {
        addListener: (cb) => runtimeListeners.push(cb)
      },
      sendMessage: (msg, cb) => {
        if (msg.type === 'GEMLATCH_SW_SLEEP') {
          const p = new Promise((resolve) => {
            swWakeTimers.push({
              due: nowMs + Math.max(0, Number(msg.ms) || 0),
              fn: () => {
                if (cb) cb({ ok: true });
                resolve({ ok: true });
              }
            });
          });
          return cb ? undefined : p;
        }
        if (msg.type === 'GEMLATCH_SCHEDULE_TICK') {
          swWakeTimers.push({
            due: nowMs + Math.max(80, Number(msg.delayMs) || 1000),
            fn: () => {
              for (const l of runtimeListeners) {
                l({ type: 'GEMLATCH_WAKE_TICK' }, {}, () => {});
              }
            }
          });
          if (cb) cb({ ok: true });
          return Promise.resolve({ ok: true });
        }
        if (msg.type === 'GEMLATCH_GATEWAY_STATE') {
          const res = {
            reachable: true,
            bridgeConnected: true,
            data: {
              ok: true,
              in_flight: gatewayInFlight,
              has_active_delegate: hasActiveDelegate
            }
          };
          if (cb) cb(res);
          return Promise.resolve(res);
        }
        if (msg.type === 'GEMLATCH_GATEWAY_ACK') {
          gatewayAcks.push(msg);
          if (cb) cb({ ok: true });
          return Promise.resolve({ ok: true });
        }
        if (cb) cb({ ok: true });
        return Promise.resolve({ ok: true });
      }
    },
    storage: {
      local: {
        get: (_defaults, cb) => cb(storedConfig)
      },
      onChanged: {
        addListener: () => {}
      }
    }
  };

  class MockEvent {
    constructor(type, init = {}) {
      this.type = type;
      Object.assign(this, init);
    }
  }

  const sandbox = {
    window: null,
    document,
    location,
    chrome,
    Element: Object,
    Event: MockEvent,
    InputEvent: MockEvent,
    KeyboardEvent: MockEvent,
    MouseEvent: MockEvent,
    PointerEvent: MockEvent,
    MutationObserver: class {
      constructor(cb) {
        mutationCb = cb;
      }
      observe() {}
      disconnect() {}
    },
    getComputedStyle: (el) => ({
      visibility: el.visible ? 'visible' : 'hidden',
      display: el.visible ? 'block' : 'none',
      opacity: el.visible ? '1' : '0'
    }),
    getSelection: () => ({
      removeAllRanges: () => {},
      addRange: () => {}
    }),
    Date: {
      now: () => nowMs
    },
    setTimeout: (fn, ms = 0) => scheduleTimer(fn, ms, false),
    clearTimeout: (id) => domTimers.delete(id),
    setInterval: (fn, ms = 0) => scheduleTimer(fn, ms, true),
    clearInterval: (id) => domTimers.delete(id),
    Promise,
    Set,
    Map,
    Array,
    Object,
    String,
    Number,
    Boolean,
    Math,
    RegExp,
    Error
  };
  sandbox.window = sandbox;

  vm.runInNewContext(CONTENT_JS_CODE, sandbox, { filename: 'content.js' });

  async function advanceTime(totalMs, stepMs = 100) {
    const target = nowMs + totalMs;
    while (nowMs < target) {
      nowMs = Math.min(target, nowMs + stepMs);
      for (let i = swWakeTimers.length - 1; i >= 0; i--) {
        if (swWakeTimers[i].due <= nowMs) {
          const item = swWakeTimers.splice(i, 1)[0];
          item.fn();
        }
      }
      for (const [id, t] of Array.from(domTimers.entries())) {
        if (t.due <= nowMs) {
          if (t.repeat) {
            t.due = nowMs + t.interval;
          } else {
            domTimers.delete(id);
          }
          t.fn();
        }
      }
      for (let k = 0; k < 12; k++) {
        await Promise.resolve();
      }
    }
  }

  function emitDoc(type, eventObj = {}) {
    for (const cb of docListeners.get(type) || []) {
      cb(eventObj);
    }
  }

  function triggerMutation() {
    if (mutationCb) mutationCb([]);
  }

  return {
    inputEl,
    replies,
    sentPrompts,
    gatewayAcks,
    extraStopButtons,
    extraButtons,
    captchaIframes,
    location,
    document,
    makeEl,
    makeReply,
    advanceTime,
    emitDoc,
    triggerMutation,
    setGenerating: (v) => {
      generating = v;
      triggerMutation();
    },
    setHidden: (v, throttled = false) => {
      hidden = v;
      throttleDomTimers = throttled;
      emitDoc('visibilitychange');
    },
    setGatewayInFlight: (n) => {
      gatewayInFlight = n;
    }
  };
}

test('1. Historical chat (including slow >5s hydration) with pre-existing GEMLATCH_RELAY: CONTINUE never false-triggers', async () => {
  const h = createHarness('/app/old-history');
  // Simulate slow network: 0 replies for the first 5 seconds, then historical reply mounts
  await h.advanceTime(5000);
  h.replies.push(h.makeReply('Previous checkpoint.\n\nGEMLATCH_RELAY: CONTINUE'));
  h.triggerMutation();
  await h.advanceTime(6000);
  assert.equal(h.sentPrompts.length, 0);
});

test('2. Preserves armed state across sidebar chat switches and triggers on return', async () => {
  const h = createHarness('/app/flowstation');
  h.replies.push(h.makeReply('Initial reply'));
  await h.advanceTime(3000);

  // User starts a new turn in /app/flowstation
  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  await h.advanceTime(500);

  // User switches to another chat in sidebar while FlowStation runs
  h.location.pathname = '/app/other-chat';
  h.replies.length = 0;
  h.replies.push(h.makeReply('Unrelated chat history'));
  h.setGenerating(false);
  await h.advanceTime(3500);
  assert.equal(h.sentPrompts.length, 0);

  // FlowStation finishes generating before user switches back
  h.location.pathname = '/app/flowstation';
  h.replies.length = 0;
  h.replies.push(h.makeReply('Initial reply'));
  h.replies.push(
    h.makeReply(
      '已完成第一阶段核心基础包落盘。\n\nGEMLATCH_RELAY: CONTINUE',
      { followupText: '需要我现在修复吗？ Yes, Please' }
    )
  );
  await h.advanceTime(5000);

  assert.deepEqual(h.sentPrompts, ['继续']);
});

test('3. Re-arms when same <model-response> settles placeholder during tool gap then grows sentinel', async () => {
  const h = createHarness('/app/flowstation');
  await h.advanceTime(3000);

  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  // Tool call mounts placeholder reply #1
  h.replies.push(h.makeReply('', { noMarkdown: true, rawInnerText: '正在连接 Gemlatch\nGemini 说' }));
  await h.advanceTime(400);

  // Stop button briefly disappears for 3s during tool gap -> placeholder settles without sentinel
  h.setGenerating(false);
  await h.advanceTime(3200);
  assert.equal(h.sentPrompts.length, 0);

  // Final markdown arrives in the SAME reply #1 while Stop button already vanished
  h.replies[0] = h.makeReply('P0-1 & P0-2 landed.\n\nGEMLATCH_RELAY: CONTINUE');
  h.triggerMutation();
  await h.advanceTime(5000);

  assert.deepEqual(h.sentPrompts, ['继续']);
});

test('4. Unthrottled background tab auto-relays in real time despite 60s DOM timer throttling', async () => {
  const h = createHarness('/app/bg-chat');
  await h.advanceTime(3000);

  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  await h.advanceTime(300);

  // Put tab in background with Chrome's 60s timer throttling active
  h.setHidden(true, true);

  // Generation completes in background tab
  h.replies.push(h.makeReply('Phase 1 complete.\n\nGEMLATCH_RELAY: CONTINUE'));
  h.setGenerating(false);

  // Within 5 seconds (far below 60s DOM timer throttle), SW wake + SW sleep must fire "继续"!
  await h.advanceTime(5000);
  assert.deepEqual(h.sentPrompts, ['继续']);
});

test('5. Alt+Tab / modifiers, stuck IME, sidebar buttons, and passive reCAPTCHA do not block relay, while Escape cancels', async () => {
  const h = createHarness('/app/gates-test');
  await h.advanceTime(3000);

  // Add sidebar buttons with "停止" and "始终允许" in aria-label + passive reCAPTCHA anchor iframe
  const sidebarStop = h.makeEl('button', { ancestors: ['bard-sidenav'] });
  sidebarStop.setAttribute('aria-label', '停止执行 M1-M5');
  h.extraStopButtons.push(sidebarStop);

  const sidebarAllow = h.makeEl('button', { ancestors: ['side-navigation-content'] });
  sidebarAllow.setAttribute('aria-label', '始终允许');
  h.extraButtons.push(sidebarAllow);

  const passiveRecaptcha = h.makeEl('iframe', {
    rect: { left: 0, top: 0, width: 256, height: 60 },
    ancestors: ['.grecaptcha-badge']
  });
  passiveRecaptcha.setAttribute('src', 'https://www.google.com/recaptcha/enterprise/anchor?k=123');
  h.captchaIframes.push(passiveRecaptcha);

  // Simulate stuck IME compositionstart followed by blur/send
  h.emitDoc('compositionstart');
  h.document.activeElement = h.document.body;
  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  await h.advanceTime(300);

  h.replies.push(h.makeReply('Step 1 done.\n- **GEMLATCH_RELAY: CONTINUE**。'));
  h.setGenerating(false);

  // Wait until 1.0s stable window triggers the 1.0s countdown
  await h.advanceTime(1300);
  // Press Alt, Tab, Control, ArrowDown while input is focused during countdown -> must NOT cancel!
  h.document.activeElement = h.inputEl;
  h.emitDoc('keydown', { key: 'Alt', altKey: true });
  h.emitDoc('keydown', { key: 'Tab', altKey: true });
  h.emitDoc('keydown', { key: 'Control', ctrlKey: true });
  h.emitDoc('keydown', { key: 'c', ctrlKey: true });
  h.emitDoc('keydown', { key: 'ArrowDown' });

  await h.advanceTime(2500);
  assert.deepEqual(h.sentPrompts, ['继续']);

  // Now test explicit Escape cancellation on relay #2
  h.replies.push(h.makeReply('Step 2 done.\nGEMLATCH_RELAY: CONTINUE'));
  h.setGenerating(false);
  await h.advanceTime(1800);
  h.emitDoc('keydown', { key: 'Escape' });
  await h.advanceTime(2500);
  assert.deepEqual(h.sentPrompts, ['继续']);

  // Virtual-scroll prepending 5 older <model-response> items at the top of the DOM
  // MUST NOT re-fire on the cancelled bottom reply!
  h.replies.unshift(
    h.makeReply('Old turn -5'),
    h.makeReply('Old turn -4'),
    h.makeReply('Old turn -3'),
    h.makeReply('Old turn -2'),
    h.makeReply('Old turn -1')
  );
  h.triggerMutation();
  await h.advanceTime(4000);
  assert.deepEqual(h.sentPrompts, ['继续']);

  // Now test real typing key ('a') in focused input box during countdown on relay #3 -> cancels immediately!
  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  await h.advanceTime(300);
  h.replies.push(h.makeReply('Step 3 done.\nGEMLATCH_RELAY: CONTINUE'));
  h.setGenerating(false);
  await h.advanceTime(1600);
  h.document.activeElement = h.inputEl;
  h.emitDoc('keydown', { key: 'a' });
  await h.advanceTime(2500);
  assert.deepEqual(h.sentPrompts, ['继续']);
});

test('6. Blank /app new-chat SPA redirect carries armed state to /app/<newId>', async () => {
  const h = createHarness('/app');
  await h.advanceTime(500);

  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.location.pathname = '/app/brand-new-chat-id';
  h.replies.push(h.makeReply('New chat checkpoint.\nGEMLATCH_RELAY: CONTINUE'));
  h.triggerMutation();

  await h.advanceTime(5000);
  assert.deepEqual(h.sentPrompts, ['继续']);
});

test('7. Gateway in_flight > 0 defers premature relay until tool execution finishes', async () => {
  const h = createHarness('/app/inflight-chat');
  await h.advanceTime(1000);

  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  await h.advanceTime(300);

  h.setGatewayInFlight(1);
  h.replies.push(h.makeReply('Checkpoint while tool finishing.\nGEMLATCH_RELAY: CONTINUE'));
  h.setGenerating(false);

  // While in_flight == 1, relay must hold off
  await h.advanceTime(4000);
  assert.equal(h.sentPrompts.length, 0);

  // As soon as in_flight drops to 0, relay completes
  h.setGatewayInFlight(0);
  await h.advanceTime(4000);
  assert.deepEqual(h.sentPrompts, ['继续']);
});

test('8. Nested <followup-component> inside .markdown container does not mask tail sentinel', async () => {
  const h = createHarness('/app/nested-followup');
  await h.advanceTime(1000);

  h.emitDoc('keydown', { key: 'Enter', shiftKey: false, isComposing: false });
  h.setGenerating(true);
  await h.advanceTime(300);

  h.replies.push(
    h.makeReply('All P0 base packages written.\n\nGEMLATCH_RELAY: CONTINUE', {
      nestedFollowupText: '需要我现在加固扩展吗？ Yes, Please'
    })
  );
  h.setGenerating(false);

  await h.advanceTime(4500);
  assert.deepEqual(h.sentPrompts, ['继续']);
});

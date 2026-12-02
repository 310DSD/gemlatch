# Phase 0: Chrome CDP & Gemini Web DOM Calibration Findings

> **Status**: Baseline DOM selectors & protocol contract established and **live-verified against Chrome CDP port `9222`** (see Section 5 below). All selectors are built on stable semantic DOM attributes (`role`, `aria-label`, `contenteditable`, Angular custom element tags), are **100% overridable via external TOML** (`--selectors path/to/selectors.toml`), and remain verifiable on any machine via `gemlatch task probe-cdp --cdp-port 9222`.

## 1. Chrome CDP Launch & Discovery

Launch everyday Chrome with loopback remote debugging:

```powershell
chrome.exe --remote-debugging-port=9222
```

- Discovery endpoint: `GET http://127.0.0.1:9222/json/list`
- New tab endpoint: `PUT http://127.0.0.1:9222/json/new?https://gemini.google.com/app` (with `GET` fallback for older Chrome builds)
- Target WebSocket URL: `webSocketDebuggerUrl` (`ws://127.0.0.1:9222/devtools/page/<targetId>`)

## 2. Gemini Web DOM Selectors (Default Table)

Prioritizes semantic attributes and custom elements over minified class names:

| Element | Default Selectors (ordered fallback) | Notes |
|---|---|---|
| Prompt input | `div.ql-editor[contenteditable="true"]`, `rich-textarea [contenteditable="true"]`, `div[role="textbox"][contenteditable="true"]` | Must use CDP `Input.insertText` after focusing; never mutate `.innerText` directly or Angular/Quill will keep Send disabled. |
| Send button | `button[aria-label*="Send"]`, `button[data-test-id="send-button"]`, `button.send-button` | Check `!disabled && aria-disabled !== "true"`. Fallback to CDP `Input.dispatchKeyEvent` (`Enter`). |
| Stop generating button | `button[aria-label*="Stop"]`, `button[data-test-id="stop-button"]`, `button.stop-button` | Presence indicates Gemini Web is actively streaming/generating. |
| Assistant response container | `model-response`, `message-content`, `[data-test-id*="model-response"]`, `.model-response-text` | Read last visible element's `.innerText`. |
| Mention (`@app`) popup items | `[role="option"]`, `[role="menuitem"]`, `mat-option`, `.mention-item` | Poll up to 2s after `Input.insertText("@<name>")`; click matching item or press `Enter`/`Tab`. |
| Tool approval (Allow/Deny) card | `button[aria-label*="Allow"]`, `button[data-test-id*="allow"]` + visible button text matching `Allow` / `Deny` | Never auto-clicked; triggers `NeedsHuman` warning + stderr bell `\x07` and `--approval-timeout-sec` grace window. |
| Login / Auth wall | URL containing `accounts.google.com` or `servicelogin`, or `Sign in` gate | Immediately exits with code `4` (`NeedsHuman`). |
| Rate-limit / Captcha banner | Visible text matching captcha / rate-limit / unusual traffic patterns | Immediately exits with code `4` (`NeedsHuman`). |
| UI mode button (`mode_button`) | `gem-segmented-button button`, `button[aria-pressed]` | Detects/switches active `chat` or `task` mode (excludes sidenav). |
| Model picker (`model_picker`) | `button[data-test-id="bard-mode-menu-button"]`, `button[aria-label*="mode picker"]` | Reads active model label (`innerText` or `aria-label` `currently ...`) and opens dropdown. |
| Model option (`model_option`) | `[role="menuitemradio"]`, `gem-menu-item`, `[data-test-id^="bard-mode-option-"]`, `[role="menuitem"]` | Matches expected `--web-model` tokens inside the opened model menu. |

## 3. `report_task_done` Annotations & Sentinel Fallback

- `get_pending_task` is annotated `readOnlyHint: true, destructiveHint: false` -> **zero Allow/Deny confirmation prompts**.
- `report_task_done` is honestly annotated `readOnlyHint: false, destructiveHint: false, idempotentHint: true`.
- If Gemini Web Developer Mode still displays an Allow/Deny card for `report_task_done`, or if the model finishes without calling the tool, `gemini_dom.rs` + `delegate.rs` provide a zero-deadlock fallback:
  1. One optional nudge (`--nudge-once`, enabled by default) after DOM settles idle for 3 consecutive samples (~6s).
  2. Extraction of the last assistant reply text with single-line sentinel parsing: `GEMLATCH_DONE: {"status":"completed|failed|needs_input","summary":"..."}`.
  3. If no sentinel is present, heuristic classification into `NeedsInput` (exit `3`) vs `CompletedUnreported` (exit `0`) with `web_reply_excerpt` + `git_diff_stat`.

## 4. Live Calibration Command

Run against a live Chrome session with Gemini Web open to verify all selectors immediately:

```powershell
gemlatch task probe-cdp --cdp-port 9222
```
## 5. Live Verification Record (2026-12-02)

- **Browser**: `Chrome/158.0.8127.37` (Windows, `--remote-debugging-port=9222 --user-data-dir="%LOCALAPPDATA%\Google\Chrome-GemLatch"`)
- **HTTP Keep-Alive Discovery Gotcha**: Chrome's built-in CDP HTTP server ignores `Connection: close` and keeps TCP connections open after sending `Content-Length` bytes. `src/local_http.rs` terminates reads immediately upon receiving `Content-Length` bytes (or chunked EOF).
- **`gemlatch task probe-cdp --cdp-port 9222` Result**: `ok: true`, `gemini_tab_found: true`, `url: https://gemini.google.com/app?pli=1`, `logged_in: true`, `input_ready: true`, `send_enabled: true`, `ready_state: "complete"`, `captcha_or_rate_limit: false`, `approval_card_visible: false`.

//! Gemini Web DOM adapter layer, decoupled from raw CDP transport.
//! Supports external TOML selector overrides so UI updates need no recompilation.
use std::fs;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::cdp::{CdpClient, CdpError};
use crate::task_bus::ReportStatus;

#[derive(Debug, Error)]
pub enum DomError {
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    #[error("failed to load selectors TOML: {0}")]
    Selectors(String),
    #[error("Gemini Web input box not found or not ready")]
    InputNotFound,
    #[error("failed to submit prompt in Gemini Web")]
    SendFailed,
    #[error("failed to enforce Gemini Web UI mode '{expected}' (observed: {observed:?})")]
    UiModeMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error("failed to enforce Gemini Web model '{expected}' (observed: {observed:?})")]
    ModelMismatch {
        expected: String,
        observed: Option<String>,
    },
    #[error(
        "failed to select any requested Gemini Web model {requested:?} (available: {available:?}, observed: {observed:?})"
    )]
    ModelCandidatesMismatch {
        requested: Vec<String>,
        available: Vec<String>,
        observed: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct DomSelectors {
    pub input: Vec<String>,
    pub send_button: Vec<String>,
    pub stop_button: Vec<String>,
    pub assistant_message: Vec<String>,
    pub mention_option: Vec<String>,
    pub approval_button: Vec<String>,
    pub mode_button: Vec<String>,
    pub model_picker: Vec<String>,
    pub model_option: Vec<String>,
}

impl Default for DomSelectors {
    fn default() -> Self {
        Self {
            input: vec![
                "div.ql-editor[contenteditable=\"true\"]".into(),
                "rich-textarea [contenteditable=\"true\"]".into(),
                "div[role=\"textbox\"][contenteditable=\"true\"]".into(),
            ],
            send_button: vec![
                "button[aria-label*=\"Send\"]".into(),
                "button[aria-label*=\"发送\"]".into(),
                "button[aria-label*=\"提交\"]".into(),
                "button[data-test-id=\"send-button\"]".into(),
                "button.send-button".into(),
            ],
            stop_button: vec![
                "button[aria-label*=\"Stop\"]".into(),
                "button[aria-label*=\"停止\"]".into(),
                "button[data-test-id=\"stop-button\"]".into(),
                "button.stop-button".into(),
            ],
            assistant_message: vec![
                "model-response".into(),
                "message-content".into(),
                "[data-test-id*=\"model-response\"]".into(),
                ".model-response-text".into(),
            ],
            mention_option: vec![
                "[role=\"option\"]".into(),
                "[role=\"menuitem\"]".into(),
                "mat-option".into(),
                ".mention-item".into(),
            ],
            approval_button: vec![
                "button[aria-label*=\"Allow\"]".into(),
                "button[aria-label*=\"允许\"]".into(),
                "button[data-test-id*=\"allow\"]".into(),
            ],
            mode_button: vec![
                "gem-segmented-button button".into(),
                "button[aria-pressed]".into(),
            ],
            model_picker: vec![
                "button[data-test-id=\"bard-mode-menu-button\"]".into(),
                "button[aria-label*=\"mode picker\"]".into(),
            ],
            model_option: vec![
                "[role=\"menuitemradio\"]".into(),
                "gem-menu-item".into(),
                "[data-test-id^=\"bard-mode-option-\"]".into(),
                "[role=\"menuitem\"]".into(),
            ],
        }
    }
}

impl DomSelectors {
    pub fn load_optional(path: Option<&Path>) -> Result<Self, DomError> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let raw = fs::read_to_string(path)
            .map_err(|e| DomError::Selectors(format!("{}: {e}", path.display())))?;
        toml::from_str(&raw).map_err(|e| DomError::Selectors(e.to_string()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PageProbe {
    pub url: String,
    #[serde(default)]
    pub ready_state: String,
    pub logged_in: bool,
    pub login_redirect: bool,
    pub captcha_or_rate_limit: bool,
    pub input_ready: bool,
    pub send_enabled: bool,
    pub generating: bool,
    pub approval_card_visible: bool,
    pub reply_count: usize,
    pub last_reply_len: usize,
    pub last_reply_preview: String,
    #[serde(default)]
    pub ui_mode: Option<String>,
    #[serde(default)]
    pub web_model: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SentinelDone {
    pub status: ReportStatus,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub verification: Option<String>,
    #[serde(default)]
    pub blockers: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default)]
    pub risk_points: Vec<String>,
}

pub const RELAY_CONTINUE_SENTINEL: &str = "GEMLATCH_RELAY: CONTINUE";

fn is_relay_continue_line(trimmed: &str) -> bool {
    let stripped = trimmed
        .trim_start_matches(['*', '`', '_', '~', '>', '-', '+', '[', '(', ' ', '\t'])
        .trim_end_matches([
            '*', '`', '_', '~', ']', ')', '.', '。', '!', '！', ';', '；', ' ', '\t',
        ]);
    let Some((lhs, rhs)) = stripped
        .split_once(':')
        .or_else(|| stripped.split_once('：'))
    else {
        return false;
    };
    lhs.trim().eq_ignore_ascii_case("GEMLATCH_RELAY") && rhs.trim().eq_ignore_ascii_case("CONTINUE")
}

pub fn has_relay_continue_sentinel(reply_text: &str) -> bool {
    const UI_ICON_NOISE: &[&str] = &[
        "content_copy",
        "thumb_up",
        "thumb_down",
        "refresh",
        "share",
        "more_vert",
        "volume_up",
        "google",
        "keep",
        "edit",
        "spark",
        "expand_more",
        "expand_less",
        "copy",
        "regenerate",
        "sources",
        "show drafts",
        "复制",
        "分享",
        "重试",
        "重新生成",
        "更多",
        "朗读",
        "编辑",
        "显示思路",
        "隐藏思路",
        "来源",
    ];
    let mut fence: Option<&str> = None;
    let mut matched = false;
    for line in reply_text.lines() {
        let trimmed = line.trim();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        let cleaned = trimmed.trim_matches(['*', '`', '_', '~', '>', ' ']);
        if cleaned.is_empty() {
            continue;
        }
        if is_relay_continue_line(trimmed) {
            matched = true;
        } else if !UI_ICON_NOISE
            .iter()
            .any(|noise| cleaned.eq_ignore_ascii_case(noise))
        {
            // Sentinel must appear at the tail of the reply, not buried mid-message.
            matched = false;
        }
    }
    matched
}

pub fn parse_sentinel(reply_text: &str) -> Option<SentinelDone> {
    let mut fence: Option<&str> = None;
    let mut last_match = None;
    for line in reply_text.lines() {
        let trimmed = line.trim();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") {
            fence = Some("```");
            continue;
        }
        if trimmed.starts_with("~~~") {
            fence = Some("~~~");
            continue;
        }
        if let Some(json_part) = trimmed.strip_prefix("GEMLATCH_DONE:")
            && let Ok(parsed) = serde_json::from_str::<SentinelDone>(json_part.trim())
        {
            last_match = Some(parsed);
        }
    }
    last_match
}
const VISIBILITY_HELPER: &str = r#"const isVis = (el) => {
    if (!el) return false;
    const r = el.getBoundingClientRect();
    const s = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none' && s.opacity !== '0';
};"#;

const CLEAN_REPLY_HELPER: &str = r#"const THOUGHT_SEL = 'model-thoughts,thought-view,.model-thoughts,.thought-container,[data-test-id*="thought"]';
const TRAILING_SEL = 'followup-component,follow-up,.followup-container,elicitations-group,suggestion-chip,.suggestion-chips,sources-carousel,citation-list,[data-test-id*="followup"],[data-test-id*="elicitation"],[data-test-id*="suggestion"]';
const EXCLUDE_REPLY_SEL = `${THOUGHT_SEL},${TRAILING_SEL}`;
const NON_CHAT_SEL = 'bard-sidenav,side-navigation-content,user-query';
const readCleanNodeText = (root) => {
    if (!root) return '';
    const nested = root.querySelectorAll ? root.querySelectorAll(EXCLUDE_REPLY_SEL) : [];
    if (!nested || !nested.length) return (root.innerText || '').trim();
    const clone = root.cloneNode(true);
    for (const bad of clone.querySelectorAll(EXCLUDE_REPLY_SEL)) bad.remove();
    for (const br of clone.querySelectorAll('br')) br.replaceWith('\n');
    for (const blk of clone.querySelectorAll('p,div,li,pre,h1,h2,h3,h4,h5,h6,tr,blockquote,section,article,hr')) {
        blk.prepend('\n');
        blk.append('\n');
    }
    return (clone.textContent || '').replace(/\n{3,}/g, '\n\n').trim();
};
const extractCleanReply = (replyNode) => {
    if (!replyNode) return '';
    const md = Array.from(replyNode.querySelectorAll('message-content .markdown, .model-response-text .markdown, .markdown'))
        .filter(el => !el.closest(THOUGHT_SEL) && !el.closest(TRAILING_SEL) && isVis(el));
    if (md.length > 0) {
        const top = md.filter(el => !md.some(o => o !== el && o.contains(el)));
        const parts = top.map(readCleanNodeText).filter(Boolean);
        if (parts.length > 0) return parts.join('\n');
    }
    const msg = Array.from(replyNode.querySelectorAll('message-content'))
        .filter(el => !el.closest(THOUGHT_SEL) && !el.closest(TRAILING_SEL) && isVis(el));
    if (msg.length > 0) {
        const parts = msg.map(readCleanNodeText).filter(Boolean);
        if (parts.length > 0) return parts.join('\n');
    }
    if (!replyNode.closest(THOUGHT_SEL) && isVis(replyNode)) return readCleanNodeText(replyNode);
    return '';
};"#;

pub async fn probe_page(cdp: &CdpClient, selectors: &DomSelectors) -> Result<PageProbe, DomError> {
    let sel_json = serde_json::to_string(selectors).unwrap_or_else(|_| "{}".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {CLEAN_REPLY_HELPER}
            const sel = {sel_json};
            const firstVis = (list) => {{
                for (const q of list || []) {{
                    for (const n of document.querySelectorAll(q)) {{ if (isVis(n)) return n; }}
                }}
                return null;
            }};
            const firstVisInChat = (list) => {{
                for (const q of list || []) {{
                    for (const n of document.querySelectorAll(q)) {{
                        if (isVis(n) && !n.closest(NON_CHAT_SEL)) return n;
                    }}
                }}
                return null;
            }};
            const allVisReplies = (list) => {{
                for (const q of list || []) {{
                    const nodes = Array.from(document.querySelectorAll(q))
                        .filter(n => isVis(n) && !n.closest(THOUGHT_SEL));
                    if (nodes.length > 0) return nodes;
                }}
                return [];
            }};
            const url = location.href || '';
            const lowerUrl = url.toLowerCase();
            const loginRedirect = lowerUrl.includes('accounts.google.com') || lowerUrl.includes('servicelogin');
            const hasCaptchaFrame = Array.from(document.querySelectorAll('iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]')).some(f => {{
                if (!isVis(f) || f.closest('.grecaptcha-badge')) return false;
                const src = (f.getAttribute('src') || '').toLowerCase();
                if (src.includes('/anchor')) return false;
                const r = f.getBoundingClientRect();
                return r.width >= 120 && r.height >= 120;
            }});
            const isSorryUrl = lowerUrl.includes('/sorry/');
            const alertNodes = Array.from(document.querySelectorAll('[role="alert"],[role="dialog"],snack-bar-container,.captcha-container'))
                .filter(n => isVis(n) && !n.closest('model-response,message-content,user-query'));
            const alertText = alertNodes.map(n => (n.innerText || '').toLowerCase()).join(' ');
            const captcha = isSorryUrl || hasCaptchaFrame || alertText.includes('unusual traffic') || alertText.includes('verify you are human') || alertText.includes('too many requests') || alertText.includes('rate limit') || alertText.includes('请求过于频繁') || alertText.includes('人机验证');
            const input = firstVis(sel.input);
            const sendBtn = firstVisInChat(sel.send_button);
            const sendEnabled = !!(sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true' && !sendBtn.classList.contains('stop'));
            const stopBtn = firstVisInChat(sel.stop_button);
            let approvalVisible = !!firstVisInChat(['button[data-test-id*="allow"]']);
            if (!approvalVisible) {{
                const buttons = Array.from(document.querySelectorAll('button')).filter(b => isVis(b) && !b.closest(NON_CHAT_SEL));
                const hasAllow = buttons.some(b => /^(allow|allow once|always allow|允许|仅允许这一次|始终允许)$/i.test((b.innerText || '').trim()))
                    || !!firstVisInChat(sel.approval_button);
                const hasDeny = buttons.some(b => /^(deny|decline|reject|cancel|拒绝|不允许|取消)$/i.test((b.innerText || '').trim()));
                approvalVisible = hasAllow && hasDeny;
            }}
            const replies = allVisReplies(sel.assistant_message);
            const lastText = replies.length > 0 ? extractCleanReply(replies[replies.length - 1]) : '';
            let uiMode = null;
            for (const q of sel.mode_button || []) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b) || b.closest('bard-sidenav,side-navigation-content')) continue;
                    const t = (b.innerText || '').trim().toLowerCase();
                    if (t !== 'chat' && t !== 'task') continue;
                    const pressed = b.getAttribute('aria-pressed') === 'true'
                        || !!(b.parentElement && (b.parentElement.className || '').toString().includes('selected'));
                    if (pressed) {{ uiMode = t; break; }}
                }}
                if (uiMode) break;
            }}
            let webModel = null;
            const picker = firstVis(sel.model_picker);
            if (picker) {{
                const txt = (picker.innerText || '').trim().replace(/\s+/g, ' ');
                if (txt) {{
                    webModel = txt;
                }} else {{
                    const aria = picker.getAttribute('aria-label') || '';
                    const m = aria.match(/currently\s+(.+)$/i);
                    if (m && m[1]) webModel = m[1].trim();
                }}
            }}
            return {{
                url,
                ready_state: document.readyState || '',
                logged_in: !loginRedirect && !!input,
                login_redirect: loginRedirect,
                captcha_or_rate_limit: captcha,
                input_ready: !!input,
                send_enabled: sendEnabled,
                generating: !!stopBtn,
                approval_card_visible: approvalVisible,
                reply_count: replies.length,
                last_reply_len: lastText.length,
                last_reply_preview: lastText.slice(-240),
                ui_mode: uiMode,
                web_model: webModel,
            }};
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(serde_json::from_value(val).unwrap_or_default())
}

pub async fn read_last_reply(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<String, DomError> {
    let sel_json =
        serde_json::to_string(&selectors.assistant_message).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            {CLEAN_REPLY_HELPER}
            for (const q of {sel_json}) {{
                const nodes = Array.from(document.querySelectorAll(q))
                    .filter(n => isVis(n) && !n.closest(THOUGHT_SEL));
                if (nodes.length > 0) return extractCleanReply(nodes[nodes.length - 1]);
            }}
            return '';
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(val.as_str().unwrap_or("").to_owned())
}

pub async fn send_prompt(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    mention: Option<&str>,
    text: &str,
) -> Result<(), DomError> {
    let _ = cdp.bring_to_front().await;
    focus_input(cdp, selectors).await?;

    if let Some(app_name) = mention.filter(|m| !m.trim().is_empty()) {
        let app_name = app_name.trim().trim_start_matches('@');
        cdp.insert_text("@").await?;
        tokio::time::sleep(Duration::from_millis(120)).await;
        cdp.insert_text(app_name).await?;

        let mut clicked = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if click_mention_option(cdp, selectors, app_name).await? {
                clicked = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        if !clicked {
            // Never press Enter here: submitting an incomplete @mention sends a stray chat turn.
            let _ = cdp.press_key("Escape", "Escape", 27).await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        cdp.insert_text(" ").await?;
    }

    // Insert prompt text in UTF-8-safe chunks via CDP Input.insertText so Quill/Angular updates.
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + 2048).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        cdp.insert_text(&text[start..end]).await?;
        start = end;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    for attempt in 0..2 {
        let clicked = click_send_button(cdp, selectors).await?;
        if !clicked {
            let _ = cdp.press_key("Enter", "Enter", 13).await;
        }
        // Poll up to 3s for either Quill clearing the input or Stop button appearing.
        let confirm_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < confirm_deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if input_is_empty(cdp, selectors).await.unwrap_or(false)
                || probe_page(cdp, selectors).await.is_ok_and(|p| p.generating)
            {
                return Ok(());
            }
        }
        if attempt == 0 {
            let _ = focus_input(cdp, selectors).await;
        }
    }
    Err(DomError::SendFailed)
}

/// Submit a short continuation prompt without stealing OS window focus (`bring_to_front`),
/// aborting immediately (`Ok(false)`) if the user has typed anything in the input box.
pub async fn send_prompt_quiet(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    text: &str,
) -> Result<bool, DomError> {
    if !input_is_empty(cdp, selectors).await? {
        return Ok(false);
    }
    focus_input(cdp, selectors).await?;
    if !input_is_empty(cdp, selectors).await? {
        return Ok(false);
    }

    let mut start = 0;
    while start < text.len() {
        let mut end = (start + 2048).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        cdp.insert_text(&text[start..end]).await?;
        start = end;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    for attempt in 0..2 {
        let clicked = click_send_button(cdp, selectors).await?;
        if !clicked {
            let _ = cdp.press_key("Enter", "Enter", 13).await;
        }
        let confirm_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < confirm_deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            if input_is_empty(cdp, selectors).await.unwrap_or(false)
                || probe_page(cdp, selectors).await.is_ok_and(|p| p.generating)
            {
                return Ok(true);
            }
        }
        if attempt == 0 {
            let _ = focus_input(cdp, selectors).await;
        }
    }
    Err(DomError::SendFailed)
}

async fn focus_input(cdp: &CdpClient, selectors: &DomSelectors) -> Result<(), DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) {{ el.focus(); el.click(); return true; }}
                }}
            }}
            return false;
        }})()"#
    );
    let ok = cdp.eval_json(&script).await?.as_bool().unwrap_or(false);
    if ok {
        Ok(())
    } else {
        Err(DomError::InputNotFound)
    }
}

async fn click_mention_option(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    app_name: &str,
) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.mention_option).unwrap_or_else(|_| "[]".into());
    let target_json =
        serde_json::to_string(&app_name.to_ascii_lowercase()).unwrap_or_else(|_| "\"\"".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const target = {target_json};
            for (const q of {sel_json}) {{
                const items = Array.from(document.querySelectorAll(q)).filter(isVis);
                const match = items.find(el => (el.innerText || '').toLowerCase().includes(target));
                if (match) {{ match.click(); return true; }}
            }}
            return false;
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

async fn click_send_button(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.send_button).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const btn of document.querySelectorAll(q)) {{
                    if (isVis(btn) && !btn.closest('bard-sidenav,side-navigation-content,user-query') && !btn.disabled && btn.getAttribute('aria-disabled') !== 'true' && !btn.classList.contains('stop')) {{
                        btn.click();
                        return true;
                    }}
                }}
            }}
            return false;
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

pub async fn input_is_empty(cdp: &CdpClient, selectors: &DomSelectors) -> Result<bool, DomError> {
    let sel_json = serde_json::to_string(&selectors.input).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (isVis(el)) return (el.innerText || '').trim().length === 0;
                }}
            }}
            return false;
        }})()"#
    );
    Ok(cdp.eval_json(&script).await?.as_bool().unwrap_or(false))
}

fn normalized_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .collect()
}

pub fn ui_mode_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp = expected.trim();
    if exp.is_empty() {
        return true;
    }
    observed.is_some_and(|obs| obs.trim().eq_ignore_ascii_case(exp))
}

pub fn web_model_matches(observed: Option<&str>, expected: &str) -> bool {
    let exp_tokens = normalized_tokens(expected);
    if exp_tokens.is_empty() {
        return true;
    }
    let Some(obs) = observed else {
        return false;
    };
    let obs_tokens = normalized_tokens(obs);
    exp_tokens
        .iter()
        .all(|needle| obs_tokens.iter().any(|hay| hay == needle))
}

async fn locate_mode_button_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.mode_button).unwrap_or_else(|_| "[]".into());
    let target_json = serde_json::to_string(&expected_mode.trim().to_ascii_lowercase())
        .unwrap_or_else(|_| "\"\"".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const target = {target_json};
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b) || b.closest('bard-sidenav,side-navigation-content')) continue;
                    if ((b.innerText || '').trim().toLowerCase() === target) {{
                        const r = b.getBoundingClientRect();
                        if ({click_flag}) b.click();
                        return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                    }}
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_model_picker_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_picker).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            for (const q of {sel_json}) {{
                for (const b of document.querySelectorAll(q)) {{
                    if (!isVis(b)) continue;
                    const r = b.getBoundingClientRect();
                    if ({click_flag}) b.click();
                    return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
                }}
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

async fn locate_model_option_point(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
    dom_click: bool,
) -> Result<Option<(f64, f64)>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let tokens_json =
        serde_json::to_string(&normalized_tokens(expected_model)).unwrap_or_else(|_| "[]".into());
    let click_flag = if dom_click { "true" } else { "false" };
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const needles = {tokens_json};
            if (!needles.length) return null;
            const tokenize = (s) => (s || '').toLowerCase().split(/[^\p{{L}}\p{{N}}]+/u).filter(Boolean);
            const visOptions = [];
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const toks = tokenize(el.innerText || el.getAttribute('aria-label') || '');
                    visOptions.push({{ el, toks }});
                }}
            }}
            const exact = visOptions.find(({{ toks }}) => toks.length === needles.length && needles.every((n, i) => toks[i] === n));
            const matched = exact || visOptions.find(({{ toks }}) => needles.every(n => toks.includes(n)));
            if (matched) {{
                const r = matched.el.getBoundingClientRect();
                if ({click_flag}) matched.el.click();
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }};
            }}
            return null;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(extract_point(&val))
}

fn extract_point(val: &serde_json::Value) -> Option<(f64, f64)> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    let w = obj.get("w").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let h = obj.get("h").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if w > 0.0 && h > 0.0 {
        Some((x, y))
    } else {
        None
    }
}

pub async fn ensure_ui_mode(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_mode: &str,
) -> Result<String, DomError> {
    let initial = probe_page(cdp, selectors).await?;
    if ui_mode_matches(initial.ui_mode.as_deref(), expected_mode) {
        return Ok(initial.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
    }
    let _ = cdp.bring_to_front().await;
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((x, y)) =
            locate_mode_button_point(cdp, selectors, expected_mode, dom_click).await?
            && !dom_click
        {
            let _ = cdp.mouse_click(x, y).await;
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1800);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let probe = probe_page(cdp, selectors).await?;
            if ui_mode_matches(probe.ui_mode.as_deref(), expected_mode) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                return Ok(probe.ui_mode.unwrap_or_else(|| expected_mode.to_owned()));
            }
        }
    }
    let final_probe = probe_page(cdp, selectors).await?;
    Err(DomError::UiModeMismatch {
        expected: expected_mode.to_owned(),
        observed: final_probe.ui_mode,
    })
}

pub async fn ensure_web_model(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    expected_model: &str,
) -> Result<String, DomError> {
    let initial = probe_page(cdp, selectors).await?;
    if web_model_matches(initial.web_model.as_deref(), expected_model) {
        return Ok(initial
            .web_model
            .unwrap_or_else(|| expected_model.to_owned()));
    }
    let _ = cdp.bring_to_front().await;
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((px, py)) = locate_model_picker_point(cdp, selectors, dom_click).await?
            && !dom_click
        {
            let _ = cdp.mouse_click(px, py).await;
        }
        // Poll up to 2.5s for the model dropdown option to become visible.
        let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        let mut clicked_option = false;
        while tokio::time::Instant::now() < opt_deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if let Some((ox, oy)) =
                locate_model_option_point(cdp, selectors, expected_model, dom_click).await?
            {
                if !dom_click {
                    let _ = cdp.mouse_click(ox, oy).await;
                }
                clicked_option = true;
                break;
            }
        }
        if clicked_option {
            let verify_deadline = tokio::time::Instant::now() + Duration::from_millis(3000);
            while tokio::time::Instant::now() < verify_deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let probe = probe_page(cdp, selectors).await?;
                if web_model_matches(probe.web_model.as_deref(), expected_model) {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    return Ok(probe.web_model.unwrap_or_else(|| expected_model.to_owned()));
                }
            }
        }
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    let final_probe = probe_page(cdp, selectors).await?;
    Err(DomError::ModelMismatch {
        expected: expected_model.to_owned(),
        observed: final_probe.web_model,
    })
}

pub async fn list_visible_model_options(
    cdp: &CdpClient,
    selectors: &DomSelectors,
) -> Result<Vec<String>, DomError> {
    let sel_json = serde_json::to_string(&selectors.model_option).unwrap_or_else(|_| "[]".into());
    let script = format!(
        r#"(() => {{
            {VISIBILITY_HELPER}
            const out = [];
            const seen = new Set();
            for (const q of {sel_json}) {{
                for (const el of document.querySelectorAll(q)) {{
                    if (!isVis(el)) continue;
                    const label = (el.innerText || el.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ');
                    if (label && !seen.has(label)) {{
                        seen.add(label);
                        out.push(label);
                    }}
                }}
            }}
            return out;
        }})()"#
    );
    let val = cdp.eval_json(&script).await?;
    Ok(val
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default())
}

pub fn pick_matching_candidate<'a>(
    candidates: &'a [String],
    available_options: &[String],
) -> Option<&'a str> {
    candidates.iter().find_map(|cand| {
        available_options
            .iter()
            .any(|opt| web_model_matches(Some(opt.as_str()), cand))
            .then_some(cand.as_str())
    })
}

pub async fn ensure_web_model_candidates(
    cdp: &CdpClient,
    selectors: &DomSelectors,
    candidates: &[String],
) -> Result<String, DomError> {
    let Some(first) = candidates.first() else {
        return Ok(String::new());
    };
    let initial = probe_page(cdp, selectors).await?;
    if web_model_matches(initial.web_model.as_deref(), first) {
        return Ok(initial.web_model.unwrap_or_else(|| first.clone()));
    }
    let _ = cdp.bring_to_front().await;
    let mut last_available = Vec::new();
    for attempt in 0..2 {
        let dom_click = attempt == 1;
        if let Some((px, py)) = locate_model_picker_point(cdp, selectors, dom_click).await?
            && !dom_click
        {
            let _ = cdp.mouse_click(px, py).await;
        }
        let opt_deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
        let mut available = Vec::new();
        while tokio::time::Instant::now() < opt_deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            available = list_visible_model_options(cdp, selectors).await?;
            if !available.is_empty() {
                break;
            }
        }
        if !available.is_empty() {
            last_available = available.clone();
        }
        if let Some(chosen) = pick_matching_candidate(candidates, &available)
            && let Some((ox, oy)) =
                locate_model_option_point(cdp, selectors, chosen, dom_click).await?
        {
            if !dom_click {
                let _ = cdp.mouse_click(ox, oy).await;
            }
            let verify_deadline = tokio::time::Instant::now() + Duration::from_millis(3000);
            while tokio::time::Instant::now() < verify_deadline {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let probe = probe_page(cdp, selectors).await?;
                if web_model_matches(probe.web_model.as_deref(), chosen) {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    return Ok(probe.web_model.unwrap_or_else(|| chosen.to_owned()));
                }
            }
        }
        let _ = cdp.press_key("Escape", "Escape", 27).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    let final_probe = probe_page(cdp, selectors).await?;
    Err(DomError::ModelCandidatesMismatch {
        requested: candidates.to_vec(),
        available: last_available,
        observed: final_probe.web_model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sentinel_line_from_reply() {
        let reply = "Summary of changes.\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fixed bug\",\"changed_files\":[\"src/lib.rs\"],\"risk_points\":[\"Needs manual smoke check\"]}";
        let parsed = parse_sentinel(reply).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Fixed bug");
        assert_eq!(parsed.changed_files, vec!["src/lib.rs"]);
        assert_eq!(parsed.risk_points, vec!["Needs manual smoke check"]);
    }

    #[test]
    fn parse_sentinel_ignores_fenced_code_blocks() {
        let inside_only = "Example:\n```json\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake\"}\n```\nDone.";
        assert!(parse_sentinel(inside_only).is_none());

        let tilde_only = "Example:\n~~~\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Fake tilde\"}\n~~~\n";
        assert!(parse_sentinel(tilde_only).is_none());

        let real_after_fence = "```text\nGEMLATCH_DONE: {\"status\":\"failed\",\"summary\":\"Fake\"}\n```\nGEMLATCH_DONE: {\"status\":\"completed\",\"summary\":\"Real\",\"risk_points\":[\"r1\"]}";
        let parsed = parse_sentinel(real_after_fence).unwrap();
        assert_eq!(parsed.status, ReportStatus::Completed);
        assert_eq!(parsed.summary, "Real");
        assert_eq!(parsed.risk_points, vec!["r1"]);
    }

    #[test]
    fn matches_ui_mode_and_web_model_tokens_strictly() {
        assert!(ui_mode_matches(Some("task"), "Task"));
        assert!(!ui_mode_matches(Some("chat"), "Task"));
        assert!(!ui_mode_matches(None, "task"));

        assert!(web_model_matches(Some("Hydrogen"), "Hydrogen"));
        assert!(web_model_matches(
            Some("Everyday help 4 Hydrogen"),
            "hydrogen"
        ));
        assert!(web_model_matches(Some("4 Hydrogen"), "4 hydrogen"));
        assert!(web_model_matches(Some("深度思考 · Pro"), "深度思考"));
        assert!(!web_model_matches(Some("Neon"), "Hydrogen"));
        assert!(!web_model_matches(Some("Neon Medium"), "Hydrogen"));
        assert!(!web_model_matches(None, "Hydrogen"));
    }

    #[test]
    fn picks_highest_priority_matching_candidate_model() {
        let candidates = vec!["Hydrogen".into(), "Pro".into(), "Thinking".into()];
        let available1 = vec!["Flash".into(), "Pro".into(), "Hydrogen".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available1),
            Some("Hydrogen")
        );

        let available2 = vec!["Flash".into(), "Thinking".into(), "Pro".into()];
        assert_eq!(
            pick_matching_candidate(&candidates, &available2),
            Some("Pro")
        );

        let available3 = vec!["Flash".into(), "Neon".into()];
        assert_eq!(pick_matching_candidate(&candidates, &available3), None);
    }

    #[test]
    fn relay_continue_sentinel_requires_tail_standalone_line_outside_fences() {
        assert!(has_relay_continue_sentinel(
            "Checkpoint saved.\nNext: run tests.\nGEMLATCH_RELAY: CONTINUE"
        ));
        assert!(has_relay_continue_sentinel(
            "Checkpoint saved.\n`GEMLATCH_RELAY: CONTINUE`\n"
        ));
        assert!(has_relay_continue_sentinel(
            "Checkpoint saved.\n- **GEMLATCH_RELAY: CONTINUE**.\n复制\n分享"
        ));
        assert!(has_relay_continue_sentinel(
            "Checkpoint saved.\n[GEMLATCH_RELAY：CONTINUE]。\n"
        ));
        assert!(!has_relay_continue_sentinel(
            "Example:\n```\nGEMLATCH_RELAY: CONTINUE\n```"
        ));
        assert!(!has_relay_continue_sentinel(
            "Do NOT output GEMLATCH_RELAY: CONTINUE when finished."
        ));
        assert!(!has_relay_continue_sentinel(
            "Note: GEMLATCH_RELAY: CONTINUE"
        ));
        assert!(!has_relay_continue_sentinel(
            "GEMLATCH_RELAY: CONTINUE\nActually everything is already complete."
        ));
    }
}

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![MCP](https://img.shields.io/badge/MCP-2025--11--25-blue.svg)](https://modelcontextprotocol.io)
[![Rust Edition](https://img.shields.io/badge/Rust_Edition-2024-orange.svg)](https://doc.rust-lang.org/edition-guide/rust-2024/index.html)

[简体中文](README.md) | English

> **Turn Gemini Web into your local Coding Agent — and a native Subagent for Antigravity** — 100% official Streamable HTTP MCP with zero browser extensions. Use `gemini.google.com` directly as a standalone local Coding Agent (inspect, edit, verify with `cargo check`, and roll back), or enable closed-loop delegation so Antigravity (also Claude Code / Cursor) offloads high-token repo exploration, multi-file edits, and build-fix loops onto your existing Gemini Web quota.

GemLatch (`gemlatch`) is a single-binary Rust MCP gateway that connects your local workspace to **Gemini Web's official Custom Apps / Developer Mode** (`gemini.google.com`) over **100% official Streamable HTTP MCP** — **no browser extension, no DOM-scraped tool loops, turning your existing Gemini Web quota into high-density local coding throughput**. Out of the box, it turns Gemini Web into your local **Coding Agent**; with `--enable-delegate`, it adds a **local task bus + pure-Rust loopback Chrome CDP closed-loop delegation workflow (`gemlatch delegate`)**, letting Antigravity dispatch work in one blocking command (`0` host tokens spent while waiting) and collect a compact `<= 16 KiB` JSON report. It ships with 8 safe-by-default composite tools (up to 11 opt-in), Rust and TypeScript/TSX outlines (`cargo check` verification remains Rust-specific; text tools work on any text files), atomic patches + instant rollback, **zero-restart workspace hot-switching**, and an **opt-in unrestricted filesystem mode**.

Four cores:

- **Two Flagship Modes — Local Coding Agent & Antigravity Subagent.** Out of the box, `@`-mention your app directly inside Gemini Web to inspect, patch, `cargo check`, and roll back local code with zero browser extensions. With `--enable-delegate`, Antigravity (as well as Claude Code / Cursor) dispatches read-only recon or multi-file coding tasks in a single `gemlatch delegate` call — **0 host tokens while waiting**, fail-closed `--ui-mode` / `--web-model` gates, automatic `/app/<id>` session URL writeback, and a compact `<= 16 KiB` JSON report.
- **Architecture — 100% official protocol, not a browser hack.** Streamable HTTP MCP (`2025-11-25` / `2025-03-26`) plus a 256-bit private path turns the Gemini Web quota you already have into native function calling, multi-step tool chaining, and Google's native Allow / Deny confirmation cards.
- **Interaction & Hot-Switching — 8 default (up to 11 opt-in) composite tools + instant project switches.** Tree + ledger → AST outline → search → batch read → atomic patch with `cargo check` → rollback. Keeps a strict single-`--root` sandbox by default while supporting loopback-only `gemlatch workspace set <dir>` / `delegate --workspace <dir>` hot-switching with zero gateway or tunnel restarts — or opt into `--unrestricted-fs` for cross-directory access.
- **Security — Safe-by-Default trust boundaries.** File tools validate canonical paths and symlinks; `scoped_exec` enforces a shell-free allowlist; patches record `.mcp-trash/` recovery snapshots; all high-privilege modes are off by default; `allowlist.toml` and `secret.key` are always hard-protected; and delegation never bypasses Google login, human verification, or Allow / Deny approval cards.

> **🔒 Safe-by-Default opt-in switches.** Out of the box, GemLatch exposes **8 tools** locked to a single `--root` sandbox; `shell_exec` and delegation tools are hidden and direct calls are rejected (`-32601`). Enable higher-privilege modes explicitly (`/health` reflects `tools`, `shell_exec`, `delegate`, `fs_mode`, and `unrestricted_fs`):
> - `--enable-shell-exec` (or `allow_shell_exec = true`): exposes the 9th tool `shell_exec` (unrestricted OS shell, no rollback; approve each call).
> - `--enable-delegate` (or `enable_delegate = true`): enables the local task bus and 2 delegation tools (`get_pending_task`, `report_task_done`) so Antigravity / Claude Code / Cursor can orchestrate Gemini Web as a closed-loop subagent via `gemlatch delegate`.
> - `--unrestricted-fs` (or `allow_unrestricted_fs = true`): enables unrestricted filesystem mode so all 8 native tools and `shell_exec` accept absolute/cross-directory paths (including cross-directory snapshots & rollback), while still hard-blocking reads, searches, or writes to `allowlist.toml` and `secret.key`.

---

## 🚀 Two Flagship Modes: Local Coding Agent & Antigravity Subagent

One gateway powers two first-class workflows — switch anytime without restarting:

| Flagship Mode | How you use it | What it solves |
|---|---|---|
| **① Turn Gemini Web into your Local Coding Agent** | Start in default safe mode (8 tools) + tunnel, then `@<AppName>` directly inside `gemini.google.com`; hot-switch repos with `workspace set` or opt into `--unrestricted-fs` | Zero browser extensions, zero extra API bills — turns your existing Gemini Web quota directly into a local Coding Agent with AST outlines, atomic patches, verify-on-write `cargo check`, and instant rollback |
| **② Turn Gemini Web into a Native Antigravity Subagent** | Enable `--enable-delegate`, drop in the delegation rule template, and let **Antigravity** (or Claude Code / Cursor) orchestrate Gemini Web via `gemlatch delegate` | **Antigravity (Host)** focuses on architecture, exact briefs, targeted `git diff` review, and tough edge cases (**`0` tokens while waiting**, `<= 16 KiB` JSON back); **Gemini Web (Subagent)** handles zero-popup read-only recon, multi-file edits, tests/docs, and compile-fix loops |

### End-to-End Dual-Mode Architecture (Standalone Coding Agent & Antigravity Subagent Loop)

```mermaid
flowchart TD
    USR["<b>Mode ① · Direct Developer Chat</b><br/>@mention inside gemini.google.com<br/>Use Gemini Web directly as your local Coding Agent"]
    AG["<b>Mode ② · Host Agent (Antigravity)</b><br/>(also compatible with Claude Code / Cursor)<br/>Plans briefs · Single-command dispatch · 0 tokens while waiting · Lightweight review"]
    BUS["<b>Local Delegation &amp; Control Plane · gemlatch delegate</b><br/>Pure-Rust no-TLS loopback Chrome CDP (127.0.0.1:9222)<br/>Fail-closed --ui-mode / --web-model gates · Local task bus<br/>Workspace hot-switch (--workspace) · /app/&lt;id&gt; URL writeback"]
    WEB["<b>Gemini Web (Coding Agent / Worker Subagent)</b><br/>gemini.google.com · English UI / Developer Mode<br/>Official Custom MCP App · Multi-step native Tool Chaining<br/>Allow / Deny cards driven by readOnlyHint / destructiveHint"]
    TUN["<b>HTTPS Tunnel · ngrok / Cloudflare Tunnel</b><br/>Forwards public HTTPS to loopback 127.0.0.1:3006<br/>Proxy headers on /health, /abort, or /local/* return 403"]
    GW["<b>Local MCP Gateway · gemlatch (single Rust binary)</b><br/>rmcp + axum + tokio + syn + ignore<br/>Constant-time 256-bit path key + Origin validation<br/>SandboxPath + .mcp-trash/ snapshots + WorkspaceLedger"]

    USR -->|"Direct @ chat<br/>Read / Patch / Verify / Rollback"| WEB
    AG -->|"1. Single-command dispatch<br/>gemlatch delegate --task-file ..."| BUS
    BUS -->|"2. Loopback CDP dispatch<br/>+ UI mode / model verification"| WEB
    WEB -->|"HTTPS · Streamable HTTP (POST)<br/>https://&lt;domain&gt;/mcp/&lt;256-bit-key&gt;"| TUN
    TUN -->|"127.0.0.1:3006 (loopback only)"| GW
    GW -->|"3. report_task_done wakes bus<br/>&lt;= 16 KiB JSON report + exit code 0–5"| AG
```

### Key Capabilities Across Both Modes

1. **Two-Stage Quota-First Funnel (Zero-Popup Recon → Precision Execution)**:
   - **Stage 1 (Read-Only Recon)**: Antigravity dispatches a pure read-only brief. Gemini Web fetches it via `get_pending_task`, explores via `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` (all `readOnlyHint: true` — **zero browser approval popups**), and returns a condensed briefing via `report_task_done`.
   - **Stage 2 (Batched Patch & Follow-Up Rework)**: Antigravity specifies the exact plan in one write brief; Gemini Web batches edits into minimal atomic `safe_patch` calls (with optional `verify="cargo_check"`) and reports back. For rework, Antigravity passes `--continue` to reuse the same Gemini Web chat (skipping `@` activation and avoiding re-reading files).
2. **Fail-Closed `--ui-mode` / `--web-model` Gating & Automatic Session URL Writeback**:
   - Configurable via CLI flags or `GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL`; if the active Gemini Web UI mode or model does not match before sending, GemLatch cancels the task and exits with code `1` so quota is never wasted on the wrong mode or model. Supports `selectors.toml` overrides (`mode_button`, `model_picker`, `model_option`) and reports `ui_mode` / `web_model` in `probe-cdp` and final reports.
   - Watchdog detects navigation from `/app` to `/app/<id>` and atomically writes back `delegate-session.json` so `--continue` stays rock-solid. Standardized exit codes `0` (completed), `1` (local preflight), `2` (failed), `3` (needs input), `4` (needs human — login, CAPTCHA, or Allow/Deny card; never bypassed), and `5` (timed out / cancelled).
3. **Loopback Zero-Restart Workspace Hot-Switching (Default Safe Mode) & Opt-In `--unrestricted-fs`**:
   - Keep your gateway and ngrok / Cloudflare tunnel running continuously while switching projects in milliseconds via the loopback-only control plane (`GET/POST /local/workspace`; any tunneled request returns `403`, and switching while a task or tool call is active returns `409 Conflict`):
     ```bash
     # Inspect current workspace root and filesystem mode
     gemlatch workspace get

     # Hot-switch to another project directory with zero restart
     gemlatch workspace set "/path/to/another-project"

     # Auto-switch workspace before dispatching a delegated task
     gemlatch delegate --workspace "/path/to/another-project" --new-chat --mention gemlatch --task-file task.md
     ```
   - For interactive Gemini Web chats across multiple repositories, explicitly opt into `--unrestricted-fs` (or `allow_unrestricted_fs = true`): cross-directory `.mcp-trash/` snapshots and `rollback_last` continue to work while `allowlist.toml` and `secret.key` stay hard-blocked.
4. **Drop-In Antigravity Rule & Single-Turn Dispatch Templates**:
   - Copy [`examples/delegation-rule.en.md`](examples/delegation-rule.en.md) ([简体中文](examples/delegation-rule.md)) into Antigravity's rules directory (`~/.gemini/config/rules/`, or `CLAUDE.md` for Claude Code / `.cursor/rules/` for Cursor) and pair it with [`examples/dispatch-delegate.ps1`](examples/dispatch-delegate.ps1) (Windows) or [`examples/dispatch-delegate.sh`](examples/dispatch-delegate.sh) (Linux/macOS, supporting `-AutoSwitchWorkspace` / `--auto-switch-workspace`).
   - See [docs/delegate-guide.md](docs/delegate-guide.md) and [docs/cdp-findings.md](docs/cdp-findings.md) for the complete reference and troubleshooting guide.

---

## <a id="prerequisites"></a>⚠️ Requirements (Hard Prerequisites)

GemLatch depends on Google's official **Connected Apps Platform (Custom MCP Apps)** and **Gemini Apps Developer Mode** ([gemini.google.com/devmode](https://gemini.google.com/devmode)). Per Google's documentation, **all four** of the following are mandatory — if any is missing, the Gemini Web UI simply hides the entry point:

1. **The UI language must be set to English.** The entry is hidden under Simplified Chinese and other non-English interfaces.
2. **Your account and network environment must be in the US region, and you must be 18 or older.**
3. **Personal Google accounts only.** Google Workspace business and education accounts are not supported yet.
4. **Gemini Apps Activity / History must be enabled.**

In addition, Google **only accepts a public HTTPS Streamable HTTP endpoint** (MCP protocol versions `2025-03-26` through `2025-11-25`). **Direct localhost connections are not supported, and neither is the legacy SSE transport** — which is exactly why this project must be paired with a public HTTPS tunnel (such as ngrok or Cloudflare Tunnel).

> 💡 **Additional Notes**
>
> 1. **ngrok is recommended for tunneling**: Cloudflare tunnels enforce request rate limits that can be triggered during frequent tool calls. **ngrok includes a free static domain upon registration**, offering more stable connectivity without needing to update the endpoint URL on every restart.
> 2. **Mention `@` your MCP first in a new Gemini Web chat**: When starting a **new conversation** on Gemini Web, type `@<your-MCP-name>` once to activate it before its tools can be used. **You only need to `@`-mention it once per session** — follow-up turns in the same chat do not need `@` again (`gemlatch delegate --new-chat --mention <name>` handles initial activation automatically and `--continue` skips `@`).

---

## Why GemLatch?

Trying to leverage Gemini Web quota previously meant either copy-pasting files back and forth from Antigravity (burning host context and time) or relying on fragile browser-extension DOM injection (UI updates break selectors, JSONL parsing silently fails, every tool call costs extra turns, stuck tasks can't be aborted cleanly, and external stdio servers often suffer from soft permission bypasses).

How each of the four cores is built:

- **Antigravity Subagent Closed-Loop Delegation**: Combines a local task bus (`get_pending_task` / `report_task_done`) with a pure-Rust loopback Chrome CDP client so Gemini Web operates as an async worker subagent callable in one command — `0` host tokens while waiting, `<= 16 KiB` JSON report back, fail-closed `--ui-mode` / `--web-model` gates, and `--workspace` zero-restart hot-switching.
- **100% Official Protocol**: Implements MCP Streamable HTTP (`2025-11-25` and `2025-03-26`) via [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk), enabling native structured function calling, multi-step Tool Chaining, and Gemini's native **Allow / Deny** confirmation cards for mutating tools.
- **8–11 Agent-Grade Composite Tools**: Compresses 40+ granular file operations into 8 safe-by-default (up to 11 opt-in) high-density tools, cutting round-trips while staying within bounded context budgets (read-only output defaults to configurable `96 KiB`; batch reads preserve complete lines and structured continuation ranges).
- **Hard Filesystem Sandbox, Atomic Patch & Rollback**: Mandatory single `--root` by default, `fs::canonicalize` path validation, parent-traversal rejection, symlink-escape detection, and hard exclusion of `.git/`, `.mcp-trash/`, `target/`, and `node_modules/`. `safe_patch` preflights exact match counts in memory before touching disk, saves pre-write snapshots to `.mcp-trash/`, performs atomic temp-file renames with compensation on failure, optionally runs `cargo_check` in the same call, and supports one-click restoration via `rollback_last`.
- **Shell-Free Command Allowlist & Private Tunnel Isolation**: `scoped_exec` spawns approved binaries directly via `Command::new` (no `cmd /c`, `powershell`, or `sh`), enforces an 18-second process timeout (`kill_on_drop`), and caps output to first `4 KiB` + last `12 KiB`. Constant-time comparison against a 43-char URL-safe base64 256-bit key (`/mcp/<key>`), `404` on unknown routes/keys, and `403` on `/health`, `/abort`, or `/local/*` whenever proxy/forwarding headers or non-loopback `Host` headers are present.

---

## The Built-in Tools (8 by default, up to 11 opt-in)

On `initialize`, the server automatically injects `SERVER_INSTRUCTIONS` into the model context so you don't have to paste manual rules into every chat. The default safe mode registers the first 8 tools below; `shell_exec` appears only with `allow_shell_exec = true` or `--enable-shell-exec`; `get_pending_task` and `report_task_done` appear only with `enable_delegate = true` or `--enable-delegate`.

| Tool | Annotation | Purpose & Guardrails |
|---|---|---|
| `workspace_snapshot` | `readOnlyHint: true` | Respects `.gitignore` (via `ignore`), returns bounded directory tree (`depth=3`, `max_entries=500`), scoped `git status --short` / `git diff --stat`, and `WorkspaceLedger` summary (reserving tail budget so recent edits/checks aren't lost). |
| `code_outline` | `readOnlyHint: true` | `.rs`: `syn` AST with syntax fallback. `.ts/.tsx`: pure Rust lexical scanner for top-level `interface/type/enum/class/function`, exported functions/components and class methods, with exact 1-based lines and no bodies. Skips `.d.ts`, `dist/`, `node_modules/`. |
| `code_search` | `readOnlyHint: true` | Embedded ripgrep engine (`grep-searcher` + `ignore`), skips binaries & `target/`, supports regex, optional `glob`, `subpath`, and line `context` (`context` defaults to 2 lines, `max_hits` to 60). |
| `batch_read` | `readOnlyHint: true` | Reads up to 8 file fragments with 1-based inclusive `[start_line, end_line]` ranges (`L{n}:` prefixes and total line count), default cap `96 KiB`; truncates at complete lines with JSON continuation ranges for every unfinished file. |
| `git_diff` | `readOnlyHint: true` | Unified diffs for literal workspace `paths`, optional `staged`, `base_ref`, `context_lines`, `subpath`, `max_bytes` (default 96 KiB). Disables external diff/textconv; reports truncated file/hunk location and an untracked-file notice. |
| `safe_patch` | `destructiveHint: true` | Two-phase atomic multi-file patch: verifies every `old_str` occurrence count strictly matches `expect` (default `1`) before writing anything → creates `.mcp-trash/` snapshot → atomic rename → returns `similar` unified diff. Optional `verify: "cargo_check"` (or `"git_readonly"`) runs verification in the same turn. |
| `scoped_exec` | `destructiveHint: true` | Executes a preset from `allowlist.toml` directly without a shell; rejects disallowed subcommands/metacharacters; 18s timeout. Ships with `cargo_check`, `cargo_test`, `git_readonly`; writable presets are opt-in — see [Configuration](#configuration-allowlisttoml). |
| `rollback_last` | `destructiveHint: true` | Atomically restores the latest or specified `snapshot_id` from `.mcp-trash/`, including deleting files newly created in that snapshot (supports cross-directory rollback in unrestricted mode with protected-path checks). |
| `shell_exec` | `destructiveHint: true` | **Opt-in (`--enable-shell-exec`).** Unrestricted PowerShell (default)/CMD with `subpath` (cross-directory in unrestricted mode), 60s default/300s maximum timeout, UTF-8, process-tree termination, head/tail capture per stream and JSON results. Command, duration and exit code are logged locally; no OS sandbox or rollback. |
| `get_pending_task` | `readOnlyHint: true` | **Opt-in (`--enable-delegate`).** Lets Gemini Web fetch the active pending delegated task payload and constraints from the local task bus (read-only, zero approval cards). |
| `report_task_done` | `idempotentHint: true` | **Opt-in (`--enable-delegate`).** Submits structured completion summary, changed files, verification status, or blockers, waking up the blocking `gemlatch delegate` process immediately for Antigravity. |

---

## Prerequisites

- **Rust Toolchain**: Rust `1.96+` (Edition 2024; required only when building from source — prebuilt releases do not need Rust).
- **Public HTTPS Tunnel CLI**: [ngrok](https://ngrok.com/) (recommended for free static domain & stability) or [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) installed and available in `PATH` (or placed in the repo root on Windows).
- **Gemini Web Account Requirements** (per [Google's Custom Connected Apps guidelines](https://support.google.com/gemini/answer/17209137)): see [Requirements](#prerequisites) above for the full list — in short, **English UI + US region + personal account + Gemini Apps Activity enabled**, plus access to Connected Apps / Developer Mode (`gemini.google.com/devmode`).
- **For Antigravity Subagent Mode (optional)**: Your regular Chrome launched with loopback-only `--remote-debugging-port=9222` and a signed-in Gemini Web tab.

---

## Quick Start

### 1. Download a prebuilt release (unzip and run)

No Rust toolchain required. Open the [Releases page](https://github.com/DicSeek/gemlatch/releases/latest), download the archive for your platform, and run it after extracting (each archive keeps a single same-named top-level directory so files don't scatter onto your desktop):

| Platform | Archive | How to start |
|---|---|---|
| Windows (x86_64) | `gemlatch-<version>-windows-x86_64.zip` | After extracting, **double-click `start.bat`** (or run `.\scripts\start.ps1 -Workspace "D:\path\to\your\project"`) |
| Linux (x86_64) | `gemlatch-<version>-linux-x86_64.tar.gz` | Extract, then `./gemlatch --root <project> --allowlist ./allowlist.toml --key-file ./secret.key` |
| macOS (Apple Silicon) | `gemlatch-<version>-macos-aarch64.tar.gz` | Extract, then `./gemlatch ...` |

Verify integrity with the `SHA256SUMS.txt` published on the same Release. The Windows archive also ships a `start.bat` launcher for newcomers: it offers to reuse the last workspace or paste/drag a new project path, then invokes `scripts\start.ps1` with `-ExecutionPolicy Bypass` so unsigned `.ps1` files run despite Windows' default policy.

> **Portable note:** `scripts/start.ps1` uses `cloudflared` by default. On Windows run `winget install Cloudflare.cloudflared`, or drop `cloudflared.exe` into the extraction root. If you prefer ngrok, launch `gemlatch` directly and expose port `3006` with `ngrok http 127.0.0.1:3006`.

---

### 2. Build from source (optional)

Prefer to build it yourself, or need another platform / architecture:

```powershell
git clone https://github.com/DicSeek/gemlatch.git
cd gemlatch
cargo build --release --locked
```

This produces `target/release/gemlatch.exe` (or `target/release/gemlatch` on Linux/macOS).

---

### 3A. Windows (One-Command PowerShell Scripts)

All Windows helper scripts live under `scripts/` and store runtime state (`.runtime/secret.key`, `.runtime/current-mcp-url.txt`, logs, and PIDs) inside `.runtime/` (gitignored).

**Start gateway + Cloudflare Quick Tunnel:**

```powershell
# Default safe mode (8 tools)
.\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project"

# Enable Antigravity subagent delegation mode (10 tools; add -EnableShellExec for 11)
.\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project" -EnableDelegate
```

> **Tip for strict networks / proxies:** If UDP port `7844` (QUIC) is blocked or your proxy uses fake-IP DNS, switch to HTTP/2 or ensure `argotunnel.com` bypasses TUN/fake-IP:
> ```powershell
> .\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project" -TunnelProtocol http2
> ```

When startup succeeds:
1. A 256-bit key is generated (or reused from `.runtime/secret.key`).
2. `cloudflared` registers an HTTPS Quick Tunnel (`https://<random>.trycloudflare.com`).
3. The script performs an actual public `POST /mcp/<key>` `initialize` check (`2025-11-25`) before printing success.
4. The full private endpoint URL (`https://<subdomain>.trycloudflare.com/mcp/<43-char-key>`) is saved to `.runtime/current-mcp-url.txt` and copied to your clipboard.

> **Treat the complete MCP URL as a password.** Anyone with that URL can access the exposed workspace tools (subject to Gemini's Allow/Deny prompt in your own browser, or directly via HTTP if leaked).

**Other daily commands:**

```powershell
# Stop gateway and tunnel (removes current-mcp-url.txt, preserves secret.key)
.\scripts\stop.ps1

# Rotate the 256-bit key (invalidates the old URL immediately) and restart tunnel
.\scripts\rotate-key.ps1

# Read-only check of the public endpoint (never prints secret.key)
.\scripts\verify-public.ps1 -FullSmoke
```

---

### 3B. Linux / macOS / Manual CLI

The Rust server is cross-platform. You can run it directly on any OS:

```bash
# 1. Start the local MCP gateway (loopback-only; add --enable-delegate for Antigravity subagent mode)
./target/release/gemlatch \
  --root /path/to/your/rust-project \
  --allowlist ./allowlist.toml \
  --key-file ./secret.key \
  --host 127.0.0.1 \
  --port 3006 \
  --enable-delegate
```

> Keep `--allowlist` outside `--root`: startup refuses an allowlist that resolves inside the exposed workspace. The example above already does this.

In a second terminal, expose port `3006` over HTTPS using `ngrok` (recommended for a free static domain) or `cloudflared`:

```bash
# Option 1: ngrok (recommended)
ngrok http 127.0.0.1:3006

# Option 2: Cloudflare Quick Tunnel
cloudflared tunnel --url http://127.0.0.1:3006 --no-autoupdate
```

Combine the allocated `https://<your-domain>` origin with the 43-character key inside `./secret.key`:

```text
https://<your-domain>/mcp/<43-char-key>
```

---

### 4. Connect in Gemini Web

> Prerequisite: confirm the four hard requirements in [Requirements](#prerequisites) above first. The steps below are how you actually make the **Developer Mode** entry appear.

#### Step 1 · Set your Google account language to English (United States)

Open [Google account language settings](https://myaccount.google.com/language) and set **Preferred Language** to `English` / `United States`. The preference propagates to Gemini Web; if the page still shows another language, reload it once.

<img src="docs/images/step-1-language-english.png" alt="Google account language settings with Preferred Language set to English, United States" width="620">

#### Step 2 · Open Developer Mode from the Gemini sidebar

Go back to [gemini.google.com](https://gemini.google.com), open the sidebar from the top-left menu, and click `</> Developer Mode` under the **Preferences** group. If the entry is missing, either the language from step 1 or the region requirement in [Requirements](#prerequisites) is not satisfied yet.

<img src="docs/images/step-2-developer-mode.png" alt="Developer Mode entry under the Preferences group in the Gemini sidebar (circled in red)" width="260">

#### Step 3 · Create a Custom MCP App

Inside Developer Mode, create a new Custom MCP App and fill in:

- **URL**: the complete `https://.../mcp/<key>` endpoint (the contents of `.runtime/current-mcp-url.txt`)
- **Protocol**: `Streamable HTTP`

#### Step 4 · Confirm the tools are discovered

After saving, the panel should list **8 tools** by default (safe mode), **9** with `--enable-shell-exec`, **10** with `--enable-delegate`, or **11** with both enabled. A different count usually means the tunnel is not reachable, the key does not match, or the mode differs — run `.\scripts\verify-public.ps1 -FullSmoke` to diagnose.

#### Step 5 · Start chatting (or wire up Antigravity below)

In chat, mention `@<Your App Name>` and ask Gemini to inspect your project with `workspace_snapshot` or `code_outline`. Mutating tools (`safe_patch`, `scoped_exec`, `shell_exec`, `rollback_last`) will show Gemini's **Allow / Deny** confirmation card before execution.

---

### 5. Wire Up Antigravity as the Host Agent (Subagent Delegation)

Once connected in Gemini Web and running with `--enable-delegate` (or `enable_delegate = true`), connect Antigravity in 3 quick steps:

1. **Launch your signed-in Chrome with loopback debugging** and probe the connection:
   ```powershell
   chrome.exe --remote-debugging-port=9222
   gemlatch task probe-cdp --cdp-port 9222
   ```
2. **Install the Antigravity quota-first delegation rule**: Copy [`examples/delegation-rule.en.md`](examples/delegation-rule.en.md) ([简体中文](examples/delegation-rule.md)) into `~/.gemini/config/rules/` (or `CLAUDE.md` for Claude Code / `.cursor/rules/` for Cursor), pointing it at [`examples/dispatch-delegate.ps1`](examples/dispatch-delegate.ps1) (Windows) or [`examples/dispatch-delegate.sh`](examples/dispatch-delegate.sh) (Linux/macOS), your `@mention` name, and optional `--ui-mode` / `--web-model` gates.
3. **Verify a single-command closed-loop dispatch** (invoked automatically by Antigravity during real tasks):
   ```powershell
   # New delegated task (add --workspace to hot-switch projects, --ui-mode / --web-model for fail-closed gating)
   gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --new-chat --format json

   # Follow-up rework in the same Gemini Web chat (skips @ activation and re-reading)
   gemlatch delegate --task-file .gemlatch/review.md --continue --format json
   ```

For interactive cross-repository browsing/editing without delegation, you can also explicitly enable unrestricted filesystem mode:

```bash
gemlatch --unrestricted-fs --root /path/to/projects --allowlist ./allowlist.toml
```

See [docs/delegate-guide.md](docs/delegate-guide.md) and [docs/cdp-findings.md](docs/cdp-findings.md) for exit codes `0–5`, `selectors.toml` overrides, automatic URL writeback, and troubleshooting.

---

## Configuration (`allowlist.toml`)

By default, `gemlatch` loads `allowlist.toml` from `--allowlist <path>` (or next to the executable). Startup **fails closed** if the resolved allowlist lies inside `--root`, so an AI model editing files inside the workspace can never modify its own command allowlist.

Presets in the shipped [`allowlist.toml`](allowlist.toml) — none of them can modify tracked files:
- `cargo_check` (`read_only = true`, runs `cargo check --message-format=short`, no extra args allowed; valid `verify` target)
- `cargo_test` (runs `cargo test` only, extra args restricted to `^[a-zA-Z0-9_:\-]+$`; **not** a `verify` target because tests can write files)
- `git_readonly` (`read_only = true`, restricted to read-only `status`, `diff`, `log`, `branch` subcommands and safe flags; injects `--no-ext-diff --no-textconv` on `diff`/`log`; valid `verify` target)

Two **writable** presets are available but not shipped: [`examples/allowlist.writable.toml`](examples/allowlist.writable.toml) defines `cargo_any` (`build`/`check`/`clippy`/`fmt`/`run`/`test`) and `git_any` (read-only git commands plus `add`, `commit`, `switch`, `checkout`, `restore`, `stash`, `merge`, `rebase`, `tag`). Copy them into your own `allowlist.toml` if you want them. They cannot be used as a verifier, they are never snapshotted or rolled back, and they only run when a model explicitly calls `scoped_exec` with that preset and you approve the Allow card.

Shell executables (`cmd`, `powershell`, `pwsh`, `sh`, `bash`, `.bat`, `.ps1`, etc.) and shell metacharacters remain rejected in **`scoped_exec` allowlist presets only**, at startup and runtime. This does not restrict the separate `shell_exec` tool.

The top-level `allow_shell_exec` switch (default `false`) controls whether `shell_exec` is exposed: the shipped [`allowlist.toml`](allowlist.toml) keeps `allow_shell_exec = false`, so only 8 tools appear by default; set it to `true` or start with `--enable-shell-exec` to expose the 9th tool. The `scoped_exec` allowlist and `shell_exec` are independent: enabling `shell_exec` never widens the allowlist, and the allowlist cannot constrain `shell_exec`.

---

## Output Configuration & New Tool Examples

Top-level settings in the TOML selected by `--allowlist`:

```toml
max_timeout_ms = 18000        # scoped_exec only; existing 18s hard cap unchanged
max_response_bytes = 98304    # optional; read-only default 96 KiB, adjustable up/down
allow_shell_exec = false      # default off; set true or use --enable-shell-exec to expose shell_exec
enable_delegate = false       # default off; set true or use --enable-delegate to expose local task bus & delegate tools
allow_unrestricted_fs = false # default off; set true or use --unrestricted-fs for cross-directory filesystem access
```

The byte setting applies to final `workspace_snapshot`, `code_outline`, `code_search` and `batch_read` responses; independent entry/hit/8 MiB file limits still apply. `batch_read` preserves complete lines and ends truncated output with `[BATCH_READ_TRUNCATION]` and JSON:

```json
{"truncated":true,"max_bytes":98304,"resume":[{"path":"src/main.rs","last_output_line":420,"remaining_start_line":421,"remaining_end_line":900,"total_lines":900},{"path":"README.md","last_output_line":null,"remaining_start_line":1,"remaining_end_line":100,"total_lines":100}]}
```

Resume with each remaining range as `start_line`/`end_line`. Not-started files use `last_output_line=null`. A single oversized line is not partially returned: increase the configured limit. A budget too small for complete metadata returns an explicit error, never broken continuation JSON.

### `shell_exec`

```json
{"command":"cargo test --workspace","subpath":"backend","shell":"powershell","timeout_ms":120000}
```

`command` is required; `subpath` defaults to `.` and must be a workspace-relative directory without traversal or symlink escape. `shell` is `powershell` (default) or `cmd`. `timeout_ms` defaults to `60000`, is capped at `300000`, and rejects zero. Windows uses system PowerShell/CMD with UTF-8; elsewhere PowerShell requires `pwsh` and CMD is unsupported. Ordinary tools keep the 20s request guard; shell calls use their own timeout plus 5s cleanup grace.

Returns JSON `exit_code` (possibly null on termination), `stdout`, `stderr`, `duration_ms`, `timed_out`, `cancelled`, and per-stream truncation/total/omitted byte counts. Each stream retains the first 8 KiB and last 56 KiB (64 KiB raw bytes plus a small omission marker), preserving diagnostic tails and valid UTF-8 boundaries. Windows Job Objects / Unix process groups terminate the whole tree on timeout, cancellation or dropped calls; pipe draining shares the same deadline. Windows preserves a console for CMD encoding; the OS may create a console window if no parent console exists.

The last 10 command records are stored in `.mcp-trash/state.json` under `recent_commands`, including command/directory/shell/duration/exit/timeout/cancellation, and invalidate earlier verification status. **Do not put secrets in command strings.** This unrestricted tool can access files outside the workspace, change configuration or use the network. It has neither snapshots nor an OS sandbox; keeping the allowlist outside the workspace does not restrict it.

### `git_diff`

```json
{"paths":["src/main.rs"],"staged":false,"base_ref":"HEAD","context_lines":3,"max_bytes":98304}
```

Omitted/empty `paths` means the entire current workspace. Paths are literal, workspace-relative and may name deleted tracked files. `staged=true` compares the index; `base_ref` is safely resolved to a commit first. `context_lines` defaults to 3 (maximum 1000). `max_bytes` inherits `max_response_bytes` (96 KiB), with a per-call range of `1024..16777216`. External diff/textconv, color and rename detection are disabled; internal/generated directories are excluded. `[GIT_DIFF_TRUNCATION]` JSON records the file, last diff line/hunk and remaining bytes: retry that path with a larger budget. Untracked files are not in Git diffs; the output points to `workspace_snapshot` and `batch_read`.

### TypeScript Outline

`.ts/.tsx` use a pure Rust lexical scanner with no tree-sitter/C build dependency. It skips comments, strings, template literals, regular expressions and JSX while retaining the compact `file: Lline signature | ...` format. It is a structural outline, not a TypeScript type checker: namespaces, interface members, destructured bindings and arbitrary HOC aliases are not expanded. Regex/division and JSX/generic ambiguity uses heuristics; exotic syntax may be omitted, and template/JSX nesting is capped at 64. Lines point to declaration keywords (method names for class methods). Existing Rust AST/fallback behavior is unchanged.

---

## Security & Operational Notes

1. **Trust boundary for `cargo check` / `cargo test`**: `read_only = true` in `allowlist.toml` is an operator authorization flag for Verify-on-Write, not an OS container. Running `cargo check` or `cargo test` can still execute `build.rs` or test code in the target project. **Only point `--root` at trusted repositories.** If you opt into the writable presets from `examples/`, note that `cargo run` executes your program and `git_any` can rewrite history, and neither is snapshotted.
2. **Tunnel & Local Control Plane Isolation**:
   - The server refuses non-loopback `--host` values.
   - `/health`, `POST /abort`, and `/local/*` (task bus & workspace hot-switch endpoints) check `ConnectInfo` loopback IP, local `Host` (`127.0.0.1` / `localhost`), and reject requests containing `CF-Connecting-IP`, `X-Forwarded-For`, `X-Real-IP`, `Forwarded`, or `Origin` (even if empty).
   - If you run a reverse proxy in front of `127.0.0.1:3006` that strips forwarding headers, restrict the proxy route strictly to `/mcp/*` so local control endpoints are never exposed.
3. **Loopback CDP & Human-in-the-Loop Guardrails**: `gemlatch delegate`'s CDP client strictly rejects any non-`127.0.0.1`/`localhost` target and never bypasses Google login, CAPTCHA/human verification, or Allow/Deny confirmation cards — it exits with code `4` (`needs_human`) so you stay in full control in Chrome.
4. **Quick Tunnel Rate Limits & Fixed URLs**:
   - Free Cloudflare Quick Tunnels assign a new `*.trycloudflare.com` domain on each restart and enforce creation rate limits (`HTTP 429`) if restarted repeatedly in a short window.
   - Prefer **ngrok's free static domain**, or a **Cloudflare Named Tunnel** on your own domain (`https://mcp.yourdomain.com/mcp/<key>`), for a permanent URL.
   - Note: `cloudflared tunnel --url` (Quick Tunnel) fails if `~/.cloudflared/config.yml` or `config.yaml` exists on your machine; `scripts/start.ps1` detects this and aborts safely without modifying your config.
5. **Control-File Hard Protection**: Startup fails if `--allowlist` resolves inside `--root`, because `safe_patch` could otherwise rewrite the allowlist and grant itself new commands (`scripts/start.ps1` automatically copies the allowlist to `.runtime/` whenever the workspace is the repository itself). Even in `--unrestricted-fs` mode, `allowlist.toml` and `secret.key` are always hard-blocked from reads, searches, and writes.
6. **Target Workspace `.gitignore`**: Add `.mcp-trash/` to your target repository's `.gitignore` so snapshots and `state.json` stay local.

---

## Testing & Verification

Run all acceptance checks (96 KiB/configured budgets and continuation ranges; filtered/staged/base-ref Git diffs and path safety; TS/TSX symbol lines; shell UTF-8, head/tail capture, process-tree timeout/cancellation; existing patch/rollback/guard regressions):

```powershell
cargo fmt --all -- --check
```

```powershell
cargo clippy --workspace --all-targets -- -D warnings
```

```powershell
cargo test --workspace
```

> The tests that exercise real child processes compile `tests/support/process_fixture.rs` with `rustc` at runtime, so `rustc` must be on `PATH` (it is, in a normal `rustup` install).

When the gateway + tunnel are running on Windows, run the 14-item end-to-end verification suite against a target workspace:

```powershell
.\scripts\e2e-verify.ps1 -Workspace "D:\path\to\your\rust-project"
```

There is also a standalone Python local HTTP smoke script in [`tests/b3_smoke.py`](tests/b3_smoke.py) for testing a locally running instance without a tunnel.

---

## License

MIT — see [LICENSE](LICENSE).

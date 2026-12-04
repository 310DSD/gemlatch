---
trigger: always_on
description: "Quota-first orchestration rule: reserve the host agent for planning, task specs, and lightweight acceptance while delegating heavy reading, multi-file edits, and build/test loops to Gemini Web via GemLatch v0.4."
---
# GemLatch v0.4 Token-Saving 5-Rule Delegation Template

> **How to use**:
> - **Antigravity**: When copying to `~/.gemini/config/rules/`, **keep the top YAML frontmatter** (otherwise it is silently ignored); or place directly into `~/.gemini/config/GEMINI.md` without frontmatter.
> - **Claude Code**: Strip the top YAML frontmatter when pasting into `CLAUDE.md`.
> - **Cursor**: Save as `.cursor/rules/gemlatch-delegation.mdc` and adjust the frontmatter to Cursor's format (e.g. `alwaysApply: true`).
> Adjust the dispatch script path, `-Mention` / `--mention` name, and `--ui-mode` / `--web-model` gates as needed.

## 1. Turn Threshold (Direct Execution vs. Delegation)

- **Do it yourself**:
  - Tasks solvable in `<= 2` tool calls;
  - Local environment/process setup, tricky async race conditions, or any subtask that already failed `2` rework rounds;
  - **Read-only evaluation / architectural judgment tasks** (e.g., evaluating delegation plans themselves or building a first-hand mental model for architectural trade-offs where you would otherwise have to re-read everything after delegation).
- **Delegate to Gemini Web**: Tasks requiring `>= 3` tool calls — broad codebase reconnaissance, multi-file refactoring, batch unit test generation, or systematic documentation updates.

## 2. Two-Phase Funnel (Zero-Popup Recon -> Targeted Build + Server Acceptance Gate)

1. **Phase 1 (Parallel Read-Only Recon)**: Pass `-Template recon` (`--template recon`) so Gemini Web fires `workspace_snapshot` / `code_outline` / `find_files` / `code_search` / `batch_read` **in parallel** within the same turn to map exact paths, line numbers, and edge cases with zero popups.
2. **Phase 2 (Targeted Implementation & Auto-Coalesced Writes)**: Pass `-Template build` (or `test`) with `-Acceptance` server-side acceptance commands. Multi-file edits can be batched in `safe_patch` (and concurrent non-conflicting `safe_patch` calls are automatically coalesced into a single atomic snapshot and deduplicated verify pass); if local acceptance fails, GemLatch automatically bounces the error back to Gemini Web until it passes or exhausts retries.

## 3. Single-Turn Dispatch

Combine writing the UTF-8 task file (or inline `-TaskText` / `--task-text`) and running the dispatch script into **one command** (0 orchestrator tokens spent while waiting):

```powershell
# Windows (PowerShell): recon / build + acceptance gate + cross-review + fallback models (adjust -WebModel to models available in your account, or omit to not enforce)
./examples/dispatch-delegate.ps1 -TaskFile .gemlatch/task.md -TargetDir (Get-Location).Path -Mode new -Template recon -Mention gemlatch -UiMode task -WebModel "Pro,Thinking"

./examples/dispatch-delegate.ps1 -TaskFile .gemlatch/build.md -TargetDir (Get-Location).Path -Mode new -Template build -Acceptance "preset:cargo_check","cargo test --locked" -CrossReview -FailOnReviewBlocker -WebModel "Pro,Thinking"

# Sequential batch queue (wakes orchestrator only once when all finish)
./examples/dispatch-delegate.ps1 -BatchFile .gemlatch/batch.json -StopOnError -WebModel "Pro,Thinking"
```

```bash
# macOS / Linux (Bash)
./examples/dispatch-delegate.sh --task-file .gemlatch/task.md --target-dir "$(pwd)" --mode new --template build --acceptance "preset:cargo_check" --cross-review --fail-on-review-blocker --mention gemlatch --ui-mode task --web-model "Pro,Thinking"
```

- Pass `-Mode continue` / `--mode continue` on rework rounds to reuse the active chat tab without `@`-mentioning again.
- Cross-project dispatch: if `outside_gateway_root` (exit code `11`) is returned, pass `-AutoSwitchWorkspace` / `--auto-switch-workspace` (forwards `--workspace` to hot-switch the idle gateway) or start the gateway with explicit `--unrestricted-fs`; never bypass checks silently.

## 4. Layered Verification & 2-Round Circuit Breaker

1. **Read the compact JSON first (`<= 3 KB`)**: Inspect `status`, `exit_code`, `changed_files`, `acceptance_passed`/`acceptance_summary`, `risk_points`, and `review`. Full details (including `acceptance_history`) are persisted at `report_path` (`.mcp-trash/reports/<task_id>.json`) — read it only on demand instead of re-reading every modified file.
2. **Use `-CrossReview` for high-risk changes**: Prefer `--cross-review --fail-on-review-blocker` to have a second read-only session inspect the diff instead of reading large diffs in the orchestrator.
3. **2-round circuit breaker**: Cap rework for any subtask at `2` rounds; if round 2 still fails acceptance, stop delegating and finish locally.

## 5. Exit Codes & Allow Card Compliance Red Lines

| Exit Code | Status | Action |
| :---: | :--- | :--- |
| `0` | `completed` | Proceed to layered verification |
| `1` | `local_error` | Fix CLI arguments or local script preflight |
| `2` | `failed` | Inspect `summary` / `blockers` / `acceptance_summary` (full `acceptance_history` at `report_path`); rework or trip circuit breaker |
| `3` | `needs_input` | Surface `questions` to user or clarify via script `-Mode continue` / `--mode continue` (native CLI `--continue`) |
| `4` | `needs_human` | Ask user to resolve Google login, captcha, or Allow/Deny card in Chrome |
| `5` | `timed_out` | Split task smaller or increase script `-TimeoutSec` / `--timeout-sec` (native CLI `--timeout-sec`) |
| `6` | `cancelled` | Task was cancelled (`task cancel` or Ctrl+C) |
| `7` | `completed_unreported` | Web stopped generating without `report_task_done`; inspect `web_reply_excerpt` or follow up via `-Mode continue` / `--mode continue` (native CLI `--continue`) |
| `10` | `gateway_unreachable` | Check that gateway is running with `--enable-delegate` |
| `11` | `workspace_conflict` / `outside_gateway_root` | Check active task lock (`--force`) or pass `-AutoSwitchWorkspace` |
| `12` | `cdp_unavailable` | Check Chrome `--remote-debugging-port=9222` and login state |
| `13` | `gate_mismatch` | Check active Gemini Web `--ui-mode` or `--web-model` |
| `14` | `review_rejected` | `--cross-review` found `BLOCKER` or `CHANGES_REQUESTED`; rework from `review` |

> **Allow Card & Security Red Lines**: **Never auto-click or bypass Allow/Deny cards**, never bypass Google login or captcha prompts, and never print `secret.key` or full private MCP URLs. Compliant efficiency practices: keep `recon`/`review` read-only (0 popups), batch writes into 1–2 multi-file `safe_patch` calls, fold tests into `--acceptance` server-side gates, and optionally use Gemini Web's native per-conversation allow toggle if offered in the UI.
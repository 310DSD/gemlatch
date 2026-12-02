# GemLatch v0.3 Token-Saving 5-Rule Delegation Template

> **How to use**: Copy this file into your orchestrator agent's rules directory (Antigravity: `~/.gemini/config/rules/`; Claude Code: `CLAUDE.md`; Cursor: `.cursor/rules/`), and adjust the dispatch script path, `--mention` app name, and `--ui-mode` / `--web-model` gates as needed.

## 1. Turn Threshold (Direct Execution vs. Delegation)

- **Do it yourself**: Tasks solvable in `<= 2` tool calls, local environment/process setup, tricky async race conditions, or any subtask that already failed `2` rework rounds.
- **Delegate to Gemini Web**: Tasks requiring `>= 3` tool calls — broad codebase reconnaissance, multi-file refactoring, batch unit test generation, or systematic documentation updates.

## 2. Two-Phase Funnel (Zero-Prompt Recon -> Single-Shot Execution)

1. **Phase 1 (Read-Only Recon)**: Instruct Gemini Web to use only `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` to map exact paths, line numbers, and edge cases without editing files, then call `report_task_done`.
2. **Phase 2 (Targeted Implementation)**: Feed Phase 1 findings into a precise build spec. Instruct Gemini Web to batch edits into minimal `safe_patch` calls (with `verify="cargo_check"` where applicable) to minimize Allow/Deny prompts, then call `report_task_done`.

## 3. Single-Turn Dispatch

Combine writing the UTF-8 task file and running the dispatch script into **one command** (0 orchestrator tokens spent while waiting):

```powershell
# Windows (PowerShell)
./examples/dispatch-delegate.ps1 -TaskFile .gemlatch/task.md -TargetDir (Get-Location).Path -Mode new -Mention gemlatch -UiMode task -WebModel Hydrogen
```

```bash
# macOS / Linux (Bash)
./examples/dispatch-delegate.sh --task-file .gemlatch/task.md --target-dir "$(pwd)" --mode new --mention gemlatch --ui-mode task --web-model Hydrogen
```

- Pass `-Mode continue` / `--mode continue` on rework rounds to reuse the active chat tab without `@`-mentioning again.
- Cross-project dispatch: if `outside_gateway_root` is returned, pass `-AutoSwitchWorkspace` / `--auto-switch-workspace` (which forwards `--workspace` to hot-switch the idle gateway) or start the gateway with explicit `--unrestricted-fs`; never bypass checks silently.

## 4. Layered Verification & 2-Round Circuit Breaker

1. **Read the compact JSON first**: Inspect `status`, `changed_files`, `verification`, and `git_diff_stat` before reading files.
2. **Spot-check diffs**: Review targeted `git diff` hunks and run local tests to confirm.
3. **2-round circuit breaker**: Cap rework for any subtask at `2` rounds; if round 2 still fails acceptance, stop delegating and finish locally.

## 5. Exit Codes & Security Red Lines

| Exit Code | Status | Action |
| :---: | :--- | :--- |
| `0` | `completed` / `completed_unreported` | Proceed to layered verification |
| `1` | Local preflight failure | Check `--enable-delegate`, Chrome CDP `9222`, `--ui-mode`/`--web-model` gate, or `outside_gateway_root` |
| `2` | `failed` | Inspect `summary` / `blockers`; rework or trip circuit breaker |
| `3` | `needs_input` | Surface `questions` to user or clarify via `--continue` |
| `4` | `needs_human` | Ask user to resolve Google login, captcha, or Allow/Deny card in Chrome |
| `5` | `timed_out` / `cancelled` | Split task smaller or inspect `gemlatch task status` |

> **Security Red Lines**: Never auto-click Allow/Deny cards, never bypass Google login or captcha prompts, and never print `secret.key` or full private MCP URLs.
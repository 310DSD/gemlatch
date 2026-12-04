---
trigger: always_on
description: "Quota-first orchestration rule: reserve the host agent for planning, task specs, and lightweight acceptance while delegating heavy reading, multi-file edits, and build/test loops to Gemini Web via GemLatch v0.4."
---
# GemLatch v0.4 省额 5 法则 Delegation Rule 模板

> **使用方式**：
> - **Antigravity**：复制到 `~/.gemini/config/rules/` 时**必须保留顶部 YAML frontmatter**（缺省会被静默忽略）；或者直接放入免 frontmatter 的 `~/.gemini/config/GEMINI.md`。
> - **Claude Code**：粘贴到项目 `CLAUDE.md` 时去掉顶部 YAML frontmatter。
> - **Cursor**：保存为 `.cursor/rules/gemlatch-delegation.mdc` 并按 Cursor 格式调整 frontmatter（如 `alwaysApply: true`）。
> 按需微调派单脚本路径、`-Mention` 名称及 `--ui-mode` / `--web-model` 门禁参数。

## 1. 回合阈值（何时自己做 vs 坚决外包）

- **自己直接做**：
  - 预估 `<= 2` 次工具调用能收工；
  - 涉及本机环境/系统配置/进程启停、高难异步竞态或同一子任务已返工 `2` 轮仍未过；
  - **评估/架构判断类只读任务**（如评估委派方案本身、需要主模型亲自建立心智模型做出架构取舍或方案判断，外包回来仍需自己重读一遍的场景）允许直接读码完成，不强行外包。
- **坚决外包给 Gemini Web**：需要 `>= 3` 次工具调用的任务——大范围读码摸底、跨文件重构、批量补全单元测试或系统性编写文档/注释。

## 2. 两阶段漏斗（0 弹窗侦察 → 精准一次施工 + 服务端验收门）

1. **阶段一（纯只读并发侦察）**：传 `-Template recon`（或 `--template recon`），引导 Gemini Web 在同一回合**并发（Parallel）**调用 `workspace_snapshot` / `code_outline` / `find_files` / `code_search` / `batch_read` 摸清路径、行号与边界，严禁写文件，0 弹窗快速返回浓缩简报。
2. **阶段二（精准施工与并发自动合并）**：传 `-Template build`（或 `test`）并配合 `-Acceptance` 服务端验收命令；支持单次多文件 `safe_patch`，且并发发出的多个无冲突 `safe_patch` 会由网关自动合并为单个原子快照与去重验证。若本地验收失败，网关会自动打回 Web 端修错直至通过或耗尽重试次数。

## 3. 单回合合并派单

将编写任务书（或短任务直接用 `-TaskText`）与调用单回合派单脚本合并为**一条命令**（等待期间上层 Agent `0` Token）：

```powershell
# Windows (PowerShell)：侦察 / 施工 + 验收门 + 交叉审查 + 候选模型回退（-WebModel 按你账号实际可用模型调整，或留空不强制）
./examples/dispatch-delegate.ps1 -TaskFile .gemlatch/task.md -TargetDir (Get-Location).Path -Mode new -Template recon -Mention gemlatch -UiMode task -WebModel "Pro,Thinking"

./examples/dispatch-delegate.ps1 -TaskFile .gemlatch/build.md -TargetDir (Get-Location).Path -Mode new -Template build -Acceptance "preset:cargo_check","cargo test --locked" -CrossReview -FailOnReviewBlocker -WebModel "Pro,Thinking"

# 批量独立子任务队列（全部完成后只唤醒一次）
./examples/dispatch-delegate.ps1 -BatchFile .gemlatch/batch.json -StopOnError -WebModel "Pro,Thinking"
```

```bash
# macOS / Linux (Bash)
./examples/dispatch-delegate.sh --task-file .gemlatch/task.md --target-dir "$(pwd)" --mode new --template build --acceptance "preset:cargo_check" --cross-review --fail-on-review-blocker --mention gemlatch --ui-mode task --web-model "Pro,Thinking"
```

- 返工时将 `-Mode` / `--mode` 改为 `continue` 复用当前会话（自动跳过 `@` 唤醒）。
- 跨项目派单：若返回 `outside_gateway_root`（退出码 `11`），可传 `-AutoSwitchWorkspace` / `--auto-switch-workspace`（透传 `--workspace` 在无活跃任务时热切网关工作区），或以显式 `--unrestricted-fs` 启动网关；禁止私自绕过安全边界。

## 4. 分层轻量验收与 2 轮熔断

1. **先看紧凑 JSON（`<= 3 KB`）**：优先检查 `status`、`exit_code`、`changed_files`、`acceptance_passed`/`acceptance_summary`、`risk_points` 与 `review`；完整详情已落盘至 `report_path`（`.mcp-trash/reports/<task_id>.json`），仅在排障时按需读取，不要全盘重读所有改动文件。
2. **高风险改动用 `-CrossReview`**：优先让第二只读会话看 `git diff`（`--cross-review --fail-on-review-blocker`），替代主模型直接读大 diff。
3. **2 轮熔断**：同一子任务最多打回返工 `2` 轮；第 2 轮仍不达标时立即熔断，由上层 Agent 直接接管收尾。

## 5. 退出码速查与 Allow 合规红线

| 退出码 | 状态 | 处理方式 |
| :---: | :--- | :--- |
| `0` | `completed` | 进入第 4 节验收 |
| `1` | `local_error` | 参数或本地脚本前置错误 |
| `2` | `failed` | 查看 `summary` / `blockers` / `acceptance_summary`（完整 `acceptance_history` 见 `report_path`），决定返工或熔断 |
| `3` | `needs_input` | 提取 `questions` 向用户澄清，或补充上下文后用脚本 `-Mode continue` / `--mode continue`（原生 CLI `--continue`） |
| `4` | `needs_human` | 提示用户切到 Chrome 处理登录、人机验证或 Allow/Deny 卡片 |
| `5` | `timed_out` | 检查任务拆分粒度或增大脚本 `-TimeoutSec` / `--timeout-sec`（原生 CLI `--timeout-sec`） |
| `6` | `cancelled` | 任务被主动取消（`task cancel` 或 Ctrl+C） |
| `7` | `completed_unreported` | Web 已停止生成但未调 `report_task_done`，检查 `web_reply_excerpt` 或用 `-Mode continue` / `--mode continue`（原生 CLI `--continue`）催交 |
| `10` | `gateway_unreachable` | 检查网关是否启动并开启 `--enable-delegate` |
| `11` | `workspace_conflict` / `outside_gateway_root` | 检查活跃任务锁（`--force`）或传入 `-AutoSwitchWorkspace` |
| `12` | `cdp_unavailable` | 检查 Chrome `--remote-debugging-port=9222` 与登录态 |
| `13` | `gate_mismatch` | 检查 Gemini Web 当前 `--ui-mode` 或 `--web-model` |
| `14` | `review_rejected` | `--cross-review` 发现 `BLOCKER` 或 `CHANGES_REQUESTED`，按 `review` 意见返工 |

> **Allow 卡片与安全红线**：**严禁自动代点或绕过 Allow/Deny 卡片**、严禁绕过 Google 登录或人机校验、严禁打印 `secret.key` 或完整私密 MCP URL。合规提效方式：`recon`/`review` 纯只读 0 弹窗、施工合并为 1–2 次多文件 `safe_patch`、用 `--acceptance` 服务端验收门替代对话内反复执行命令、若 Gemini Web 官方界面提供“本对话始终允许”类原生选项可由用户按需勾选。
# GemLatch v0.3 省额 5 法则 Delegation Rule 模板

> **使用方式**：将本文件复制到你的上层 Agent 规则目录即可生效（Antigravity：`~/.gemini/config/rules/`；Claude Code：项目 `CLAUDE.md`；Cursor：`.cursor/rules/`），并按需微调派单脚本路径、`-Mention` 名称及 `--ui-mode` / `--web-model` 门禁参数。

## 1. 回合阈值（何时自己做 vs 坚决外包）

- **自己直接做**：预估 `<= 2` 次工具调用能收工；涉及本机环境/系统配置/进程启停；高难异步竞态或同一子任务已返工 `2` 轮仍未过。
- **坚决外包给 Gemini Web**：需要 `>= 3` 次工具调用的任务——大范围读码摸底、跨文件重构、批量补全单元测试或系统性编写文档/注释。

## 2. 两阶段漏斗（0 弹窗侦察 → 精准一次施工）

1. **阶段一（纯只读侦察）**：任务书中明确要求 Gemini Web 仅用 `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` 摸清路径、行号与边界，严禁写文件，读完立即 `report_task_done` 返回浓缩简报。
2. **阶段二（精准一次施工）**：基于阶段一简报下发精确施工单，要求将改动合并为尽量少的 `safe_patch`（带 `verify="cargo_check"` 或对应验证），减少浏览器 Allow/Deny 确认次数，完成后调用 `report_task_done` 精简汇报。

## 3. 单回合合并派单

将编写 UTF-8 任务书与调用单回合派单脚本合并为**一条命令**（等待期间上层 Agent `0` Token）：

```powershell
# Windows (PowerShell)
./examples/dispatch-delegate.ps1 -TaskFile .gemlatch/task.md -TargetDir (Get-Location).Path -Mode new -Mention gemlatch -UiMode task -WebModel Hydrogen
```

```bash
# macOS / Linux (Bash)
./examples/dispatch-delegate.sh --task-file .gemlatch/task.md --target-dir "$(pwd)" --mode new --mention gemlatch --ui-mode task --web-model Hydrogen
```

- 返工时将 `-Mode` / `--mode` 改为 `continue` 复用当前会话（自动跳过 `@` 唤醒）。
- 跨项目派单：若返回 `outside_gateway_root`，可传 `-AutoSwitchWorkspace` / `--auto-switch-workspace`（透传 `--workspace` 在无活跃任务时热切网关工作区），或以显式 `--unrestricted-fs` 启动网关；禁止私自绕过安全边界。

## 4. 分层轻量验收与 2 轮熔断

1. **先看紧凑 JSON**：优先检查 `status`、`changed_files`、`verification` 与 `git_diff_stat`，不要全盘重读所有改动文件。
2. **定向抽审**：仅用 `git diff` 或小范围读取抽审核心修改点，必要时在本地跑测试最终确认。
3. **2 轮熔断**：同一子任务最多打回返工 `2` 轮；第 2 轮仍不达标时立即熔断，由上层 Agent 直接接管收尾。

## 5. 退出码速查与安全红线

| 退出码 | 状态 | 处理方式 |
| :---: | :--- | :--- |
| `0` | `completed` / `completed_unreported` | 进入第 4 节验收 |
| `1` | 本地前置失败 | 检查网关 `--enable-delegate`、Chrome CDP `9222`、`--ui-mode`/`--web-model` 门禁或 `outside_gateway_root` |
| `2` | `failed` | 查看 `summary` / `blockers`，决定返工或熔断 |
| `3` | `needs_input` | 提取 `questions` 向用户澄清，或补充上下文后 `--continue` |
| `4` | `needs_human` | 提示用户切到 Chrome 处理登录、人机验证或 Allow/Deny 卡片 |
| `5` | `timed_out` / `cancelled` | 检查任务拆分粒度或执行 `gemlatch task status` |

> **安全红线**：严禁尝试自动点击 Allow/Deny、严禁绕过 Google 登录或人机校验、严禁在日志或回复中打印 `secret.key` 或完整私密 MCP URL。
# GemLatch v0.4 `delegate` 使用指南

GemLatch v0.4 提供 **本地任务总线 + 纯 Rust CDP 闭环委派 + 服务端验收门 + 交叉审查 + 批量队列**，让 Antigravity（或任何本地 CLI/IDE Agent）仅负责规划、验收与交付，把高 Token 的读码、改码与编译修错闭环交给已登录的 Gemini Web Custom MCP App 执行。

## 1. 启动前提

### 1.1 以远程调试端口启动日常 Chrome（仅回环 `127.0.0.1`）

```powershell
chrome.exe --remote-debugging-port=9222
```

> **安全提示**：`--remote-debugging-port=9222` 默认仅绑定本机回环 `127.0.0.1`。GemLatch 的 CDP 客户端严格拒绝任何非 `127.0.0.1`/`localhost` 地址，绝不外发公网请求，也不会绕过 Google 登录、人机校验或 Allow/Deny 确认卡片。

### 1.2 开启 `--enable-delegate` 启动网关

```powershell
# PowerShell 一键脚本
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -EnableDelegate

# 或手动启动
gemlatch --root D:\path\to\your\project --allowlist .\allowlist.toml --key-file .\secret.key --enable-delegate
```

默认不加 `--enable-delegate` 时仍保持 **8 工具（安全模式）/ 9 工具（`--enable-shell-exec`）**；开启后增加 `get_pending_task`（纯只读）与 `report_task_done`（变为 10 / 11 工具）。也可在 `allowlist.toml` 中设置 `enable_delegate = true`。

## 2. 诊断与常用命令

```powershell
# 1. 体检 Chrome CDP 连接、Gemini 标签页、登录态与 DOM 选择器
gemlatch task probe-cdp --cdp-port 9222

# 2. 发起新对话委派（阻塞直到完工，等待期间上层 Agent 0 Token）
gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --new-chat --format json

# 3. 验收不通过时复用同一会话打回返工（跳过 @ 唤醒）
gemlatch delegate --task-file .gemlatch/review.md --continue --format json

# 4. 查看当前任务状态与 MCP 心跳 / 取消卡死任务
gemlatch task status --port 3006
gemlatch task cancel --port 3006 <task_id> --abort-inflight

# 5. 查看或热切网关工作区（仅本机回环可用，且要求无活跃任务/飞行中写入）
gemlatch workspace get --port 3006
gemlatch workspace set D:\path\to\another\project --port 3006

# 6. 派单时自动热切工作区（无需重启网关）
gemlatch delegate --task-file .gemlatch/task.md --workspace D:\path\to\another\project --mention gemlatch --new-chat --format json

# 7. v0.4 模板 + 服务端验收门 + 第二会话交叉审查 + 候选模型回退
gemlatch delegate --task-file .gemlatch/build.md --template build --acceptance "preset:cargo_check" --acceptance "cargo test --locked" --cross-review --fail-on-review-blocker --web-model "Pro,Thinking" --format json

# 8. 顺序执行批量任务队列（全部完成后只唤醒一次）
gemlatch delegate-batch --batch-file .gemlatch/batch.json --stop-on-error --web-model "Pro,Thinking" --format json
```

### 2.1 `--ui-mode` 与 `--web-model` 硬性门禁（Fail-Closed）

`gemlatch delegate` 支持强制校验 Gemini Web 的 UI 模式与模型名称，未达标时**直接取消远端任务并以退出码 `13`（`gate_mismatch`）拒发**，避免误在普通对话或非目标模型上空耗额度：

- **参数优先级**：CLI 参数（`--ui-mode` / `--web-model`） > 环境变量（`GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL`） > 默认不强制（`None`，仅做空白裁剪）。
- **匹配语义**：
  - `--ui-mode`：忽略大小写的精确匹配（如 `task` / `chat`）。
  - `--web-model`：支持逗号分隔或重复传参的候选模型列表（如 `"Pro,Thinking"`），按优先级依次匹配；按非字母数字分词，选择菜单项时优先精确匹配，再回退子集包含匹配。
- **执行链路**：`ensure_ui_mode`（`--continue` 续接时若 DOM 切换栏不可见，可回退校验 `delegate-session.json` 中已保存的 `ui_mode`） → `ensure_web_model` → 发送前 `probe_page` 二次复核。

```powershell
# 同时要求处于 task 模式且使用指定模型
gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --ui-mode task --web-model Pro --format json
```

### 2.2 `probe-cdp` 与委派报告新增字段

`gemlatch task probe-cdp` 的 `probe` 对象、`delegate` 最终 JSON/Markdown 报告以及 `.mcp-trash/delegate-session.json` 均包含当前观测到的 `ui_mode` 与 `web_model`（不存在时在报告中自动省略）：

```json
// gemlatch task probe-cdp --cdp-port 9222（节选）
{
  "ok": true,
  "gemini_tab_found": true,
  "probe": {
    "url": "https://gemini.google.com/app/9f3eb000901ad530",
    "logged_in": true,
    "input_ready": true,
    "ui_mode": "task",
    "web_model": "Pro"
  }
}
```

```json
// gemlatch delegate --format json（节选）
{
  "task_id": "task_20261202_095051_377ec4",
  "status": "completed",
  "chat_url": "https://gemini.google.com/app/9f3eb000901ad530",
  "ui_mode": "task",
  "web_model": "Pro",
  "summary": "..."
}
```

### 2.3 本机热切工作区与显式 `--unrestricted-fs` 自由模式

- **本机热切工作区（默认安全模式可用）**：通过 `POST /local/workspace`、`gemlatch workspace set <PATH>` 或 `gemlatch delegate --workspace <DIR>`（以及派单脚本 `-AutoSwitchWorkspace` / `--auto-switch-workspace`），可在**无活跃任务且无飞行中写入**时原子切换网关 `--root`（忙碌返回 `409 Conflict`，安全模式下目标目录包含 `allowlist.toml` / `secret.key` 返回 `400`；接口受 `local_only` 中间件保护，经公网隧道访问一律 `403`）。
- **显式 `--unrestricted-fs` 自由模式（Safe-by-Default）**：默认关闭；仅当启动时显式传入 `--unrestricted-fs` 或在 `allowlist.toml` 中设置 `allow_unrestricted_fs = true` 时启用。开启后允许工具使用绝对路径与 `..` 跨目录/跨盘读写，并支持省略 `--root`（默认当前目录）；但 **`allowlist.toml`、`secret.key`、`.git`、`.mcp-trash` 与 NTFS ADS (`:`) 仍强制受保护并拒绝访问**。

### 2.4 v0.4 核心特性速览

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **服务端验收门（`--acceptance` / `--acceptance-note` / `--acceptance-cwd` / `--acceptance-timeout-sec` / `--max-acceptance-retries`）**：`report_task_done` 触发服务端真实执行命令（支持 `preset:<name>`），失败则自动打回 Web 端修错直至通过或耗尽重试上限。
- **两层汇报（`--max-stdout-bytes` 默认 `3072` + `--report-path`）**：stdout 严格控制在 `<= 3 KB` 内，完整报告自动落盘至 `.mcp-trash/reports/<task_id>.json` 按需读取。
- **第二会话交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，不污染主任务会话；若发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker`，返回退出码 `14`。
- **批量队列（`gemlatch delegate-batch --batch-file`）**：顺序执行 JSON 清单中的多个独立子任务，支持 `--stop-on-error` 与优先级退出码聚合。

## 3. 退出码规范

| 退出码 | 状态 | 含义 |
| :---: | :--- | :--- |
| `0` | `completed` | 任务完成，可检查 `report_path` 与改动验收 |
| `1` | `local_error` | 本地参数或脚本前置错误 |
| `2` | `failed` | Gemini Web 回报失败，或服务端 `--acceptance` 耗尽重试仍未通过 |
| `3` | `needs_input` | Gemini Web 提出澄清问题（见 `questions` / `web_reply_excerpt`） |
| `4` | `needs_human` | 登录过期、人机校验或 Allow/Deny 确认卡片超时，需切去 Chrome 人工处理 |
| `5` | `timed_out` | 超过 `--timeout-sec` |
| `6` | `cancelled` | 任务被取消（`task cancel` 或 `Ctrl+C`） |
| `7` | `completed_unreported` | Web 停止生成但未调用 `report_task_done`，可查看 `web_reply_excerpt` |
| `10` | `gateway_unreachable` | 网关未启动或未开启 `--enable-delegate` |
| `11` | `workspace_conflict` | 存在未完成的活跃任务（可传 `--force`）或目标目录位于 `gateway_root` 外 |
| `12` | `cdp_unavailable` | Chrome CDP 不可达或页面未就绪 |
| `13` | `gate_mismatch` | 当前 `--ui-mode` 或 `--web-model` 不满足门禁要求 |
| `14` | `review_rejected` | `--cross-review` 发现 `BLOCKER` / `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` |

## 4. 自定义 DOM 选择器覆盖

若 Gemini Web 前端更新导致默认选择器失效，无需重新编译，传入 `--selectors path\to\selectors.toml` 即可覆盖：

```toml
input = ['div.ql-editor[contenteditable="true"]', 'rich-textarea [contenteditable="true"]', 'div[role="textbox"][contenteditable="true"]']
send_button = ['button[aria-label*="Send"]', 'button[aria-label*="发送"]', 'button[aria-label*="提交"]', 'button[data-test-id="send-button"]', 'button.send-button']
stop_button = ['button[aria-label*="Stop"]', 'button[aria-label*="停止"]', 'button[data-test-id="stop-button"]', 'button.stop-button']
assistant_message = ['model-response', 'message-content', '[data-test-id*="model-response"]', '.model-response-text']
mention_option = ['[role="option"]', '[role="menuitem"]', 'mat-option', '.mention-item']
approval_button = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]']
mode_button = ['gem-segmented-button button', 'button[aria-pressed]']
model_picker = ['button[data-test-id="bard-mode-menu-button"]', 'button[aria-label*="mode picker"]']
model_option = ['[role="menuitemradio"]', 'gem-menu-item', '[data-test-id^="bard-mode-option-"]', '[role="menuitem"]']
```

## 5. 开箱即用模板（省额委派规则与单回合派单脚本）

仓库 `examples/` 目录内置了可直接复用的委派规则与跨平台单回合派单脚本：

- **委派规则模板**：[`examples/delegation-rule.md`](../examples/delegation-rule.md)（中文）与 [`examples/delegation-rule.en.md`](../examples/delegation-rule.en.md)（English），可直接复制到 Antigravity（`~/.gemini/config/rules/`）、Claude Code（`CLAUDE.md`）或 Cursor（`.cursor/rules/`），并按需调整项目路径、Mention 名称与 `--ui-mode` / `--web-model` 门禁。
- **单回合派单脚本**：
  - Windows PowerShell：[`examples/dispatch-delegate.ps1`](../examples/dispatch-delegate.ps1)
  - Linux / macOS Bash：[`examples/dispatch-delegate.sh`](../examples/dispatch-delegate.sh)

脚本会自动绕过代理检查 `/health`（不可达返回退出码 `10`）、校验目标目录是否位于 `gateway_root` 内（越界返回退出码 `11`，位于子目录且传了 `-Acceptance` 时自动填充 `--acceptance-cwd`；传入 `-AutoSwitchWorkspace` / `--auto-switch-workspace` 时支持普通派单与 `-BatchFile` / `--batch-file` 模式热切工作区）、透传 `-Template` / `-TaskText` / `-Acceptance` / `-CrossReview` / `-BatchFile` / `--ui-mode` / `--web-model`（默认不强制，可通过 `GEMLATCH_WEB_MODEL` 或传参指定），并在新对话冷启动超时（退出码 `1` 或 `12`）时自动重试 1 次。
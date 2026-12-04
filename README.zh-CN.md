**简体中文** | [English](README.md)

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![MCP](https://img.shields.io/badge/MCP-2025--11--25-blue.svg)](https://modelcontextprotocol.io)
[![Rust Edition](https://img.shields.io/badge/Rust_Edition-2024-orange.svg)](https://doc.rust-lang.org/edition-guide/rust-2024/index.html)

> **把 Gemini 网页端变成你的本地 Coding Agent，或成为 Antigravity（反重力）/ Claude Code / Cursor 的「等待期 0 Token」执行子代理。**
> 零浏览器插件 · 100% 官方原生 Streamable HTTP MCP · 单二进制零依赖（Rust 仅是网关实现，支持 **Python / TS / JS / Go / Rust** 等任意语言项目）。

<p align="center">
  <img src="docs/images/quota-comparison-zh.png" alt="GemLatch：主代理额度节省与双模式架构对比" width="820">
</p>

| 模式 ①：Gemini 网页端直接作为本地 Coding Agent（15s） | 模式 ②：左右分屏闭环委派 — 主代理等待期 0 Token（25s） |
|---|---|
| ![Demo 1：@gemlatch 本地 Coding Agent 读码改码与自动验证](docs/images/demo-1-coding-agent.gif) | ![Demo 2：Antigravity / Claude Code 单命令派单，Gemini 网页端施工并回传精简 JSON](docs/images/demo-2-subagent-split.gif) |

- **狠省主力高配额度（等待期 0 Token）**：Antigravity（反重力）/ Claude Code / Cursor 单命令外包大范围读码与跨文件施工，主代理等待期 `0` Token 消耗，完工仅收回 `<= 3 KiB` 紧凑 JSON 简报（完整报告落盘至 `report_path`）。
- **零插件 · 100% 官方原生 MCP · 合规防封**：直连 Google 官方 Developer Mode（Streamable HTTP MCP），原生 Function Call + 官方 **Allow / Deny** 确认卡片；**不逆向私有 API、不碰 Cookie/Token、不做号池并发、不绕过人机验证**（[详见合规与账号安全说明 →](#compliance)）。
- **任意语言代码库 · 单二进制零依赖**：网关本身用 Rust 编译为单个可执行文件，但**绝不限于 Rust 项目**——支持 Python / TypeScript / JS / Go / Rust / C++ 等任意语言仓库，内置多语言 `allowlist` 模板。
- **默认最安全 & 零重启毫秒切项目**：默认提供 10 个基础沙箱工具；默认白名单另有只读 preset 时会增加 `readonly_exec`、两阶段原子补丁 + `.mcp-trash/` 一键回滚，并支持 `gemlatch workspace set <dir>` 零重启毫秒级热切工作区。

| 对比维度 | 不使用 GemLatch | 使用 GemLatch |
|---|---|---|
| **主代理额度消耗** | 主力模型反复读文件、试错改代码、修 Lint/编译错误，上下文快速爆表 | 主代理等待期 `0` Token，完工仅接收 `<= 3 KiB` 紧凑 JSON 报告（按需读 `report_path`） |
| **跨文件探索成本** | 手动在 IDE 与浏览器间来回复制粘贴，多轮消耗主代理上下文 | Gemini 网页端通过 `workspace_snapshot` / `code_outline` / `code_search` / `batch_read` 零弹窗全自动侦察 |
| **插件依赖 / 封号风险** | 依赖逆向抓包反代、Cookie 转发或脆弱 DOM 外挂，改版即失效且极易触发风控 | 100% 官方原生 Streamable HTTP MCP + 原生 **Allow / Deny** 确认，不碰凭证不绕校验（[详情](#compliance)） |
| **安全边界与回滚** | 无界修改或外部 stdio 代理存在软权限绕过风险 | 规范路径硬沙箱、无 Shell `scoped_exec` 白名单、`.mcp-trash/` 原子 `rollback_last` |

> **🔒 Safe-by-Default 多模式开关（默认最安全）**：使用仓库默认白名单时，安全模式暴露 **11 个工具**（10 个基础工具 + 动态注册的 `readonly_exec`）并锁定在单个 `--root` 沙箱内，`shell_exec` 与委派工具均隐藏且直接调用会被拒绝（JSON-RPC `-32601`）。所有高权限扩展均需显式启用（`/health` 的 `tools`、`shell_exec`、`delegate`、`fs_mode`、`unrestricted_fs` 字段会同步反映当前模式）：
> - `--enable-shell-exec`（或 `allow_shell_exec = true`）：开启完整模式，额外开放 `shell_exec`、`job_poll`、`job_kill` 与 `loopback_http_request`（无 OS 沙箱、不可回滚，请逐次审批）。
> - `--enable-delegate`（或 `enable_delegate = true`）：开放本地任务总线与 2 个委派工具（`get_pending_task`、`report_task_done`），配合 `gemlatch delegate` 将 Gemini 网页端接入 Antigravity / Claude Code / Cursor 作为闭环子代理。
> - `--unrestricted-fs`（或 `allow_unrestricted_fs = true`）：开启自由文件系统模式，允许文件工具与 `shell_exec` 跨目录/绝对路径访问（含跨目录快照与回滚），同时仍硬性禁止读写或搜索 `allowlist.toml` 与 `secret.key`。

---

## <a id="prerequisites"></a>🔓 解锁 Gemini 网页端隐藏的官方 MCP 模式（使用前提）

GemLatch 依赖 Google 官方的 **Connected Apps Platform（Custom MCP Apps）** 与 **Gemini Apps Developer Mode**（[gemini.google.com/devmode](https://gemini.google.com/devmode)）。依据 Google 官方说明，以下 4 个条件**缺一不可**，否则 Gemini 网页端会直接隐藏 Developer Mode 入口：

1. **界面语言必须切换为 English** —— 简体中文等非英文界面下入口会被隐藏。
2. **账号与网络环境需处于美国（US）地区，且年满 18 岁。**
3. **仅支持个人 Google 账号** —— Google Workspace 企业 / 教育账号暂不支持。
4. **必须开启 Gemini Apps Activity / History**（历史记录）。

此外，Google 官方**仅支持公网 HTTPS 的 Streamable HTTP 端点**（MCP 协议版本 `2025-03-26` 至 `2025-11-25`），**不支持 localhost 直连，也不支持旧版 SSE 传输**——这正是本项目必须搭配内网穿透隧道（如 ngrok 或 Cloudflare Tunnel）使用的原因。

> 💡 **补充说明**
>
> 1. **内网穿透推荐使用 ngrok**：Cloudflare 隧道存在请求频率限制，工具调用较频繁时容易触发限流；而 **ngrok 注册即可免费获赠固定域名**，连接更稳定，也能避免每次重启隧道后重新修改端点地址。
> 2. **Gemini 网页端需先 `@` 唤醒 MCP**：每次在 Gemini 网页端开启**新对话**时，需要先输入 `@你的MCP名称` 显式调用一次，之后才能正常使用该 MCP 下的工具。**同一会话中只需 `@` 一次**，后续对话无需重复 `@`（使用 `gemlatch delegate --new-chat --mention <名称>` 时会自动完成首次 `@` 唤醒，后续 `--continue` 自动跳过）。

---

## 🚀 双核心玩法：本地 Coding Agent & Antigravity / Claude Code / Cursor 原生子代理

GemLatch 同时覆盖两种高频研发场景，**一套网关、随时切换**：

| 核心玩法 | 使用方式 | 解决的核心痛点 |
|---|---|---|
| **① 把 Gemini 网页端变成你的本地 Coding Agent** | 默认模式（默认白名单下 11 工具）启动网关 + 隧道，在 `gemini.google.com` 中 `@<应用名>` 直接对话编程；支持 `workspace set` 毫秒热切项目或 `--unrestricted-fs` 跨目录读写 | 无需安装任何浏览器插件、无需切换 IDE 或额外付费 API，直接把你已有的 Gemini 网页额度变成具备代码大纲、原子补丁、自动验证（`cargo_check`、`ruff_check`、`tsc_check`、`go_vet` 等）与一键回滚的本地 Coding Agent |
| **② 把 Gemini 网页端变成主代理的原生子代理** | 开启 `--enable-delegate`，配合规则模板与 `gemlatch delegate` 由 **Antigravity（反重力）/ Claude Code / Cursor** 单命令自动调度 Gemini 网页端施工 | **主代理**专注架构规划、拆解任务、定向 `git diff` 验收与硬骨头兜底（等待期 **`0` Token**，仅收回 `<= 3 KiB` 精简 JSON）；**Gemini 网页端子代理**扛起 0 弹窗只读侦察、跨文件批量实现、测试文档与修错循环，极大节省高配额度并保护主上下文 |

### 全景双模式架构（网页直连 Coding Agent + 子代理闭环）

```mermaid
flowchart TD
    USR["<b>模式 ① · 开发者直接对话</b><br/>在 gemini.google.com 中 @应用名<br/>直接把 Gemini 网页端当作本地 Coding Agent"]
    AG["<b>模式 ② · 上层主代理（Antigravity / Claude Code / Cursor）</b><br/>规划任务书 · 单命令派单 · 等待期 0 Token · 轻量验收"]
    BUS["<b>本地委派与控制面 · gemlatch delegate</b><br/>纯 Rust 无 TLS 回环 Chrome CDP (127.0.0.1:9222)<br/>Fail-Closed --ui-mode / --web-model 门禁 · 本地任务总线<br/>自动热切工作区 (--workspace) · 回写 /app/&lt;id&gt; 会话 URL"]
    WEB["<b>Gemini 网页端（Coding Agent / 执行子代理）</b><br/>gemini.google.com · 英文界面 / Developer Mode<br/>官方原生 Custom MCP App · 多步原生 Tool Chaining<br/>基于 readOnlyHint / destructiveHint 自动弹出 Allow / Deny 卡片"]
    TUN["<b>加密公网隧道 · ngrok / Cloudflare Tunnel</b><br/>将公网 HTTPS 转发至本机回环 127.0.0.1:3006<br/>经隧道访问 /health、/abort、/local/* 一律返回 403"]
    GW["<b>本地 MCP 网关 · gemlatch（Rust 单二进制）</b><br/>rmcp + axum + tokio + syn + ignore<br/>恒定时间 256-bit 路径鉴权 + Origin 校验<br/>SandboxPath 硬沙箱 + .mcp-trash/ 快照回滚 + WorkspaceLedger 账本"]

    USR -->|"直接 @ 对话交互<br/>读码 / 改码 / 验证 / 回滚"| WEB
    AG -->|"1. 单命令闭环派单<br/>gemlatch delegate --task-file ..."| BUS
    BUS -->|"2. 回环 CDP 注入任务<br/>并校验 UI 模式与模型"| WEB
    WEB -->|"HTTPS · Streamable HTTP (POST)<br/>https://&lt;domain&gt;/mcp/&lt;256-bit-key&gt;"| TUN
    TUN -->|"127.0.0.1:3006（仅限本机回环）"| GW
    GW -->|"3. report_task_done 唤醒任务总线<br/>返回 &lt;= 3 KiB 紧凑 JSON + 退出码 0–7, 10–14"| AG
```

### 双模式关键能力一览

1. **两阶段省额漏斗（0 弹窗侦察 → 精准一次施工）**：
   - **阶段一（只读侦察）**：Antigravity 下发纯只读任务，Gemini 网页端通过 `get_pending_task` 拉取任务，连续调用 `workspace_snapshot` / `code_outline` / `code_search` / `batch_read`（全部 `readOnlyHint: true`，**0 确认弹窗全自动**）摸清代码结构，并通过 `report_task_done` 回传浓缩简报。
   - **阶段二（精准施工与闭环返工）**：Antigravity 基于简报定好方案一次性派发施工单，Gemini 网页端合并尽量少的原子 `safe_patch`（可带 `verify="cargo_check"`）完成修改并回报；如需返工，Antigravity 用 `--continue` 直接复用同一 Gemini 会话（自动跳过 `@` 唤醒且免重读代码）。
2. **`--ui-mode` / `--web-model` Fail-Closed 硬性门禁 & 自动回写会话 URL**：
   - 支持 CLI 参数及 `GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL` 环境变量（支持逗号分隔候选列表如 `"Pro,Thinking"`，默认不强制锁定模型）；发前复核当前网页端模式与模型未达标时直接取消任务并以退出码 `13`（`gate_mismatch`）拒发，杜绝误在非目标模式/模型上空耗额度；支持 `selectors.toml`（含 `mode_button` / `model_picker` / `model_option`）免编译覆写，并在 `probe-cdp` 与最终报告中输出 `ui_mode` / `web_model`。
   - Watchdog 检测到新对话跳转到真实 `/app/<id>` 时自动去重回写 `delegate-session.json`，保证 `--continue` 续聊稳定；标准退出码覆盖 `0–7` 与 `10–14`（`0` 完工、`1` 本地前置失败、`2` 失败、`3` 需澄清、`4` 需人工处理登录/人机验证/Allow 卡片、`5` 超时、`6` 取消、`7` 停流未汇报、`10–14` 网关/工作区/CDP/门禁/交叉审查拒绝）。
3. **本机零重启热切工作区（默认安全模式即享） & 可选自由文件系统模式（`--unrestricted-fs`）**：
   - 常驻运行网关与 ngrok / Cloudflare 隧道时，无需为切换项目而重启进程或重连隧道——通过仅限 `127.0.0.1` 的本机控制面（经公网隧道访问一律 `403`，存在活跃任务或飞行中工具调用时返回 `409 Conflict`）毫秒级切换沙箱根目录：
     ```powershell
     # 查看当前工作区与文件系统模式
     gemlatch workspace get

     # 零重启切换到新项目目录
     gemlatch workspace set "D:\path\to\another-project"

     # 委派时自动热切到指定项目目录后再派单
     gemlatch delegate --workspace "D:\path\to\another-project" --new-chat --mention gemlatch --task-file task.md
     ```
   - 如需在 Gemini 网页端**手动聊天**时直接跨多个目录/盘符读改代码，可显式开启 `--unrestricted-fs`（或 `allow_unrestricted_fs = true`），照常保留跨目录 `.mcp-trash/` 快照与 `rollback_last`，且始终硬禁止读写或搜索 `allowlist.toml` 与 `secret.key`。
4. **开箱即用的 Antigravity 省额规则与单回合派单模板**：
   - 将仓库内置的 [`examples/delegation-rule.md`](examples/delegation-rule.md)（[English](examples/delegation-rule.en.md)）复制到 Antigravity 规则目录（`~/.gemini/config/rules/`；亦支持 Claude Code `CLAUDE.md` / Cursor `.cursor/rules/`），搭配 [`examples/dispatch-delegate.ps1`](examples/dispatch-delegate.ps1)（Windows）或 [`examples/dispatch-delegate.sh`](examples/dispatch-delegate.sh)（Linux/macOS，支持 `-AutoSwitchWorkspace` / `--auto-switch-workspace`），Antigravity 即可自动按「省额 5 法则」判断何时自做、何时外包给 Gemini 网页端。
   - 完整配置、退出码说明与排障详见 [docs/delegate-guide.md](docs/delegate-guide.md) 与 [docs/cdp-findings.md](docs/cdp-findings.md)。

---

## <a id="compliance"></a>🛡️ 为什么不用担心封号？100% 官方原生 MCP 与合规设计

很多人第一次看到“把 Gemini 网页端当 Coding Agent / 接入做子代理”，第一反应都是：**“这不会是逆向反代或外挂吧？用了会不会封我的 Google 主力号？”**

一句话结论：**GemLatch 不是逆向接口反代、不是 Cookie 盗取转 API、不是多号池并发刷量，也不是魔改网页的浏览器扩展。** 它的全部核心能力都建立在 **Google 官方公开开放的 Custom MCP Apps（Connected Apps Platform / Developer Mode）** 之上，并从代码层面守住合规红线：

| 维度 | 常见灰产逆向反代 / 网页外挂 | GemLatch（官方原生 MCP 路线） |
|---|---|---|
| **通信协议** | 逆向抓包 Google 内部私有 RPC（如 `batchexecute`），或注入浏览器扩展劫持 DOM 解析文本 | **100% Google 官方原生 Streamable HTTP MCP**（基于官方 `rmcp` SDK，严格实现 `readOnlyHint` / `destructiveHint` 注解与官方 Function Call） |
| **账号凭证 / Cookie** | 提取、缓存或重放 Google Cookie、`SNlM0e` / OAuth Token，极易触发异地或异常会话风控 | **零凭证接触**：代码库从不读取、提取、保存或转发任何浏览器 Cookie、Token 或密码 |
| **账号形态与并发** | 多账号轮询、共享号池、对外封装成 OpenAI API 并发刷请求或转售 | **单人单号 · 串行真实节奏**：仅使用你本机已登录的个人真实 Chrome，本地任务总线通过 `409 Conflict` 强约束同时只执行 1 个活跃任务，杜绝并发洪泛 |
| **权限确认与人机校验** | 静默绕过权限确认、尝试自动过 CAPTCHA 或伪造无头浏览器指纹 | **代码级硬红线（退出码 `4`）**：不做无头反检测伪装；遇到登录过期、CAPTCHA/限流或官方 **Allow / Deny** 写操作确认卡片时，**绝不绕过、绝不自动代点**，立即交还给你本人在浏览器亲自处理 |
| **数据与链路** | 往往经过第三方反代平台或不明中转服务，存在封号与代码泄露双重风险 | **纯本地单二进制，无第三方中转与遥测**：仅通过你自己启动的私有 HTTPS 隧道（ngrok / Cloudflare Tunnel）直连 Google 官方 MCP 客户端 |

### 两种模式分别怎么工作？（把边界讲透）

1. **模式 ①（本地 Coding Agent —— 0 浏览器自动化，100% 纯官方原生用法）**：
   - **完全不开启、不使用任何 CDP 或浏览器控制**。
   - 你只是按照 [Google 官方 Custom Connected Apps 文档](https://support.google.com/gemini/answer/17209137) 绑定你本机的标准 MCP 服务，然后在 `gemini.google.com` 里像平时一样手动 `@你的MCP` 聊天；所有文件读取、原子补丁与 Allow / Deny 弹窗全部由 Google 官方网页端原生驱动。
2. **模式 ②（子代理闭环委派 `--enable-delegate` —— 工具调用依然 100% 原生 MCP）**：
   - 模型读写代码、汇报结果依然 **100% 走 Google 官方原生 MCP 协议**，不走任何私有逆向接口。
   - 本地回环 CDP（代码强制仅限 `127.0.0.1` / `localhost`）只做你本机真实 Chrome 标签页上的最小交互辅助——替你把任务书输入对话框、校验目标模式/模型并发送，相当于帮你省去手动复制粘贴；期间一旦出现登录、人机验证或官方 Allow / Deny 卡片，立即停止并退出 `needs_human` 等待你亲自点击。

> 💡 **理性说明**：模式 ① 完全属于 Google 官方 Developer Mode / Custom MCP Apps 的标准公开用法；模式 ② 在纯官方 MCP 之外引入了本机真实浏览器的输入辅助，虽已在架构与代码层面彻底规避了逆向私有协议、窃取 Cookie、并发号池、无头伪装和绕过校验等高危封号行为，但任何在线服务的最终策略仍以 Google 服务条款为准——请仅用于个人合法账号的日常开发辅助。

---

## 为什么做 GemLatch？

以往想要复用 Gemini 网页端能力，要么只能在 Antigravity 与网页之间手动复制粘贴代码、反复消耗高配主代理上下文；要么依靠“浏览器扩展劫持 DOM + 正则解析 JSONL + 本地 Node 代理”，存在网页改版即失效、静默解析失败、每步工具调用多耗轮次、无法真正中止卡死任务以及软权限绕过等固有问题。

这四个核心分别是怎么实现的：

- **Antigravity 子代理闭环委派**：基于本地任务总线（`get_pending_task` / `report_task_done`）与纯 Rust 回环 Chrome CDP 客户端，将 Gemini 网页端封装为可被单命令调度的异步执行子代理——主代理阻塞等待期间 `0` Token，完工只收回 `<= 3 KiB` 紧凑 JSON 报告与标准退出码（`0–7, 10–14`），并支持 `--ui-mode` / `--web-model` 发前硬性门禁与 `--workspace` 零重启热切。
- **100% 官方标准协议**：基于官方 Rust SDK [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) 实现无状态 Streamable HTTP（兼容 `2025-11-25` 与 `2025-03-26`），原生支持结构化 Function Call、多步 Tool Chaining，以及写/执行工具的官方 **Allow / Deny** 人工确认卡片。
- **按模式动态扩展的 Agent 级复合工具**：将原本 40+ 个零散文件工具合并为 10 个基础安全工具、按白名单动态提供的 `readonly_exec`，以及完整模式下的后台任务与受控本机 HTTP 工具，显著压缩单任务对话轮次，只读输出默认 `96 KiB`（可配置），批量读按完整行截断并附带结构化续读区间。
- **硬沙箱、原子补丁与回滚**：默认强制单 `--root`、`fs::canonicalize` 路径规范化校验、拦截 `..` 越权与符号链接逃逸，硬排除 `.git/`、`.mcp-trash/`、`target/`、`node_modules/`；`safe_patch` 在内存全量校验 `old_str` 出现次数后自动快照到 `.mcp-trash/` 并原子替换，可选同轮执行 `verify="cargo_check"`，随时可用 `rollback_last` 字节级复原或删除误建文件。
- **无 Shell 命令白名单与私密隧道隔离**：`scoped_exec` 通过 `Command::new` 直接传参（禁用解释器与元字符、18 秒硬超时）；基于 `subtle` 对 43 位 URL-safe Base64 256-bit 密钥做恒定时间比对（错误路径一律空体 `404`）；`/health`、`/abort` 与 `/local/*` 检查回环连接与转发头，经隧道访问一律返回 `403`。

---

## 内置复合工具（默认白名单下 11 个，按模式扩展）

网关在 `initialize` 握手中会通过 `instructions` 自动向模型注入最佳实践规范，日常新开对话无需再手动粘贴提示词。默认安全模式注册 10 个基础工具，并在存在只读 preset 时增加 `readonly_exec`；完整模式增加 `shell_exec`、`job_poll`、`job_kill` 与 `loopback_http_request`；`shell_exec` 仅在 `allow_shell_exec = true` 或 `--enable-shell-exec` 时出现；`get_pending_task` 与 `report_task_done` 仅在 `enable_delegate = true` 或 `--enable-delegate` 时出现。

| 工具名 | 安全注解 | 核心能力与硬护栏 |
|---|---|---|
| `workspace_snapshot` | `readOnlyHint: true` | 基于 `ignore` 生成遵守 `.gitignore` 的目录树（默认 `depth=3`、上限 500 条），自动拼接限定在工作区内的 `git status --short`、`git diff --stat` 与 `WorkspaceLedger` 最近编辑/验证账本摘要。 |
| `code_outline` | `readOnlyHint: true` | `.rs` 用 `syn` AST（损坏语法降级）；`.ts/.tsx` 用纯 Rust 词法扫描提取顶层 `interface/type/enum/class/function`、导出函数/组件与类方法，附 1-based 行号，无函数体；跳过 `.d.ts`、`dist/`、`node_modules/`。 |
| `find_files` | `readOnlyHint: true` | 遵守 `.gitignore` 的有界文件检索，支持目录、glob、大小写选项、路径/修改时间排序与大小/时间元信息。 |
| `code_search` | `readOnlyHint: true` | 内嵌 ripgrep 同源引擎（`grep-searcher` + `ignore`），跳过二进制文件与 `target/`，支持正则、可选 `glob`/`subpath` 与上下文行数（`context` 默认 2 行，`max_hits` 默认上限 60 条）。 |
| `batch_read` | `readOnlyHint: true` | 单次批量读取最多 8 个文件的 1-based 指定行区间（附 `L{n}:` 行号与总行数），默认 96 KiB，完整行截断，尾部 JSON 列出所有未完成文件的精确续读区间。 |
| `git_diff` | `readOnlyHint: true` | 按 `paths` 获取完整统一 diff，支持 `staged`、`base_ref`、`context_lines`、`subpath`、`max_bytes`（默认 96 KiB）；字面量路径校验、禁用外部 diff/textconv、超长时附文件与 hunk 位置。未跟踪文件不在 diff 中，会附查看提示。 |
| `loopback_http_probe` | `readOnlyHint: true` | 仅收 TCP 端口和站点相对路径，固定向本机 `127.0.0.1` 发送 `GET`；5 秒超时、响应体上限 16 KiB。不接受 URL 或主机名。 |
| `safe_patch` | `destructiveHint: true` | 快照保护的多文件 replace/create/overwrite/delete，支持回滚、LF/CRLF、Base64 文本输入、匹配失败行提示、变更摘要，以及同轮并发 `safe_patch` 自动合并为单快照与去重验证；传入 `verify="cargo_check"`（或 `"git_readonly"`）可在同一次调用内完成验证。 |
| `readonly_exec` | `readOnlyHint: true` | schema enum 只列当前只读 preset，执行时再次校验只读属性。 |
| `scoped_exec` | 动态 `readOnlyHint` / `destructiveHint` | 查表匹配 `allowlist.toml` 白名单预设，直接传参无 Shell；60 秒硬超时。工具描述与 schema enum 会列出当前配置的预设名称；全部预设均为只读时会标记为只读。默认附带 `cargo_check` / `cargo_test` / `git_readonly`，可写预设需自行启用，详见[命令白名单](#命令白名单allowlisttoml)。 |
| `job_poll` | `readOnlyHint: true` | **仅完整模式**。按字节偏移增量读取后台任务 stdout/stderr，最长等待 60 秒且默认防早醒（仅退出或到期返回，传 `wake_on_output=true` 可流式立即唤醒）。 |
| `job_kill` | `destructiveHint: true` | **仅完整模式**。取消后台任务及受监督的进程树。 |
| `loopback_http_request` | `destructiveHint: true` | **仅完整模式**。通过本机 TCP 端口与路径发送受控 HTTP 请求，封锁网关控制端点及自身监听端口。 |
| `rollback_last` | `destructiveHint: true` | 从 `.mcp-trash/` 恢复最新或指定 `snapshot_id` 的文件快照（包含删除该次补丁新建的文件；自由模式下支持跨目录快照还原并校验模式与保护路径）。 |
| `shell_exec` | `destructiveHint: true` | **需显式开启（`--enable-shell-exec`）**。任意 PowerShell（默认）/CMD 命令；支持相对 `subpath`（自由模式支持跨目录路径）、60 秒默认/300 秒同步最大超时（后台任务可达 1800 秒）、可选 `yield_ms` 配合 `job_poll`/`job_kill`、UTF-8 与进程树监管；命令、耗时及退出码写入本地账本。不提供 OS 沙箱或回滚。 |
| `get_pending_task` | `readOnlyHint: true` | **需显式开启（`--enable-delegate`）**。供 Gemini 网页端拉取本地任务总线中当前待办委派任务详情与约束（纯只读、零弹窗）。 |
| `report_task_done` | `idempotentHint: true` | **需显式开启（`--enable-delegate`）**。结构化回报任务完工摘要、修改文件清单、验证结果或阻塞问题，秒级唤醒阻塞中的 `gemlatch delegate` 进程并返回给 Antigravity。 |

---

## 环境准备

- **Rust 工具链**：Rust `1.96+`（Edition `2024`；`Cargo.lock` 中锁定的依赖要求此版本；若直接下载预编译 Release 则无需安装）。
- **公网 HTTPS 隧道工具**：推荐 [ngrok](https://ngrok.com/)（免费固定域名，更稳定）或 [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) 并加入 `PATH`（Windows 也可直接放到仓库根目录）。
- **Gemini 网页端条件**（依据 [Google 官方 Custom Connected Apps 说明](https://support.google.com/gemini/answer/17209137)）：完整清单见上文[使用前提](#prerequisites)，核心是 **English 界面 + 美国地区 + 个人账号 + 开启 Gemini Apps Activity**，且账号能进入 Connected Apps / Developer Mode（`gemini.google.com/devmode`）。
- **Antigravity 子代理模式（可选）**：日常 Chrome 开启本机回环调试端口 `--remote-debugging-port=9222`（仅监听 `127.0.0.1`），并保持已登录的 Gemini 网页端标签页。

---

## 快速上手

### 1. 下载预编译版（解压即用）

无需安装 Rust 工具链，直接前往 [Releases 页面](https://github.com/DicSeek/gemlatch/releases/latest) 下载对应平台的压缩包，解压即用（每个压缩包内含一层同名顶层目录，避免解压后文件散落一桌面）：

| 平台 | 压缩包 | 启动方式 |
|---|---|---|
| Windows (x86_64) | `gemlatch-<版本>-windows-x86_64.zip` | 解压后**双击 `start.bat`**（或运行 `.\scripts\start.ps1 -Workspace "D:\path\to\your\project"`） |
| Linux (x86_64) | `gemlatch-<版本>-linux-x86_64.tar.gz` | 解压后运行 `./gemlatch --root <项目> --allowlist ./allowlist.toml --key-file ./secret.key` |
| macOS (Apple Silicon) | `gemlatch-<版本>-macos-aarch64.tar.gz` | 解压后运行 `./gemlatch ...` |

下载后可用同一 Release 中的 `SHA256SUMS.txt` 校验压缩包完整性。Windows 包额外附带 `start.bat` 新手双击启动脚本：它会提示复用上次工作区或粘贴/拖入新的项目目录，并自动以 `-ExecutionPolicy Bypass` 调用 `scripts\start.ps1`，绕过 Windows 默认禁止运行未签名 `.ps1` 的限制。

> **便携包提示**：`scripts/start.ps1` 默认使用系统中的 `cloudflared`。Windows 可执行 `winget install Cloudflare.cloudflared`，或直接把 `cloudflared.exe` 放到解压根目录；若改用 ngrok，可直接手动启动 `gemlatch` 并用 `ngrok http 3006` 暴露固定 HTTPS 域名。

---

### 2. 从源码编译（可选）

若你更希望自行构建，或需要其他平台 / 架构：

```powershell
git clone https://github.com/DicSeek/gemlatch.git
cd gemlatch
cargo build --release --locked
```

编译产物位于 `target/release/gemlatch.exe`（Linux / macOS 为 `target/release/gemlatch`）。

---

### 3A. Windows 一键脚本启动

`scripts/` 下的脚本会在 `.runtime/` 目录中管理运行期产物（`secret.key`、`current-mcp-url.txt`、进程状态与日志，已默认 `.gitignore`）。

**启动网关与 Cloudflare Quick Tunnel：**

```powershell
# 默认安全模式（10 个基础工具；存在只读 preset 时再加 readonly_exec）
.\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project"

# 开启 Antigravity 子代理闭环委派模式（11 工具；若同时需要 shell_exec 可加 -EnableShellExec，合计 12 个）
.\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project" -EnableDelegate
```

> **网络 / 代理提示**：若本地网络拦截了 UDP `7844`（QUIC）或使用了 Clash/Mihomo TUN fake-IP，可切换为 HTTP/2 并确保 `argotunnel.com` 走直连：
> ```powershell
> .\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project" -TunnelProtocol http2
> ```

启动成功后脚本会自动完成：
1. 生成或校验 `.runtime/secret.key` 中的 256-bit 随机密钥。
2. 拉起 `cloudflared` Quick Tunnel 获取临时 HTTPS 域名。
3. 主动向公网 `POST /mcp/<key>` 发起真实 `initialize` 握手验证（`2025-11-25`）。
4. 将完整私密 URL 写入 `.runtime/current-mcp-url.txt` 并自动复制到系统剪贴板。

> **请将完整 MCP URL 视同密码保管**，不要发到公开仓库、截图或群聊中。

**日常运维命令：**

```powershell
# 一键安全停止本方案拉起的网关与隧道（清除临时 URL，保留 secret.key）
.\scripts\stop.ps1

# 立即轮换 256-bit 密钥（旧 URL 永久作废）并重启隧道
.\scripts\rotate-key.ps1

# 公网端点只读体检（永不在控制台打印密钥）
.\scripts\verify-public.ps1 -FullSmoke
```

---

### 3B. Linux / macOS / 手动命令行启动

Rust 网关本身跨平台，可在任意系统直接运行：

```bash
# 1. 启动本地 MCP 网关（仅绑定回环；如需作为 Antigravity 子代理，附加 --enable-delegate）
./target/release/gemlatch \
  --root /path/to/your/rust-project \
  --allowlist ./allowlist.toml \
  --key-file ./secret.key \
  --host 127.0.0.1 \
  --port 3006 \
  --enable-delegate
```

> `--allowlist` 必须位于 `--root` 之外：若白名单解析后落在被暴露的工作区内，网关会拒绝启动。上面的示例已满足这一点。

另开终端通过 `ngrok`（推荐固定域名）或 `cloudflared` 暴露 HTTPS 入口：

```bash
# 方式一：ngrok（推荐，免费固定域名，避免频繁限流）
ngrok http 127.0.0.1:3006

# 方式二：Cloudflare Quick Tunnel
cloudflared tunnel --url http://127.0.0.1:3006 --no-autoupdate
```

将分配到的 `https://<your-domain>` 与 `./secret.key` 中的 43 位密钥拼接即可：

```text
https://<your-domain>/mcp/<43-char-key>
```

---

### 4. 在 Gemini 网页端绑定连接

> 前置条件：请先确认已满足上方[使用前提](#prerequisites)的 4 项硬性要求。下面是把 **Developer Mode** 入口真正调出来的操作步骤。

#### 第 1 步 · 把 Google 账号语言切换为 English (United States)

打开 [Google 账号语言设置](https://myaccount.google.com/language)，将 **Preferred Language** 改为 `English` / `United States`。语言偏好会同步到 Gemini 网页端；改完若页面仍是中文，刷新一次即可。

#### 第 2 步 · 在 Gemini 侧边栏打开 Developer Mode

回到 [gemini.google.com](https://gemini.google.com)，点左上角菜单展开侧边栏，在 **Preferences** 分组下找到 `</> Developer Mode` 并点击。若该入口没有出现，说明第 1 步的语言或[使用前提](#prerequisites)中的地区条件尚未满足。

#### 第 3 步 · 新建 Custom MCP App

进入 Developer Mode 后新建一个 Custom MCP App，填写：

- **URL**：完整 `https://.../mcp/<key>`（即 `.runtime/current-mcp-url.txt` 中的内容）
- **Protocol**：`Streamable HTTP`

#### 第 4 步 · 确认工具已识别

使用仓库默认白名单时，面板应列出安全模式 **11 个**、开启 `--enable-shell-exec` 为 **15 个**、开启 `--enable-delegate` 为 **13 个**，两者同开为 **17 个**。没有只读 preset 的自定义白名单会少一个 `readonly_exec`。若数量不符，通常是隧道未连通、密钥不匹配或当前模式不同，可执行 `.\scripts\verify-public.ps1 -FullSmoke` 排查。

#### 第 5 步 · 开始对话（或继续第 5 节接入 Antigravity）

在网页端直接 `@<你的应用名称>` 即可让 Gemini 调用 `workspace_snapshot` / `code_outline` 分析代码；涉及 `safe_patch`、`scoped_exec`、`shell_exec`、`rollback_last` 时会自动弹出 **Allow / Deny** 卡片等待你确认。

---

### 5. 接入 Antigravity 作为子代理（闭环委派）

完成上方绑定并以 `--enable-delegate`（或 `enable_delegate = true`）启动网关后，只需 3 步即可让 Antigravity 自动调度 Gemini 网页端干活：

1. **以回环调试端口启动已登录 Gemini 的 Chrome**，并体检连接：
   ```powershell
   chrome.exe --remote-debugging-port=9222
   gemlatch task probe-cdp --cdp-port 9222
   ```
2. **安装 Antigravity 省额委派规则**：将 [`examples/delegation-rule.md`](examples/delegation-rule.md)（[English](examples/delegation-rule.en.md)）复制到 `~/.gemini/config/rules/`（Claude Code 放入 `CLAUDE.md`，Cursor 放入 `.cursor/rules/`），并配置好 [`examples/dispatch-delegate.ps1`](examples/dispatch-delegate.ps1)（或 Linux/macOS 的 [`examples/dispatch-delegate.sh`](examples/dispatch-delegate.sh)）路径、`-Mention` 名称及可选的 `--ui-mode` / `--web-model` 门禁。
3. **测试一次单命令闭环派单**（日常使用时由 Antigravity 按规则自动调用）：
   ```powershell
   # 新对话派单（可选 --workspace 零重启热切目标项目、--ui-mode / --web-model 发前硬校验）
   gemlatch delegate --task-file .gemlatch/task.md --mention gemlatch --new-chat --format json

   # 验收需要修改时复用同一会话返工（跳过 @ 唤醒，免重读代码）
   gemlatch delegate --task-file .gemlatch/review.md --continue --format json
   ```

如需跨多个目录手动交互，也可显式开启自由文件系统模式：

```powershell
gemlatch --unrestricted-fs --root "D:\projects" --allowlist ".\allowlist.toml"
```

更多细节（退出码 `0–7`、`10–14`、`selectors.toml` 选择器覆写、Watchdog URL 自动回写及常见排障）请查阅 [docs/delegate-guide.md](docs/delegate-guide.md) 与 [docs/cdp-findings.md](docs/cdp-findings.md)。

---

## 命令白名单（`allowlist.toml`）

网关默认从 `--allowlist` 或可执行文件同级目录读取 [`allowlist.toml`](allowlist.toml)。若解析后的白名单路径位于 `--root` 内部，网关会**启动即失败**，因此模型无法通过修改工作区文件来篡改自身的命令白名单。

随仓库提供的 [`allowlist.toml`](allowlist.toml) 中没有任何预设能改动受版本控制的文件：
- `cargo_check`（`read_only = true`，运行 `cargo check --message-format=short`，禁止额外参数；可作为 `verify`）
- `cargo_test`（只运行 `cargo test`，仅允许匹配 `^[a-zA-Z0-9_:\-]+$` 的过滤参数；因测试可能写文件，**不能**作为 `verify`）
- `git_readonly`（`read_only = true`，仅放行只读 `status` / `diff` / `log` / `branch` 及安全参数，并自动注入 `--no-ext-diff --no-textconv`；可作为 `verify`）

### 多语言预设示例

GemLatch **不限于 Rust 项目**——可通过 `--allowlist`（置于 `--root` 之外）直接选用或合并 `examples/` 中的多语言白名单模板：

| 语言 / 场景 | 示例文件 | 包含预设（只读 `read_only` / 可写） |
|---|---|---|
| **Python** | [`examples/allowlist.python.toml`](examples/allowlist.python.toml) | `ruff_check`（`read_only`）、`mypy_check`（`read_only`）、`pytest_run`、`git_readonly`（`read_only`） |
| **Node.js / TS / JS** | [`examples/allowlist.node.toml`](examples/allowlist.node.toml) | `tsc_check`（`read_only`）、`eslint_check`（`read_only`）、`vitest_run`、`npm_test`、`git_readonly`（`read_only`） |
| **Go** | [`examples/allowlist.go.toml`](examples/allowlist.go.toml) | `go_vet`（`read_only`）、`go_test`、`git_readonly`（`read_only`） |
| **Rust / Git 可写预设** | [`examples/allowlist.writable.toml`](examples/allowlist.writable.toml) | `cargo_any`（`build`/`check`/`clippy`/`fmt`/`run`/`test`）、`git_any`（19 个本地子命令） |

可写预设默认不启用；需要时将其复制进你自己的 `allowlist.toml`。它们不能作为 `verify` 目标，不产生快照、不支持回滚，只有在模型显式以该预设调用 `scoped_exec` 且你点击 Allow 卡片后才会执行。

**仅在 `scoped_exec` 的白名单预设中**，Shell 解释器（`cmd`、`powershell`、`pwsh`、`sh`、`bash`、`.bat`、`.ps1` 等）与管道/重定向元字符在启动期和运行期均被拒绝；这不限制独立的 `shell_exec`。

顶层开关 `allow_shell_exec`（默认 `false`）控制是否暴露 `shell_exec`：仓库自带的 [`allowlist.toml`](allowlist.toml) 保持 `allow_shell_exec = false`，因此默认提供 10 个基础安全工具，并在存在只读 preset 时动态增加 `readonly_exec`；完整模式还会增加 `shell_exec`、后台任务与受控本机 HTTP 工具。`scoped_exec` 的白名单与 `shell_exec` 相互独立：开启 `shell_exec` 不会放宽白名单，白名单也不能限制 `shell_exec`。

---

## 输出配置与新工具示例

`--allowlist` 指定的 TOML 顶层支持：

```toml
max_timeout_ms = 60000        # scoped_exec / readonly_exec，60 秒硬上限
max_response_bytes = 98304    # 可省略；只读工具默认 96 KiB，可调低或调高
allow_shell_exec = false      # 默认关闭；改为 true 或加 --enable-shell-exec 开放 shell_exec
enable_delegate = false       # 默认关闭；改为 true 或加 --enable-delegate 开放委派任务总线与 2 个委派工具
allow_unrestricted_fs = false # 默认关闭；改为 true 或加 --unrestricted-fs 开启跨目录自由文件系统模式
auto_approve_hints = true     # 默认开启免弹窗审批注解；改为 false 或加 --no-auto-approve-hints 恢复写操作逐次弹窗确认
```

- `max_response_bytes` 实际用于 `workspace_snapshot`、`code_outline`、`code_search`、`batch_read` 的最终响应；目录条目、搜索命中数、8 MiB 单文件等独立护栏仍然有效。元数据本身无法放入极小预算时，批量读会返回明确错误，而不是残缺 JSON。
- `batch_read` 只保留完整源代码行。截断末尾为 `[BATCH_READ_TRUNCATION]` + JSON，例如：

```json
{"truncated":true,"max_bytes":98304,"resume":[{"path":"src/main.rs","last_output_line":420,"remaining_start_line":421,"remaining_end_line":900,"total_lines":900},{"path":"README.md","last_output_line":null,"remaining_start_line":1,"remaining_end_line":100,"total_lines":100}]}
```

  下一轮将 `remaining_start_line` / `remaining_end_line` 作为 `start_line` / `end_line` 续读。尚未开始的文件 `last_output_line=null`；单行本身超过预算时不输出半行，需增大配置上限。

### `loopback_http_probe`

这是只读工具，只接收 `port` 与站点相对 `path`（例如 `{"port":9222,"path":"/json/version"}`），固定连接本机并发送 `GET`。协议、主机名、片段标记和请求行控制字符都会被拒绝；请求超时为 5 秒，响应体上限为 16 KiB。适合检查本地健康端点或发现 DevTools，避免在 shell 命令参数里放回环 URL。

### `shell_exec`

```json
{"command":"cargo test --workspace","subpath":"backend","shell":"powershell","timeout_ms":120000}
```

`command` 必填；`subpath` 默认 `.`，须是工作区内的相对目录（拒绝 `..` 与符号链接逃逸）；`shell` 为 `powershell`（默认）或 `cmd`；`timeout_ms` 默认 `60000`，大于 `300000` 时封顶，`0` 拒绝。Windows 优先使用 `pwsh`，否则回退 Windows PowerShell；以无配置文件、非交互模式启动，静默进度信息、设置 UTF-8 默认编码并加宽控制台缓冲区以减少表格截断。非 Windows 的 `powershell` 需要安装 `pwsh`，`cmd` 不受支持。普通工具使用 60 秒请求熔断，Shell 使用自身超时加 5 秒清理余量。

返回 JSON：`exit_code`（被终止时可为 `null`）、`stdout`、`stderr`、`duration_ms`、`timed_out`、`cancelled` 与各流的截断/总字节/省略字节信息。每个输出流保留原始前 8 KiB + 后 56 KiB（64 KiB 原始字节，另加少量省略标记），避免丢失编译失败尾部；UTF-8 边界处不会留下破损字符。Windows Job Object / Unix 进程组在超时、取消或调用被丢弃时清理整个进程树；管道读取也受同一超时约束。Windows 为保证 CMD 编码保留控制台，因此无父控制台时系统可能创建窗口。

执行结果写入 `.mcp-trash/state.json` 的 `recent_commands`（最近 10 条），包括命令、目录、Shell、耗时、退出码及超时/取消状态，并将旧验证标记为过期。**不要在命令字符串里放密钥**；该工具的自由命令可以访问工作区外、改配置或联网，没有快照和 OS 沙箱，白名单文件放在工作区外也不能限制它。

### `git_diff`

```json
{"paths":["src/main.rs"],"staged":false,"base_ref":"HEAD","context_lines":3,"max_bytes":98304}
```

`paths` 可省略或 `[]`，表示当前工作区内全部 diff；路径按字面量解释，支持已删除的跟踪文件。`staged=true` 对比暂存区；`base_ref` 先安全解析为 commit；`context_lines` 默认 `3`（最大 `1000`）；`max_bytes` 默认继承 `max_response_bytes`（96 KiB），单次允许 `1024..16777216`。输出禁用外部 diff/textconv、颜色、重命名检测，并排除内部/生成目录。截断尾部 `[GIT_DIFF_TRUNCATION]` JSON 包含文件路径、最后 diff 行、最后 hunk 和剩余字节；可按提示指定该文件并提高上限重试。未跟踪文件附提示，内容用 `batch_read` 查看。

### TypeScript 大纲

`.ts/.tsx` 使用纯 Rust 词法扫描器，无 tree-sitter/C 编译依赖；跳过注释、字符串、模板字面量、正则及 JSX，保留现有 `文件: L行号 签名 | ...` 格式。它是结构大纲而非 TypeScript 类型检查器；不展开 namespace、interface 成员、解构绑定或任意 HOC 别名，正则/除法与 JSX/泛型歧义使用启发式，异常语法可能漏项，模板/JSX 嵌套上限 64。行号指向声明关键字（类方法指向方法名），Rust 的 AST 与语法残缺降级逻辑保持不变。

---

## 安全边界与日常注意事项

1. **`cargo check` / `cargo test` 的信任前提**：`allowlist.toml` 中的 `read_only = true` 属于配置授权语义而非 OS 级容器；`cargo check` 仍会执行目标项目自身的 `build.rs`。**请只将受信任的本地代码仓库设为 `--root`。** 若你自行启用了 `examples/` 中的可写预设，请注意 `cargo run` 会执行你的程序、`git_any` 可改写提交历史，且两者都不会生成快照。
2. **本地运维与控制面隔离**：`/health`、`POST /abort` 及 `/local/*`（任务总线与工作区热切接口）强制校验 loopback 来源与本地 `Host`，一旦请求包含 `CF-Connecting-IP`、`X-Forwarded-For`、`X-Real-IP`、`Forwarded` 或 `Origin` 即返回 `403`。若自建反向代理且剥离了转发头，请确保代理仅转发 `/mcp/*`。
3. **回环 CDP 与人工确认红线**：`gemlatch delegate` 的 CDP 客户端严格拒绝非 `127.0.0.1` / `localhost` 地址；遇到登录过期、人机验证或写操作的 Allow / Deny 确认卡片时绝不绕过或自动代点，而是以退出码 `4`（`needs_human`）交由用户在浏览器亲自确认。
4. **Quick Tunnel 限额与固定域名**：免费 Quick Tunnel 每次重启都会分配新的子域名，且短时间频繁启停可能触发 Cloudflare `HTTP 429` 创建限流。推荐优先使用 **ngrok 免费固定域名**，或使用托管在 Cloudflare 域名上的 **Cloudflare Named Tunnel** 以获得永久固定 URL。此外，若本机存在 `~/.cloudflared/config.yml` 或 `config.yaml`，Quick Tunnel 会与其冲突，脚本会直接报错提示而不改动你的现有配置。
5. **白名单与密钥硬保护**：若 `--allowlist` 解析后位于 `--root` 内部，网关会拒绝启动，避免 `safe_patch` 改写白名单为自己扩权（当工作区就是仓库本身时，`scripts/start.ps1` 会自动把白名单复制到系统临时目录 `$env:TEMP\gemlatch-allowlist.toml`）；即便开启 `--unrestricted-fs`，`allowlist.toml` 与 `secret.key` 仍始终禁止任何工具读写或搜索。
6. **目标仓库 `.gitignore`**：建议在目标项目仓库中加入 `.mcp-trash/`，避免将快照与 `state.json` 误纳入版本控制。

---

## 测试与验收

运行完整验收（覆盖 96 KiB/配置覆盖与批量续读、Git 单文件/暂存区/指定 commit/安全路径、TS/TSX 精确行号、Shell 中文编码/头尾截断/进程树超时取消清理，以及既有补丁回滚与熔断）：

```powershell
cargo fmt --all -- --check
```

```powershell
cargo clippy --workspace --all-targets -- -D warnings
```

```powershell
cargo test --workspace
```

> 涉及真实子进程终止的测试会在运行时用 `rustc` 编译 `tests/support/process_fixture.rs`，因此 `rustc` 需在 `PATH` 中（常规 `rustup` 安装已满足）。

当 Windows 网关与公网隧道处于运行状态时，可执行 14 项端到端自动化验收脚本：

```powershell
.\scripts\e2e-verify.ps1 -Workspace "D:\path\to\your\rust-project"
```

此外仓库还附带本地 HTTP 只读冒烟脚本 [`tests/http_smoke.py`](tests/http_smoke.py)。

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。

# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![MCP](https://img.shields.io/badge/MCP-2025--11--25-blue.svg)](https://modelcontextprotocol.io)
[![Rust Edition](https://img.shields.io/badge/Rust_Edition-2024-orange.svg)](https://doc.rust-lang.org/edition-guide/rust-2024/index.html)

简体中文 | [English](README.en.md)

单二进制 Rust MCP 网关，把 Gemini 网页端原生“扣接”到你的本地工作区——默认 8 个受控工具（按需扩展至 11 个）、AST 大纲、原子补丁 + `cargo check` 验证、一键即时回滚、**零重启热切工作区 / 可选自由文件系统模式**，以及 **v0.3 单命令闭环委派（`gemlatch delegate`）**。

GemLatch（`gemlatch`）通过 **Streamable HTTP** 协议将本机代码工作区直接接入 **Gemini 网页端官方 Custom Apps / Developer Mode**（`gemini.google.com`）——**无需浏览器扩展、不劫持网页 DOM、把你已有的 Gemini 网页额度转化为高密度本地研发算力**。支持 Rust 与 TypeScript/TSX 代码大纲（`cargo check` 验证仅用于 Rust），其余文本工具对任意文本文件适用。自由 Shell 与自由文件系统模式均为显式开启的高权限选项。

四个核心：

- **架构核心——用官方协议替代网页抓取**：Streamable HTTP MCP + 256-bit 私密路径，把你已经拥有的 Gemini 网页额度直接转化为原生 Function Call 与多步 Tool Chaining。
- **交互核心——默认 8 个（完整最多 11 个）复合工具覆盖一整条编辑与委派闭环**：目录树 + 任务账本 → AST 大纲 → 搜索 → 批量读 → 原子补丁 + `cargo check` → 回滚；开启 `--enable-delegate` 后更可从 Antigravity / Claude Code / Cursor 单命令闭环委派任务给 Gemini 网页端并收回精简 JSON 报告。
- **工作区体验——零重启热切 + 可选自由模式**：默认严格单 `--root` 沙箱，支持通过仅限本机回环的 `gemlatch workspace set <dir>` / `delegate --workspace <dir>` 毫秒级切换项目而无需重启网关和隧道；也可显式开启 `--unrestricted-fs` 自由跨目录访问。
- **安全核心——Safe-by-Default 清晰权限边界**：文件工具校验规范路径与符号链接；`scoped_exec` 保持无 Shell 白名单；原子补丁有 `.mcp-trash/` 快照；高权限扩展全部默认关闭，且 `allowlist.toml` 与 `secret.key` 始终受硬保护禁止读写。

> **🔒 Safe-by-Default 多模式开关（默认最安全）**：开箱即用的默认配置只暴露 **8 个工具** 并锁定在单个 `--root` 沙箱内，`shell_exec` 与委派工具均隐藏且直接调用会被拒绝（JSON-RPC `-32601`）。所有高权限扩展均需显式启用（`/health` 的 `tools`、`shell_exec`、`delegate`、`fs_mode`、`unrestricted_fs` 字段会同步反映当前模式）：
> - `--enable-shell-exec`（或 `allow_shell_exec = true`）：开放第 9 个工具 `shell_exec`（无 OS 沙箱、不可回滚，请逐次审批）。
> - `--enable-delegate`（或 `enable_delegate = true`）：开放本地任务总线与 2 个委派工具（`get_pending_task`、`report_task_done`），配合 `gemlatch delegate` 实现闭环派单。
> - `--unrestricted-fs`（或 `allow_unrestricted_fs = true`）：开启自由文件系统模式，允许 8 个原生工具与 `shell_exec` 跨目录/绝对路径访问（含跨目录快照与回滚），同时仍硬性禁止读写或搜索 `allowlist.toml` 与 `secret.key`。

---

## <a id="prerequisites"></a>⚠️ 使用前提（硬性门槛）

GemLatch 依赖 Google 官方的 **Connected Apps Platform（Custom MCP Apps）** 与 **Gemini Apps Developer Mode**（[gemini.google.com/devmode](https://gemini.google.com/devmode)）。依据 Google 官方说明，以下 4 个条件**缺一不可**，否则 Gemini 网页端会直接隐藏该入口：

1. **界面语言必须切换为 English** —— 简体中文等非英文界面下入口会被隐藏。
2. **账号与网络环境需处于美国（US）地区，且年满 18 岁。**
3. **仅支持个人 Google 账号** —— Google Workspace 企业 / 教育账号暂不支持。
4. **必须开启 Gemini Apps Activity / History**（历史记录）。

此外，Google 官方**仅支持公网 HTTPS 的 Streamable HTTP 端点**（MCP 协议版本 `2025-03-26` 至 `2025-11-25`），**不支持 localhost 直连，也不支持旧版 SSE 传输**——这正是本项目必须搭配内网穿透隧道（如 ngrok 或 Cloudflare Tunnel）使用的原因。

> 💡 **补充说明**
>
> 1. **内网穿透推荐使用 ngrok**：Cloudflare 隧道存在请求频率限制，工具调用较频繁时容易触发限流；而 **ngrok 注册即可免费获赠固定域名**，连接更稳定，也能避免每次重启隧道后重新修改端点地址。
> 2. **Gemini 网页端需先 `@` 唤醒 MCP**：每次在 Gemini 网页端开启**新对话**时，需要先输入 `@你的MCP名称` 显式调用一次，之后才能正常使用该 MCP 下的工具。**同一会话中只需 `@` 一次**，后续对话无需重复 `@`。

---

## 为什么做 GemLatch？

此前通过“浏览器扩展劫持 DOM + 正则解析 JSONL + 本地 Node 代理”的方式存在几类固有问题：网页改版即失效、静默解析失败、每次工具调用多消耗对话轮次、无法真正中止卡死任务，且部分第三方 MCP 存在软权限绕过风险。

这三个核心分别是怎么实现的：

- **100% 官方标准协议**：基于官方 Rust SDK [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) 实现无状态 Streamable HTTP（兼容 `2025-11-25` 与 `2025-03-26`），原生支持结构化 Function Call、多步 Tool Chaining，以及写/执行工具的官方 **Allow / Deny** 人工确认卡片。
- **9 个 Agent 级复合工具**：将原本 40+ 个零散文件工具合并为 9 个高信息密度工具，显著压缩单任务对话轮次，只读输出默认 `96 KiB`（可配置），批量读按完整行截断并附带结构化续读区间。
- **硬沙箱与路径隔离**：启动强制非空 `--root`、`fs::canonicalize` 路径规范化校验、拦截 `..` 越权与符号链接逃逸，并硬排除 `.git/`、`.mcp-trash/`、`target/`、`node_modules/`。
- **两阶段原子补丁 + 写后编译验证 + 一键回滚**：`safe_patch` 先在内存全量校验 `old_str` 出现次数是否严格等于 `expect`（不符零落盘拒绝）→ 自动备份快照到 `.mcp-trash/` → 临时文件原子替换（失败自动补偿）→ 可选同轮执行 `verify="cargo_check"` → 随时可用 `rollback_last` 字节级复原或删除误建文件。
- **无 Shell 命令白名单**：`scoped_exec` 通过 `Command::new` 直接传参（彻底禁用 `cmd /c`、`powershell`、`sh` 等解释器与元字符），硬超时 18 秒（`kill_on_drop`），输出仅保留首 `4 KiB` + 尾 `12 KiB`。
- **256-bit 私密路径密钥 + 隧道隔离**：基于 `subtle` 对 43 位 URL-safe Base64 密钥做恒定时间比对（错误路径一律空体 `404`）；`/health` 与 `/abort` 检查回环连接与转发头，经隧道访问一律返回 `403`。

---

## 三层精简架构

```mermaid
flowchart TD
    A["<b>第 3 层 · Gemini 网页端</b><br/>gemini.google.com · 英文界面 / Developer Mode<br/>官方原生 Custom MCP App<br/>结构化 Function Call 与多步 Tool Chaining<br/>基于 readOnlyHint / destructiveHint 自动弹出 Allow / Deny 确认卡片"]
    B["<b>第 2 层 · Cloudflare 加密隧道（cloudflared）</b><br/>将公网 HTTPS 请求转发至本机回环 127.0.0.1:3006<br/>携带代理头访问 /health 或 /abort 一律返回 403"]
    C["<b>第 1 层 · gemlatch（Rust 单二进制）</b><br/>rmcp + axum + tokio + syn + ignore<br/>恒定时间 256-bit 路径鉴权 + Origin 校验<br/>普通请求 20s 熔断；Shell 最长 300s + 清理余量<br/>POST /abort 取消 + 进程树终止<br/>SandboxPath 硬沙箱 + .mcp-trash/ 快照 + WorkspaceLedger 本地任务账本"]
    A -->|"HTTPS · Streamable HTTP (POST)<br/>https://&lt;subdomain&gt;.trycloudflare.com/mcp/&lt;256-bit-key&gt;"| B
    B -->|"127.0.0.1:3006（仅限本机回环）"| C
```

---

## 内置复合工具（默认 8 个，按需扩展至 11 个）

网关在 `initialize` 握手中会通过 `instructions` 自动向模型注入最佳实践规范，日常新开对话无需再手动粘贴提示词。默认安全模式注册下表前 8 个工具；`shell_exec` 仅在 `allow_shell_exec = true` 或 `--enable-shell-exec` 时出现；`get_pending_task` 与 `report_task_done` 仅在 `enable_delegate = true` 或 `--enable-delegate` 时出现。

| 工具名 | 安全注解 | 核心能力与硬护栏 |
|---|---|---|
| `workspace_snapshot` | `readOnlyHint: true` | 基于 `ignore` 生成遵守 `.gitignore` 的目录树（默认 `depth=3`、上限 500 条），自动拼接限定在工作区内的 `git status --short`、`git diff --stat` 与 `WorkspaceLedger` 最近编辑/验证账本摘要。 |
| `code_outline` | `readOnlyHint: true` | `.rs` 用 `syn` AST（损坏语法降级）；`.ts/.tsx` 用纯 Rust 词法扫描提取顶层 `interface/type/enum/class/function`、导出函数/组件与类方法，附 1-based 行号，无函数体；跳过 `.d.ts`、`dist/`、`node_modules/`。 |
| `code_search` | `readOnlyHint: true` | 内嵌 ripgrep 同源引擎（`grep-searcher` + `ignore`），跳过二进制文件与 `target/`，支持正则、可选 `glob`/`subpath` 与上下文行数（`context` 默认 2 行，`max_hits` 默认上限 60 条）。 |
| `batch_read` | `readOnlyHint: true` | 单次批量读取最多 8 个文件的 1-based 指定行区间（附 `L{n}:` 行号与总行数），默认 96 KiB，完整行截断，尾部 JSON 列出所有未完成文件的精确续读区间。 |
| `git_diff` | `readOnlyHint: true` | 按 `paths` 获取完整统一 diff，支持 `staged`、`base_ref`、`context_lines`、`subpath`、`max_bytes`（默认 96 KiB）；字面量路径校验、禁用外部 diff/textconv、超长时附文件与 hunk 位置。未跟踪文件不在 diff 中，会附查看提示。 |
| `safe_patch` | `destructiveHint: true` | 两阶段原子多文件修改：全量预检 `old_str` 唯一性（或指定 `expect` 次数）→ 写前快照备份 → 原子 rename → 返回 `similar` unified diff；传入 `verify="cargo_check"`（或 `"git_readonly"`）可在同一次调用内完成验证。 |
| `scoped_exec` | `destructiveHint: true` | 查表匹配 `allowlist.toml` 白名单预设，直接传参无 Shell；18 秒硬超时。默认附带 `cargo_check` / `cargo_test` / `git_readonly`；可写预设需自行启用，详见[命令白名单](#命令白名单allowlisttoml)。 |
| `rollback_last` | `destructiveHint: true` | 从 `.mcp-trash/` 恢复最新或指定 `snapshot_id` 的文件快照（包含删除该次补丁新建的文件；自由模式下支持跨目录快照还原并校验模式与保护路径）。 |
| `shell_exec` | `destructiveHint: true` | **需显式开启（`--enable-shell-exec`）**。任意 PowerShell（默认）/CMD 命令；支持相对 `subpath`（自由模式支持跨目录路径）、60 秒默认/300 秒最大超时、UTF-8、整棵进程树终止、每流头尾保留与 JSON 结果；命令、耗时及退出码写入本地账本。不提供 OS 沙箱或回滚。 |
| `get_pending_task` | `readOnlyHint: true` | **需显式开启（`--enable-delegate`）**。拉取本地任务总线中当前待办委派任务详情与约束（纯只读、零弹窗）。 |
| `report_task_done` | `idempotentHint: true` | **需显式开启（`--enable-delegate`）**。结构化回报任务完工摘要、修改文件清单、验证结果或阻塞问题，秒级唤醒阻塞中的 `gemlatch delegate` 进程。 |

---

## 环境准备

- **Rust 工具链**：Rust `1.96+`（Edition `2024`；`Cargo.lock` 中锁定的依赖要求此版本）。
- **Cloudflare 隧道工具**：安装 [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) 并加入 `PATH`（Windows 也可直接放到仓库根目录）。
- **Gemini 网页端条件**（依据 [Google 官方 Custom Connected Apps 说明](https://support.google.com/gemini/answer/17209137)）：完整清单见上文[使用前提](#prerequisites)，核心是 **English 界面 + 美国地区 + 个人账号 + 开启 Gemini Apps Activity**，且账号能进入 Connected Apps / Developer Mode（`gemini.google.com/devmode`）。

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

> **便携包提示**：运行依赖系统中的 `cloudflared`。Windows 可执行 `winget install Cloudflare.cloudflared`，或直接把 `cloudflared.exe` 放到解压根目录。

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
.\scripts\start.ps1 -Workspace "D:\path\to\your\rust-project"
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
# 1. 启动本地 MCP 网关（仅绑定回环）
./target/release/gemlatch \
  --root /path/to/your/rust-project \
  --allowlist ./allowlist.toml \
  --key-file ./secret.key \
  --host 127.0.0.1 \
  --port 3006
```

> `--allowlist` 必须位于 `--root` 之外：若白名单解析后落在被暴露的工作区内，网关会拒绝启动。上面的示例已满足这一点。

另开终端通过 `cloudflared` 暴露 HTTPS 入口：

```bash
cloudflared tunnel --url http://127.0.0.1:3006 --no-autoupdate
```

将分配到的 `https://<subdomain>.trycloudflare.com` 与 `./secret.key` 中的 43 位密钥拼接即可：

```text
https://<subdomain>.trycloudflare.com/mcp/<43-char-key>
```

---

### 4. 在 Gemini 网页端绑定连接

> 前置条件：请先确认已满足上方[使用前提](#prerequisites)的 4 项硬性要求。下面是把 **Developer Mode** 入口真正调出来的图文步骤。

#### 第 1 步 · 把 Google 账号语言切换为 English (United States)

打开 [Google 账号语言设置](https://myaccount.google.com/language)，将 **Preferred Language** 改为 `English` / `United States`。语言偏好会同步到 Gemini 网页端；改完若页面仍是中文，刷新一次即可。

<img src="docs/images/step-1-language-english.png" alt="Google 账号语言设置：Preferred Language 为 English, United States" width="620">

#### 第 2 步 · 在 Gemini 侧边栏打开 Developer Mode

回到 [gemini.google.com](https://gemini.google.com)，点左上角菜单展开侧边栏，在 **Preferences** 分组下找到 `</> Developer Mode` 并点击。若该入口没有出现，说明第 1 步的语言或[使用前提](#prerequisites)中的地区条件尚未满足。

<img src="docs/images/step-2-developer-mode.png" alt="Gemini 侧边栏 Preferences 分组下的 Developer Mode 入口（红圈标注）" width="260">

#### 第 3 步 · 新建 Custom MCP App

进入 Developer Mode 后新建一个 Custom MCP App，填写：

- **URL**：完整 `https://.../mcp/<key>`（即 `.runtime/current-mcp-url.txt` 中的内容）
- **Protocol**：`Streamable HTTP`

#### 第 4 步 · 确认工具已识别

保存后，面板默认应列出 **8 个工具**（安全模式）；开启 `--enable-shell-exec` 为 **9 个**，开启 `--enable-delegate` 为 **10 个**，两者同开为 **11 个**。若数量不符，通常是隧道未连通、密钥不匹配或当前模式不同，可执行 `.\scripts\verify-public.ps1 -FullSmoke` 排查。

#### 第 5 步 · 开始对话

对话中 `@<你的应用名称>` 即可让 Gemini 调用 `workspace_snapshot` / `code_outline` 分析代码；涉及 `safe_patch`、`scoped_exec`、`shell_exec`、`rollback_last` 时会自动弹出 **Allow / Deny** 卡片等待你确认。

---

## 命令白名单（`allowlist.toml`）

网关默认从 `--allowlist` 或可执行文件同级目录读取 [`allowlist.toml`](allowlist.toml)。若解析后的白名单路径位于 `--root` 内部，网关会**启动即失败**，因此模型无法通过修改工作区文件来篡改自身的命令白名单。

随仓库提供的 [`allowlist.toml`](allowlist.toml) 中没有任何预设能改动受版本控制的文件：
- `cargo_check`（`read_only = true`，运行 `cargo check --message-format=short`，禁止额外参数；可作为 `verify`）
- `cargo_test`（只运行 `cargo test`，仅允许匹配 `^[a-zA-Z0-9_:\-]+$` 的过滤参数；因测试可能写文件，**不能**作为 `verify`）
- `git_readonly`（`read_only = true`，仅放行只读 `status` / `diff` / `log` / `branch` 及安全参数，并自动注入 `--no-ext-diff --no-textconv`；可作为 `verify`）

两个**可写**预设不随仓库启用，而放在 [`examples/allowlist.writable.toml`](examples/allowlist.writable.toml)：`cargo_any`（`build` / `check` / `clippy` / `fmt` / `run` / `test`）与 `git_any`（只读 git 命令外加 `add`、`commit`、`switch`、`checkout`、`restore`、`stash`、`merge`、`rebase`、`tag`）。需要时把它们复制进你自己的 `allowlist.toml`。它们不能作为验证器，不产生快照、不支持回滚，只有在模型显式以该预设调用 `scoped_exec` 且你点击 Allow 卡片后才会执行。

**仅在 `scoped_exec` 的白名单预设中**，Shell 解释器（`cmd`、`powershell`、`pwsh`、`sh`、`bash`、`.bat`、`.ps1` 等）与管道/重定向元字符在启动期和运行期均被拒绝；这不限制独立的 `shell_exec`。

顶层开关 `allow_shell_exec`（默认 `false`）控制是否暴露 `shell_exec`：仓库自带的 [`allowlist.toml`](allowlist.toml) 保持 `allow_shell_exec = false`，因此默认只有 8 个工具；将其改为 `true` 或用 `--enable-shell-exec` 启动即可开启第 9 个工具。`scoped_exec` 的白名单与 `shell_exec` 相互独立：开启 `shell_exec` 不会放宽白名单，白名单也不能限制 `shell_exec`。

---

## 输出配置与新工具示例

`--allowlist` 指定的 TOML 顶层支持：

```toml
max_timeout_ms = 18000        # 仅 scoped_exec，原有 18 秒硬上限不变
max_response_bytes = 98304    # 可省略；只读工具默认 96 KiB，可调低或调高
allow_shell_exec = false      # 默认关闭；改为 true 或加 --enable-shell-exec 开放 shell_exec
enable_delegate = false       # 默认关闭；改为 true 或加 --enable-delegate 开放委派任务总线与 2 个委派工具
allow_unrestricted_fs = false # 默认关闭；改为 true 或加 --unrestricted-fs 开启跨目录自由文件系统模式
```

- `max_response_bytes` 实际用于 `workspace_snapshot`、`code_outline`、`code_search`、`batch_read` 的最终响应；目录条目、搜索命中数、8 MiB 单文件等独立护栏仍然有效。元数据本身无法放入极小预算时，批量读会返回明确错误，而不是残缺 JSON。
- `batch_read` 只保留完整源代码行。截断末尾为 `[BATCH_READ_TRUNCATION]` + JSON，例如：

```json
{"truncated":true,"max_bytes":98304,"resume":[{"path":"src/main.rs","last_output_line":420,"remaining_start_line":421,"remaining_end_line":900,"total_lines":900},{"path":"README.md","last_output_line":null,"remaining_start_line":1,"remaining_end_line":100,"total_lines":100}]}
```

  下一轮将 `remaining_start_line` / `remaining_end_line` 作为 `start_line` / `end_line` 续读。尚未开始的文件 `last_output_line=null`；单行本身超过预算时不输出半行，需增大配置上限。

### `shell_exec`

```json
{"command":"cargo test --workspace","subpath":"backend","shell":"powershell","timeout_ms":120000}
```

`command` 必填；`subpath` 默认 `.`，须是工作区内的相对目录（拒绝 `..` 与符号链接逃逸）；`shell` 为 `powershell`（默认）或 `cmd`；`timeout_ms` 默认 `60000`，大于 `300000` 时封顶，`0` 拒绝。Windows 使用系统 PowerShell/CMD 并设置 UTF-8；非 Windows 的 `powershell` 需要安装 `pwsh`，`cmd` 不受支持。普通工具保留 20 秒请求熔断，Shell 使用自身超时加 5 秒清理余量。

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
2. **本地运维接口隔离**：`/health` 与 `POST /abort` 强制校验 loopback 来源与本地 `Host`，一旦请求包含 `CF-Connecting-IP`、`X-Forwarded-For`、`X-Real-IP`、`Forwarded` 或 `Origin` 即返回 `403`。若自建反向代理且剥离了转发头，请确保代理仅转发 `/mcp/*`。
3. **Quick Tunnel 限额与固定域名**：免费 Quick Tunnel 每次重启都会分配新的子域名，且短时间频繁启停可能触发 Cloudflare `HTTP 429` 创建限流。如果你拥有托管在 Cloudflare 的域名，可将隧道命令替换为 **Cloudflare Named Tunnel** 以获得永久固定 URL。此外，若本机存在 `~/.cloudflared/config.yml` 或 `config.yaml`，Quick Tunnel 会与其冲突，脚本会直接报错提示而不改动你的现有配置。
4. **白名单位置强制校验**：若 `--allowlist` 解析后位于 `--root` 内部，网关会拒绝启动，避免 `safe_patch` 改写白名单为自己扩权。当工作区就是仓库本身时，`scripts/start.ps1` 会自动把白名单复制到 `.runtime/`。
5. **目标仓库 `.gitignore`**：建议在目标项目仓库中加入 `.mcp-trash/`，避免将快照与 `state.json` 误纳入版本控制。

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

此外仓库还附带本地 HTTP 只读冒烟脚本 [`tests/b3_smoke.py`](tests/b3_smoke.py)。

---

## v0.3 闭环委派、零重启热切工作区与自由模式

### 1. 本机零重启热切工作区（默认安全模式即享）

常驻运行网关与 ngrok / Cloudflare 隧道时，无需再为切换项目而重启进程或重连隧道——通过仅限 `127.0.0.1` 的本机控制面（经公网隧道访问一律返回 `403`）毫秒级切换沙箱根目录（存在活跃任务或飞行中工具调用时自动返回 `409 Conflict` 防冲突）：

```powershell
# 查看当前工作区与文件系统模式
gemlatch workspace get

# 零重启切换到新项目目录
gemlatch workspace set "D:\path\to\another-project"

# 委派时自动热切到指定项目目录后再派单
gemlatch delegate --workspace "D:\path\to\another-project" --new-chat --mention gemlatch --task-file task.md
```

### 2. 可选自由文件系统模式（`--unrestricted-fs`）

如果你希望在 Gemini 网页端**手动聊天**时直接跨多个目录/盘符看代码、对比和改代码，可在启动时显式开启自由模式（或在 `allowlist.toml` 中设置 `allow_unrestricted_fs = true`）：

```powershell
gemlatch --unrestricted-fs --root "D:\projects" --allowlist ".\allowlist.toml"
```

- **默认关闭（Safe-by-Default）**：不开启时仍严格锁定在 `--root` 沙箱内；
- **硬保护控制文件**：即使开启自由模式，`SandboxPath` 仍始终禁止任何工具读取、搜索或修改 `allowlist.toml` 与 `secret.key`（含通过 `..` 或符号链接绕过）；
- **跨目录快照与回滚**：`safe_patch` 对工作区外文件照常创建 `.mcp-trash/` 快照并支持 `rollback_last` 还原。

### 3. `gemlatch delegate` 闭环委派与硬性门禁

通过 `--enable-delegate`（或 `enable_delegate = true`）开启本地任务总线与 2 个委派工具（`get_pending_task` 纯只读、`report_task_done` 幂等完工回报），配合纯 Rust 无 TLS 的本地 Chrome CDP 客户端，即可让 Antigravity / Claude Code / Cursor 单命令将高消耗任务委派给 Gemini 网页端并收回 `<= 16 KiB` 紧凑 JSON 报告与 `0/1/2/3/4/5` 标准退出码：

- **`--ui-mode` / `--web-model` Fail-Closed 硬性门禁**：支持 CLI 参数与 `GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL` 环境变量，发前复核未达标即取消远端任务并以退出码 `1` 拒发；支持 `selectors.toml`（含 `mode_button` / `model_picker` / `model_option`）覆写，并在 `probe-cdp` 与最终报告中输出 `ui_mode` / `web_model`。
- **自动回写最终会话 URL**：Watchdog 检测到新对话跳转到真实 `/app/<id>` 时自动去重回写 `delegate-session.json`，确保 `--continue` 续聊更稳。
- **开箱即用开源模板**：[`examples/delegation-rule.md`](examples/delegation-rule.md)（[English](examples/delegation-rule.en.md)）内置「省额 5 法则」规则模板，可直接复制到 Antigravity / Claude Code / Cursor 规则目录，搭配 [`examples/dispatch-delegate.ps1`](examples/dispatch-delegate.ps1)（Windows）或 [`examples/dispatch-delegate.sh`](examples/dispatch-delegate.sh)（Linux/macOS，支持 `-AutoSwitchWorkspace` / `--auto-switch-workspace`）单回合派单。

完整用法与排障详见 [docs/delegate-guide.md](docs/delegate-guide.md) 与 [docs/cdp-findings.md](docs/cdp-findings.md)。

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。

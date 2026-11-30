# GemLatch

[![CI](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml/badge.svg)](https://github.com/DicSeek/gemlatch/actions/workflows/ci.yml)
[![Latest Release](https://img.shields.io/github/v/release/DicSeek/gemlatch?sort=semver)](https://github.com/DicSeek/gemlatch/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![MCP](https://img.shields.io/badge/MCP-2025--11--25-blue.svg)](https://modelcontextprotocol.io)
[![Rust Edition](https://img.shields.io/badge/Rust_Edition-2024-orange.svg)](https://doc.rust-lang.org/edition-guide/rust-2024/index.html)

简体中文 | [English](README.en.md)

单二进制 Rust MCP 网关，把 Gemini 网页端原生“扣接”到你的本地工作区——7 个 Agent 级复合工具、AST 大纲、原子补丁 + `cargo check` 验证、一键即时回滚。

GemLatch（`gemlatch`）通过 **Streamable HTTP** 协议将本机受沙箱隔离的代码工作区直接接入 **Gemini 网页端官方 Custom Apps / Developer Mode**（`gemini.google.com`）——**无需浏览器扩展、不劫持网页 DOM、不消耗其他 IDE/CLI Agent 额度**。主要面向 Rust 项目（AST 大纲与 `cargo check` 验证是 Rust 专属），其余工具对任意文本文件同样适用。

三个核心：

- **架构核心——用官方协议替代网页抓取**：Streamable HTTP MCP + 256-bit 私密路径，把你已经拥有的 Gemini 网页额度直接转化为原生 Function Call 与多步 Tool Chaining。
- **交互核心——7 个复合工具覆盖一整条编辑闭环**：目录树 + 任务账本 → AST 大纲 → 搜索 → 批量读 → 原子补丁 + `cargo check` → 回滚。一个任务通常只需几轮对话，而不是几十轮。
- **安全核心——沙箱下沉到进程内部**：路径 `canonicalize`、彻底禁用 Shell、唯一匹配才落盘的原子写入、`.mcp-trash/` 快照兜底——模型就算跑偏也出不了工作区，改错了也能用 `rollback_last` 复原。

---

## <a id="prerequisites"></a>⚠️ 使用前提（硬性门槛）

GemLatch 依赖 Google 官方的 **Connected Apps Platform（Custom MCP Apps）** 与 **Gemini Apps Developer Mode**（[gemini.google.com/devmode](https://gemini.google.com/devmode)）。依据 Google 官方说明，以下 4 个条件**缺一不可**，否则 Gemini 网页端会直接隐藏该入口：

1. **界面语言必须切换为 English** —— 简体中文等非英文界面下入口会被隐藏。
2. **账号与网络环境需处于美国（US）地区，且年满 18 岁。**
3. **仅支持个人 Google 账号** —— Google Workspace 企业 / 教育账号暂不支持。
4. **必须开启 Gemini Apps Activity / History**（历史记录）。

此外，Google 官方**仅支持公网 HTTPS 的 Streamable HTTP 端点**（MCP 协议版本 `2025-03-26` 至 `2025-11-25`），**不支持 localhost 直连，也不支持旧版 SSE 传输**——这正是本项目必须搭配 Cloudflare 隧道使用的原因。

---

## 为什么做 GemLatch？

此前通过“浏览器扩展劫持 DOM + 正则解析 JSONL + 本地 Node 代理”的方式存在几类固有问题：网页改版即失效、静默解析失败、每次工具调用多消耗对话轮次、无法真正中止卡死任务，且部分第三方 MCP 存在软权限绕过风险。

这三个核心分别是怎么实现的：

- **100% 官方标准协议**：基于官方 Rust SDK [`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) 实现无状态 Streamable HTTP（兼容 `2025-11-25` 与 `2025-03-26`），原生支持结构化 Function Call、多步 Tool Chaining，以及写/执行工具的官方 **Allow / Deny** 人工确认卡片。
- **7 个 Agent 级复合工具**：将原本 40+ 个零散文件工具合并为 7 个高信息密度工具，显著压缩单任务对话轮次，统一执行 `32 KiB` UTF-8 边界安全截断。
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
    C["<b>第 1 层 · gemlatch（Rust 单二进制）</b><br/>rmcp + axum + tokio + syn + ignore<br/>恒定时间 256-bit 路径鉴权 + Origin 校验<br/>20s 请求硬超时熔断 + POST /abort 急停取消令牌<br/>SandboxPath 硬沙箱 + .mcp-trash/ 快照 + WorkspaceLedger 本地任务账本"]
    A -->|"HTTPS · Streamable HTTP (POST)<br/>https://&lt;subdomain&gt;.trycloudflare.com/mcp/&lt;256-bit-key&gt;"| B
    B -->|"127.0.0.1:3006（仅限本机回环）"| C
```

---

## 7 个内置复合工具

网关在 `initialize` 握手中会通过 `instructions` 自动向模型注入最佳实践规范，日常新开对话无需再手动粘贴提示词。

| 工具名 | 安全注解 | 核心能力与硬护栏 |
|---|---|---|
| `workspace_snapshot` | `readOnlyHint: true` | 基于 `ignore` 生成遵守 `.gitignore` 的目录树（默认 `depth=3`、上限 500 条），自动拼接限定在工作区内的 `git status --short`、`git diff --stat` 与 `WorkspaceLedger` 最近编辑/验证账本摘要。 |
| `code_outline` | `readOnlyHint: true` | 使用 `syn` 解析 `.rs` AST（语法残缺文件自动正则降级），一次性提取 `mod/struct/enum/trait/impl/fn` 签名与行号，不含函数体，极省上下文。 |
| `code_search` | `readOnlyHint: true` | 内嵌 ripgrep 同源引擎（`grep-searcher` + `ignore`），跳过二进制文件与 `target/`，支持正则、可选 `glob`/`subpath` 与上下文行数（`context` 默认 2 行，`max_hits` 默认上限 60 条）。 |
| `batch_read` | `readOnlyHint: true` | 单次批量读取最多 8 个文件的 1-based 指定行区间（附 `L{n}:` 行号与总行数），输出在 32 KiB UTF-8 字符边界安全截断。 |
| `safe_patch` | `destructiveHint: true` | 两阶段原子多文件修改：全量预检 `old_str` 唯一性（或指定 `expect` 次数）→ 写前快照备份 → 原子 rename → 返回 `similar` unified diff；传入 `verify="cargo_check"`（或 `"git_readonly"`）可在同一次调用内完成验证。 |
| `scoped_exec` | `destructiveHint: true` | 查表匹配 `allowlist.toml` 白名单预设，直接传参无 Shell；18 秒硬超时。默认附带 `cargo_check` / `cargo_test` / `git_readonly`；可写预设需自行启用，详见[命令白名单](#命令白名单allowlisttoml)。 |
| `rollback_last` | `destructiveHint: true` | 从 `.mcp-trash/` 恢复最新或指定 `snapshot_id` 的文件快照（包含删除该次补丁新建的文件）。 |

---

## 环境准备

- **Rust 工具链**：Rust `1.96+`（Edition `2024`；`Cargo.lock` 中锁定的依赖要求此版本）。
- **Cloudflare 隧道工具**：安装 [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) 并加入 `PATH`（Windows 也可直接放到仓库根目录）。
- **Gemini 网页端条件**（依据 [Google 官方 Custom Connected Apps 说明](https://support.google.com/gemini/answer/17209137)）：完整清单见上文[使用前提](#prerequisites)，核心是 **English 界面 + 美国地区 + 个人账号 + 开启 Gemini Apps Activity**，且账号能进入 Connected Apps / Developer Mode（`gemini.google.com/devmode`）。

---

## 快速上手

> **也可直接前往 [Releases 页面](https://github.com/DicSeek/gemlatch/releases/latest) 下载预编译二进制**（Windows / Linux / macOS，免装 Rust 工具链）。

### 1. 编译发布版二进制

```powershell
git clone https://github.com/DicSeek/gemlatch.git
cd gemlatch
cargo build --release --locked
```

编译产物位于 `target/release/gemlatch.exe`（Linux / macOS 为 `target/release/gemlatch`）。

---

### 2A. Windows 一键脚本启动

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

### 2B. Linux / macOS / 手动命令行启动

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

### 3. 在 Gemini 网页端绑定连接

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

保存后，面板应列出全部 **7 个工具**。若少于 7 个，通常是隧道未连通或密钥不匹配，可执行 `.\scripts\verify-public.ps1 -FullSmoke` 排查。

#### 第 5 步 · 开始对话

对话中 `@<你的应用名称>` 即可让 Gemini 调用 `workspace_snapshot` / `code_outline` 分析代码；涉及 `safe_patch`、`scoped_exec`、`rollback_last` 时会自动弹出 **Allow / Deny** 卡片等待你确认。

---

## 命令白名单（`allowlist.toml`）

网关默认从 `--allowlist` 或可执行文件同级目录读取 [`allowlist.toml`](allowlist.toml)。若解析后的白名单路径位于 `--root` 内部，网关会**启动即失败**，因此模型无法通过修改工作区文件来篡改自身的命令白名单。

随仓库提供的 [`allowlist.toml`](allowlist.toml) 中没有任何预设能改动受版本控制的文件：
- `cargo_check`（`read_only = true`，运行 `cargo check --message-format=short`，禁止额外参数；可作为 `verify`）
- `cargo_test`（只运行 `cargo test`，仅允许匹配 `^[a-zA-Z0-9_:\-]+$` 的过滤参数；因测试可能写文件，**不能**作为 `verify`）
- `git_readonly`（`read_only = true`，仅放行只读 `status` / `diff` / `log` / `branch` 及安全参数，并自动注入 `--no-ext-diff --no-textconv`；可作为 `verify`）

两个**可写**预设不随仓库启用，而放在 [`examples/allowlist.writable.toml`](examples/allowlist.writable.toml)：`cargo_any`（`build` / `check` / `clippy` / `fmt` / `run` / `test`）与 `git_any`（只读 git 命令外加 `add`、`commit`、`switch`、`checkout`、`restore`、`stash`、`merge`、`rebase`、`tag`）。需要时把它们复制进你自己的 `allowlist.toml`。它们不能作为验证器，不产生快照、不支持回滚，只有在模型显式以该预设调用 `scoped_exec` 且你点击 Allow 卡片后才会执行。

所有 Shell 解释器（`cmd`、`powershell`、`pwsh`、`sh`、`bash`、`.bat`、`.ps1` 等）与管道/重定向元字符在启动期和运行期都会被严格拒绝。

---

## 安全边界与日常注意事项

1. **`cargo check` / `cargo test` 的信任前提**：`allowlist.toml` 中的 `read_only = true` 属于配置授权语义而非 OS 级容器；`cargo check` 仍会执行目标项目自身的 `build.rs`。**请只将受信任的本地代码仓库设为 `--root`。** 若你自行启用了 `examples/` 中的可写预设，请注意 `cargo run` 会执行你的程序、`git_any` 可改写提交历史，且两者都不会生成快照。
2. **本地运维接口隔离**：`/health` 与 `POST /abort` 强制校验 loopback 来源与本地 `Host`，一旦请求包含 `CF-Connecting-IP`、`X-Forwarded-For`、`X-Real-IP`、`Forwarded` 或 `Origin` 即返回 `403`。若自建反向代理且剥离了转发头，请确保代理仅转发 `/mcp/*`。
3. **Quick Tunnel 限额与固定域名**：免费 Quick Tunnel 每次重启都会分配新的子域名，且短时间频繁启停可能触发 Cloudflare `HTTP 429` 创建限流。如果你拥有托管在 Cloudflare 的域名，可将隧道命令替换为 **Cloudflare Named Tunnel** 以获得永久固定 URL。此外，若本机存在 `~/.cloudflared/config.yml` 或 `config.yaml`，Quick Tunnel 会与其冲突，脚本会直接报错提示而不改动你的现有配置。
4. **白名单位置强制校验**：若 `--allowlist` 解析后位于 `--root` 内部，网关会拒绝启动，避免 `safe_patch` 改写白名单为自己扩权。当工作区就是仓库本身时，`scripts/start.ps1` 会自动把白名单复制到 `.runtime/`。
5. **目标仓库 `.gitignore`**：建议在目标项目仓库中加入 `.mcp-trash/`，避免将快照与 `state.json` 误纳入版本控制。

---

## 测试与验收

运行完整的 Rust 单元测试与集成测试（覆盖 AST 提取、ripgrep 搜索、CRLF 字节级回滚、并发补丁串行化、20 秒硬超时熔断与真实子进程终止）：

```bash
cargo test --locked
```

> 涉及真实子进程终止的测试会在运行时用 `rustc` 编译 `tests/support/process_fixture.rs`，因此 `rustc` 需在 `PATH` 中（常规 `rustup` 安装已满足）。

当 Windows 网关与公网隧道处于运行状态时，可执行 14 项端到端自动化验收脚本：

```powershell
.\scripts\e2e-verify.ps1 -Workspace "D:\path\to\your\rust-project"
```

此外仓库还附带本地 HTTP 只读冒烟脚本 [`tests/b3_smoke.py`](tests/b3_smoke.py)。

---

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。

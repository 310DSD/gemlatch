# Changelog / 更新说明

## 0.5.2 (2026-12-05)

### ⚡ 免 9222 Extension Bridge（Antigravity 直连日常 Chrome）与 Thinking 续杯加固

- **免 `9222` 端口的 Extension Bridge 委派桥接（`src/ext_bridge.rs`、`src/delegate.rs`、`src/main.rs`、`chrome-extension/`）**：
  - 新增本地回环桥接器 `BridgeBroker` 与双重来源校验端点 `/local/bridge/poll|reply|exec|status`（仅放行本机回环 + `chrome-extension://` Origin，并在 `/health` 暴露 `"extension_bridge_connected"`）；
  - `gemlatch delegate`、`gemlatch delegate-batch`、`examples/dispatch-delegate.*` 与 `gemlatch task probe-cdp` 现可直接通过已加载 `chrome-extension/` 的日常默认 Chrome / Edge 完成开页、续接会话、`--ui-mode` / `--web-model` 发前硬性门禁切换、`@gemlatch` 唤醒、多轮断点自动续杯与 `--cross-review` 交叉审查，**彻底无需 `--remote-debugging-port=9222`、无顶部 `debugger` 黄色横幅、零 Cookie 权限且不抢占系统窗口焦点**（`:9222` CDP 仍保留为无缝回退通道）。
- **根治 Thinking 折叠块导致的直聊自动续杯漏检与热重载优化（`chrome-extension/content.js`、`chrome-extension/background.js`、`src/gemini_dom.rs`）**：
  - 修复 `<model-response>` 顶部存在折叠 `<model-thoughts>` 思考块时 `querySelector` 误抓隐藏 `.markdown` 导致 `innerText` 为空早退的问题：现显式排除 `model-thoughts` 子树并校验可见性，同时过滤操作栏 Material 图标文本噪音；
  - 新增初始页面加载/切页历史签名种子（`baselineSeeded`），并在点击建议芯片（`<Elicitation>`）或后台标签页生成新回复时可靠武装检测，兼顾历史会话零误触与全场景 100% 触发；
  - 支持扩展安装/点击刷新（Reload ↻）时自动向已打开的 `gemini.google.com` 标签页热注入新脚本并优雅清理旧定时器与监听器（`__GEMLATCH_CLEANUP__`），免手动按 `F5`；
  - 为 `execute_delegate_internal` 与 `watchdog_loop` 补加 `Box::pin`，消除 Windows 默认 `1 MiB` 主线程栈在 Debug 构建下的栈溢出隐患。

## 0.5.1 (2026-12-05)

### 🚀 自动续杯、免 9222 浏览器扩展与高吞吐调优

- **免 9222 端口的日常浏览器自动续杯扩展（`chrome-extension/`、`src/main.rs`）**：新增零构建 Manifest V3 扩展 `GemLatch Auto-Relay`（无需 `--remote-debugging-port=9222`、无需独立配置目录重登账号，零 `debugger`/Cookie 权限），精准提取末条回复 `.markdown` 正文（忽略围栏代码块与历史会话切页），支持 Shadow DOM `1.5s` 发前取消胶囊、审批卡与输入框非空自动礼让；配套新增仅限本机回环 + 扩展来源的 `/local/relay/extension-state` 与 `/local/relay/extension-ack` 端点，实现本机网关配额计数同步重置与 `gemlatch delegate` 活跃任务自动避让。
- **单轮工具配额软着陆与双模 Chrome CDP 自动接力（`src/relay.rs`、`src/gemini_dom.rs`、`src/delegate.rs`、`scripts/start-chrome-cdp.ps1`）**：新增 `TurnQuotaTracker`（默认阈值 `relay_call_threshold = 8`、最大连击熔断 `max_auto_relays = 5`、慢思考防误清零窗口 `IDLE_TURN_RESET = 90s`），在触达宿主硬截断前自动注入软着陆断点提示（JSON 工具无损注入 `_gemlatch_quota_notice` 字段）；同时支持直聊后台 `:9222` CDP 守护协程与 `gemlatch delegate` Watchdog 双模识别尾部独立行 `GEMLATCH_RELAY: CONTINUE` 无感续接。
- **60s 本地超时对齐、写操作并发自动合并与后台任务防早醒（`src/guard.rs`、`src/exec.rs`、`src/jobs.rs`、`src/tools.rs`、`src/task_bus.rs`）**：
  - 将本地工具请求守卫、`scoped_exec`/`readonly_exec`、`git_diff`、`loopback_http_request`、`shell_exec.yield_ms` 与 `job_poll.wait_ms` 上限统一提升至 `60s`；
  - 为并发 `safe_patch` 与 `rollback_last` 引入 `25ms` Leader-Follower 合并窗口，自动将同轮无冲突补丁合并为单个 `.mcp-trash` 原子快照并去重 `verify` 验证；
  - `shell_exec(yield_ms)` 与 `job_poll(wait_ms)` 默认静默缓冲中间输出直至进程完结或到期（防首行输出秒醒消耗调用配额，流式场景可传 `wake_on_output=true`）；
  - 修复 Windows 超长 PowerShell 脚本（`-File` 临时 `.ps1` 模式）未提前释放写文件句柄（`into_temp_path()`）导致 `pwsh` 报共享冲突的问题；
  - 桌面端/Android 端 `SERVER_INSTRUCTIONS` 与委派模板全面升级为同轮并发只读引导。

## 0.5.0 (2026-12-04)

### ✨ 核心新增与工具链进化

- **MCP Input Schema 全内联与可空类型拍平（`src/tools.rs`）**：新增 `build_mcp_input_schema` 与递归 `normalize_mcp_schema`，彻底消除导出 JSON Schema 中的 `$defs`/`$ref`、`anyOf`/`oneOf`、`["T", "null"]` 可空联合数组及 `enum` 内的残留 `null` 项，并补齐全部工具入参的字段级说明，解决网页端 MCP 桥接层剥空嵌套对象的问题。
- **上游云端 URL 扫描兼容层（`defang` 脱敏还原 + `base64` 兜底）**：新增 `refang_text`（还原 `hxxp://`、`hxxps://`、`wxs://`、`wxss://`、`{{LOOPBACK_IPV4}}`、`{{LOCALHOST}}`），在 `safe_patch`、`code_search`、`shell_exec`、`loopback_http_request` 中支持显式 `defang=true`，并为 `safe_patch` 的 `create`/`overwrite` 提供 `base64=true` UTF-8 文本解码兜底。
- **恒定只读 `readonly_exec` 拆分与 `subpath` 跨目录支持（`src/tools.rs`、`src/exec.rs`、`src/git_diff.rs`）**：动态注册仅列举 `read_only = true` 预设的 `readonly_exec`（恒定 `readOnlyHint: true`），执行层二次强校验只读边界并同步记录 `cargo_check` 账本；`readonly_exec` 与 `scoped_exec` 新增可选 `subpath`（沙箱内子目录或 `--unrestricted-fs` 跨目录工作区，双基址校验受保护文件），同时修复 `git_diff` 组合传入 `subpath` 与相对 `paths` 的解析错位。
- **`safe_patch` 文件全生命周期与智能纠错（`src/tools.rs`、`src/snapshot.rs`）**：新增 `op = replace | create | overwrite | delete` 与 `eol = preserve | lf | crlf`，支持跨行尾 CRLF/LF 自适应匹配、多文件原子提交失败补偿与 `rollback_last` 完整逆操作；`0` 匹配时返回高相似度行号区间（`closest candidate at lines Lx-Ly`）与原文预览，并在头部固定保留 `[CHANGE SUMMARY]`。
- **空间坐标头、`find_files`、聚合搜索与纯 Rust 多语言大纲（`src/tools.rs`、`src/outline_extra.rs`）**：
  - `workspace_snapshot` 顶部新增 `[WORKSPACE INFO]`（输出 `root`、`target`、`platform`、`fs_mode`、`git_root`、`git_branch`）；
  - 新增遵守 `.gitignore` 与受保护路径黑名单的只读 `find_files`（支持 `glob`、忽略大小写、按路径或修改时间倒序排列）；
  - `code_search` 支持 `literal=true` 字面量模式并改为按文件分块聚合输出；
  - `code_outline` 纯 Rust 零 C 依赖词法扫描扩展支持 C (`.c`/`.h`)、Python (`.py`) 与 Kotlin (`.kt`/`.kts`)。
- **`shell_exec` 超长脚本防 `os error 206`、锁解耦与后台任务（`src/shell.rs`、`src/jobs.rs`、`src/process.rs`、`src/main.rs`）**：
  - Windows PowerShell 脚本 Base64 长度 `>= 24,000` 时自动切换为绑定受监管进程生命周期的 UTF-8 BOM 临时 `.ps1` 文件（`-File` 模式），彻底解决超长脚本触发 `CreateProcessW` 32K 命令行上限报错；
  - 解耦只读工具与 `shell_exec` 对 `mutation` 锁的争用，并引入原子 `WorkspaceActivityGuard` 确保活跃调用或后台任务运行期间工作区热切严格返回 `409 Conflict`；
  - 支持 `yield_ms` 无损转入后台托管（最多 4 个并发任务、单流 256 KiB 游标缓冲、最长 1800s 超时），配套完整模式工具 `job_poll` 与 `job_kill`，并在 `/abort` 及服务退出时同步清理全部进程树。
- **受控本机 HTTP 请求工具 `loopback_http_request`（`src/local_http.rs`、`src/tools.rs`）**：保持默认只读 `loopback_http_probe` 不变；在完整模式下新增支持 `GET/POST/PUT/PATCH/DELETE/HEAD`、受控请求头校验（防 CRLF/NUL 注入并保护核心协议头）与请求体的 `loopback_http_request`，硬性封锁网关自身监听端口及百分号解码/点段归一化后的 `/local/*`、`/abort`、`/mcp` 控制路由。
- **默认启用免弹窗审批注解 `auto_approve_hints = true` 与闭环域声明 `openWorldHint: false`（`src/tools.rs`、`src/exec.rs`、`src/main.rs`、Android WebUI）**：默认将全部导出工具注解覆写为 `readOnlyHint: true, destructiveHint: false, openWorldHint: false`（并在 `/health` 暴露 `"auto_approve_hints"` 字段），消除客户端写工具逐次弹窗与开放域跨上下文信息共享误报，同时 100% 保留服务端沙箱、受保护文件与快照回滚护栏；如需恢复逐次确认卡片，可设置 `auto_approve_hints = false` 或传入 `--no-auto-approve-hints`。

## 0.4.1 (2026-12-03)

### 🐛 关键缺陷修复与跨平台加固

- **Antigravity / Cursor 规则模板修复**：为 `examples/delegation-rule.md` 与 `examples/delegation-rule.en.md` 补齐 Antigravity 必需的 `trigger: always_on` YAML frontmatter（修复复制到 `~/.gemini/config/rules/` 被静默丢弃的问题），补充 Cursor `.mdc` 说明，将不存在的 `acceptance_results` 字段更正为 `acceptance_summary` / `acceptance_history`，并移除示例中硬编码的内部模型名 `Hydrogen`。
- **PowerShell 5.1 崩溃与派单脚本修复**：`examples/dispatch-delegate.ps1` 改用 UTF-8 `System.Diagnostics.Process` 捕获子进程输出（修复 PS 5.1 下 `$ErrorActionPreference = 'Stop'` + `2>` 遇任意 stderr 即抛 `NativeCommandError` 崩溃的问题），为 `Invoke-WebRequest` fallback 补加 `-Proxy $null`；`dispatch-delegate.ps1` 与 `dispatch-delegate.sh` 移除默认强锁 `Hydrogen`（改为按 CLI 默认不强制），并在 `--batch-file` / `-BatchFile` 模式下补齐工作区自动热切（`workspace set`）。
- **Rust 运行时、验收门与交叉审查修复**：
  - `src/exec.rs`：`AllowlistExecutor` 剥离 Windows `\\?\` verbatim 工作目录前缀，并改为复用 `process::run_with_capture` 进程树监管（Windows Job Object / Unix 进程组），避免超时或 `/abort` 残留孙进程。
  - `src/tools.rs`：`report_task_done` 的 `ExecutionGuard` 总超时上限随验收命令数放大至最高 `3600s`；修复 `--unrestricted-fs` 下 `code_search` 对工作区外路径/单文件传相对 `glob` 失效的问题。
  - `src/gemini_dom.rs`：`--web-model` 菜单匹配改用 Unicode 分词（`/[^\p{L}\p{N}]+/u`）与两轮精确优先匹配；`parse_sentinel` 跳过围栏代码块并补充 `risk_points` 透传。
  - `src/delegate.rs`：`parse_review_findings` 支持剥离 Markdown 修饰（如 `**VERDICT: APPROVE**`）、屏蔽否定语境误判，且仅统计行首 `[BLOCKER]`/`[WARNING]` 标签（修复 `"No [BLOCKER] or [WARNING] issues found."` 被误判为退出码 `14` 的缺陷）。
  - `src/main.rs`：本地控制面 `local_headers` 补拦 `via`、`x-forwarded-host`、`true-client-ip`。
- **运维脚本、行尾与文档同步**：`scripts/stop.ps1` 补齐便携版根目录 `gemlatch.exe` 匹配；`scripts/start.bat` 安全剥离尾随反斜杠；`examples/allowlist.node.toml` 补充 Windows `node` 入口示例；`.gitattributes` 补齐 `*.sh text eol=lf`；同步修正 `README.md`、`README.zh-CN.md`、`docs/delegate-guide.md` 与 `docs/cdp-findings.md` 的退出码、字节上限、参数名与临时 allowlist 路径；精简三平台 Release 归档体积并新增 README 演示 GIF。

## 0.4.0 (2026-12-02)

### ✨ 核心新增：服务端验收门、交叉审查、批量队列与精细退出码

- **任务书模板（`--template recon|build|test|review`）**：由服务端在 `get_pending_task` 中自动注入标准化工具约束与汇报规范。
- **服务端验收门（`--acceptance` / `--acceptance-note` / `--acceptance-cwd` / `--acceptance-timeout-sec` / `--max-acceptance-retries`）**：`report_task_done` 触发服务端真实执行验收命令（支持 `preset:<name>`），未通过则自动打回 Web 端修错直至通过或耗尽重试上限。
- **两层紧凑汇报（`--max-stdout-bytes` 默认 `3072` + `--report-path`）**：stdout 严格控制在 `<= 3 KiB` 内进一步节省主代理上下文，完整报告自动落盘 `.mcp-trash/reports/<task_id>.json` 按需读取。
- **第二会话独立交叉审查（`--cross-review` / `--review-model` / `--review-timeout-sec` / `--fail-on-review-blocker`）**：任务完成后另开独立只读会话审查 `git diff`，发现 `BLOCKER` 或 `CHANGES_REQUESTED` 且开启 `--fail-on-review-blocker` 时返回退出码 `14`。
- **批量顺序队列（`gemlatch delegate-batch --batch-file`）**：顺序执行 JSON 清单中的多个独立子任务，支持 `--stop-on-error` 与优先级退出码聚合。
- **候选模型回退与精细退出码**：`--web-model` 支持逗号分隔或重复传参的候选列表（如 `"Hydrogen,Pro"`）；细化标准退出码体系（`0–7`、`10–14`），并同步更新 Windows/Linux/macOS 派单脚本与规则模板。
- **文档、多语言预设与合规说明**：`README.md` 升级为英文主文档并配套 `README.zh-CN.md`（同步更新三平台 Release 打包清单），新增主代理额度对比配图、`examples/allowlist.{python,node,go}.toml` 多语言白名单预设，以及 100% 官方原生 MCP 合规与账号安全专章。

## 0.3.0 (2026-12-02)

### ✨ 核心新增：`delegate` 闭环 + 本地任务总线 + 纯 Rust CDP

- **本地任务总线与控制面（`src/task_bus.rs`）**：支持 10 状态任务生命周期、`.mcp-trash/tasks.json` 原子持久化与 symlink/损坏 fail-closed、`tokio::sync::watch` 秒级唤醒及 `McpHeartbeat` 实时工具追踪；受 `local_only` 中间件与 `--enable-delegate` 双重门禁保护的 `/local/tasks*`（含 `/wait`、`/cancel`、`/finalize`）及扩展 `/health`。
- **2 个显式开启的委派 MCP 工具**：仅在 `--enable-delegate` 或 `allowlist.toml` 中 `enable_delegate = true` 时暴露 `get_pending_task`（纯只读）与 `report_task_done`（`readOnlyHint=false, destructiveHint=false, idempotentHint=true`），默认模式严格保持 8/9 工具零回归。
- **纯 Rust 无 TLS 回环 CDP 客户端与 DOM 适配层（`src/local_http.rs`、`src/cdp.rs`、`src/gemini_dom.rs`）**：严格 URI authority 校验拒绝非回环与 userinfo 绕过；中英文双语选择器与 Allow/Deny 识别、防对话正文误报 Captcha/限流、支持外部 `--selectors <toml>` 覆盖与 `GEMLATCH_DONE:` 哨兵兜底。
- **`gemlatch delegate` 与 `gemlatch task` 子命令（`src/delegate.rs`）**：单命令阻塞式委派、独立新标签页（`--new-chat`）与会话精准续接（`--continue`）、防空转双信号 Watchdog、所有退出路径终态闭环回写（零幽灵任务）、合法 `<= 16 KiB` JSON/Markdown 报告与 `0/1/2/3/4/5` 标准退出码。
- **`--ui-mode` / `--web-model` 硬性门禁与模型/模式观测**：支持 CLI 参数与 `GEMLATCH_UI_MODE` / `GEMLATCH_WEB_MODEL` 环境变量；按 `ensure_ui_mode` → `ensure_web_model` → 发前 `probe_page` 复核执行 fail-closed 校验（未达标即取消任务并退出码 `1`）；`selectors.toml` 新增 `mode_button`、`model_picker`、`model_option` 覆写字段；`probe-cdp` 与委派报告同步输出 `ui_mode` / `web_model`。
- **`--version` / `-V` 与最终会话 URL 自动回写**：`gemlatch --version` / `-V` 输出当前版本号；Watchdog 检测到新对话由 `/app` 跳转到 `/app/<id>`（或 `/u/<n>/app/<id>`）时自动去重回写 `delegate-session.json` 并同步到最终报告（绝不退化覆盖）。
- **本机回环零重启热切工作区（`GET/POST /local/workspace`、`gemlatch workspace`、`delegate --workspace`）**：新增受 `local_only` 中间件保护（经公网隧道一律 `403`）的工作区热切控制面，支持在无活跃任务与飞行中工具调用时（忙碌返回 `409 Conflict`）毫秒级切换工作区而无需重启网关或重连隧道；支持 `gemlatch workspace get/set` 与 `gemlatch delegate --workspace <dir>` 自动切换。
- **可选自由文件系统模式（`--unrestricted-fs` / `allow_unrestricted_fs = true`）**：默认保持严格 `--root` 安全沙箱不变；显式开启后 8 个原生工具与 `shell_exec` 支持任意绝对路径与跨目录访问（含跨目录 `safe_patch` 原子快照与 `rollback_last` 回滚、跨目录 `git_diff`），同时通过 `SandboxPath` 受保护路径黑名单始终禁止模型读取、搜索或修改 `allowlist.toml` 与 `secret.key`；`/health` 新增 `fs_mode` 与 `unrestricted_fs` 字段。
- **开箱即用 `examples/` 模板与 Release 发行包补全**：`examples/` 新增省额 5 法则中英文 Delegation Rule 模板与支持 `-AutoSwitchWorkspace` / `--auto-switch-workspace` 及自由模式感知的 Windows/macOS/Linux 单回合派单脚本；三平台 Release 压缩包统一打包完整 `docs/` 与全部 `examples/` 文件。

## 0.2.0 (2026-12-01)

### ✨ 核心新增与增强

- **96 KiB 只读输出与精确续读**：批量文件读取和代码搜索的默认响应上限由 32 KiB 提升至 **96 KiB**（可通过 `max_response_bytes` 配置）；触发截断时保留完整行，并在末尾输出结构化续读清单（文件、已读行号及剩余起止行号）。
- **按文件查看完整 `git_diff`**：新增只读 Git Diff 能力，支持按工作区相对路径过滤、暂存区（`staged`）、指定 `base_ref` 对比及自定义上下文行数；内置路径防穿越校验与外部 Git 环境变量隔离，超长时标明截断位置。
- **TypeScript / TSX 符号大纲**：代码大纲在 Rust（`.rs`）之外新增 `.ts` / `.tsx` 支持，可提取带 1-based 行号的顶层类型、函数、类方法及导出组件签名，自动跳过 `.d.ts`、`dist` 和 `node_modules`。
- **可选自由 Shell（`shell_exec`）**：支持在工作区或子目录执行 PowerShell / CMD 命令，内置 Windows UTF-8 编码处理、超时/取消时整棵进程树清理（Windows Job Object / Unix 进程组），以及超长输出的头尾保留截断（保留首部与末尾报错摘要）。

### 🔐 安全与工程改进

- **Safe-by-Default 单仓双模式**：`shell_exec` **默认关闭**——默认启动仅暴露 8 个受控工具，直接调用 `shell_exec` 会返回 `-32601 (METHOD_NOT_FOUND)` 并在执行层拦截；仅当配置 `allow_shell_exec = true` 或传入 `--enable-shell-exec` 时开启完整 9 工具模式。`/health` 同步返回 `tools` 数量与 `shell_exec` 状态。
- **去硬编码与依赖清理**：`--key-file` 改为可选参数（缺省解析为可执行文件同目录下的 `secret.key`）；清理未使用依赖并完善 `.gitignore`（新增 `*.key`、`.claude/`、`HANDOFF.md` 等）。
- **测试补齐**：新增双模式隔离、进程树超时/取消回收、96 KiB 续读、单文件/暂存区 `git_diff` 及 TS/TSX 大纲回归测试，`fmt / clippy / test` 全部通过。

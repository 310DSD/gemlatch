# GemLatch Auto-Relay & Bridge Chrome Extension (免 9222 直聊续杯 + 反重力直连委派扩展)

适用于日常默认启动的 Chrome / Edge 浏览器（**无需 `--remote-debugging-port=9222`**、无需双开独立用户目录或重新登录 Google 账号）。一次安装同时打通两大能力：

1. **手动直聊自动续杯**：当 GemLatch 网关在单轮工具调用触达软着陆阈值（默认第 `8` 次调用）提示 Gemini 保存断点并以独立末行输出 `GEMLATCH_RELAY: CONTINUE` 时，在页面稳态且输入框为空时自动安全发送 `继续`。
2. **Antigravity / CLI 免 `9222` 闭环委派（Extension Bridge）**：通过本机回环长轮询桥接 `127.0.0.1:3006/local/bridge/*`，让 `gemlatch delegate`、`gemlatch delegate-batch`、`dispatch-delegate.ps1` 与 `gemlatch task probe-cdp` 直接驱动日常 Chrome 完成新建/续接会话、`--ui-mode` / `--web-model` 门禁切换、`@gemlatch` 唤醒、多轮自动续杯与 `--cross-review` 交叉审查（同时不抢夺当前 IDE/终端的系统窗口焦点）。

## 1. 安装 / 升级步骤

1. 在日常 Chrome 地址栏打开 `chrome://extensions`（Edge 打开 `edge://extensions`），开启右上角 **开发者模式**。
2. 首次安装点击左上角 **加载已解压的扩展程序（Load unpacked）** 选择本 `chrome-extension` 目录；若已安装旧版，直接点击扩展卡片右下角的 **刷新（Reload ↻）** 按钮即可（已打开的 Gemini 标签页会在派单时自动热注入最新脚本，无需手动逐个刷新）。

## 2. 安全防误触与合规边界

- **零黄条、零凭证接触**：仅使用标准 `storage`、`tabs`、`alarms`、`scripting` 与本机回环/`gemini.google.com` 权限，**绝不申请** `debugger`（无顶部黄色调试横幅）或 `cookies` 权限。
- **回环与扩展源双重隔离**：网关 `/local/bridge/poll` 与 `/local/bridge/reply` 强制校验 `127.0.0.1` 回环来源与 `chrome-extension://` Origin（普通网页或公网隧道请求一律 `403`）；`/local/bridge/exec` 仅限本机 CLI 进程调用。
- **人工优先与审批礼让**：遇到登录过期、人机验证、MCP Allow/Deny 确认卡片或用户正在打字时自动礼让，严格遵守退出码 `4`（`needs_human`）合规红线。

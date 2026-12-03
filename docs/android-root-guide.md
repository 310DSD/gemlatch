# GemLatch4Root（Android KernelSU / Magisk 模块指南）

面向 **已 Root 的 Android 设备（`arm64-v8a`，Android 10–17）**，将上游 [DicSeek/gemlatch](https://github.com/DicSeek/gemlatch) 移植并改造为免 ADB 调试的一体化 KernelSU / Magisk 模块：

- **双层执行模型（只读查询 vs 全能 Root Shell）**：
  - **只读工具 `scoped_exec`（`readOnlyHint = true`、`destructiveHint = false`）**：不经过 `/system/bin/sh`，通过白名单直接调用二进制并校验安全参数。内置丰富的只读安卓诊断预设（覆盖 `id`/`uname`/`getenforce`/`uptime`/`date`/`hostname`/`getprop`、`dmesg`/`lsmod`/`sysctl`/`free`/`blkid`/`mount`/`df`/`du`、`ps`/`top`/`top_threads`/`pgrep`/`pidof`/`lsof`、`ls`/`stat`/`readlink`/`cat`/`head`/`tail`/`grep`/`find`/`sha256sum`/`wc`/`which`、`dumpsys`/`logcat`/`logcat_tail`/`pm_list`/`pm_path`/`pm_dump`/`settings_list`/`settings_get`/`service_list`/`am_get_user`/`am_get_config`/`wm_size`/`wm_density`、`ip_addr`/`ip_route`/`ip_link`/`ip_neigh`/`ip_rule`/`ss`/`netstat`/`ping`/`iptables_list`/`ip6tables_list`），并严格拦截写参数、清空动作以及受保护的网关配置/密码文件。
  - **全能工具 `shell_exec`（`destructiveHint = true`）**：使用 `/system/bin/sh`（守护进程以 `uid=0` 运行，非 root 时回退 `su -c`），补齐 KernelSU / APatch / Magisk / Android 系统 `PATH`。手机服务端收到合法鉴权请求后**本机无需任何 root 弹窗审批直接执行**（可在 WebUI 关闭 `ALLOW_SHELL_EXEC` 以退回纯只读执行模式；客户端是否弹 Allow/Deny 卡片仍取决于 Google Gemini App / 网页端自身基于 MCP `ToolAnnotations` 的策略）。
- **跟随手机 Doze 自动休眠（不阻止 Doze）**：默认 `DOZE_MODE='deep'`。手机进入 Deep Doze（`IDLE`）后，自动断开公网隧道并向 `gemlatch` 发送 `SIGSTOP` 冻结进程（0 CPU、0 定时器、无网络心跳），随后通过内核阻塞等待唤醒事件；手机退出 Doze 回到 `ACTIVE` 后自动 `SIGCONT` 恢复网关并重连隧道（可在 WebUI 中选 `deep` / `light` / `off`）。
- **全盘自由访问**：默认启用 `--unrestricted-fs`，读写与补丁跨 `/data`、`/sdcard`、`/system`、`/vendor` 等绝对路径，同时保护 `allowlist.toml`、`password.txt` 与 `secret.key`。工作区快照 `.mcp-trash` 落在可写的 `/data/adb/gemlatch/workspace`，避免对只读 `/` 写入失败。
- **内置 DNS 隔离注入**：内置 `gemlatch android-dns-exec`，在独立挂载命名空间（`CLONE_NEWNS`）中按当前 `getprop net.dns1..4` 与备用 DNS 注入 `/etc/resolv.conf`，**不修改系统分区，不依赖 `meta-overlayfs`**，同时兼容 `ngrok` 与 `cloudflared`（含 Conscrypt CA 路径）。
- **三种隧道模式**：支持 **`ngrok`**、**`cf`（Cloudflare Quick / Named Tunnel）**，以及预留 **`custom`（自定义服务器 / 外部隧道命令）**。
- **自定义密码鉴权**：支持任意 UTF-8 自定义密码（`/data/adb/gemlatch/password.txt`，权限 `0600`），同时兼容：
  - 路径鉴权：`https://<domain>/mcp/<URL编码后的密码>`（推荐直接填进 Gemini Custom MCP App）
  - Header 鉴权：`https://<domain>/mcp` + `Authorization: Bearer <密码>` 或 `X-Gemlatch-Password: <密码>`

---

## 一、构建刷机包（Windows）

先确保已安装 Rust `>= 1.96`（含 `aarch64-linux-android` target）、Android NDK 与 Python 3，然后在仓库根目录执行：

```powershell
.\scripts\build-android-module.ps1
```

产出位于 `dist/gemlatch4root-<version>-arm64-v8a.zip`，内部已包含：
- `bin/gemlatch`（`aarch64-linux-android` Release，仅依赖系统 Bionic `libc.so` / `libdl.so` / `libm.so`）
- `bin/ngrok`（官方 `linux-arm64` 静态二进制）
- `bin/cloudflared`（官方 `linux-arm64` 静态二进制）
- `webroot/index.html`（KernelSU WebUI 控制台）
- `service.sh` / `action.sh` / `scripts/gemlatchctl.sh`

---

## 二、安装与配置（无需连接电脑调试）

1. 将 `dist/gemlatch4root-...-arm64-v8a.zip` 复制到手机。
2. 在 **KernelSU Manager**（或 **APatch** / **Magisk**）中刷入该模块并重启手机。
3. 重启后打开管理器中 **GemLatch4Root** 的 **WebUI**（若使用 Magisk，可搭配 WebUI X，或直接用 root 文件管理器/终端编辑 `/data/adb/gemlatch/config.env` 与 `/data/adb/gemlatch/password.txt`）：
   - 在 **鉴权配置** 中设置你的**自定义访问密码**。
   - 在 **公网隧道配置** 中二选一：
     - **ngrok**：填入 `NGROK_AUTHTOKEN`（可选填你的免费静态域名 `NGROK_DOMAIN`）。
     - **Cloudflare (`cf`)**：选 Quick Tunnel（免配置临时域名）或 Named Tunnel（填入 `CF_TUNNEL_TOKEN` 与 `CF_PUBLIC_URL`），协议建议保持 `http2`。
     - **自定义服务器 (`custom`)**：预留接口，可填 `CUSTOM_PUBLIC_URL` 及可选的 `CUSTOM_TUNNEL_CMD`。
4. 点击 **「保存配置并重启服务」**。
5. 状态显示 `running` 后，可先点 **「本地 MCP 自检」**（实测 `uid=0`、自定义密码鉴权、`scoped_exec` 只读预设与可选的 `shell_exec`），再点击 **「复制 MCP 地址」**。
6. 在 **Gemini 网页版**（英文界面、`gemini.google.com/apps` → Custom apps）添加该地址（协议选 `Streamable HTTP`），保存后即可在手机端 Gemini App 新对话中通过 `@` 调用。

---

## 三、配置文件位置（手机端 `/data/adb/gemlatch/`）

| 文件 | 用途 |
|---|---|
| `/data/adb/gemlatch/config.env` | 端口、隧道模式、Token、开关、DNS 配置 |
| `/data/adb/gemlatch/password.txt` | 自定义密码（单行，`0600`） |
| `/data/adb/gemlatch/allowlist.toml` | 默认权限与 `scoped_exec` 只读预设 |
| `/data/adb/gemlatch/workspace` | 默认工作区（含 `.mcp-trash/` 快照与账本） |
| `/data/adb/gemlatch/run/current-mcp-url.txt` | 当前完整公网 MCP URL（`0600`） |
| `/data/adb/gemlatch/logs/` | `supervisor.log`、`gemlatch.log`、`tunnel.log` |

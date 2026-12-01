# Changelog / 更新说明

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

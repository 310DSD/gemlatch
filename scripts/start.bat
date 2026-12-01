@echo off
setlocal EnableExtensions
chcp 65001 >nul

rem GemLatch Windows double-click launcher.
rem Ships in the extraction root of the Windows release and calls scripts\start.ps1.

set "RUNTIME_DIR=%~dp0.runtime"
set "LAST_FILE=%RUNTIME_DIR%\last-workspace.txt"
set "WORKSPACE="
set "LAST_WS="
set "INPUT="

if exist "%LAST_FILE%" (
    for /f "usebackq delims=" %%A in ("%LAST_FILE%") do set "LAST_WS=%%A"
)

echo ============================================
echo   GemLatch - Gemini Web MCP Gateway Launcher
echo ============================================
echo.

if defined LAST_WS (
    echo 检测到上次使用的工作区:
    echo     %LAST_WS%
    echo.
    echo 直接按回车复用上次工作区，或粘贴 / 拖入新的项目目录路径后回车:
) else (
    echo 请粘贴或拖入要暴露给 Gemini 的项目目录路径，然后回车:
)
set /p "INPUT="

if defined INPUT (
    set "WORKSPACE=%INPUT%"
) else (
    set "WORKSPACE=%LAST_WS%"
)

rem 去掉路径两端可能存在的双引号（拖入目录时通常带引号）。
if defined WORKSPACE set "WORKSPACE=%WORKSPACE:"=%"

if not defined WORKSPACE (
    echo.
    echo [错误] 未提供工作区目录，已退出。
    pause
    exit /b 1
)

if not exist "%~dp0scripts\start.ps1" (
    echo.
    echo [错误] 找不到 scripts\start.ps1，请确认压缩包已完整解压。
    pause
    exit /b 1
)

echo.
echo 正在启动 GemLatch，工作区:
echo     %WORKSPACE%
echo.
echo 启动成功后，完整私密 MCP URL 会写入 .runtime\current-mcp-url.txt 并复制到剪贴板。
echo.

powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\start.ps1" -Workspace "%WORKSPACE%"
set "RC=%ERRORLEVEL%"

echo.
if not "%RC%"=="0" (
    echo [失败] 启动脚本以退出码 %RC% 结束，请查看上方报错信息。
) else (
    echo [完成] 启动脚本已结束。
)
pause
endlocal

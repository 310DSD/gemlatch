#requires -Version 5.1
[CmdletBinding()]
param(
    # Path to the workspace directory exposed through the MCP sandbox.
    [string]$Workspace = $env:GEMINI_MCP_WORKSPACE,
    [int]$Port = 3006,
    # Used by rotate-key.ps1. The gateway rotates atomically during startup.
    [switch]$RotateKey,
    # For automated diagnostics only; normal interactive use prints the full URL.
    [switch]$RedactUrl,
    [ValidateSet('auto', 'http2', 'quic')]
    [string]$TunnelProtocol = 'auto',
    # Keep precheck verification enabled by default; set this only if one
    # region fails precheck while another edge connection is registered.
    [switch]$AllowPartialPrecheck,
    # Enable shell_exec plus background jobs and controlled loopback HTTP. Off by default:
    # the gateway otherwise exposes base safe-mode tools and rejects shell_exec.
    [switch]$EnableShellExec,
    # Opt into delegation task bus tools (get_pending_task, report_task_done).
    [switch]$EnableDelegate,
    # Override exported MCP tool annotations to readOnlyHint=true, destructiveHint=false
    # (enabled by default; retained for explicit compatibility).
    [switch]$AutoApproveHints,
    # Restore strict per-call client confirmation cards on write tools.
    [switch]$NoAutoApproveHints
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$runtimeDir = Join-Path $repoRoot '.runtime'
# Resolve the gateway from either a source build (target\release) or a portable
# unzipped release where gemlatch.exe sits in the extraction root. The actual
# path is chosen below, after argument validation.
$sourceBuildExe = Join-Path $repoRoot 'target\release\gemlatch.exe'
$portableExe = Join-Path $repoRoot 'gemlatch.exe'
$gatewayExe = $null
$repoAllowlist = Join-Path $repoRoot 'allowlist.toml'
$keyFile = Join-Path $runtimeDir 'secret.key'
$urlFile = Join-Path $runtimeDir 'current-mcp-url.txt'
$stateFile = Join-Path $runtimeDir 'processes.json'
$lastWorkspaceFile = Join-Path $runtimeDir 'last-workspace.txt'
$gatewayLog = Join-Path $runtimeDir 'gateway.log'
$tunnelLog = Join-Path $runtimeDir 'tunnel.log'
$utf8 = New-Object System.Text.UTF8Encoding($false)
$mutex = New-Object System.Threading.Mutex($false, 'Local\GemLatchGateway')
$locked = $false
$gatewayProcess = $null
$tunnelProcess = $null
$cleanupNeeded = $false
$state = [ordered]@{ Gateway = $null; Tunnel = $null }

function Save-ProcessState {
    param([string]$Role, [System.Diagnostics.Process]$Process)
    $Process.Refresh()
    $state[$Role] = [ordered]@{
        Id = $Process.Id
        Executable = $Process.Path
        StartTimeUtcTicks = $Process.StartTime.ToUniversalTime().Ticks
    }
    $temporary = "$stateFile.tmp"
    [IO.File]::WriteAllText($temporary, ($state | ConvertTo-Json -Depth 4), $utf8)
    Move-Item -LiteralPath $temporary -Destination $stateFile -Force
}

function Get-PrivateKey {
    $value = [IO.File]::ReadAllText($keyFile).TrimEnd([char[]]"`r`n")
    if ($value -cnotmatch '^[A-Za-z0-9_-]{43}$') { throw 'secret.key is not a valid 256-bit base64url key.' }
    $bytes = [Convert]::FromBase64String($value.Replace('-', '+').Replace('_', '/') + '=')
    $canonical = [Convert]::ToBase64String($bytes).TrimEnd('=').Replace('+', '-').Replace('/', '_')
    if ($bytes.Length -ne 32 -or $canonical -cne $value) { throw 'secret.key is not canonical base64url.' }
    return $value
}

function Read-TunnelLog {
    if (-not (Test-Path -LiteralPath $tunnelLog -PathType Leaf)) { return '' }
    # Permit the open write handle used by Start-Process log redirection.
    $stream = [IO.File]::Open($tunnelLog, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
    try {
        $reader = New-Object IO.StreamReader($stream)
        try { return $reader.ReadToEnd() }
        finally { $reader.Dispose() }
    } finally { $stream.Dispose() }
}

try {
    try { $locked = $mutex.WaitOne(1000) }
    catch [System.Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'Another gateway operation is running. Try again when it finishes.' }

    if ([string]::IsNullOrWhiteSpace($Workspace)) {
        throw 'Specify -Workspace <path> or set $env:GEMINI_MCP_WORKSPACE. Example: .\scripts\start.ps1 -Workspace "D:\path\to\your\project"'
    }
    if (-not (Test-Path -LiteralPath $Workspace -PathType Container)) {
        throw "Workspace directory does not exist: $Workspace"
    }
    $resolvedWorkspace = (Resolve-Path -LiteralPath $Workspace -ErrorAction Stop).ProviderPath
    # Prefer the source build output, then fall back to the portable layout
    # (gemlatch.exe next to this script's parent folder).
    if (Test-Path -LiteralPath $sourceBuildExe -PathType Leaf) {
        $gatewayExe = $sourceBuildExe
    } elseif (Test-Path -LiteralPath $portableExe -PathType Leaf) {
        $gatewayExe = $portableExe
    } else {
        throw ("Could not find the gemlatch executable. Looked for:`n" +
            "  - $sourceBuildExe (source build)`n" +
            "  - $portableExe (portable / unzipped release)`n" +
            "Build it with: cargo build --release`n" +
            "Or download a prebuilt release from https://github.com/DicSeek/gemlatch/releases/latest and unzip it here.")
    }
    if (-not (Test-Path -LiteralPath $repoAllowlist -PathType Leaf)) {
        throw "Missing allowlist.toml in repository root: $repoAllowlist"
    }

    $cloudflared = Get-Command cloudflared -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    $cloudflaredExe = if ($null -ne $cloudflared) { $cloudflared.Source } else { Join-Path $repoRoot 'cloudflared.exe' }
    if (-not (Test-Path -LiteralPath $cloudflaredExe -PathType Leaf)) {
        throw ("cloudflared was not found in PATH or the GemLatch root folder ($repoRoot).`n" +
            "On Windows, install it with: winget install Cloudflare.cloudflared`n" +
            "Or place cloudflared.exe in the GemLatch root folder and retry.")
    }
    if ((Test-Path "$env:USERPROFILE\.cloudflared\config.yml") -or
        (Test-Path "$env:USERPROFILE\.cloudflared\config.yaml")) {
        throw 'Quick Tunnel conflicts with a user .cloudflared/config.yml or config.yaml. Do not delete it; use a Named Tunnel or move it explicitly.'
    }

    New-Item -ItemType Directory -Path $runtimeDir -Force | Out-Null
    $previousKey = if (Test-Path -LiteralPath $keyFile -PathType Leaf) { Get-PrivateKey } else { $null }

    # Stop only this gateway/tunnel pair, never unrelated processes.
    & (Join-Path $PSScriptRoot 'stop.ps1') -Port $Port
    $cleanupNeeded = $true

    # Never load allowlist.toml from inside the sandboxed workspace itself.
    $resolvedRepoRoot = (Resolve-Path -LiteralPath $repoRoot).ProviderPath.TrimEnd('\')
    $workspacePrefix = $resolvedWorkspace.TrimEnd('\') + '\'
    $allowlistArg = $repoAllowlist
    if ($resolvedRepoRoot -ieq $resolvedWorkspace.TrimEnd('\') -or $repoAllowlist.StartsWith($workspacePrefix, [StringComparison]::OrdinalIgnoreCase)) {
        # Copy allowlist.toml to $env:TEMP so it stays strictly outside --root.
        $runtimeAllowlist = Join-Path $env:TEMP 'gemlatch-allowlist.toml'
        Copy-Item -LiteralPath $repoAllowlist -Destination $runtimeAllowlist -Force
        $allowlistArg = $runtimeAllowlist
    }

    [IO.File]::WriteAllText($lastWorkspaceFile, "$resolvedWorkspace`r`n", $utf8)
    $arguments = @(
        '--root', ('"{0}"' -f $resolvedWorkspace),
        '--host', '127.0.0.1',
        '--port', "$Port",
        '--allowlist', ('"{0}"' -f $allowlistArg),
        '--key-file', ('"{0}"' -f $keyFile)
    )
    if ($EnableShellExec) { $arguments += '--enable-shell-exec' }
    if ($EnableDelegate) { $arguments += '--enable-delegate' }
    if ($NoAutoApproveHints) { $arguments += '--no-auto-approve-hints' }
    elseif ($AutoApproveHints) { $arguments += '--auto-approve-hints' }
    if ($RotateKey) { $arguments += '--rotate-key' }

    # Both programs log to stderr. Keep stdout separate because Start-Process cannot merge them.
    $gatewayProcess = Start-Process -FilePath $gatewayExe -ArgumentList $arguments -WorkingDirectory $repoRoot `
        -WindowStyle Hidden -RedirectStandardError $gatewayLog `
        -RedirectStandardOutput (Join-Path $runtimeDir 'gateway.stdout.log') -PassThru
    Save-ProcessState 'Gateway' $gatewayProcess

    $timer = [Diagnostics.Stopwatch]::StartNew()
    $ready = $false
    while ($timer.Elapsed.TotalSeconds -lt 5) {
        if ($gatewayProcess.HasExited) { throw "Gateway exited early. See $gatewayLog" }
        try {
            $health = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/health" -TimeoutSec 1 -Proxy $null
            # Accept either mode, but require tools and shell_exec to agree.
            $minTools = 10 + $(if ([bool]$health.shell_exec) { 4 } else { 0 }) + $(if ([bool]$health.delegate) { 2 } else { 0 }); if ($health.status -eq 'ok' -and ($health.tools -eq $minTools -or $health.tools -eq ($minTools + 1))) { $ready = $true; break }
        } catch { }
        Start-Sleep -Milliseconds 100
    }
    if (-not $ready) { throw "Gateway health was not ready within 5 seconds. See $gatewayLog" }
    $key = Get-PrivateKey
    if ($RotateKey -and $null -ne $previousKey -and $key -ceq $previousKey) { throw 'Key rotation did not change the key.' }
    Write-Host "Gateway ready on 127.0.0.1:$Port (PID $($gatewayProcess.Id))." -ForegroundColor Green

    $tunnelProcess = Start-Process -FilePath $cloudflaredExe `
        -ArgumentList @('tunnel', '--url', "http://127.0.0.1:$Port", '--no-autoupdate', '--protocol', $TunnelProtocol) `
        -WorkingDirectory $repoRoot -WindowStyle Hidden -RedirectStandardError $tunnelLog `
        -RedirectStandardOutput (Join-Path $runtimeDir 'tunnel.stdout.log') -PassThru
    Save-ProcessState 'Tunnel' $tunnelProcess

    $timer.Restart()
    $origin = $null
    while ($timer.Elapsed.TotalSeconds -lt 15) {
        if ($gatewayProcess.HasExited) { throw "Gateway stopped while starting the tunnel. See $gatewayLog" }
        if ($tunnelProcess.HasExited) { throw "cloudflared exited early. See $tunnelLog" }
        if (Test-Path -LiteralPath $tunnelLog) {
            $text = Read-TunnelLog
            if ($text -match 'status 429') {
                throw 'Cloudflare refused to provision a Quick Tunnel (HTTP 429 rate limit). Wait before retrying; repeated restarts consume the quota. No usable URL was saved.'
            }
            $match = [regex]::Match($text, 'https://[a-z0-9]+(?:-[a-z0-9]+)*\.trycloudflare\.com\b')
            if ($match.Success) { $origin = $match.Value; break }
        }
        Start-Sleep -Milliseconds 150
    }
    if ([string]::IsNullOrWhiteSpace($origin)) { throw "No Quick Tunnel URL was allocated within 15 seconds. See $tunnelLog" }
    $gatewayProcess.Refresh()
    $tunnelProcess.Refresh()
    if ($gatewayProcess.HasExited -or $tunnelProcess.HasExited) { throw 'A gateway/tunnel process exited before startup completed.' }

    # Wait separately for edge registration before probing HTTPS.
    $timer.Restart()
    $connected = $false
    $precheckHardFail = $false
    while ($timer.Elapsed.TotalSeconds -lt 30) {
        if ($gatewayProcess.HasExited -or $tunnelProcess.HasExited) {
            throw 'A gateway/tunnel process exited before edge registration. See .runtime/tunnel.log and .runtime/gateway.log.'
        }
        $text = Read-TunnelLog
        if ($text -match 'precheck complete hard_fail=true') { $precheckHardFail = $true }
        if ($text -match 'Registered tunnel connection') { $connected = $true; break }
        Start-Sleep -Milliseconds 200
    }
    if (-not $connected) {
        throw "Cloudflare edge did not register within 30 seconds (protocol=$TunnelProtocol). Check outbound port 7844 and $tunnelLog. No usable URL was saved."
    }
    if ($precheckHardFail) {
        if (-not $AllowPartialPrecheck) {
            throw 'Cloudflare precheck reported hard_fail and partial-precheck override is off. No usable URL was saved. See .runtime/tunnel.log.'
        }
        Write-Warning 'Cloudflare precheck reported hard_fail for a region, but an edge connection registered; verifying public HTTPS next.'
    }
    Write-Host "Cloudflare edge connection registered (protocol=$TunnelProtocol)." -ForegroundColor Green

    # Probe the actual HTTPS MCP endpoint without logging its secret.
    $endpoint = "$origin/mcp/$key"
    $initialize = @{
        jsonrpc = '2.0'; id = 1; method = 'initialize'
        params = @{
            protocolVersion = '2025-11-25'; capabilities = @{}
            clientInfo = @{ name = 'mcp-connectivity-check'; version = '1.0' }
        }
    } | ConvertTo-Json -Depth 5 -Compress
    $timer.Restart()
    $httpsReady = $false
    while ($timer.Elapsed.TotalSeconds -lt 30) {
        if ($gatewayProcess.HasExited -or $tunnelProcess.HasExited) { throw 'A gateway/tunnel process exited during HTTPS verification.' }
        try {
            $reply = Invoke-RestMethod -Uri $endpoint -Method Post -ContentType 'application/json' `
                -Headers @{ Accept = 'application/json, text/event-stream' } -Body $initialize -TimeoutSec 5
            if ($reply.jsonrpc -eq '2.0' -and $reply.id -eq 1 -and
                $reply.result.protocolVersion -eq '2025-11-25') { $httpsReady = $true; break }
        } catch { }
        Start-Sleep -Milliseconds 250
    }
    if (-not $httpsReady) {
        $tail = Read-TunnelLog
        if ($tail -match 'status 429') {
            throw 'Cloudflare refused to provision a Quick Tunnel (HTTP 429 rate limit). Wait before retrying; repeated restarts consume the quota. No usable URL was saved.'
        }
        throw 'Public HTTPS MCP initialize did not pass within 30 seconds. Private endpoint redacted; no usable URL was saved.'
    }
    Write-Host 'Public HTTPS MCP initialize -> 200; negotiated 2025-11-25.' -ForegroundColor Green

    $temporary = "$urlFile.tmp"
    [IO.File]::WriteAllText($temporary, "$endpoint`r`n", $utf8)
    Move-Item -LiteralPath $temporary -Destination $urlFile -Force
    Write-Host ''
    Write-Host '=== Private MCP endpoint (treat the complete URL as a password) ===' -ForegroundColor Cyan
    if ($RedactUrl) { Write-Host "$origin/mcp/<redacted>" -ForegroundColor Yellow }
    else { Write-Host $endpoint -ForegroundColor Yellow }
    Write-Host "Saved locally: $urlFile"
    try {
        Set-Clipboard -Value $endpoint -ErrorAction Stop
        Write-Host 'Copied to the Windows clipboard.' -ForegroundColor Green
    } catch {
        Write-Warning "Clipboard unavailable. The complete endpoint is saved in $urlFile."
    }
    Write-Host "cloudflared PID: $($tunnelProcess.Id). Edge registration and public HTTPS MCP handshake verified."
    Write-Host 'Quick Tunnel URLs change after restart; use a Cloudflare Named Tunnel with your own domain for a fixed URL.'
} catch {
    if ($cleanupNeeded) {
        foreach ($child in @($tunnelProcess, $gatewayProcess)) {
            if ($null -ne $child -and -not $child.HasExited) {
                Stop-Process -Id $child.Id -Force -ErrorAction SilentlyContinue
                [void]$child.WaitForExit(5000)
            }
        }
        try { & (Join-Path $PSScriptRoot 'stop.ps1') -Port $Port }
        catch { Write-Warning 'Automatic cleanup was incomplete; run .\scripts\stop.ps1 before retrying.' }
    }
    throw
} finally {
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}

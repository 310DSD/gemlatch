#requires -Version 5.1
[CmdletBinding()]
param(
    [string]$Workspace = $env:GEMINI_MCP_WORKSPACE,
    [int]$Port = 3006,
    [ValidateSet('auto', 'http2', 'quic')]
    [string]$TunnelProtocol = 'auto',
    [switch]$AllowPartialPrecheck,
    [switch]$RedactUrl
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$lastWorkspaceFile = Join-Path $repoRoot '.runtime\last-workspace.txt'
$mutex = New-Object System.Threading.Mutex($false, 'Local\GemLatchGateway')
$locked = $false

try {
    try { $locked = $mutex.WaitOne(1000) }
    catch [System.Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'Another gateway operation is running. Try again when it finishes.' }

    if ([string]::IsNullOrWhiteSpace($Workspace) -and (Test-Path -LiteralPath $lastWorkspaceFile -PathType Leaf)) {
        $Workspace = [IO.File]::ReadAllText($lastWorkspaceFile).Trim()
    }
    if ([string]::IsNullOrWhiteSpace($Workspace)) {
        throw 'Specify -Workspace <path> or run .\scripts\start.ps1 first so last-workspace.txt is recorded.'
    }

    & (Join-Path $PSScriptRoot 'stop.ps1') -Port $Port
    Write-Host 'Previous route stopped. Rotating the 256-bit key and starting a new tunnel...' -ForegroundColor Cyan
    & (Join-Path $PSScriptRoot 'start.ps1') `
        -Workspace $Workspace `
        -Port $Port `
        -TunnelProtocol $TunnelProtocol `
        -AllowPartialPrecheck:$AllowPartialPrecheck `
        -RotateKey `
        -RedactUrl:$RedactUrl
} finally {
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}

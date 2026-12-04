#requires -Version 5.1
# Launch Chrome or Edge with loopback-only CDP (--remote-debugging-port=9222) for GemLatch auto-relay & delegate.
[CmdletBinding()]
param(
    [int]$CdpPort = 9222,
    [string]$Url = 'https://gemini.google.com/app',
    [string]$ProfileDir = (Join-Path (Split-Path -Parent $PSScriptRoot) '.runtime\chrome-cdp-profile')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$existing = Get-NetTCPConnection -LocalPort $CdpPort -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1
if ($null -ne $existing) {
    Write-Host "CDP port $CdpPort is already listening (PID $($existing.OwningProcess)). Auto-relay & delegate are ready!" -ForegroundColor Green
    exit 0
}

$candidates = @(
    "$env:ProgramFiles\Google\Chrome\Application\chrome.exe",
    "${env:ProgramFiles(x86)}\Google\Chrome\Application\chrome.exe",
    "$env:LOCALAPPDATA\Google\Chrome\Application\chrome.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe",
    "${env:ProgramFiles(x86)}\Microsoft\Edge\Application\msedge.exe"
)
$browserExe = $candidates | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
if (-not $browserExe) {
    throw 'Could not locate Chrome or Edge executable.'
}

New-Item -ItemType Directory -Path $ProfileDir -Force | Out-Null
$argsList = @(
    "--remote-debugging-port=$CdpPort",
    '--remote-allow-origins=http://127.0.0.1,http://localhost',
    "--user-data-dir=`"$ProfileDir`"",
    '--no-first-run',
    '--no-default-browser-check',
    $Url
)
$proc = Start-Process -FilePath $browserExe -ArgumentList $argsList -PassThru
for ($i = 0; $i -lt 30; $i++) {
    if (Get-NetTCPConnection -LocalPort $CdpPort -State Listen -ErrorAction SilentlyContinue) {
        Write-Host "Started $($proc.ProcessName) (PID $($proc.Id)) with loopback CDP on 127.0.0.1:$CdpPort" -ForegroundColor Green
        Write-Host "Profile dir: $ProfileDir (sign into Google once; cookies persist across restarts)" -ForegroundColor Cyan
        exit 0
    }
    Start-Sleep -Milliseconds 200
}
throw "Browser launched (PID $($proc.Id)) but port $CdpPort did not start listening within 6s."

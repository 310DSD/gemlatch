#requires -Version 5.1
# Read-only public endpoint check. Never prints the secret key.
[CmdletBinding()]
param(
    [string]$RuntimeDir = (Join-Path (Split-Path -Parent $PSScriptRoot) '.runtime'),
    [switch]$FullSmoke
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tunnelLog = Join-Path $RuntimeDir 'tunnel.log'
$keyFile = Join-Path $RuntimeDir 'secret.key'

if (-not (Test-Path -LiteralPath $tunnelLog -PathType Leaf)) {
    throw "No tunnel log at $tunnelLog. Run scripts/start.ps1 first, then retry."
}
$stream = [IO.File]::Open($tunnelLog, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
try {
    $reader = New-Object IO.StreamReader($stream)
    try { $log = $reader.ReadToEnd() }
    finally { $reader.Dispose() }
} finally { $stream.Dispose() }

$origin = [regex]::Match($log, 'https://[a-z0-9]+(?:-[a-z0-9]+)*\.trycloudflare\.com').Value
if (-not $origin) { throw "No Quick Tunnel origin found in $tunnelLog. Run scripts/start.ps1 first, then retry." }
$key = [IO.File]::ReadAllText($keyFile).TrimEnd([char[]]"`r`n")
if ($key -cnotmatch '^[A-Za-z0-9_-]{43}$') { throw "$keyFile is invalid" }
$endpoint = "$origin/mcp/$key"

function Show([string]$label, [scriptblock]$action) {
    try {
        $value = & $action
        Write-Host "$label -> $value" -ForegroundColor Green
        return $value
    } catch {
        $status = 0
        if ($null -ne $_.Exception.Response) { $status = [int]$_.Exception.Response.StatusCode }
        Write-Host "$label -> status $status ($($_.Exception.Message))" -ForegroundColor Yellow
        return $status
    }
}

Write-Host "Public origin: $origin" -ForegroundColor Cyan
Show 'GET /            (expect 404)' { (Invoke-WebRequest -Uri "$origin/" -TimeoutSec 20 -UseBasicParsing).StatusCode }
Show 'GET /health      (expect 403)' { (Invoke-WebRequest -Uri "$origin/health" -TimeoutSec 20 -UseBasicParsing).StatusCode }
Show 'POST /mcp/wrong  (expect 404)' {
    (Invoke-WebRequest -Uri "$origin/mcp/wrong-key" -Method Post -ContentType 'application/json' -Body '{}' -TimeoutSec 20 -UseBasicParsing).StatusCode
}

$initialize = @{
    jsonrpc = '2.0'; id = 1; method = 'initialize'
    params  = @{
        protocolVersion = '2025-11-25'; capabilities = @{}
        clientInfo = @{ name = 'public-mcp-check'; version = '1.0' }
    }
} | ConvertTo-Json -Depth 5 -Compress

$initResult = Show 'POST /mcp/<key>  (expect 200)' {
    $response = Invoke-WebRequest -Uri $endpoint -Method Post -ContentType 'application/json' `
        -Headers @{ Accept = 'application/json, text/event-stream' } -Body $initialize -TimeoutSec 25 -UseBasicParsing
    $json = $response.Content | ConvertFrom-Json
    "status $($response.StatusCode); protocol=$($json.result.protocolVersion); instructions=$($json.result.instructions.Length) chars"
}
if ($initResult -is [int] -and $initResult -ne 200) { throw 'Public initialize failed' }

$headers = @{ 'MCP-Protocol-Version' = '2025-11-25'; Accept = 'application/json, text/event-stream' }
$toolsBody = '{"jsonrpc":"2.0","id":2,"method":"tools/list"}'
Show 'POST tools/list (expect 200, 11 to 17 tools)' {
    $response = Invoke-WebRequest -Uri $endpoint -Method Post -ContentType 'application/json' -Headers $headers -Body $toolsBody -TimeoutSec 25 -UseBasicParsing
    $json = $response.Content | ConvertFrom-Json
    $names = @($json.result.tools | Select-Object -ExpandProperty name)
    "status $($response.StatusCode); count=$($names.Count); tools=$($names -join ',')"
}

if ($FullSmoke) {
    Show 'POST workspace_snapshot (read-only)' {
        $body = '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"workspace_snapshot","arguments":{"depth":1,"max_entries":20}}}'
        $response = Invoke-WebRequest -Uri $endpoint -Method Post -ContentType 'application/json' -Headers $headers -Body $body -TimeoutSec 30 -UseBasicParsing
        $json = $response.Content | ConvertFrom-Json
        $text = ($json.result.content | ForEach-Object { $_.text }) -join "`n"
        "status $($response.StatusCode); isError=$($json.result.isError); bytes=$([Text.Encoding]::UTF8.GetByteCount($text)); hasTree=$($text.Contains('[WORKSPACE TREE]'))"
    }
}
Write-Host 'Public verification complete (secret key never printed).' -ForegroundColor Cyan

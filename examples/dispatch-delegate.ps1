<#
.SYNOPSIS
Single-turn dispatch helper for `gemlatch delegate` on Windows PowerShell 5.1+.
#>
[CmdletBinding()]
param(
    [string]$TaskFile = '',

    [string]$TaskText = '',

    [string]$TargetDir = (Get-Location).Path,

    [ValidateSet('new', 'continue')]
    [string]$Mode = 'new',

    [ValidateSet('', 'recon', 'build', 'test', 'review')]
    [string]$Template = '',

    [string[]]$Acceptance = @(),

    [string[]]$AcceptanceNote = @(),

    [string]$AcceptanceCwd = '',

    [int]$AcceptanceTimeoutSec = 180,

    [int]$MaxAcceptanceRetries = 3,

    [int]$MaxStdoutBytes = 3072,

    [string]$ReportPath = '',

    [switch]$CrossReview,

    [string]$ReviewModel = '',

    [int]$ReviewTimeoutSec = 300,

    [switch]$FailOnReviewBlocker,

    [string]$BatchFile = '',

    [switch]$StopOnError,

    [string]$Mention = $(if ($env:GEMLATCH_MENTION) { $env:GEMLATCH_MENTION } else { 'gemlatch' }),

    [string]$UiMode = $env:GEMLATCH_UI_MODE,

    [string]$WebModel = $(if ($env:GEMLATCH_WEB_MODEL) { $env:GEMLATCH_WEB_MODEL } else { 'Hydrogen' }),

    [string]$GemlatchBin = $env:GEMLATCH_BIN,

    [int]$TimeoutSec = 600,

    [int]$ApprovalTimeoutSec = 180,

    [int]$Port = 3006,

    [int]$CdpPort = 9222,

    [switch]$Force,

    [switch]$AllowCrossRoot,

    [switch]$AutoSwitchWorkspace,

    [switch]$CheckOnly
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[Console]::InputEncoding = $utf8NoBom
[Console]::OutputEncoding = $utf8NoBom
$OutputEncoding = $utf8NoBom

function Write-ErrorJson([string]$ErrorCode, [string]$Message, [hashtable]$Extra = @{}, [int]$ExitCode = 1) {
    $payload = @{
        ok        = $false
        exit_code = $ExitCode
        error     = $ErrorCode
        message   = $Message
    }
    foreach ($k in $Extra.Keys) {
        $payload[$k] = $Extra[$k]
    }
    Write-Output ($payload | ConvertTo-Json -Compress -Depth 6)
}

function Resolve-GemlatchBinary([string]$Explicit) {
    if (-not [string]::IsNullOrWhiteSpace($Explicit)) {
        if (Test-Path -LiteralPath $Explicit) {
            return (Resolve-Path -LiteralPath $Explicit).Path
        }
        return $null
    }
    $fromPath = Get-Command gemlatch -ErrorAction SilentlyContinue
    if ($fromPath) {
        return $fromPath.Source
    }
    $fallback = Join-Path $PSScriptRoot '..\target\release\gemlatch.exe'
    if (Test-Path -LiteralPath $fallback) {
        return (Resolve-Path -LiteralPath $fallback).Path
    }
    return $null
}

$binPath = Resolve-GemlatchBinary $GemlatchBin
if (-not $binPath) {
    Write-ErrorJson 'gemlatch_not_found' 'Cannot locate gemlatch binary via -GemlatchBin, $env:GEMLATCH_BIN, PATH, or ..\target\release\gemlatch.exe.'
    exit 1
}

$isBatch = -not [string]::IsNullOrWhiteSpace($BatchFile)
$resolvedBatchFile = ''
$resolvedTaskFile = ''
$tempTaskFile = ''

if (-not $CheckOnly) {
    if ($isBatch) {
        if (-not (Test-Path -LiteralPath $BatchFile)) {
            Write-ErrorJson 'batch_file_missing' "Batch file not found: $BatchFile" @{} 1
            exit 1
        }
        $resolvedBatchFile = (Resolve-Path -LiteralPath $BatchFile).Path
    } else {
        if ([string]::IsNullOrWhiteSpace($TaskFile)) {
            if ([string]::IsNullOrWhiteSpace($TaskText)) {
                Write-ErrorJson 'missing_task_input' 'Provide -TaskFile, -TaskText, or -BatchFile.' @{} 1
                exit 1
            }
            $tempTaskFile = Join-Path ([System.IO.Path]::GetTempPath()) ("gemlatch-task-" + [System.Guid]::NewGuid().ToString('N') + ".md")
            [System.IO.File]::WriteAllText($tempTaskFile, $TaskText, $utf8NoBom)
            $resolvedTaskFile = $tempTaskFile
        } else {
            if (-not (Test-Path -LiteralPath $TaskFile)) {
                Write-ErrorJson 'task_file_missing' "Task file not found: $TaskFile" @{} 1
                exit 1
            }
            $resolvedTaskFile = (Resolve-Path -LiteralPath $TaskFile).Path
        }
    }
}

try {
if (-not (Test-Path -LiteralPath $TargetDir)) {
    Write-ErrorJson 'target_dir_missing' "Target directory not found: $TargetDir" @{} 1
    exit 1
}
$resolvedTargetDir = (Resolve-Path -LiteralPath $TargetDir).Path.TrimEnd('\', '/')

# Bypass system HTTP proxies for loopback /health check.
$healthUrl = "http://127.0.0.1:$Port/health"
$healthRaw = $null
try {
    if (Get-Command curl.exe -ErrorAction SilentlyContinue) {
        $healthRaw = & curl.exe --noproxy '*' -fsS --max-time 3 $healthUrl 2>$null
    } else {
        $healthRaw = (Invoke-WebRequest -UseBasicParsing -Uri $healthUrl -TimeoutSec 3).Content
    }
} catch {
    $healthRaw = $null
}

if ([string]::IsNullOrWhiteSpace($healthRaw)) {
    Write-ErrorJson 'gateway_unreachable' "Cannot reach gemlatch gateway at $healthUrl" @{} 10
    exit 10
}

try {
    $health = $healthRaw | ConvertFrom-Json
} catch {
    Write-ErrorJson 'gateway_invalid_health' "Invalid JSON returned from $healthUrl" @{} 10
    exit 10
}

if ($health.status -ne 'ok') {
    Write-ErrorJson 'gateway_unhealthy' "Gateway status is '$($health.status)'" @{} 10
    exit 10
}
if (-not $health.delegate) {
    Write-ErrorJson 'delegate_disabled' 'Gateway has delegate disabled; restart with --enable-delegate.' @{} 10
    exit 10
}

$unrestrictedFs = [bool]($health.PSObject.Properties['unrestricted_fs'] -and $health.unrestricted_fs)
$fsMode = if ($health.PSObject.Properties['fs_mode'] -and -not [string]::IsNullOrWhiteSpace([string]$health.fs_mode)) {
    [string]$health.fs_mode
} elseif ($unrestrictedFs) {
    'unrestricted'
} else {
    'sandbox'
}

$gatewayRoot = [string]$health.root
$needsWorkspaceSwitch = $false
$isSubdirOfRoot = $false
if (-not [string]::IsNullOrWhiteSpace($gatewayRoot)) {
    $resolvedRoot = $gatewayRoot
    if (Test-Path -LiteralPath $gatewayRoot) {
        $resolvedRoot = (Resolve-Path -LiteralPath $gatewayRoot).Path
    }
    $resolvedRootNorm = $resolvedRoot.TrimEnd('\', '/')
    $isSubdirOfRoot = $resolvedTargetDir.StartsWith("$resolvedRootNorm\", [System.StringComparison]::OrdinalIgnoreCase) -or
        $resolvedTargetDir.StartsWith("$resolvedRootNorm/", [System.StringComparison]::OrdinalIgnoreCase)
    $isInside = $resolvedTargetDir.Equals($resolvedRootNorm, [System.StringComparison]::OrdinalIgnoreCase) -or $isSubdirOfRoot

    if (-not $isInside -and -not $unrestrictedFs) {
        if ($AutoSwitchWorkspace) {
            $needsWorkspaceSwitch = $true
        } elseif (-not $AllowCrossRoot) {
            Write-ErrorJson 'outside_gateway_root' "TargetDir '$resolvedTargetDir' is outside gateway root '$resolvedRootNorm'. Pass -AutoSwitchWorkspace or -AllowCrossRoot to override." @{
                target_dir   = $resolvedTargetDir
                gateway_root = $resolvedRootNorm
                fs_mode      = $fsMode
            } 11
            exit 11
        }
    }
}

if ($CheckOnly) {
    $okPayload = @{
        ok              = $true
        binary          = $binPath
        gateway_root    = $gatewayRoot
        target_dir      = $resolvedTargetDir
        fs_mode         = $fsMode
        unrestricted_fs = $unrestrictedFs
        will_switch     = $needsWorkspaceSwitch
        is_batch        = $isBatch
        mode            = $Mode
        template        = $Template
        ui_mode         = $UiMode
        web_model       = $WebModel
    }
    Write-Output ($okPayload | ConvertTo-Json -Compress -Depth 4)
    exit 0
}

if ($isBatch) {
    $baseArgs = @(
        'delegate-batch',
        '--batch-file', $resolvedBatchFile,
        '--port', $Port.ToString(),
        '--cdp-port', $CdpPort.ToString(),
        '--max-stdout-bytes', $MaxStdoutBytes.ToString(),
        '--format', 'json'
    )
    if (-not [string]::IsNullOrWhiteSpace($Mention)) {
        $baseArgs += @('--mention', $Mention)
    }
    if (-not [string]::IsNullOrWhiteSpace($UiMode)) {
        $baseArgs += @('--ui-mode', $UiMode.Trim())
    }
    if (-not [string]::IsNullOrWhiteSpace($WebModel)) {
        $baseArgs += @('--web-model', $WebModel.Trim())
    }
    if ($StopOnError) {
        $baseArgs += '--stop-on-error'
    }
    if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
        $baseArgs += @('--report-path', $ReportPath.Trim())
    }
} else {
    $baseArgs = @(
        'delegate',
        '--task-file', $resolvedTaskFile,
        '--port', $Port.ToString(),
        '--cdp-port', $CdpPort.ToString(),
        '--timeout-sec', $TimeoutSec.ToString(),
        '--approval-timeout-sec', $ApprovalTimeoutSec.ToString(),
        '--max-stdout-bytes', $MaxStdoutBytes.ToString(),
        '--format', 'json'
    )

    if ($Mode -eq 'continue') {
        $baseArgs += '--continue'
    } else {
        $baseArgs += '--new-chat'
        if (-not [string]::IsNullOrWhiteSpace($Mention)) {
            $baseArgs += @('--mention', $Mention)
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($Template)) {
        $baseArgs += @('--template', $Template)
    }
    foreach ($cmd in $Acceptance) {
        if (-not [string]::IsNullOrWhiteSpace($cmd)) {
            $baseArgs += @('--acceptance', $cmd)
        }
    }
    foreach ($note in $AcceptanceNote) {
        if (-not [string]::IsNullOrWhiteSpace($note)) {
            $baseArgs += @('--acceptance-note', $note)
        }
    }
    $effectiveAcceptanceCwd = $AcceptanceCwd.Trim()
    if ([string]::IsNullOrWhiteSpace($effectiveAcceptanceCwd) -and $Acceptance.Count -gt 0 -and $isSubdirOfRoot) {
        $effectiveAcceptanceCwd = $resolvedTargetDir
    }
    if (-not [string]::IsNullOrWhiteSpace($effectiveAcceptanceCwd)) {
        $baseArgs += @('--acceptance-cwd', $effectiveAcceptanceCwd)
    }
    if ($Acceptance.Count -gt 0 -or $AcceptanceTimeoutSec -ne 180) {
        $baseArgs += @('--acceptance-timeout-sec', $AcceptanceTimeoutSec.ToString())
    }
    if ($Acceptance.Count -gt 0 -or $MaxAcceptanceRetries -ne 3) {
        $baseArgs += @('--max-acceptance-retries', $MaxAcceptanceRetries.ToString())
    }
    if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
        $baseArgs += @('--report-path', $ReportPath.Trim())
    }
    if ($CrossReview) {
        $baseArgs += '--cross-review'
    }
    if (-not [string]::IsNullOrWhiteSpace($ReviewModel)) {
        $baseArgs += @('--review-model', $ReviewModel.Trim())
    }
    if ($CrossReview -or $ReviewTimeoutSec -ne 300) {
        $baseArgs += @('--review-timeout-sec', $ReviewTimeoutSec.ToString())
    }
    if ($FailOnReviewBlocker) {
        $baseArgs += '--fail-on-review-blocker'
    }
    if (-not [string]::IsNullOrWhiteSpace($UiMode)) {
        $baseArgs += @('--ui-mode', $UiMode.Trim())
    }
    if (-not [string]::IsNullOrWhiteSpace($WebModel)) {
        $baseArgs += @('--web-model', $WebModel.Trim())
    }
    if ($Force) {
        $baseArgs += '--force'
    }
    if ($needsWorkspaceSwitch) {
        $baseArgs += @('--workspace', $resolvedTargetDir)
    }
}

function Invoke-DelegateOnce([string[]]$CmdArgs) {
    $stderrFile = [System.IO.Path]::GetTempFileName()
    try {
        $stdout = & $binPath @CmdArgs 2> $stderrFile
        $code = $LASTEXITCODE
        $stderr = if (Test-Path -LiteralPath $stderrFile) {
            [System.IO.File]::ReadAllText($stderrFile, $utf8NoBom)
        } else {
            ''
        }
        return @{
            Code   = $code
            Stdout = ($stdout -join "`n")
            Stderr = $stderr
        }
    } finally {
        if (Test-Path -LiteralPath $stderrFile) {
            Remove-Item -LiteralPath $stderrFile -Force -ErrorAction SilentlyContinue
        }
    }
}

$res = Invoke-DelegateOnce $baseArgs
# Retry once on new-chat cold-start input box timeout.
if (-not $isBatch -and ($res.Code -eq 1 -or $res.Code -eq 12) -and $Mode -eq 'new' -and $res.Stderr -match 'input box did not become ready within \d+s') {
    Start-Sleep -Seconds 2
    $res = Invoke-DelegateOnce $baseArgs
}

if (-not [string]::IsNullOrWhiteSpace($res.Stderr)) {
    [Console]::Error.WriteLine($res.Stderr.TrimEnd())
}
if (-not [string]::IsNullOrWhiteSpace($res.Stdout)) {
    Write-Output $res.Stdout.TrimEnd()
}
exit $res.Code
} finally {
    if (-not [string]::IsNullOrWhiteSpace($tempTaskFile) -and (Test-Path -LiteralPath $tempTaskFile)) {
        Remove-Item -LiteralPath $tempTaskFile -Force -ErrorAction SilentlyContinue
    }
}
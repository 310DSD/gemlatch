#requires -Version 5.1
[CmdletBinding()]
param(
    [int]$ApiLevel = 29,
    [switch]$SkipDownload,
    [string]$OutZip
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$cargoToml = Join-Path $repoRoot 'Cargo.toml'
$moduleSrc = Join-Path $repoRoot 'android-module'
$vendorDir = Join-Path $repoRoot 'vendor-bin\arm64-v8a'
$stageDir = Join-Path $repoRoot 'build\android-module-stage'
$distDir = Join-Path $repoRoot 'dist'

function Resolve-NdkBin {
    $candidates = @()
    if ($env:ANDROID_NDK_HOME) { $candidates += $env:ANDROID_NDK_HOME }
    if ($env:ANDROID_NDK_ROOT) { $candidates += $env:ANDROID_NDK_ROOT }
    foreach ($sdk in @($env:ANDROID_HOME, $env:ANDROID_SDK_ROOT, "$env:LOCALAPPDATA\Android\Sdk")) {
        if ($sdk -and (Test-Path (Join-Path $sdk 'ndk'))) {
            $versions = Get-ChildItem (Join-Path $sdk 'ndk') -Directory | Sort-Object Name -Descending
            foreach ($v in $versions) { $candidates += $v.FullName }
        }
    }
    foreach ($ndk in $candidates) {
        $bin = Join-Path $ndk 'toolchains\llvm\prebuilt\windows-x86_64\bin'
        if (Test-Path $bin) { return $bin }
    }
    throw 'Could not locate Android NDK LLVM prebuilt bin directory. Set ANDROID_NDK_HOME or ANDROID_HOME.'
}

function Resolve-RustToolchain {
    $toolchains = @(rustup toolchain list)
    foreach ($tc in $toolchains) {
        $name = ($tc -split '\s+')[0]
        if (-not $name) { continue }
        $verOut = & rustc "+$name" --version 2>$null
        if ($verOut -match 'rustc\s+(\d+)\.(\d+)\.') {
            $major = [int]$Matches[1]
            $minor = [int]$Matches[2]
            if ($major -gt 1 -or ($major -eq 1 -and $minor -ge 96)) {
                $targets = @(rustup target list --installed --toolchain $name)
                if ($targets -contains 'aarch64-linux-android') {
                    return $name
                }
            }
        }
    }
    throw 'No installed Rust toolchain >= 1.96 with target aarch64-linux-android found. Run: rustup toolchain install 1.100.1 --target aarch64-linux-android'
}

$ndkBin = Resolve-NdkBin
$clangCmd = Join-Path $ndkBin "aarch64-linux-android$ApiLevel-clang.cmd"
if (-not (Test-Path -LiteralPath $clangCmd)) {
    throw "NDK linker not found: $clangCmd"
}
$llvmAr = Join-Path $ndkBin 'llvm-ar.exe'
$llvmReadelf = Join-Path $ndkBin 'llvm-readelf.exe'
$toolchain = Resolve-RustToolchain

Write-Host "Using Rust toolchain : $toolchain" -ForegroundColor Cyan
Write-Host "Using NDK clang      : $clangCmd" -ForegroundColor Cyan

$env:RUSTUP_TOOLCHAIN = $toolchain
$env:CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER = $clangCmd
$env:CC_aarch64_linux_android = $clangCmd
$env:AR_aarch64_linux_android = $llvmAr

Write-Host 'Building gemlatch for aarch64-linux-android (release)...' -ForegroundColor Cyan
& cargo build --manifest-path $cargoToml --locked --release --target aarch64-linux-android
if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }

$gemlatchBin = Join-Path $repoRoot 'target\aarch64-linux-android\release\gemlatch'
if (-not (Test-Path -LiteralPath $gemlatchBin)) {
    throw "Built binary not found: $gemlatchBin"
}

$elfInfo = (& $llvmReadelf -h -l -d $gemlatchBin) -join "`n"
if ($elfInfo -notmatch 'Machine:\s+AArch64' -or $elfInfo -notmatch '/system/bin/linker64') {
    throw "Built gemlatch binary failed ELF AArch64 /system/bin/linker64 verification."
}
$needed = [regex]::Matches($elfInfo, '\(NEEDED\)\s+Shared library:\s+\[([^\]]+)\]') | ForEach-Object { $_.Groups[1].Value }
foreach ($lib in $needed) {
    if ($lib -notin @('libc.so', 'libdl.so', 'libm.so')) {
        throw "Unexpected dynamic library dependency in gemlatch: $lib"
    }
}
Write-Host "Verified gemlatch ELF deps: $($needed -join ', ')" -ForegroundColor Green

New-Item -ItemType Directory -Path $vendorDir -Force | Out-Null
$ngrokBin = Join-Path $vendorDir 'ngrok'
$cfBin = Join-Path $vendorDir 'cloudflared'

if (-not $SkipDownload) {
    if (-not (Test-Path -LiteralPath $ngrokBin)) {
        Write-Host 'Downloading ngrok linux-arm64...' -ForegroundColor Cyan
        $tgz = Join-Path $vendorDir 'ngrok-v3-stable-linux-arm64.tgz'
        Invoke-WebRequest -Uri 'https://bin.equinox.io/c/bNyj1mQVY4c/ngrok-v3-stable-linux-arm64.tgz' -OutFile $tgz -TimeoutSec 120
        & tar -xzf $tgz -C $vendorDir
        Remove-Item -LiteralPath $tgz -Force -ErrorAction SilentlyContinue
    }
    if (-not (Test-Path -LiteralPath $cfBin)) {
        Write-Host 'Downloading cloudflared linux-arm64...' -ForegroundColor Cyan
        Invoke-WebRequest -Uri 'https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64' -OutFile $cfBin -TimeoutSec 120
    }
}

foreach ($binPath in @($ngrokBin, $cfBin)) {
    if (-not (Test-Path -LiteralPath $binPath)) {
        throw "Missing tunnel binary: $binPath"
    }
    $info = (& $llvmReadelf -h $binPath) -join "`n"
    if ($info -notmatch 'Machine:\s+AArch64') {
        throw "Binary is not AArch64 ELF: $binPath"
    }
}
Write-Host 'Verified ngrok and cloudflared AArch64 static ELF headers.' -ForegroundColor Green

if (Test-Path -LiteralPath $stageDir) {
    Remove-Item -LiteralPath $stageDir -Recurse -Force
}
New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
Copy-Item -Path (Join-Path $moduleSrc '*') -Destination $stageDir -Recurse -Force

$binStage = Join-Path $stageDir 'bin'
New-Item -ItemType Directory -Path $binStage -Force | Out-Null
Copy-Item -LiteralPath $gemlatchBin -Destination (Join-Path $binStage 'gemlatch') -Force
Copy-Item -LiteralPath $ngrokBin -Destination (Join-Path $binStage 'ngrok') -Force
Copy-Item -LiteralPath $cfBin -Destination (Join-Path $binStage 'cloudflared') -Force

# Normalize all text/script files to LF (\n) for Android mksh compatibility.
$textFiles = Get-ChildItem -Path $stageDir -Recurse -File | Where-Object {
    $_.Extension -in @('.sh', '.prop', '.toml', '.html', '.md') -or
    $_.Name -in @('update-binary', 'updater-script')
}
foreach ($f in $textFiles) {
    $raw = [IO.File]::ReadAllText($f.FullName)
    $lf = $raw.Replace("`r`n", "`n").Replace("`r", "`n")
    [IO.File]::WriteAllText($f.FullName, $lf, (New-Object System.Text.UTF8Encoding($false)))
}

$versionLine = (Get-Content (Join-Path $moduleSrc 'module.prop') | Where-Object { $_ -like 'version=*' } | Select-Object -First 1)
$version = if ($versionLine) { ($versionLine -split '=', 2)[1].Trim() } else { 'v0.5.0-root' }

New-Item -ItemType Directory -Path $distDir -Force | Out-Null
if (-not $OutZip) {
    $OutZip = Join-Path $distDir "gemlatch4root-$version-arm64-v8a.zip"
}

$pyCode = @'
import os, sys, zipfile

stage_dir, out_zip = sys.argv[1], sys.argv[2]
exec_names = {"update-binary", "customize.sh", "service.sh", "action.sh", "uninstall.sh"}

with zipfile.ZipFile(out_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
    for root, dirs, files in os.walk(stage_dir):
        dirs.sort()
        files.sort()
        for fn in files:
            full = os.path.join(root, fn)
            rel = os.path.relpath(full, stage_dir).replace("\\", "/")
            is_exec = rel.startswith("bin/") or rel.startswith("scripts/") or fn in exec_names or fn.endswith(".sh")
            zi = zipfile.ZipInfo(rel)
            zi.create_system = 3  # Unix
            mode = 0o100755 if is_exec else 0o100644
            zi.external_attr = (mode & 0xFFFF) << 16
            with open(full, "rb") as fp:
                zf.writestr(zi, fp.read(), compress_type=zipfile.ZIP_DEFLATED)
'@

& python -c $pyCode $stageDir $OutZip
if ($LASTEXITCODE -ne 0) { throw 'Python zip packaging failed.' }

$zipItem = Get-Item -LiteralPath $OutZip
Write-Host ("Packaged module: {0} ({1:N2} MB)" -f $zipItem.FullName, ($zipItem.Length / 1MB)) -ForegroundColor Green

<#
.SYNOPSIS
    构建 Bangumini 桌面应用 Release 二进制并打包便携版 ZIP（含 SHA-256 与可选 Minisign 签名）。
#>
[CmdletBinding()]
param(
    [string]$Version,
    [string]$TargetDir = $(if ($env:LOCALAPPDATA) { Join-Path $env:LOCALAPPDATA "bangumini-native-target" } else { Join-Path $PSScriptRoot "..\target" }),
    [string]$OutputDir,
    [switch]$SkipBuild,
    [string]$MinisignKeyPath,
    [string]$MinisignPassword
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$NativeRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

if (-not $Version) {
    $CargoTomlPath = Join-Path $NativeRoot "Cargo.toml"
    $CargoToml = Get-Content -Path $CargoTomlPath -Raw -Encoding UTF8
    if ($CargoToml -match '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "Failed to detect workspace version from $CargoTomlPath"
    }
}
$NormalizedVersion = $Version.TrimStart('v', 'V')

if (-not $OutputDir) {
    $OutputDir = Join-Path $TargetDir "release"
}

if (-not $SkipBuild) {
    Push-Location $NativeRoot
    try {
        Write-Host "Building release binary Bangumini.exe (target-dir: $TargetDir)..."
        & cargo build --release -p bangumini-app --bin Bangumini --target-dir $TargetDir
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

$ExePath = Join-Path (Join-Path $TargetDir "release") "Bangumini.exe"
if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "Release binary not found at $ExePath"
}

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null

$StagingDir = Join-Path $OutputDir "portable-staging"
if (Test-Path -LiteralPath $StagingDir) {
    Remove-Item -LiteralPath $StagingDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $StagingDir | Out-Null

Copy-Item -LiteralPath $ExePath -Destination (Join-Path $StagingDir "Bangumini.exe") -Force
# 与 bangumini_platform::distribution::PORTABLE_MARKER_FILE 保持一致
$MarkerPath = Join-Path $StagingDir "Bangumini.portable"
[System.IO.File]::WriteAllBytes($MarkerPath, [byte[]]@())

$ZipName = "Bangumini_${NormalizedVersion}_portable.zip"
$ZipPath = Join-Path $OutputDir $ZipName
if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force
}

Compress-Archive -Path (Join-Path $StagingDir "*") -DestinationPath $ZipPath -Force

$HashHex = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
$Sha256Path = "$ZipPath.sha256"
[System.IO.File]::WriteAllText(
    $Sha256Path,
    "$HashHex  $ZipName`n",
    [System.Text.UTF8Encoding]::new($false)
)

$SigPath = $null
if ($MinisignKeyPath) {
    $MinisignCmd = Get-Command "minisign" -ErrorAction SilentlyContinue
    if (-not $MinisignCmd) {
        throw "MinisignKeyPath was specified, but 'minisign' executable was not found in PATH."
    }
    $SigPath = "$ZipPath.sig"
    if ($MinisignPassword) {
        $MinisignPassword | & $MinisignCmd.Source -S -s $MinisignKeyPath -m $ZipPath -x $SigPath
    } else {
        & $MinisignCmd.Source -S -s $MinisignKeyPath -m $ZipPath -x $SigPath
    }
    if ($LASTEXITCODE -ne 0) {
        throw "minisign failed with exit code $LASTEXITCODE"
    }
}

$ZipSize = (Get-Item -LiteralPath $ZipPath).Length
Write-Host "Portable package created:"
Write-Host "  ZIP:    $ZipPath ($ZipSize bytes)"
Write-Host "  SHA256: $Sha256Path ($HashHex)"
if ($SigPath) {
    Write-Host "  SIG:    $SigPath"
}

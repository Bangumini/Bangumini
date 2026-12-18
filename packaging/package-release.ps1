#requires -Version 7.0
[CmdletBinding()]
param(
    [string]$TargetDir = $(Join-Path $PSScriptRoot '../target'),
    [string]$OutputDir,
    [string]$MakensisPath = 'makensis.exe',
    [ValidateRange(1, 128)]
    [int]$Jobs = 1,
    [switch]$SkipBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$NativeRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$Version = & (Join-Path $PSScriptRoot 'get-workspace-version.ps1')
$TargetDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($TargetDir)
if (-not $OutputDir) {
    $OutputDir = Join-Path $NativeRoot 'target/dist'
}
$OutputDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDir)
$InstallerName = "Bangumini_${Version}_x64-setup.exe"
$ZipName = "Bangumini_${Version}_portable.zip"
foreach ($SignedOutput in @("$InstallerName.sig", 'latest.json')) {
    if (Test-Path -LiteralPath (Join-Path $OutputDir $SignedOutput)) {
        throw 'Refusing to overwrite a signed release; use a clean -OutputDir.'
    }
}
$Makensis = (Get-Command -Name $MakensisPath -CommandType Application | Select-Object -First 1).Source

if (-not $SkipBuild) {
    Push-Location $NativeRoot
    try {
        # 默认 host 目标保留本地 Windows x64 构建缓存的 release/ 路径。
        & cargo build --locked --release -j $Jobs -p bangumini-app --bin Bangumini --target-dir $TargetDir
        if ($LASTEXITCODE -ne 0) {
            throw "Cargo build failed (exit $LASTEXITCODE)."
        }
    } finally {
        Pop-Location
    }
}

$ExePath = Join-Path $TargetDir 'release/Bangumini.exe'
if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "Native release binary not found: $ExePath"
}
# 不发布标错架构的安装器，也检查 -SkipBuild 传入的产物。
$Reader = [IO.BinaryReader]::new([IO.File]::OpenRead($ExePath))
try {
    if ($Reader.ReadUInt16() -ne 0x5a4d) { throw 'Expected a Windows PE executable.' }
    $Reader.BaseStream.Position = 0x3c
    $Reader.BaseStream.Position = $Reader.ReadUInt32()
    if ($Reader.ReadUInt32() -ne 0x4550 -or $Reader.ReadUInt16() -ne 0x8664) {
        throw 'Expected a Windows x86-64 PE executable.'
    }
} finally {
    $Reader.Dispose()
}

New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
$Staging = (New-Item -ItemType Directory -Path (Join-Path $OutputDir ([guid]::NewGuid().ToString('N')))).FullName
try {
    # 两种包共用同一个暂存 EXE；不会二次构建或重新读取 Cargo 产物。
    $StagedTarget = Join-Path $Staging 'payload'
    $null = New-Item -ItemType Directory -Path (Join-Path $StagedTarget 'release')
    $StagedExe = Join-Path $StagedTarget 'release/Bangumini.exe'
    Copy-Item -LiteralPath $ExePath -Destination $StagedExe
    $InstallerPath = Join-Path $Staging $InstallerName
    Push-Location $PSScriptRoot
    try {
        & $Makensis "/DVERSION=$Version" "/DEXE_PATH=$StagedExe" "/DOUT_FILE=$InstallerPath" 'installer.nsi'
        if ($LASTEXITCODE -ne 0) {
            throw "NSIS compilation failed (exit $LASTEXITCODE)."
        }
    } finally {
        Pop-Location
    }
    if ((Get-Item -LiteralPath $InstallerPath).Length -eq 0) { throw 'NSIS output is empty.' }

    & (Join-Path $PSScriptRoot 'package-portable.ps1') -Version $Version -SkipBuild -TargetDir $StagedTarget -OutputDir $Staging
    foreach ($Name in @($InstallerName, $ZipName, "$ZipName.sha256")) {
        Move-Item -LiteralPath (Join-Path $Staging $Name) -Destination (Join-Path $OutputDir $Name) -Force
    }
} finally {
    Remove-Item -LiteralPath $Staging -Recurse -Force
}
Write-Host "Native packages: $OutputDir"

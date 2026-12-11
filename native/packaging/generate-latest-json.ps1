<#
.SYNOPSIS
    生成与 bangumini-core::updater::LatestReleaseManifest 兼容的 latest.json 更新清单。
#>
[CmdletBinding()]
param(
    [string]$Version,
    [Parameter(Mandatory = $true)]
    [string]$InstallerPath,
    [string]$SignaturePath,
    [string]$Signature,
    [string]$DownloadUrl,
    [string]$BaseUrl = "https://github.com/Bangumini/Bangumini/releases/download",
    [string]$PlatformKey = "windows-x86_64",
    [string]$Notes = "See the release page for changelog.",
    [string]$PubDate,
    [string]$OutFile,
    [switch]$WrapSignatureBase64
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
if ($NormalizedVersion -notmatch '^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$') {
    throw "Invalid semver version: '$Version'"
}
$TagVersion = "v$NormalizedVersion"

if (-not (Test-Path -LiteralPath $InstallerPath -PathType Leaf)) {
    throw "Installer file not found: $InstallerPath"
}
$InstallerItem = Get-Item -LiteralPath $InstallerPath

if (-not $Signature) {
    if (-not $SignaturePath) {
        $CandidateSig = "$($InstallerItem.FullName).sig"
        if (Test-Path -LiteralPath $CandidateSig -PathType Leaf) {
            $SignaturePath = $CandidateSig
        } else {
            throw "Either -Signature or -SignaturePath (or sidecar .sig file) must be provided."
        }
    }
    if (-not (Test-Path -LiteralPath $SignaturePath -PathType Leaf)) {
        throw "Signature file not found: $SignaturePath"
    }
    $Signature = (Get-Content -LiteralPath $SignaturePath -Raw -Encoding UTF8).Trim()
}

if ([string]::IsNullOrWhiteSpace($Signature)) {
    throw "Updater signature cannot be empty."
}

if ($WrapSignatureBase64 -and ($Signature -match '(?m)^untrusted comment:')) {
    $SigBytes = [System.Text.Encoding]::UTF8.GetBytes($Signature)
    $Signature = [System.Convert]::ToBase64String($SigBytes)
}

if (-not $DownloadUrl) {
    $Base = $BaseUrl.TrimEnd('/')
    $DownloadUrl = "$Base/$TagVersion/$($InstallerItem.Name)"
}

if (-not $PubDate) {
    $PubDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
}

if (-not $OutFile) {
    $OutFile = Join-Path $InstallerItem.DirectoryName "latest.json"
}

$Manifest = [ordered]@{
    version   = $TagVersion
    notes     = $Notes
    pub_date  = $PubDate
    platforms = [ordered]@{
        $PlatformKey = [ordered]@{
            signature = $Signature
            url       = $DownloadUrl
        }
    }
}

$Json = $Manifest | ConvertTo-Json -Depth 4
$OutDir = Split-Path -Path $OutFile -Parent
if ($OutDir) {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
}
[System.IO.File]::WriteAllText(
    $OutFile,
    "$Json`n",
    [System.Text.UTF8Encoding]::new($false)
)

Write-Host "Generated $OutFile for $TagVersion ($PlatformKey -> $DownloadUrl)"

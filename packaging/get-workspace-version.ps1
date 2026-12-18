#requires -Version 7.0
[CmdletBinding()]
param([string]$ReleaseTag)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Manifest = Join-Path $PSScriptRoot '../Cargo.toml'
$Toml = Get-Content -LiteralPath $Manifest -Raw
$Section = [regex]::Match($Toml, '(?ms)^\[workspace\.package\][^\S\r\n]*\r?$\n(.*?)(?=^\s*\[|\z)')
$Versions = [regex]::Matches($Section.Groups[1].Value, '(?m)^\s*version\s*=\s*"([^"\r\n]+)"[^\S\r\n]*(?:#[^\r\n]*)?\r?$')
if ($Versions.Count -ne 1) {
    throw 'Expected exactly one version in Cargo.toml [workspace.package].'
}
$Version = $Versions[0].Groups[1].Value
# NSIS 文件版本资源需要纯数字的三段版本，第四段由安装脚本补为 0。
if ($Version -cnotmatch '\A(?:0|[1-9][0-9]{0,4})(?:\.(?:0|[1-9][0-9]{0,4})){2}\z' -or
    @($Version.Split('.') | Where-Object { [int]$_ -gt 65535 }).Count -gt 0) {
    throw 'Expected a three-part Cargo workspace version compatible with Windows version resources.'
}
if ($PSBoundParameters.ContainsKey('ReleaseTag') -and $ReleaseTag -cne "v$Version") {
    throw "Release tag must exactly match the native Cargo workspace version (v$Version)."
}
$Version

#requires -Version 7.4
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string]$InstallerPath,
    [string]$MinisignPath = 'minisign.exe',
    # 仅供本地合成密钥测试；发版工作流始终使用客户端内置公钥。
    [string]$TestPublicKeyPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Installer = Get-Item -LiteralPath $InstallerPath
$Version = & (Join-Path $PSScriptRoot 'get-workspace-version.ps1')
if ($Installer.PSIsContainer -or $Installer.Length -eq 0 -or $Installer.Name -cne "Bangumini_${Version}_x64-setup.exe") {
    throw "Expected the nonempty Bangumini_${Version}_x64-setup.exe installer."
}
$Minisign = (Get-Command -Name $MinisignPath -CommandType Application | Select-Object -First 1).Source
$Envelope = $env:TAURI_SIGNING_PRIVATE_KEY
$Password = [string]$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD
if ([string]::IsNullOrWhiteSpace($Envelope)) { throw 'TAURI_SIGNING_PRIVATE_KEY is missing.' }
if ($Password -match '[\x00\r\n]') { throw 'The signing password cannot contain NUL or a line break.' }

function Invoke-Minisign {
    param([string[]]$Arguments, [switch]$Sign)
    $Info = [Diagnostics.ProcessStartInfo]::new($Minisign)
    $Info.UseShellExecute = $false
    $Info.CreateNoWindow = $true
    $Info.RedirectStandardOutput = $true
    $Info.RedirectStandardError = $true
    $Info.RedirectStandardInput = $true
    $Info.StandardInputEncoding = [Text.UTF8Encoding]::new($false)
    foreach ($Argument in $Arguments) { $Info.ArgumentList.Add($Argument) }
    foreach ($Name in @('TAURI_SIGNING_PRIVATE_KEY', 'TAURI_SIGNING_PRIVATE_KEY_PASSWORD', 'MINISIGN_PASSWORD')) {
        $null = $Info.Environment.Remove($Name)
    }
    if ($Sign) { $Info.Environment['MINISIGN_PASSWORD'] = $Password }
    $Process = [Diagnostics.Process]::Start($Info)
    try {
        # 丢弃输出，避免失败诊断意外泄漏密码或其他密钥材料。
        $Stdout = $Process.StandardOutput.BaseStream.CopyToAsync([IO.Stream]::Null)
        $Stderr = $Process.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
        try {
            if ($Sign) { $Process.StandardInput.Write("$Password`n") }
            $Process.StandardInput.Close()
        } catch [IO.IOException] {
            # 不加密的私钥不读取 stdin；仍须检查退出码和签名。
        }
        if (-not $Process.WaitForExit(60000)) {
            $Process.Kill($true)
            $Process.WaitForExit()
            throw 'Minisign timed out.'
        }
        $null = $Stdout.GetAwaiter().GetResult()
        $null = $Stderr.GetAwaiter().GetResult()
        if ($Process.ExitCode -ne 0) {
            $Operation = if ($Sign) { 'signing (check the configured key and password)' } else { 'verification (installer or public key mismatch)' }
            throw "Minisign $Operation failed (exit $($Process.ExitCode))."
        }
    } finally {
        $Process.Dispose()
    }
}

$OutputSignature = "$($Installer.FullName).sig"
$OutputManifest = Join-Path $Installer.DirectoryName 'latest.json'
if ((Test-Path -LiteralPath $OutputSignature) -or (Test-Path -LiteralPath $OutputManifest)) {
    throw 'Refusing to reuse existing signature or manifest; package into a clean directory.'
}
$Temp = [IO.Directory]::CreateTempSubdirectory('bangumini-sign-').FullName
$Complete = $false
try {
    $PrivateKey = Join-Path $Temp 'updater.key'
    $PublicKey = Join-Path $Temp 'updater.pub'
    $RawSignature = Join-Path $Temp 'updater.minisig'
    try {
        [byte[]]$DecodedKey = [Convert]::FromBase64String($Envelope)
        try {
            $KeyText = [Text.UTF8Encoding]::new($false, $true).GetString($DecodedKey)
            if ($KeyText -cnotmatch '\Auntrusted comment:[^\r\n]*\r?\n([A-Za-z0-9+/]+={0,2})(?:\r?\n)?\z') {
                throw 'Invalid Minisign key text.'
            }
            $KeyBlob = [Convert]::FromBase64String($Matches[1])
            try {
                if ($KeyBlob.Length -ne 158 -or $KeyBlob[0] -ne 0x45 -or $KeyBlob[1] -ne 0x64) {
                    throw 'Invalid Minisign key packet.'
                }
            } finally {
                [array]::Clear($KeyBlob)
            }
            [IO.File]::WriteAllBytes($PrivateKey, $DecodedKey)
        } finally {
            [array]::Clear($DecodedKey)
        }
    } catch {
        throw 'TAURI_SIGNING_PRIVATE_KEY must be a Base64-wrapped Minisign private key.'
    }

    if ($TestPublicKeyPath) {
        Copy-Item -LiteralPath $TestPublicKeyPath -Destination $PublicKey
    } else {
        # 直接使用客户端的生产信任锚，防止发布可签名但客户端不信任的安装器。
        $Verifier = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../crates/bangumini-core/src/updater/verify.rs') -Raw
        if ($Verifier -cnotmatch '(?m)^pub const BANGUMINI_UPDATER_PUBKEY: &str = "([A-Za-z0-9+/=]+)";\r?$') {
            throw 'Could not read the embedded production updater public key.'
        }
        [IO.File]::WriteAllBytes($PublicKey, [Convert]::FromBase64String($Matches[1]))
    }
    Invoke-Minisign -Sign -Arguments @('-S', '-s', $PrivateKey, '-m', $Installer.FullName, '-x', $RawSignature)
    Invoke-Minisign -Arguments @('-V', '-p', $PublicKey, '-m', $Installer.FullName, '-x', $RawSignature)

    $SignatureBytes = [IO.File]::ReadAllBytes($RawSignature)
    $SignatureText = [Text.UTF8Encoding]::new($false, $true).GetString($SignatureBytes)
    if ($SignatureText -cnotmatch '\Auntrusted comment:[^\r\n]*\r?\n([A-Za-z0-9+/]+={0,2})\r?\ntrusted comment:[^\r\n]*\r?\n[A-Za-z0-9+/]+={0,2}(?:\r?\n)?\z') {
        throw 'Expected a four-line Minisign signature.'
    }
    $Packet = [Convert]::FromBase64String($Matches[1])
    if ($Packet.Length -ne 74 -or $Packet[0] -ne 0x45 -or $Packet[1] -ne 0x44) {
        throw 'Expected a prehashed Minisign signature (ED) for the native updater.'
    }
    # 旧 Tauri updater 直接解码外层 Base64；签名文本里的换行按原始字节保留。
    $Signature = [Convert]::ToBase64String($SignatureBytes)
    & (Join-Path $PSScriptRoot 'generate-latest-json.ps1') -Version $Version -InstallerPath $Installer.FullName -Signature $Signature -OutFile $OutputManifest
    [IO.File]::WriteAllText($OutputSignature, $Signature, [Text.UTF8Encoding]::new($false))
    $Complete = $true
} finally {
    try {
        Remove-Item -LiteralPath $Temp -Recurse -Force
    } finally {
        if (-not $Complete) {
            foreach ($Path in @($OutputSignature, $OutputManifest)) {
                if (Test-Path -LiteralPath $Path) { Remove-Item -LiteralPath $Path -Force }
            }
        }
    }
}
Write-Host "Verified updater signature for $($Installer.Name)."

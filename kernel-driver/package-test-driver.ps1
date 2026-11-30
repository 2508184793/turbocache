param(
    [Parameter(Mandatory)] [string]$Inf2Cat,
    [Parameter(Mandatory)] [string]$SignTool
)

$ErrorActionPreference = 'Stop'
$Inf2Cat = (Resolve-Path -LiteralPath $Inf2Cat).Path
$SignTool = (Resolve-Path -LiteralPath $SignTool).Path
$repo = Split-Path -Parent $PSScriptRoot
$desktop = Join-Path $repo 'ui/TurboCache.Wpf/bin/Release/TurboCache.exe'
$sys = Join-Path $repo 'target/windows-driver/TurboCacheDrv.sys'
$service = Join-Path $repo 'target/release/turbocache-service.exe'
foreach ($file in @($desktop, $sys, $service)) {
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { throw "请先构建：$file" }
}

$stage = Join-Path $repo ('target/native-l2-driver-kit/' + [guid]::NewGuid().ToString('N'))
$bundle = Join-Path $stage 'TurboCache-VolumeFilter-Test-x64'
$driver = Join-Path $bundle 'driver'
$null = New-Item -ItemType Directory -Path $driver
Copy-Item -LiteralPath $desktop,$service -Destination $bundle
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'inf/TurboCacheDrv.inf'),$sys -Destination $driver
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'package/Bind-TestVolume.ps1'),(Join-Path $PSScriptRoot 'package/VolumeFilter.cs') -Destination $bundle
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'package/Test-OriginalVolumeL2.ps1') -Destination $bundle
Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'package/TEST-README.md') -Destination $bundle

# Sign only copies; never add the test certificate to the build machine's trust stores.
$pfx = Join-Path $stage 'private-test-signing.pfx'
$password = [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(16))
$rsa = [Security.Cryptography.RSA]::Create(3072)
$cert = $null
try {
    $req = [Security.Cryptography.X509Certificates.CertificateRequest]::new(
        'CN=TurboCache Isolated Driver Test', $rsa, [Security.Cryptography.HashAlgorithmName]::SHA256,
        [Security.Cryptography.RSASignaturePadding]::Pkcs1)
    $eku = [Security.Cryptography.OidCollection]::new()
    $null = $eku.Add([Security.Cryptography.Oid]::new('1.3.6.1.5.5.7.3.3'))
    $req.CertificateExtensions.Add([Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]::new($eku, $false))
    $req.CertificateExtensions.Add([Security.Cryptography.X509Certificates.X509KeyUsageExtension]::new(
        [Security.Cryptography.X509Certificates.X509KeyUsageFlags]::DigitalSignature, $true))
    $cert = $req.CreateSelfSigned([DateTimeOffset]::UtcNow.AddDays(-1), [DateTimeOffset]::UtcNow.AddDays(90))
    [IO.File]::WriteAllBytes($pfx, $cert.Export([Security.Cryptography.X509Certificates.X509ContentType]::Pfx, $password))
    $publicCert = Join-Path $driver 'TurboCache-Test.cer'
    [IO.File]::WriteAllBytes($publicCert, $cert.Export([Security.Cryptography.X509Certificates.X509ContentType]::Cert))

    $signedSys = Join-Path $driver 'TurboCacheDrv.sys'
    & $SignTool sign /fd SHA256 /f $pfx /p $password $signedSys
    if ($LASTEXITCODE -ne 0) { throw '驱动测试签名失败。' }

    & $Inf2Cat "/driver:$driver" /os:10_NI_X64,10_GE_X64 /uselocaltime
    if ($LASTEXITCODE -ne 0) { throw '驱动目录文件生成失败。' }
    $catalog = Join-Path $driver 'TurboCacheDrv.cat'
    & $SignTool sign /fd SHA256 /f $pfx /p $password $catalog
    if ($LASTEXITCODE -ne 0) { throw '目录文件测试签名失败。' }

    $signed = Get-AuthenticodeSignature -LiteralPath $signedSys
    if ($signed.SignerCertificate.Thumbprint -ne $cert.Thumbprint -or $signed.Status -in @('NotSigned','HashMismatch')) {
        throw '驱动签名未通过文件与证书匹配检查。'
    }
    Add-Type -AssemblyName System.Security.Cryptography.Pkcs
    $cms = [Security.Cryptography.Pkcs.SignedCms]::new()
    $cms.Decode([IO.File]::ReadAllBytes($catalog))
    $cms.CheckSignature($true)
    if ($cms.SignerInfos.Count -ne 1 -or $cms.SignerInfos[0].Certificate.Thumbprint -ne $cert.Thumbprint) {
        throw '目录签名和测试证书不匹配。'
    }
} finally {
    if ([IO.File]::Exists($pfx)) { [IO.File]::Delete($pfx) }
    if ($cert) { $cert.Dispose() }
    $rsa.Dispose()
}

$manifest = Join-Path $bundle 'SHA256SUMS.txt'
Get-ChildItem -LiteralPath $bundle -File -Recurse | Sort-Object FullName | ForEach-Object {
    $file = [IO.Path]::GetRelativePath($bundle, $_.FullName).Replace('\', '/')
    '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName).Hash.ToLowerInvariant(), $file
} | Set-Content -LiteralPath $manifest -Encoding utf8

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$zip = Join-Path $repo "target/TurboCache-VolumeFilter-Test-x64-$stamp.zip"
if (Test-Path -LiteralPath $zip) { throw '同名 ZIP 已存在，请重新打包。' }
Compress-Archive -LiteralPath $bundle -DestinationPath $zip -CompressionLevel Optimal
Get-FileHash -LiteralPath $zip

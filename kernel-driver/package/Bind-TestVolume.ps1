[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)] [ValidatePattern('^[A-Za-z]:?$')] [string]$Drive,
    [ValidateSet('Preview', 'Attach', 'Detach')] [string]$Action = 'Preview'
)

$ErrorActionPreference = 'Stop'
$Drive = $Drive.Substring(0, 1).ToUpperInvariant() + ':'
if (-not ('TurboCache.TestKit.VolumeFilter' -as [type])) {
    Add-Type -Path (Join-Path $PSScriptRoot 'VolumeFilter.cs')
}
$partition = Get-Partition -DriveLetter $Drive.Substring(0, 1)
$target = [TurboCache.TestKit.VolumeFilter]::Inspect($Drive)
if ($target.DiskNumber -ne $partition.DiskNumber -or $target.PartitionNumber -ne $partition.PartitionNumber) {
    throw '卷盘符和设备实例未能交叉验证。'
}
if ($Action -eq 'Preview') {
    $target
    return
}

$computer = Get-CimInstance Win32_ComputerSystem
$isGuest = ($computer.Manufacturer -eq 'Microsoft Corporation' -and $computer.Model -eq 'Virtual Machine') -or
    $computer.Manufacturer -match 'VMware|innotek|QEMU|Xen' -or
    $computer.Model -match 'VirtualBox|KVM|Parallels Virtual Platform|VMware Virtual Platform'
if (-not $isGuest) { throw '绑定与解除绑定只允许在受识别的隔离 Windows 虚拟机里执行。' }

$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw '请以管理员身份在测试虚拟机运行。'
}
$disk = Get-Disk -Number $partition.DiskNumber
if ($partition.IsBoot -or $partition.IsSystem -or $disk.IsBoot -or $disk.IsSystem -or $Drive -eq $env:SystemDrive) {
    throw '请选择独立的测试数据盘。'
}

if (-not $PSCmdlet.ShouldProcess("$Drive ($($target.InstanceId))", $Action)) { return }

if ($Action -eq 'Attach') {
    if (-not [TurboCache.TestKit.VolumeFilter]::TestSigningAllowed()) {
        throw 'Windows 当前不允许加载测试签名的驱动。未安装驱动或修改卷过滤配置。'
    }
    $class = 'HKLM:\SYSTEM\CurrentControlSet\Control\Class\{71A27CDD-812A-11D0-BEC7-08002BE2092F}'
    $classFilters = Get-ItemPropertyValue -LiteralPath $class -Name UpperFilters -ErrorAction SilentlyContinue
    if ($classFilters -contains 'TurboCacheDrv') {
        throw '检测到旧版全局卷过滤器配置。请在干净的虚拟机快照中测试。'
    }
    $driverFolder = Join-Path $PSScriptRoot 'driver'
    $certPath = Join-Path $driverFolder 'TurboCache-Test.cer'
    $cert = [Security.Cryptography.X509Certificates.X509Certificate2]::new($certPath)
    try {
        foreach ($file in @('TurboCacheDrv.sys', 'TurboCacheDrv.cat')) {
            $signature = Get-AuthenticodeSignature -LiteralPath (Join-Path $driverFolder $file)
            if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -ne $cert.Thumbprint) {
                throw '此虚拟机未信任随包测试证书，或驱动包签名无法验证。'
            }
        }
    } finally { $cert.Dispose() }

    $inf = Join-Path $driverFolder 'TurboCacheDrv.inf'
    & "$env:SystemRoot\System32\pnputil.exe" /add-driver $inf /install
    if ($LASTEXITCODE -notin @(0, 3010)) { throw "Windows 未接受测试驱动包（退出码 $LASTEXITCODE）。" }
    if (-not (Test-Path -LiteralPath 'HKLM:\SYSTEM\CurrentControlSet\Services\TurboCacheDrv')) {
        throw '驱动服务尚未注册。没有写入卷过滤器配置。'
    }
}

[TurboCache.TestKit.VolumeFilter]::SetBinding(
    $Drive, $target.InstanceId, $target.DiskNumber, $target.PartitionNumber, $Action -eq 'Attach'
)
'卷的过滤器配置已更新。重启测试虚拟机后应用变更。'

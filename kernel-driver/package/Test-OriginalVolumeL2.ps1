param(
    [Parameter(Mandatory)] [string]$TaskId,
    [Parameter(Mandatory)] [string]$File,
    [ValidateRange(1, 65535)] [int]$Port = 17890
)

$ErrorActionPreference = 'Stop'
$item = Get-Item -LiteralPath $File
if ($item.PSIsContainer -or $item.Length -lt 65536 -or $item.FullName -notmatch '^[A-Za-z]:\\') {
    throw '请选择源盘符下已有的本地文件，至少 64 KiB。'
}
if (($item.Attributes -band [IO.FileAttributes]::Compressed) -or
    ($item.Attributes -band [IO.FileAttributes]::SparseFile) -or
    ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    throw '请选择普通、未压缩、非稀疏的测试文件。'
}
if (-not ('TurboCache.TestKit.VolumeFilter' -as [type])) {
    Add-Type -Path (Join-Path $PSScriptRoot 'VolumeFilter.cs')
}

$volume = $item.FullName.Substring(0, 2).ToUpperInvariant()
$api = "http://127.0.0.1:$Port/api"
$id = [uri]::EscapeDataString($TaskId)
$task = Invoke-RestMethod -Uri "$api/tasks/$id" -TimeoutSec 5
if (-not $task.native_volume_active -or $task.config.target.WindowsVolume.volume_letter -ne $volume) {
    throw "任务尚未接管原盘 $volume。"
}
# This is an explicit cold-cache test for the supplied test task.
$null = Invoke-RestMethod -Method Post -Uri "$api/tasks/$id/clear" -TimeoutSec 10
$statsUri = "$api/driver/volumes/$($volume.Substring(0, 1))"
$before = (Invoke-RestMethod -Uri $statsUri -TimeoutSec 5).stats
$first = [TurboCache.TestKit.VolumeFilter]::HashFirstUnbufferedRead($item.FullName)

$filled = $null
$deadline = [DateTime]::UtcNow.AddSeconds(5)
do {
    $filled = (Invoke-RestMethod -Uri $statsUri -TimeoutSec 5).stats
    if ($filled.l2_fill_bytes -gt $before.l2_fill_bytes) { break }
    Start-Sleep -Milliseconds 150
} while ([DateTime]::UtcNow -lt $deadline)
if ($filled.l2_fill_bytes -le $before.l2_fill_bytes) {
    throw "未观察到从原盘 $volume 读取后填充 L2。"
}

$second = [TurboCache.TestKit.VolumeFilter]::HashFirstUnbufferedRead($item.FullName)
$after = (Invoke-RestMethod -Uri $statsUri -TimeoutSec 5).stats
if ($first -ne $second) { throw '两次读取的内容不一致。' }
if ($after.l2_hit_bytes -le $filled.l2_hit_bytes) {
    throw "第二次从原盘 $volume 读取后未观察到 L2 命中。"
}
[pscustomobject]@{
    SourceVolume = $volume
    FilledBytes = $filled.l2_fill_bytes - $before.l2_fill_bytes
    HitBytes = $after.l2_hit_bytes - $filled.l2_hit_bytes
    DataHash = $second
}

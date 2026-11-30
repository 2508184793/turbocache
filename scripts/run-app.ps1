$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$wpfExe = Join-Path $root "TurboCache.exe"

if (-not (Test-Path $wpfExe)) {
    Write-Host "尚未编译，正在执行 scripts\build-all.ps1 ..." -ForegroundColor Yellow
    & (Join-Path $PSScriptRoot "build-all.ps1")
}

Write-Host "正在启动单文件桌面控制台: $wpfExe" -ForegroundColor Green
Start-Process -FilePath $wpfExe -WorkingDirectory $root

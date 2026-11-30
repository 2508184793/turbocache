$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

Write-Host "=== [1/3] 编译 Rust 核心引擎、控制服务与 CLI (Release) ===" -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "Rust Release 编译失败" }

Write-Host "=== [2/3] 运行 turbocache-core 单元测试 ===" -ForegroundColor Cyan
cargo test -p turbocache-core
if ($LASTEXITCODE -ne 0) { throw "turbocache-core 单元测试失败" }

Write-Host "=== [3/3] 编译 C# WPF 原生桌面端 ===" -ForegroundColor Cyan
$msbuildCandidates = @(
    "D:\env\Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\MSBuild.exe",
    "D:\app\Microsoft Visual Studio\2022\Preview\MSBuild\Current\Bin\MSBuild.exe",
    "C:\Program Files\Microsoft Visual Studio\2022\Community\MSBuild\Current\Bin\MSBuild.exe",
    "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\MSBuild\Current\Bin\MSBuild.exe"
)
$msbuild = $msbuildCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $msbuild) {
    throw "未找到 VS2022 MSBuild.exe，请安装 Visual Studio Build Tools。"
}

& $msbuild "ui\TurboCache.Wpf\TurboCache.Wpf.csproj" /p:Configuration=Release /v:minimal
if ($LASTEXITCODE -ne 0) { throw "WPF 编译失败" }

# 输出单文件双击即用版到项目根目录
$outDir = Join-Path $root "ui\TurboCache.Wpf\bin\Release"
$standaloneExe = Join-Path $root "TurboCache.exe"
Copy-Item (Join-Path $outDir "TurboCache.exe") $standaloneExe -Force
Copy-Item (Join-Path $root "target\release\turbocache.exe") (Join-Path $outDir "turbocache-cli.exe") -Force

$sizeKb = [Math]::Round((Get-Item $standaloneExe).Length / 1KB, 1)
Write-Host "`n构建全部成功！单文件双击版已生成: $standaloneExe ($sizeKb KB)" -ForegroundColor Green

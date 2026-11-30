param(
    [Parameter(Mandatory)] [string]$KitRoot,
    [Parameter(Mandatory)] [string]$CompilerBin,
    [string]$KitVersion = "10.0.26100.0",
    [string]$FrameworkVersion = "1.31",
    [string]$SdkInclude
)

$ErrorActionPreference = "Stop"
$kit = (Resolve-Path -LiteralPath $KitRoot).Path
$compiler = (Resolve-Path -LiteralPath $CompilerBin).Path
$include = Join-Path $kit "Include/$KitVersion"
$frameworkInclude = Join-Path $kit "Include/wdf/kmdf/$FrameworkVersion"
$kernelLib = Join-Path $kit "Lib/$KitVersion/km/x64"
$frameworkLib = Join-Path $kit "Lib/wdf/kmdf/x64/$FrameworkVersion"
$source = Join-Path $PSScriptRoot "src"
$output = Join-Path (Split-Path -Parent $PSScriptRoot) "target/windows-driver"
$null = New-Item -ItemType Directory -Force -Path $output

$version = [version]$FrameworkVersion
$compileOptions = @(
    "/nologo", "/c", "/kernel", "/W4", "/WX", "/external:W0", "/O2", "/GS", "/Zl", "/guard:cf",
    "/D_AMD64_", "/DAMD64", "/D_WIN64", "/D_WIN32_WINNT=0x0A00",
    "/DNTDDI_VERSION=0x0A000008", "/DKMDF_VERSION_MAJOR=$($version.Major)",
    "/DKMDF_VERSION_MINOR=$($version.Minor)",
    "/external:I$include/km", "/external:I$include/shared", "/external:I$frameworkInclude",
    "/external:I$compiler/../../../include"
)
if ($SdkInclude) {
    $sdk = (Resolve-Path -LiteralPath $SdkInclude).Path
    $compileOptions += @("/external:I$sdk/shared", "/external:I$sdk/ucrt")
} elseif (-not (Test-Path -LiteralPath (Join-Path $include "shared/ntdef.h"))) {
    throw "This WDK does not include the SDK headers. Pass the versioned SDK Include directory with -SdkInclude."
}

$objects = foreach ($unit in @("driver", "filter", "cache_core", "broker")) {
    $object = Join-Path $output "$unit.obj"
    & (Join-Path $compiler "cl.exe") @compileOptions "/Fo$object" (Join-Path $source "$unit.c") | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "Driver compilation failed for $unit (exit $LASTEXITCODE)" }
    $object
}

$driver = Join-Path $output "TurboCacheDrv.sys"
$linkOptions = @(
    "/NOLOGO", "/DRIVER", "/SUBSYSTEM:NATIVE", "/MACHINE:X64", "/NODEFAULTLIB",
    "/MANIFEST:NO", "/INCREMENTAL:NO", "/DYNAMICBASE", "/NXCOMPAT", "/GUARD:CF",
    "/ENTRY:FxDriverEntry", "/OUT:$driver"
)
$libraries = @(
    (Join-Path $kernelLib "ntoskrnl.lib")
    (Join-Path $kernelLib "BufferOverflowFastFailK.lib")
    (Join-Path $frameworkLib "wdfdriverentry.lib")
    (Join-Path $frameworkLib "wdfldr.lib")
)
& (Join-Path $compiler "link.exe") @linkOptions @objects @libraries
if ($LASTEXITCODE -ne 0) { throw "Driver link failed (exit $LASTEXITCODE)" }
Get-Item -LiteralPath $driver

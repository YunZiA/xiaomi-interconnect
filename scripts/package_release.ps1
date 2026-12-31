#requires -Version 5.1
<#
.SYNOPSIS
  构建 Windows (MSVC) 发布包。

.DESCRIPTION
  编译唯一的 xiaomi_interconnect.exe（GUI + 托盘 + 运行时 + 入站服务线程 + 内嵌图片资源），
  装配到 dist/ 并打包为 zip。
  等价于 Linux 侧的 scripts/package_release.sh。

.PARAMETER SkipBuild
  复用已有的 target/release 产物，只重新装配与打包。

.PARAMETER NoZip
  只装配目录，不压缩。

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts/package_release.ps1

.EXAMPLE
  pwsh ./scripts/package_release.ps1 -SkipBuild
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [switch]$NoZip
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RootDir = Split-Path -Parent $PSScriptRoot
$DistDir = Join-Path $RootDir 'dist'

function Get-CargoVersion {
    $line = Select-String -Path (Join-Path $RootDir 'Cargo.toml') `
        -Pattern '^version = "([^"]+)"$' | Select-Object -First 1
    if (-not $line) {
        throw '无法从 Cargo.toml 读取版本号'
    }
    return $line.Matches[0].Groups[1].Value
}

function Get-HostTriple {
    $hostLine = & rustc -vV | Select-String -Pattern '^host: (.+)$'
    if (-not $hostLine) {
        throw '无法确定 Rust 宿主三元组（rustc 是否已在 PATH 中？）'
    }
    return $hostLine.Matches[0].Groups[1].Value
}

$Version = Get-CargoVersion
# 支持 CI 传入 RELEASE_VERSION（如 0.1.0-nightly.20261225.da220f1）覆盖安装包命名版本；
# 本地未设置时默认沿用 Cargo.toml 中的正式版本号。
$PackageVersion = if ($env:RELEASE_VERSION) { $env:RELEASE_VERSION } else { $Version }
if ($PackageVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$') {
    throw "无效的发布版本号格式: $PackageVersion"
}
$Triple = Get-HostTriple
if ($Triple -notmatch '^x86_64-pc-windows-') {
    Write-Warning "当前宿主三元组为 $Triple，仅 x86_64-pc-windows-msvc 经过验证。"
}
$ArchName = if ($Triple -like 'aarch64*') { 'arm64' } elseif ($Triple -like 'i686*') { 'x86' } else { 'x64' }
$ReleaseName = "xiaomi-interconnect-$PackageVersion-windows-$ArchName"

$GitRevision = 'source'
try {
    $revision = & git -C $RootDir rev-parse --short=12 HEAD 2>$null
    if ($LASTEXITCODE -eq 0 -and $revision) {
        $GitRevision = $revision.Trim()
    }
} catch {
    # 非 git 检出目录也能打包。
}
$BuildId = if ($env:INTERCONNECT_BUILD_ID) {
    $env:INTERCONNECT_BUILD_ID
} elseif ($env:CLIPBOARD_SYNC_BUILD_ID) {
    $env:CLIPBOARD_SYNC_BUILD_ID
} else {
    "$PackageVersion+$GitRevision.$((Get-Date).ToUniversalTime().ToString('yyyyMMddHHmmss'))"
}

if (-not $SkipBuild) {
    Write-Host '构建 Rust 原生二进制与 GPUI 客户端...'
    $env:INTERCONNECT_BUILD_ID = $BuildId
    Push-Location $RootDir
    try {
        & cargo build --release `
            --bin xiaomi_interconnect
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build 失败（退出码 $LASTEXITCODE）"
        }
    } finally {
        Pop-Location
    }
}

$ReleaseDir = Join-Path $DistDir $ReleaseName

$Required = @(
    (Join-Path $RootDir 'target/release/xiaomi_interconnect.exe')
)
foreach ($file in $Required) {
    if (-not (Test-Path -LiteralPath $file)) {
        throw "缺少构建产物：$file（去掉 -SkipBuild 重新构建）"
    }
}

# 校验 Windows 可执行文件已嵌入应用图标与版本资源，防止打包出无图标产物。
$PythonCmd = Get-Command python -ErrorAction SilentlyContinue
if (-not $PythonCmd) {
    $PythonCmd = Get-Command python3 -ErrorAction SilentlyContinue
}
if ($PythonCmd) {
    & $PythonCmd.Source (Join-Path $RootDir 'scripts/check_pe_icon.py') $Required[0]
    if ($LASTEXITCODE -ne 0) {
        throw "PE 图标资源校验失败：$($Required[0])"
    }
} else {
    $bytes = [System.IO.File]::ReadAllBytes($Required[0])
    $peOffset = [BitConverter]::ToInt32($bytes, 0x3C)
    $magic = [BitConverter]::ToUInt16($bytes, $peOffset + 24)
    $dataDirsOffset = if ($magic -eq 0x20B) { $peOffset + 24 + 112 } else { $peOffset + 24 + 96 }
    $rsrcRva = [BitConverter]::ToUInt32($bytes, $dataDirsOffset + 16)
    $rsrcSize = [BitConverter]::ToUInt32($bytes, $dataDirsOffset + 20)
    if ($rsrcRva -eq 0 -or $rsrcSize -eq 0) {
        throw "PE 未嵌入任何资源表（图标缺失）：$($Required[0])"
    }
}

if (Test-Path -LiteralPath $ReleaseDir) {
    Remove-Item -LiteralPath $ReleaseDir -Recurse -Force
}
New-Item -ItemType Directory -Path $ReleaseDir -Force | Out-Null

Copy-Item -LiteralPath $Required[0] -Destination $ReleaseDir

$Readme = @"
小米互联 Windows 发布包 $PackageVersion

直接运行：xiaomi_interconnect.exe
  首次登录后可用「设置 → 通用」开启开机自启（带 --hidden，窗口最小化到托盘）及资源管理器文件右键互传菜单 / 「发送到」菜单。

防火墙放行说明：
  Windows 下 Wi-Fi Direct 虚拟网卡默认划归「公用网络」，若防火墙拦截本程序入站端口，会导致
  小米互传或投屏等待超时。可在应用内「设置 → 系统诊断」点击「一键放行防火墙」，或以管理员
  身份运行：xiaomi_interconnect.exe --configure-firewall

目录说明：
  xiaomi_interconnect.exe  桌面客户端 / 托盘 / 运行时 / 入站服务（单进程多线程，图片已内嵌）

构建信息：
  build_id  = $BuildId
  host      = $Triple
"@
Set-Content -LiteralPath (Join-Path $ReleaseDir 'README.txt') -Value $Readme -Encoding UTF8

$ZipPath = Join-Path $DistDir "$ReleaseName.zip"
if (-not $NoZip) {
    if (Test-Path -LiteralPath $ZipPath) {
        Remove-Item -LiteralPath $ZipPath -Force
    }
    Compress-Archive -Path $ReleaseDir -DestinationPath $ZipPath -CompressionLevel Optimal
    $hash = (Get-FileHash -LiteralPath $ZipPath -Algorithm SHA256).Hash
    $size = [math]::Round((Get-Item -LiteralPath $ZipPath).Length / 1MB, 1)
    Write-Host "已生成 $ZipPath ($size MB)"
    Write-Host "SHA256 $hash"
} else {
    Write-Host "已装配 $ReleaseDir"
}
Write-Host "版本 $PackageVersion / 宿主 $Triple"

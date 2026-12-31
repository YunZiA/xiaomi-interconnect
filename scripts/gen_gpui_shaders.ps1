#requires -Version 5.1
<#
.SYNOPSIS
  使用微软 Windows SDK 原生 fxc.exe 编译官方 gpui_renderer_d3d11 的全部 16 个 D3D11 着色器（.cso）。

.DESCRIPTION
  从 Cargo.lock 与 cargo metadata 自动定位锁定版本 gpui_renderer_d3d11 的 src/shaders.hlsl，
  自动查找本机 Windows SDK 原生 x64\fxc.exe（或使用 -FxcPath / $env:GPUI_FXC_PATH），
  按上游 gpui_renderer_d3d11/build.rs 的 Release 选项（/nologo /T {vs,ps}_4_1 /E ... /O3）
  生成 16 个 .cso 文件并同步写入 CRATE_CHECKSUM，最后调用 scripts/check_d3d11_shaders.py
  --require-microsoft-fxc 校验全部产物均来自微软原生 HLSL 编译器。

.PARAMETER HlslPath
  可选：手动指定 gpui_renderer_d3d11 的 src/shaders.hlsl 路径；留空时自动从 Cargo 缓存解析。

.PARAMETER OutDir
  可选：输出目录，默认 assets/windows/gpui_d3d11_shaders。

.PARAMETER FxcPath
  可选：手动指定 fxc.exe 路径；留空时依次检查 $env:GPUI_FXC_PATH、Windows Kits 10 SDK 与 PATH。

.PARAMETER SkipVerify
  跳过编译完成后的 check_d3d11_shaders.py 严格校验。

.EXAMPLE
  pwsh -File scripts/gen_gpui_shaders.ps1

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File scripts/gen_gpui_shaders.ps1 -OutDir assets/windows/gpui_d3d11_shaders
#>
[CmdletBinding()]
param(
    [string]$HlslPath = '',
    [string]$OutDir = '',
    [string]$FxcPath = '',
    [switch]$SkipVerify
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RootDir = Split-Path -Parent $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = Join-Path $RootDir 'assets/windows/gpui_d3d11_shaders'
}

function Resolve-FxcExecutable {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "指定的 fxc.exe 不存在: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    if (-not [string]::IsNullOrWhiteSpace($env:GPUI_FXC_PATH)) {
        if (-not (Test-Path -LiteralPath $env:GPUI_FXC_PATH -PathType Leaf)) {
            throw "环境变量 GPUI_FXC_PATH 指向的 fxc.exe 不存在: $($env:GPUI_FXC_PATH)"
        }
        return (Resolve-Path -LiteralPath $env:GPUI_FXC_PATH).Path
    }

    $kitRoots = @()
    if (-not [string]::IsNullOrWhiteSpace(${env:ProgramFiles(x86)})) {
        $kitRoots += (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin')
    }
    if (-not [string]::IsNullOrWhiteSpace($env:ProgramFiles)) {
        $kitRoots += (Join-Path $env:ProgramFiles 'Windows Kits\10\bin')
    }

    $candidates = @()
    foreach ($kitRoot in $kitRoots) {
        if (-not (Test-Path -LiteralPath $kitRoot -PathType Container)) {
            continue
        }
        $verDirs = Get-ChildItem -LiteralPath $kitRoot -Directory -ErrorAction SilentlyContinue
        foreach ($dir in $verDirs) {
            $parsedVer = $null
            if (-not [version]::TryParse($dir.Name, [ref]$parsedVer)) {
                continue
            }
            $fxcCandidate = Join-Path $dir.FullName 'x64\fxc.exe'
            if (Test-Path -LiteralPath $fxcCandidate -PathType Leaf) {
                $candidates += [pscustomobject]@{
                    Version = $parsedVer
                    Path    = $fxcCandidate
                }
            }
        }
    }

    if ($candidates.Count -gt 0) {
        $latest = $candidates | Sort-Object -Property Version -Descending | Select-Object -First 1
        return $latest.Path
    }

    $fromPath = Get-Command fxc.exe -ErrorAction SilentlyContinue
    if ($fromPath) {
        return $fromPath.Source
    }

    throw '未找到微软 Windows SDK 原生 fxc.exe，请安装 Windows 10/11 SDK 或设置 GPUI_FXC_PATH / -FxcPath。'
}

function Get-LockfileShaderChecksum {
    param([string]$CargoLockPath)

    if (-not (Test-Path -LiteralPath $CargoLockPath -PathType Leaf)) {
        throw "找不到 Cargo.lock: $CargoLockPath"
    }
    $lockText = Get-Content -LiteralPath $CargoLockPath -Raw -Encoding UTF8
    $match = [regex]::Match(
        $lockText,
        '\[\[package\]\]\s+name = "gpui_renderer_d3d11"\s+version = "[^"]+"\s+source = "[^"]+"\s+checksum = "([0-9a-f]+)"'
    )
    if (-not $match.Success) {
        throw "Cargo.lock 中未找到 gpui_renderer_d3d11 包的 checksum"
    }
    return $match.Groups[1].Value
}

function Resolve-GpuiHlslPath {
    param([string]$ExplicitPath)

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "指定的 shaders.hlsl 不存在: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).Path
    }

    Push-Location $RootDir
    try {
        $metaJson = & cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc
        if ($LASTEXITCODE -ne 0) {
            throw "cargo metadata 执行失败（退出码 $LASTEXITCODE）"
        }
        $meta = $metaJson | ConvertFrom-Json
        $pkg = $meta.packages | Where-Object { $_.name -eq 'gpui_renderer_d3d11' } | Select-Object -First 1
        if (-not $pkg) {
            throw 'cargo metadata 中未找到 gpui_renderer_d3d11 包'
        }
        $crateDir = Split-Path -Parent $pkg.manifest_path
        $hlsl = Join-Path $crateDir 'src\shaders.hlsl'
        if (-not (Test-Path -LiteralPath $hlsl -PathType Leaf)) {
            Write-Host '本地 Cargo 缓存缺少 gpui_renderer_d3d11 源码，正在执行 cargo fetch...'
            & cargo fetch --locked --target x86_64-pc-windows-msvc
            if ($LASTEXITCODE -ne 0) {
                throw "cargo fetch 失败（退出码 $LASTEXITCODE）"
            }
        }
        if (-not (Test-Path -LiteralPath $hlsl -PathType Leaf)) {
            throw "仍找不到 gpui_renderer_d3d11 的 shaders.hlsl: $hlsl"
        }
        return (Resolve-Path -LiteralPath $hlsl).Path
    } finally {
        Pop-Location
    }
}

$ResolvedFxc = Resolve-FxcExecutable -ExplicitPath $FxcPath
$ResolvedHlsl = Resolve-GpuiHlslPath -ExplicitPath $HlslPath
$CargoLockPath = Join-Path $RootDir 'Cargo.lock'
$Checksum = Get-LockfileShaderChecksum -CargoLockPath $CargoLockPath

New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
$ResolvedOutDir = (Resolve-Path -LiteralPath $OutDir).Path

Write-Host "使用原生 fxc.exe: $ResolvedFxc"
Write-Host "HLSL 源文件: $ResolvedHlsl"
Write-Host "输出目录: $ResolvedOutDir"

$Modules = @(
    'quad',
    'opaque_quad',
    'shadow',
    'path_tile',
    'underline',
    'monochrome_sprite',
    'subpixel_sprite',
    'polychrome_sprite'
)

$Stages = @(
    @{ Entry = 'vertex'; Profile = 'vs_4_1'; Suffix = 'vs' },
    @{ Entry = 'fragment'; Profile = 'ps_4_1'; Suffix = 'ps' }
)

foreach ($mod in $Modules) {
    foreach ($stage in $Stages) {
        $entryPoint = "${mod}_$($stage.Entry)"
        $outFile = Join-Path $ResolvedOutDir "${mod}_$($stage.Suffix).cso"
        & $ResolvedFxc /nologo /T $stage.Profile /E $entryPoint /Fo $outFile /O3 $ResolvedHlsl
        if ($LASTEXITCODE -ne 0) {
            throw "fxc.exe 编译 $entryPoint 失败（退出码 $LASTEXITCODE）"
        }
    }
}

$ChecksumPath = Join-Path $ResolvedOutDir 'CRATE_CHECKSUM'
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($ChecksumPath, "$Checksum`n", $Utf8NoBom)

Write-Host "已通过微软原生 fxc.exe 生成 16 个 .cso 着色器并写入 CRATE_CHECKSUM ($Checksum)"

if (-not $SkipVerify) {
    $PythonCmd = Get-Command python -ErrorAction SilentlyContinue
    if (-not $PythonCmd) {
        $PythonCmd = Get-Command python3 -ErrorAction SilentlyContinue
    }
    if (-not $PythonCmd) {
        throw '未找到 python / python3，无法执行 check_d3d11_shaders.py 严格校验（如确需跳过请传入 -SkipVerify）。'
    }
    & $PythonCmd.Source (Join-Path $RootDir 'scripts/check_d3d11_shaders.py') `
        --shader-dir $ResolvedOutDir `
        --cargo-lock $CargoLockPath `
        --require-microsoft-fxc
    if ($LASTEXITCODE -ne 0) {
        throw "D3D11 着色器微软原生 fxc.exe 校验失败（退出码 $LASTEXITCODE）"
    }
    Write-Host 'check_d3d11_shaders.py --require-microsoft-fxc 校验通过。'
}

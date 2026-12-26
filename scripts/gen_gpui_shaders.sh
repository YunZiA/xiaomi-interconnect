#!/bin/bash
# 通过 GPUI_FXC_PATH（Wine 包装的 fxc.exe 或 Windows 原生 fxc.exe）预编译
# 官方 gpui_renderer_d3d11 的全部 HLSL 着色器，输出 16 个 .cso 字节码文件，
# 供 .cargo/config.toml 中的 GPUI_SHADERS_DIR 在交叉编译 Windows Release 时复用。
# 与上游 gpui_renderer_d3d11/build.rs 的模块清单、入口命名、profile（vs_4_1 / ps_4_1）
# 及优化参数（/O3）保持一致。
set -euo pipefail

: "${GPUI_FXC_PATH:?GPUI_FXC_PATH 未设置}"
HLSL_PATH="${1:?用法: $0 <gpui_renderer_d3d11 的 shaders.hlsl 路径> [输出目录，默认 assets/windows/gpui_d3d11_shaders]}"
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${2:-$ROOT_DIR/assets/windows/gpui_d3d11_shaders}"

[ -f "$HLSL_PATH" ] || { echo "找不到 HLSL 源文件: $HLSL_PATH" >&2; exit 1; }
HLSL_ABS="$(cd "$(dirname "$HLSL_PATH")" && pwd)/$(basename "$HLSL_PATH")"
mkdir -p "$OUT_DIR"
OUT_ABS="$(cd "$OUT_DIR" && pwd)"

modules=(quad opaque_quad shadow path_tile underline monochrome_sprite subpixel_sprite polychrome_sprite)

# fxc.exe 在 Wine 下运行时需将 Unix 绝对路径转为 Z:\ 路径；原生 Windows 路径原样返回。
to_fxc_path() {
    case "$1" in
        /*) echo "$1" | sed 's|^/|Z:\\|;s|/|\\|g' ;;
        *) echo "$1" ;;
    esac
}

FXC_HLSL="$(to_fxc_path "$HLSL_ABS")"
for mod in "${modules[@]}"; do
    "$GPUI_FXC_PATH" /nologo /T vs_4_1 /E "${mod}_vertex" /Fo "$(to_fxc_path "$OUT_ABS/${mod}_vs.cso")" /O3 "$FXC_HLSL" >/dev/null
    "$GPUI_FXC_PATH" /nologo /T ps_4_1 /E "${mod}_fragment" /Fo "$(to_fxc_path "$OUT_ABS/${mod}_ps.cso")" /O3 "$FXC_HLSL" >/dev/null
done

echo "已生成 16 个 .cso 着色器到 $OUT_ABS"
echo "请同步将 Cargo.lock 中 gpui_renderer_d3d11 的 checksum 写入 $OUT_ABS/CRATE_CHECKSUM"

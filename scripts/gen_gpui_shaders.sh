#!/bin/bash
# 通过 GPUI_FXC_PATH（Wine 包装的 fxc.exe）预编译 gpui-pre-windows 的全部
# HLSL 着色器，生成 src/shaders_bytes.generated.rs 供 [patch] 后的
# gpui-pre-windows build.rs include。
# 与上游 build.rs 的模块清单/入口命名/profile 保持一致（vs_4_1 / ps_4_1）。
set -euo pipefail

: "${GPUI_FXC_PATH:?GPUI_FXC_PATH 未设置}"
SRC_DIR="${1:?用法: $0 <gpui-pre-windows 的 src 目录>}"
OUT="$(mktemp -d)"
trap 'rm -rf "$OUT"' EXIT

modules=(quad shadow path_rasterization path_sprite underline monochrome_sprite subpixel_sprite polychrome_sprite)

hlsl_to_rs() { # <hlsl> <module> <out_rs>
    local hlsl="$1" mod="$2" rs="$3"
    local upper; upper="$(echo "$mod" | tr '[:lower:]' '[:upper:]')"
    # fxc 是 Windows 程序：输出路径须转为 Z:\ 形式（wine 下 Z:\ → / 映射）。
    local wpath; wpath() { echo "$1" | sed 's|^/|Z:\\|;s|/|\\|g'; }
    "$GPUI_FXC_PATH" /T vs_4_1 /E "${mod}_vertex" /Fh "$(wpath "$OUT/${mod}_vs.h")" /Vn "${upper}_VERTEX_BYTES" /O3 /nologo "$(wpath "$hlsl")" >/dev/null
    "$GPUI_FXC_PATH" /T ps_4_1 /E "${mod}_fragment" /Fh "$(wpath "$OUT/${mod}_ps.h")" /Vn "${upper}_FRAGMENT_BYTES" /O3 /nologo "$(wpath "$hlsl")" >/dev/null
    python3 - "$OUT/${mod}_vs.h" "$OUT/${mod}_ps.h" >> "$rs" <<'PY'
import re, sys
for varname, path in (("", sys.argv[1]), ("", sys.argv[2])):
    text = open(path).read()
    name = re.search(r'const BYTE (\w+)\[\]', text).group(1)
    body = text[text.index('{') + 1:text.rindex('}')]
    print(f"const {name}: &[u8] = &[{body}];\n")
PY
}

RS="$SRC_DIR/shaders_bytes.generated.rs"
: > "$RS"
for m in "${modules[@]}"; do
    hlsl_to_rs "$SRC_DIR/shaders.hlsl" "$m" "$RS"
done
hlsl_to_rs "$SRC_DIR/color_text_raster.hlsl" "emoji_rasterization" "$RS"
echo "已生成 $RS ($(wc -c < "$RS") bytes)"

#!/bin/bash
# 构建 Windows (MSVC, 通过 cargo-xwin 从 Linux 交叉编译) 发布包。
# 与 scripts/package_release.ps1 等价：产出 dist/*-windows-x64.zip 与 .sha256。
#
# 依赖：
#   - cargo-xwin + x86_64-pc-windows-msvc rustup target
#   - GPUI_FXC_PATH 指向可用的 fxc 包装（如 ~/.local/opt/winsdk-bin/fxc，
#     用于 [patch] 的 gpui-pre-windows 预生成着色器，见 scripts/gen_gpui_shaders.sh）
#
# 用法：
#   scripts/package_release_win.sh            # 完整构建 + 打包
#   scripts/package_release_win.sh --no-zip   # 只装配目录不压缩
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
TARGET_TRIPLE="x86_64-pc-windows-msvc"

if [ -d "$HOME/.local/bin" ]; then
    export PATH="$HOME/.local/bin:$PATH"
fi

RC_TOOL="${RC_PATH:-llvm-rc}"
if ! command -v "$RC_TOOL" >/dev/null 2>&1; then
    echo "缺少 Windows 资源编译器: $RC_TOOL（请安装 llvm-rc 或设置 RC_PATH，否则产出 exe 将无图标）" >&2
    exit 1
fi
NO_ZIP=0
for arg in "$@"; do
    case "$arg" in
        --no-zip) NO_ZIP=1 ;;
        *) echo "未知参数: $arg" >&2; exit 2 ;;
    esac
done

VERSION="$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT_DIR/Cargo.toml" | head -1)"
[ -n "$VERSION" ] || { echo "无法从 Cargo.toml 读取版本号" >&2; exit 1; }
ARCH_NAME="x64"
RELEASE_NAME="xiaomi-interconnect-${VERSION}-windows-${ARCH_NAME}"
EXE_PATH="$ROOT_DIR/target/${TARGET_TRIPLE}/release/xiaomi_interconnect.exe"

GIT_REVISION="source"
if git -C "$ROOT_DIR" rev-parse --short=12 HEAD >/dev/null 2>&1; then
    GIT_REVISION="$(git -C "$ROOT_DIR" rev-parse --short=12 HEAD)"
fi
BUILD_ID="${VERSION}+${GIT_REVISION}.$(date +%Y%m%d%H%M%S)"

echo "构建 Rust 原生二进制与 GPUI 客户端 (cargo-xwin, ${TARGET_TRIPLE})..."
CLIPBOARD_SYNC_BUILD_ID="$BUILD_ID" \
    cargo xwin build --release --bin xiaomi_interconnect --target "$TARGET_TRIPLE" --manifest-path "$ROOT_DIR/Cargo.toml"

[ -f "$EXE_PATH" ] || { echo "缺少构建产物: $EXE_PATH" >&2; exit 1; }
python3 "$ROOT_DIR/scripts/check_pe_icon.py" "$EXE_PATH"

RELEASE_DIR="$DIST_DIR/$RELEASE_NAME"
rm -rf "$RELEASE_DIR"
mkdir -p "$RELEASE_DIR"
cp "$EXE_PATH" "$RELEASE_DIR/"

cat > "$RELEASE_DIR/README.txt" <<README_EOF
小米互联 Windows 发布包 ${VERSION}

直接运行：xiaomi_interconnect.exe
  首次登录后可用「设置 → 开机自启」写入注册表自启项（带 --hidden，窗口最小化到托盘）。

目录说明：
  xiaomi_interconnect.exe  桌面客户端 / 托盘 / 运行时 / 入站服务（单进程多线程，图片已内嵌）

构建信息：
  build_id  = ${BUILD_ID}
  host      = ${TARGET_TRIPLE}（cargo-xwin 交叉编译）
README_EOF

if [ "$NO_ZIP" -eq 0 ]; then
    ZIP_PATH="$DIST_DIR/${RELEASE_NAME}.zip"
    rm -f "$ZIP_PATH" "$ZIP_PATH.sha256"
    (cd "$DIST_DIR" && zip -qr "$(basename "$ZIP_PATH")" "$RELEASE_NAME")
    (cd "$DIST_DIR" && sha256sum "$(basename "$ZIP_PATH")" | awk '{print $1"  "$2}' > "${RELEASE_NAME}.zip.sha256")
    SIZE_MB="$(du -m "$ZIP_PATH" | awk '{printf "%.1f", $1}')"
    echo "已生成 $ZIP_PATH (${SIZE_MB} MB)"
    echo "SHA256 $(cut -d' ' -f1 "$ZIP_PATH.sha256")"
else
    echo "已装配 $RELEASE_DIR"
fi
echo "版本 $VERSION / 目标 $TARGET_TRIPLE"

#!/bin/bash
# 构建 Windows (MSVC, 通过 cargo-xwin 从 Linux 交叉编译) 发布包。
# 与 scripts/package_release.ps1 等价：产出 dist/*-windows-x64.zip 与 .sha256。
#
# 依赖：
#   - cargo-xwin + x86_64-pc-windows-msvc rustup target
#   - assets/windows/gpui_d3d11_shaders 下的预编译 .cso 着色器
#     （已由 .cargo/config.toml 配置 GPUI_SHADERS_DIR，无需在本机运行 fxc.exe）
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
# 支持 CI 传入 RELEASE_VERSION（如 0.1.0-nightly.20261225.da220f1）覆盖安装包命名版本；
# 本地未设置时默认沿用 Cargo.toml 中的正式版本号。
PACKAGE_VERSION="${RELEASE_VERSION:-$VERSION}"
if [[ ! "$PACKAGE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
    echo "无效的发布版本号格式: $PACKAGE_VERSION" >&2
    exit 1
fi
ARCH_NAME="x64"
RELEASE_NAME="xiaomi-interconnect-${PACKAGE_VERSION}-windows-${ARCH_NAME}"
EXE_PATH="$ROOT_DIR/target/${TARGET_TRIPLE}/release/xiaomi_interconnect.exe"

GIT_REVISION="source"
if git -C "$ROOT_DIR" rev-parse --short=12 HEAD >/dev/null 2>&1; then
    GIT_REVISION="$(git -C "$ROOT_DIR" rev-parse --short=12 HEAD)"
fi
BUILD_ID="${INTERCONNECT_BUILD_ID:-${CLIPBOARD_SYNC_BUILD_ID:-${PACKAGE_VERSION}+${GIT_REVISION}.$(date -u +%Y%m%d%H%M%S)}}"

echo "构建 Rust 原生二进制与 GPUI 客户端 (cargo-xwin, ${TARGET_TRIPLE})..."
INTERCONNECT_BUILD_ID="$BUILD_ID" \
GPUI_SHADERS_DIR="${GPUI_SHADERS_DIR:-$ROOT_DIR/assets/windows/gpui_d3d11_shaders}" \
    cargo xwin build --release --bin xiaomi_interconnect --target "$TARGET_TRIPLE" --manifest-path "$ROOT_DIR/Cargo.toml"

[ -f "$EXE_PATH" ] || { echo "缺少构建产物: $EXE_PATH" >&2; exit 1; }
python3 "$ROOT_DIR/scripts/check_pe_icon.py" "$EXE_PATH"

RELEASE_DIR="$DIST_DIR/$RELEASE_NAME"
rm -rf "$RELEASE_DIR"
mkdir -p "$RELEASE_DIR"
cp "$EXE_PATH" "$RELEASE_DIR/"

cat > "$RELEASE_DIR/README.txt" <<README_EOF
小米互联 Windows 发布包 ${PACKAGE_VERSION}

直接运行：xiaomi_interconnect.exe
  首次登录后可用「设置 → 通用」开启开机自启（带 --hidden，窗口最小化到托盘）及资源管理器文件右键互传菜单 / 「发送到」菜单。

防火墙放行说明：
  Windows 下 Wi-Fi Direct 虚拟网卡默认划归「公用网络」，若防火墙拦截本程序入站端口，会导致
  小米互传或投屏等待超时。可在应用内「设置 → 系统诊断」点击「一键放行防火墙」，或以管理员
  身份运行：xiaomi_interconnect.exe --configure-firewall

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
echo "版本 $PACKAGE_VERSION / 目标 $TARGET_TRIPLE"

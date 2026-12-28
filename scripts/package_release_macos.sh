#!/usr/bin/env bash
# 构建并组装 macOS `.app` 应用包、分发 `.zip` 归档与 `.dmg` 磁盘镜像。
#
# 用法：
#   scripts/package_release_macos.sh                        # 按当前宿主架构完整构建并打包（.app + .zip + .dmg）
#   scripts/package_release_macos.sh --arch arm64           # 指定目标架构（arm64 | x86_64）
#   scripts/package_release_macos.sh --skip-build           # 跳过 cargo build，直接复用已有二进制装配 Bundle
#   scripts/package_release_macos.sh --no-zip               # 跳过 .zip 归档生成
#   scripts/package_release_macos.sh --no-dmg               # 跳过 .dmg 镜像生成
#   BIN_PATH=/path/to/xiaomi_interconnect scripts/package_release_macos.sh --skip-build
#   CODESIGN_IDENTITY="Developer ID Application: ..." scripts/package_release_macos.sh
#   （未设置 CODESIGN_IDENTITY 时，自动优先使用本地固定证书 "XiaomiInterconnect Local Dev"，否则回退 ad-hoc 签名 "-"）
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$ROOT_DIR/dist"
APP_NAME="XiaomiInterconnect.app"
APP_DIR="$DIST_DIR/$APP_NAME"
BINARY_NAME="xiaomi_interconnect"
ICON_NAME="AppIcon"
MACOS_ICON_BUNDLE="$ROOT_DIR/assets/macos/AppIcon.icon"
FINDER_SYNC_DIR="$ROOT_DIR/assets/macos/FinderSync"
FINDER_SYNC_SWIFT="$FINDER_SYNC_DIR/FinderSync.swift"
FINDER_SYNC_PLIST_IN="$FINDER_SYNC_DIR/Info.plist.in"
FINDER_SYNC_ENTITLEMENTS="$FINDER_SYNC_DIR/FinderSync.entitlements"
FINDER_SYNC_APPEX_NAME="XiaomiInterconnectFinderSync.appex"
FINDER_SYNC_BIN_NAME="XiaomiInterconnectFinderSync"
ICON_SRC="$ROOT_DIR/assets/images/app_icon.png"
DEFAULT_LOCAL_CODESIGN_IDENTITY="XiaomiInterconnect Local Dev"

HOST_ARCH="$(uname -m)"
ARCH="${ARCH:-$HOST_ARCH}"
SKIP_BUILD=0
NO_ZIP=0
NO_DMG=0
BIN_PATH="${BIN_PATH:-}"

# 统一管理临时目录生命周期，避免多处覆盖 EXIT trap 导致残留。
CLEANUP_DIRS=()
cleanup() {
    # 兼容 macOS 默认 Bash 3.2 在 set -u 下展开空数组报错的问题。
    [[ ${#CLEANUP_DIRS[@]} -gt 0 ]] || return 0
    for dir in "${CLEANUP_DIRS[@]}"; do
        [[ -n "$dir" ]] && rm -rf "$dir"
    done
}
trap cleanup EXIT

while [[ $# -gt 0 ]]; do
    case "$1" in
        --arch)
            [[ $# -ge 2 ]] || { echo "错误：--arch 需要参数（arm64 或 x86_64）" >&2; exit 2; }
            ARCH="$2"
            shift 2
            ;;
        --arch=*)
            ARCH="${1#*=}"
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --no-zip)
            NO_ZIP=1
            shift
            ;;
        --no-dmg)
            NO_DMG=1
            shift
            ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0
            ;;
        *)
            echo "错误：未知参数 $1" >&2
            exit 2
            ;;
    esac
done

case "$ARCH" in
    arm64|aarch64)
        ARCH="arm64"
        TARGET_TRIPLE="aarch64-apple-darwin"
        ;;
    x86_64|amd64)
        ARCH="x86_64"
        TARGET_TRIPLE="x86_64-apple-darwin"
        ;;
    *)
        echo "错误：不支持的 macOS 架构 '$ARCH'（仅支持 arm64 或 x86_64）" >&2
        exit 2
        ;;
esac

case "$HOST_ARCH" in
    aarch64) HOST_ARCH="arm64" ;;
esac

VERSION="$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT_DIR/Cargo.toml" | head -1)"
[[ -n "$VERSION" ]] || { echo "错误：无法从 Cargo.toml 读取版本号" >&2; exit 1; }
# 支持 CI 传入 RELEASE_VERSION（如 0.1.0-nightly.20261225.da220f1）覆盖安装包命名版本；
# 本地未设置时默认沿用 Cargo.toml 中的正式版本号。
PACKAGE_VERSION="${RELEASE_VERSION:-$VERSION}"
if [[ ! "$PACKAGE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
    echo "错误：无效的发布版本号格式: $PACKAGE_VERSION" >&2
    exit 1
fi

GIT_REVISION="source"
if git -C "$ROOT_DIR" rev-parse --short=12 HEAD >/dev/null 2>&1; then
    GIT_REVISION="$(git -C "$ROOT_DIR" rev-parse --short=12 HEAD)"
fi
BUILD_ID="${INTERCONNECT_BUILD_ID:-${CLIPBOARD_SYNC_BUILD_ID:-${PACKAGE_VERSION}+${GIT_REVISION}.$(date -u +%Y%m%d%H%M%S)}}"

if [[ -z "$BIN_PATH" ]]; then
    if [[ "$ARCH" == "$HOST_ARCH" ]]; then
        BIN_PATH="$ROOT_DIR/target/release/$BINARY_NAME"
    else
        BIN_PATH="$ROOT_DIR/target/${TARGET_TRIPLE}/release/$BINARY_NAME"
    fi
else
    # 显式传入 BIN_PATH 时直接复用该二进制，跳过编译。
    SKIP_BUILD=1
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "构建 macOS Release 二进制 (${TARGET_TRIPLE})..."
    if [[ "$ARCH" == "$HOST_ARCH" ]]; then
        INTERCONNECT_BUILD_ID="$BUILD_ID" \
            cargo build --release --bin "$BINARY_NAME" --manifest-path "$ROOT_DIR/Cargo.toml"
    else
        INTERCONNECT_BUILD_ID="$BUILD_ID" \
            cargo build --release --bin "$BINARY_NAME" --target "$TARGET_TRIPLE" --manifest-path "$ROOT_DIR/Cargo.toml"
    fi
fi

[[ -f "$BIN_PATH" ]] || { echo "错误：缺少可执行文件 $BIN_PATH" >&2; exit 1; }

echo "组装 $APP_DIR ..."
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/$BINARY_NAME"
chmod +x "$APP_DIR/Contents/MacOS/$BINARY_NAME"

# 从 PNG 源图通过 sips + iconutil 生成兼容 macOS 13–15 的多尺寸 .icns 图标。
generate_icns_from_png() {
    local src_png="$1"
    local dst_icns="$2"
    if [[ ! -f "$src_png" ]] || ! command -v sips >/dev/null 2>&1 || ! command -v iconutil >/dev/null 2>&1; then
        return 1
    fi
    local work_dir
    work_dir="$(mktemp -d)"
    CLEANUP_DIRS+=("$work_dir")
    local iconset_dir="$work_dir/${ICON_NAME}.iconset"
    mkdir -p "$iconset_dir"
    sips -z 16 16     "$src_png" --out "$iconset_dir/icon_16x16.png" >/dev/null 2>&1 \
        && sips -z 32 32     "$src_png" --out "$iconset_dir/icon_16x16@2x.png" >/dev/null 2>&1 \
        && sips -z 32 32     "$src_png" --out "$iconset_dir/icon_32x32.png" >/dev/null 2>&1 \
        && sips -z 64 64     "$src_png" --out "$iconset_dir/icon_32x32@2x.png" >/dev/null 2>&1 \
        && sips -z 128 128   "$src_png" --out "$iconset_dir/icon_128x128.png" >/dev/null 2>&1 \
        && sips -z 256 256   "$src_png" --out "$iconset_dir/icon_128x128@2x.png" >/dev/null 2>&1 \
        && sips -z 256 256   "$src_png" --out "$iconset_dir/icon_256x256.png" >/dev/null 2>&1 \
        && sips -z 512 512   "$src_png" --out "$iconset_dir/icon_256x256@2x.png" >/dev/null 2>&1 \
        && sips -z 512 512   "$src_png" --out "$iconset_dir/icon_512x512.png" >/dev/null 2>&1 \
        && sips -z 1024 1024 "$src_png" --out "$iconset_dir/icon_512x512@2x.png" >/dev/null 2>&1 \
        && iconutil -c icns "$iconset_dir" -o "$dst_icns" >/dev/null 2>&1
}

# 主路径：使用 actool 编译 Icon Composer .icon 矢量包，产出适配 macOS 26+ Liquid Glass 的 Assets.car
# 与包含全尺寸（16x16–512x512@2x）的 AppIcon.icns；缺少 actool 时降级回传统 PNG → .icns 流程。
ICON_FILE_ENTRY="$ICON_NAME"
ICON_NAME_ENTRY=""
RESOURCES_DIR="$APP_DIR/Contents/Resources"
if [[ -d "$MACOS_ICON_BUNDLE" ]] && command -v xcrun >/dev/null 2>&1 && xcrun --find actool >/dev/null 2>&1; then
    TMP_ICON_DIR="$(mktemp -d)"
    CLEANUP_DIRS+=("$TMP_ICON_DIR")
    echo "使用 actool 编译 ${MACOS_ICON_BUNDLE} ..."
    if ! xcrun actool "$MACOS_ICON_BUNDLE" \
        --compile "$RESOURCES_DIR" \
        --output-format human-readable-text \
        --notices --warnings --errors \
        --output-partial-info-plist "$TMP_ICON_DIR/assetcatalog_generated_info.plist" \
        --app-icon "$ICON_NAME" \
        --include-all-app-icons \
        --enable-on-demand-resources NO \
        --standalone-icon-behavior all \
        --development-region zh-Hans \
        --target-device mac \
        --platform macosx \
        --minimum-deployment-target 13.0; then
        echo "错误：actool 编译 ${MACOS_ICON_BUNDLE} 失败" >&2
        exit 1
    fi
    if [[ ! -f "$RESOURCES_DIR/Assets.car" ]]; then
        echo "错误：actool 未生成 ${RESOURCES_DIR}/Assets.car" >&2
        exit 1
    fi
    if [[ ! -f "$RESOURCES_DIR/${ICON_NAME}.icns" ]]; then
        FALLBACK_PNG="$ICON_SRC"
        ICTOOL_BIN="$(xcrun --find ictool 2>/dev/null || true)"
        if [[ -z "$ICTOOL_BIN" ]]; then
            XCODE_ICTOOL="/Applications/Xcode.app/Contents/Applications/Icon Composer.app/Contents/Executables/ictool"
            [[ -x "$XCODE_ICTOOL" ]] && ICTOOL_BIN="$XCODE_ICTOOL"
        fi
        if [[ -n "$ICTOOL_BIN" ]]; then
            EXPORTED_PNG="$TMP_ICON_DIR/${ICON_NAME}_default.png"
            if "$ICTOOL_BIN" "$MACOS_ICON_BUNDLE" \
                --export-image \
                --output-file "$EXPORTED_PNG" \
                --platform macOS \
                --rendition Default \
                --width 512 \
                --height 512 \
                --scale 2 >/dev/null 2>&1 && [[ -f "$EXPORTED_PNG" ]]; then
                FALLBACK_PNG="$EXPORTED_PNG"
            fi
        fi
        if ! generate_icns_from_png "$FALLBACK_PNG" "$RESOURCES_DIR/${ICON_NAME}.icns"; then
            echo "错误：无法生成兼容用 ${RESOURCES_DIR}/${ICON_NAME}.icns" >&2
            exit 1
        fi
    fi
    ICON_FILE_ENTRY="$ICON_NAME"
    ICON_NAME_ENTRY="$ICON_NAME"
elif [[ -f "$ICON_SRC" ]]; then
    echo "警告：未找到可用 actool 或 ${MACOS_ICON_BUNDLE}，降级使用传统 AppIcon.icns（macOS 26+ 可能显示兼容灰框）" >&2
    if generate_icns_from_png "$ICON_SRC" "$RESOURCES_DIR/${ICON_NAME}.icns"; then
        ICON_FILE_ENTRY="$ICON_NAME"
    else
        echo "警告：AppIcon.icns 生成失败，降级复制 PNG 图标" >&2
        cp "$ICON_SRC" "$RESOURCES_DIR/AppIcon.png"
        ICON_FILE_ENTRY="AppIcon.png"
    fi
fi

ICON_NAME_PLIST=""
if [[ -n "$ICON_NAME_ENTRY" ]]; then
    ICON_NAME_PLIST="    <key>CFBundleIconName</key>
    <string>${ICON_NAME_ENTRY}</string>
"
fi

# 宿主 App 与 FinderSync 扩展的 CFBundleShortVersionString / CFBundleVersion 保持纯数字主版本号，
# 避免 macOS pluginkit 因预发布后缀拒绝注册扩展；通道与构建标识写入产物名和 INTERCONNECT_BUILD_ID。
cat > "$APP_DIR/Contents/Info.plist" <<PLIST_EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.xiaomi.interconnect</string>
    <key>CFBundleName</key>
    <string>Xiaomi Interconnect</string>
    <key>CFBundleDisplayName</key>
    <string>Xiaomi Interconnect</string>
    <key>CFBundleAllowMixedLocalizations</key>
    <true/>
    <key>CFBundleExecutable</key>
    <string>${BINARY_NAME}</string>
    <key>CFBundleIconFile</key>
    <string>${ICON_FILE_ENTRY}</string>
${ICON_NAME_PLIST}    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key>
            <string>com.xiaomi.interconnect</string>
            <key>CFBundleURLSchemes</key>
            <array>
                <string>xiaomi-interconnect</string>
            </array>
        </dict>
    </array>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>LSUIElement</key>
    <true/>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>小米互联需要访问本地网络以发现并连接同一局域网内的小米设备，实现剪贴板同步、文件互传、应用接力与投屏。</string>
    <key>NSBonjourServices</key>
    <array>
        <string>_lyra-mdns._udp</string>
    </array>
    <key>NSBluetoothAlwaysUsageDescription</key>
    <string>小米互联需要使用蓝牙进行附近小米设备的发现、低功耗唤醒与安全配对握手。</string>
    <key>NSLocationUsageDescription</key>
    <string>允许小米互联识别手机的临时 Wi-Fi 网络，用于直连投屏和互传。应用不会读取你的位置坐标。</string>
    <key>NSLocationWhenInUseUsageDescription</key>
    <string>允许小米互联识别手机的临时 Wi-Fi 网络，用于直连投屏和互传。应用不会读取你的位置坐标。</string>
</dict>
</plist>
PLIST_EOF

# 生成主应用包的中英文 InfoPlist.strings，使应用名称与系统权限提示随 macOS 系统语言切换。
mkdir -p "$RESOURCES_DIR/zh-Hans.lproj" "$RESOURCES_DIR/en.lproj"
cat > "$RESOURCES_DIR/zh-Hans.lproj/InfoPlist.strings" <<'STRINGS_EOF'
"CFBundleName" = "小米互联";
"CFBundleDisplayName" = "小米互联";
"NSLocalNetworkUsageDescription" = "小米互联需要访问本地网络以发现并连接同一局域网内的小米设备，实现剪贴板同步、文件互传、应用接力与投屏。";
"NSBluetoothAlwaysUsageDescription" = "小米互联需要使用蓝牙进行附近小米设备的发现、低功耗唤醒与安全配对握手。";
"NSLocationUsageDescription" = "允许小米互联识别手机的临时 Wi-Fi 网络，用于直连投屏和互传。应用不会读取你的位置坐标。";
"NSLocationWhenInUseUsageDescription" = "允许小米互联识别手机的临时 Wi-Fi 网络，用于直连投屏和互传。应用不会读取你的位置坐标。";
STRINGS_EOF

cat > "$RESOURCES_DIR/en.lproj/InfoPlist.strings" <<'STRINGS_EOF'
"CFBundleName" = "Xiaomi Interconnect";
"CFBundleDisplayName" = "Xiaomi Interconnect";
"NSLocalNetworkUsageDescription" = "Xiaomi Interconnect needs local network access to discover and connect to Xiaomi devices on the same LAN for clipboard sync, MiShare, app handoff, and screen mirroring.";
"NSBluetoothAlwaysUsageDescription" = "Xiaomi Interconnect uses Bluetooth to discover nearby Xiaomi devices, wake them over BLE, and complete secure pairing.";
"NSLocationUsageDescription" = "Allow Xiaomi Interconnect to identify temporary phone Wi-Fi networks for direct mirroring and file transfer. Your location coordinates are not read.";
"NSLocationWhenInUseUsageDescription" = "Allow Xiaomi Interconnect to identify temporary phone Wi-Fi networks for direct mirroring and file transfer. Your location coordinates are not read.";
STRINGS_EOF

APPEX_DIR=""
if [[ -f "$FINDER_SYNC_SWIFT" || -f "$FINDER_SYNC_PLIST_IN" || -f "$FINDER_SYNC_ENTITLEMENTS" ]]; then
    if [[ ! -f "$FINDER_SYNC_SWIFT" || ! -f "$FINDER_SYNC_PLIST_IN" || ! -f "$FINDER_SYNC_ENTITLEMENTS" ]]; then
        echo "错误：${FINDER_SYNC_DIR} 缺少必需的 FinderSync 扩展源码、Info.plist.in 或 entitlements 文件" >&2
        exit 1
    fi
    SWIFTC_BIN=""
    if command -v xcrun >/dev/null 2>&1; then
        SWIFTC_BIN="$(xcrun --find swiftc 2>/dev/null || true)"
    fi
    if [[ -z "$SWIFTC_BIN" ]]; then
        SWIFTC_BIN="$(command -v swiftc 2>/dev/null || true)"
    fi
    [[ -n "$SWIFTC_BIN" ]] || { echo "错误：未找到 swiftc，无法编译访达右键扩展 ${FINDER_SYNC_APPEX_NAME}" >&2; exit 1; }

    MACOS_SDK_PATH="$(xcrun --show-sdk-path --sdk macosx 2>/dev/null || true)"
    [[ -n "$MACOS_SDK_PATH" ]] || { echo "错误：无法通过 xcrun 定位 macOS SDK 路径" >&2; exit 1; }

    APPEX_DIR="$APP_DIR/Contents/PlugIns/$FINDER_SYNC_APPEX_NAME"
    mkdir -p "$APPEX_DIR/Contents/MacOS" "$APPEX_DIR/Contents/Resources"

    echo "编译访达右键扩展 ${FINDER_SYNC_APPEX_NAME} (${ARCH}-apple-macos13.0)..."
    "$SWIFTC_BIN" \
        -target "${ARCH}-apple-macos13.0" \
        -sdk "$MACOS_SDK_PATH" \
        -parse-as-library \
        -application-extension \
        -O \
        -framework Cocoa \
        -framework FinderSync \
        -Xlinker -e -Xlinker _NSExtensionMain \
        "$FINDER_SYNC_SWIFT" \
        -o "$APPEX_DIR/Contents/MacOS/$FINDER_SYNC_BIN_NAME"
    chmod +x "$APPEX_DIR/Contents/MacOS/$FINDER_SYNC_BIN_NAME"

    sed "s/@VERSION@/${VERSION}/g" "$FINDER_SYNC_PLIST_IN" > "$APPEX_DIR/Contents/Info.plist"
    mkdir -p "$APPEX_DIR/Contents/Resources/zh-Hans.lproj" "$APPEX_DIR/Contents/Resources/en.lproj"
    cat > "$APPEX_DIR/Contents/Resources/zh-Hans.lproj/InfoPlist.strings" <<'STRINGS_EOF'
"CFBundleName" = "小米互联";
"CFBundleDisplayName" = "小米互联";
STRINGS_EOF
    cat > "$APPEX_DIR/Contents/Resources/en.lproj/InfoPlist.strings" <<'STRINGS_EOF'
"CFBundleName" = "Xiaomi Interconnect";
"CFBundleDisplayName" = "Xiaomi Interconnect";
STRINGS_EOF
    if [[ -f "$RESOURCES_DIR/${ICON_NAME}.icns" ]]; then
        cp "$RESOURCES_DIR/${ICON_NAME}.icns" "$APPEX_DIR/Contents/Resources/${ICON_NAME}.icns"
    elif [[ -f "$RESOURCES_DIR/AppIcon.png" ]]; then
        cp "$RESOURCES_DIR/AppIcon.png" "$APPEX_DIR/Contents/Resources/AppIcon.png"
    fi
fi

if command -v codesign >/dev/null 2>&1; then
    if [[ -n "${CODESIGN_IDENTITY:-}" ]]; then
        SIGN_IDENTITY="$CODESIGN_IDENTITY"
    elif command -v security >/dev/null 2>&1 \
        && security find-identity -v -p codesigning 2>/dev/null | grep -Fq "\"${DEFAULT_LOCAL_CODESIGN_IDENTITY}\""; then
        SIGN_IDENTITY="$DEFAULT_LOCAL_CODESIGN_IDENTITY"
    else
        SIGN_IDENTITY="-"
    fi

    echo "使用 codesign 签名（identity=${SIGN_IDENTITY}）..."
    # 必须先带 entitlements 签内层 .appex，再不带 --deep 签外层 .app，防止剥离沙盒权限。
    if [[ -n "$APPEX_DIR" ]]; then
        codesign --force --sign "$SIGN_IDENTITY" \
            --entitlements "$FINDER_SYNC_ENTITLEMENTS" \
            "$APPEX_DIR"
        if ! codesign -d --entitlements - "$APPEX_DIR" 2>&1 | grep -Fq "com.apple.security.app-sandbox"; then
            echo "错误：FinderSync 扩展签名缺少 com.apple.security.app-sandbox 权限" >&2
            exit 1
        fi
    fi
    codesign --force --sign "$SIGN_IDENTITY" "$APP_DIR"
    codesign --verify --deep --strict "$APP_DIR"
    if [[ "$SIGN_IDENTITY" == "-" ]]; then
        echo "提示：当前使用 ad-hoc 签名，重编后可能触发 macOS 钥匙串重新授权；可运行 bash scripts/setup_macos_codesign_cert.sh 创建固定本地证书。"
    fi
else
    echo "警告：未找到 codesign，跳过代码签名" >&2
fi

RELEASE_NAME="xiaomi-interconnect-${PACKAGE_VERSION}-macos-${ARCH}"

if [[ "$NO_ZIP" -eq 0 ]]; then
    ZIP_PATH="$DIST_DIR/${RELEASE_NAME}.zip"
    rm -f "$ZIP_PATH" "$ZIP_PATH.sha256"
    ditto -c -k --keepParent "$APP_DIR" "$ZIP_PATH"
    if command -v shasum >/dev/null 2>&1; then
        (cd "$DIST_DIR" && shasum -a 256 "$(basename "$ZIP_PATH")" > "${RELEASE_NAME}.zip.sha256")
    elif command -v sha256sum >/dev/null 2>&1; then
        (cd "$DIST_DIR" && sha256sum "$(basename "$ZIP_PATH")" | awk '{print $1"  "$2}' > "${RELEASE_NAME}.zip.sha256")
    fi
    SIZE_MB="$(du -m "$ZIP_PATH" | awk '{printf "%.1f", $1}')"
    echo "已生成 $ZIP_PATH (${SIZE_MB} MB)"
    if [[ -f "$ZIP_PATH.sha256" ]]; then
        echo "SHA256 $(cut -d' ' -f1 "$ZIP_PATH.sha256")"
    fi
fi

if [[ "$NO_DMG" -eq 0 ]]; then
    if command -v hdiutil >/dev/null 2>&1; then
        DMG_PATH="$DIST_DIR/${RELEASE_NAME}.dmg"
        rm -f "$DMG_PATH" "$DMG_PATH.sha256"
        TMP_DMG_DIR="$(mktemp -d)"
        CLEANUP_DIRS+=("$TMP_DMG_DIR")
        # 使用 ditto 保留应用包签名与扩展属性，并附带 /Applications 快捷方式便于拖拽安装。
        ditto "$APP_DIR" "$TMP_DMG_DIR/$APP_NAME"
        ln -s /Applications "$TMP_DMG_DIR/Applications"
        hdiutil create \
            -volname "小米互联" \
            -srcfolder "$TMP_DMG_DIR" \
            -ov \
            -format UDZO \
            "$DMG_PATH" >/dev/null
        if command -v shasum >/dev/null 2>&1; then
            (cd "$DIST_DIR" && shasum -a 256 "$(basename "$DMG_PATH")" > "${RELEASE_NAME}.dmg.sha256")
        elif command -v sha256sum >/dev/null 2>&1; then
            (cd "$DIST_DIR" && sha256sum "$(basename "$DMG_PATH")" | awk '{print $1"  "$2}' > "${RELEASE_NAME}.dmg.sha256")
        fi
        DMG_SIZE_MB="$(du -m "$DMG_PATH" | awk '{printf "%.1f", $1}')"
        echo "已生成 $DMG_PATH (${DMG_SIZE_MB} MB)"
        if [[ -f "$DMG_PATH.sha256" ]]; then
            echo "DMG SHA256 $(cut -d' ' -f1 "$DMG_PATH.sha256")"
        fi
    else
        echo "警告：未找到 hdiutil，跳过 .dmg 镜像生成" >&2
    fi
fi

if [[ "$NO_ZIP" -ne 0 && "$NO_DMG" -ne 0 ]]; then
    echo "已装配 $APP_DIR"
fi
echo "版本 $PACKAGE_VERSION / 目标 $TARGET_TRIPLE"

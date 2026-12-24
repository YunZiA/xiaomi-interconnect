#!/usr/bin/env bash
# macOS 开发期原地快速更新 .app 应用包（跳过图标转换、.zip/.dmg 打包与手动拖拽安装）。
#
# 用法：
#   scripts/dev_install_macos.sh                        # 默认构建 Debug 二进制，原地覆盖 /Applications/XiaomiInterconnect.app 并重签拉起
#   scripts/dev_install_macos.sh --release              # 构建 Release 二进制后原地更新
#   scripts/dev_install_macos.sh --skip-build           # 跳过编译，直接复用已有二进制
#   scripts/dev_install_macos.sh --no-launch            # 更新并重签后不自动启动
#   scripts/dev_install_macos.sh --daemon-only          # 更新后仅以 --daemon 静默启动后台
#   scripts/dev_install_macos.sh --refresh-bundle       # 强制通过打包脚本重建 .app 骨架（图标、Assets.car、Info.plist）
#   scripts/dev_install_macos.sh --app-dir <path>       # 指定目标 .app 路径
#   scripts/dev_install_macos.sh --help                 # 显示帮助信息
set -euo pipefail

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "错误：此脚本仅支持在 macOS 上运行" >&2
    exit 1
fi

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY_NAME="xiaomi_interconnect"
DEFAULT_LOCAL_CODESIGN_IDENTITY="XiaomiInterconnect Local Dev"
MACOS_ICON_BUNDLE="$ROOT_DIR/assets/macos/AppIcon.icon"
FINDER_SYNC_DIR="$ROOT_DIR/assets/macos/FinderSync"
FINDER_SYNC_ENTITLEMENTS="$FINDER_SYNC_DIR/FinderSync.entitlements"
FINDER_SYNC_BUNDLE_ID="com.xiaomi.interconnect.finder-sync"
FINDER_SYNC_APPEX_REL="Contents/PlugIns/XiaomiInterconnectFinderSync.appex"
FINDER_SYNC_BIN_REL="$FINDER_SYNC_APPEX_REL/Contents/MacOS/XiaomiInterconnectFinderSync"
LSREGISTER_BIN="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"

USE_RELEASE=0
SKIP_BUILD=0
NO_LAUNCH=0
DAEMON_ONLY=0
REFRESH_BUNDLE=0
APP_DIR="/Applications/XiaomiInterconnect.app"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --release)
            USE_RELEASE=1
            shift
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --no-launch)
            NO_LAUNCH=1
            shift
            ;;
        --daemon-only)
            DAEMON_ONLY=1
            shift
            ;;
        --refresh-bundle)
            REFRESH_BUNDLE=1
            shift
            ;;
        --app-dir)
            [[ $# -ge 2 && -n "$2" ]] || { echo "错误：--app-dir 需要非空路径参数" >&2; exit 2; }
            APP_DIR="$2"
            shift 2
            ;;
        --app-dir=*)
            APP_DIR="${1#*=}"
            [[ -n "$APP_DIR" ]] || { echo "错误：--app-dir 需要非空路径参数" >&2; exit 2; }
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

PROFILE_DIR="debug"
BUILD_ARGS=(build --bin "$BINARY_NAME" --manifest-path "$ROOT_DIR/Cargo.toml")
if [[ "$USE_RELEASE" -eq 1 ]]; then
    PROFILE_DIR="release"
    BUILD_ARGS+=(--release)
fi
BIN_PATH="$ROOT_DIR/target/$PROFILE_DIR/$BINARY_NAME"

# 仅列出可执行文件路径完全等于目标二进制路径的 PID（兼容路径含空格）。
list_pids_by_exe() {
    local target_exe="$1"
    ps -axo pid=,comm= | awk -v exe="$target_exe" -v self="$$" '
        {
            pid = $1
            if (pid == self) next
            cmd = $0
            sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "", cmd)
            if (cmd == exe) {
                print pid
            }
        }
    '
}

# 列出所有基名为 xiaomi_interconnect 的本应用进程 PID。
list_all_app_pids() {
    ps -axo pid=,comm= | awk -v name="$BINARY_NAME" -v self="$$" '
        {
            pid = $1
            if (pid == self) next
            cmd = $0
            sub(/^[[:space:]]*[0-9]+[[:space:]]+/, "", cmd)
            if (cmd == name || (length(cmd) >= length(name) + 1 && substr(cmd, length(cmd) - length(name)) == "/" name)) {
                print pid
            }
        }
    '
}

stop_pids_gracefully() {
    local pids=("$@")
    [[ "${#pids[@]}" -gt 0 ]] || return 0

    local pid
    for pid in "${pids[@]}"; do
        kill -TERM "$pid" 2>/dev/null || true
    done

    local deadline=$((SECONDS + 3))
    local alive=()
    while (( SECONDS < deadline )); do
        alive=()
        for pid in "${pids[@]}"; do
            if kill -0 "$pid" 2>/dev/null; then
                alive+=("$pid")
            fi
        done
        if [[ "${#alive[@]}" -eq 0 ]]; then
            return 0
        fi
        sleep 0.1
    done

    for pid in "${alive[@]}"; do
        kill -KILL "$pid" 2>/dev/null || true
    done
}

resolve_codesign_identity() {
    if [[ -n "${CODESIGN_IDENTITY:-}" ]]; then
        printf '%s\n' "$CODESIGN_IDENTITY"
    elif command -v security >/dev/null 2>&1 \
        && security find-identity -v -p codesigning 2>/dev/null | grep -Fq "\"${DEFAULT_LOCAL_CODESIGN_IDENTITY}\""; then
        printf '%s\n' "$DEFAULT_LOCAL_CODESIGN_IDENTITY"
    else
        printf '%s\n' "-"
    fi
}

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    echo "增量编译 ${PROFILE_DIR} 二进制（不注入时间戳 BUILD_ID，保持增量缓存）..."
    cargo "${BUILD_ARGS[@]}"
fi

if [[ ! -f "$BIN_PATH" ]]; then
    echo "错误：缺少可执行文件 $BIN_PATH" >&2
    exit 1
fi

APP_EXE="$APP_DIR/Contents/MacOS/$BINARY_NAME"
PIDS_TO_STOP=()
if [[ "$NO_LAUNCH" -eq 0 ]]; then
    # 即将重新启动新后台：一并优雅停止旧后台及残留 --ui，避免相同 build_id 导致未重启接管。
    while IFS= read -r pid; do
        [[ -n "$pid" ]] && PIDS_TO_STOP+=("$pid")
    done < <(list_all_app_pids)
else
    # 仅替换指定 .app 而不启动：只停止该 .app 自身的进程，避免干扰其他正在运行的实例。
    while IFS= read -r pid; do
        [[ -n "$pid" ]] && PIDS_TO_STOP+=("$pid")
    done < <(list_pids_by_exe "$APP_EXE")
fi

if [[ "${#PIDS_TO_STOP[@]}" -gt 0 ]]; then
    echo "停止旧进程以避免覆盖运行中的 Mach-O 映像：${PIDS_TO_STOP[*]}"
    stop_pids_gracefully "${PIDS_TO_STOP[@]}"
fi

is_temp_app_dir() {
    case "$APP_DIR" in
        /tmp/*|/private/tmp/*) return 0 ;;
    esac
    if [[ -n "${TMPDIR:-}" ]]; then
        local tmp_prefix="${TMPDIR%/}/"
        [[ "$APP_DIR" == "$tmp_prefix"* ]] && return 0
    fi
    return 1
}

register_bundle_and_finder_sync() {
    if is_temp_app_dir; then
        echo "检测到临时目录烟测目标，跳过 LaunchServices 与 PlugInKit 注册：${APP_DIR}"
        return 0
    fi
    if [[ -x "$LSREGISTER_BIN" ]]; then
        local dist_app="$ROOT_DIR/dist/XiaomiInterconnect.app"
        if [[ -d "$dist_app" && "$dist_app" != "$APP_DIR" ]]; then
            "$LSREGISTER_BIN" -u "$dist_app" >/dev/null 2>&1 || true
        fi
        "$LSREGISTER_BIN" -f "$APP_DIR" >/dev/null 2>&1 || true
    fi
    local appex_path="$APP_DIR/$FINDER_SYNC_APPEX_REL"
    if [[ -d "$appex_path" ]] && command -v pluginkit >/dev/null 2>&1; then
        pluginkit -a "$appex_path" >/dev/null 2>&1 || true
        pluginkit -e use -i "$FINDER_SYNC_BUNDLE_ID" >/dev/null 2>&1 || true
        local plugin_status
        plugin_status="$(pluginkit -m -v -i "$FINDER_SYNC_BUNDLE_ID" 2>/dev/null || true)"
        if printf '%s\n' "$plugin_status" | grep -q '^[[:space:]]*+'; then
            echo "访达右键扩展已注册并启用：${FINDER_SYNC_BUNDLE_ID}"
        else
            echo "访达右键扩展已注册：${FINDER_SYNC_BUNDLE_ID}（如未出现在右键菜单，请在「系统设置 → 通用 → 登录项与扩展 → 访达」中启用「小米互传」）"
        fi
    fi
}

# 判断是否需要重建 .app 骨架（首次安装、显式要求、新版图标资源/Info.plist/URL Scheme 或 FinderSync 扩展已过期）。
needs_bundle_refresh() {
    if [[ "$REFRESH_BUNDLE" -eq 1 ]]; then
        return 0
    fi
    local plist_path="$APP_DIR/Contents/Info.plist"
    if [[ ! -f "$plist_path" ]]; then
        return 0
    fi
    if [[ -x /usr/libexec/PlistBuddy ]]; then
        if ! /usr/libexec/PlistBuddy -c "Print :CFBundleURLTypes" "$plist_path" >/dev/null 2>&1; then
            return 0
        fi
    fi
    if [[ -d "$FINDER_SYNC_DIR" ]]; then
        local appex_bin="$APP_DIR/$FINDER_SYNC_BIN_REL"
        if [[ ! -f "$appex_bin" ]]; then
            return 0
        fi
        if [[ -n "$(find "$FINDER_SYNC_DIR" -type f -newer "$appex_bin" -print -quit 2>/dev/null)" ]]; then
            return 0
        fi
    fi
    if [[ -d "$MACOS_ICON_BUNDLE" ]] && command -v xcrun >/dev/null 2>&1 && xcrun --find actool >/dev/null 2>&1; then
        local assets_car="$APP_DIR/Contents/Resources/Assets.car"
        if [[ ! -f "$assets_car" ]]; then
            return 0
        fi
        local icon_name=""
        if [[ -x /usr/libexec/PlistBuddy ]]; then
            icon_name="$(/usr/libexec/PlistBuddy -c "Print :CFBundleIconName" "$plist_path" 2>/dev/null || true)"
        fi
        if [[ -z "$icon_name" ]]; then
            return 0
        fi
        if [[ -n "$(find "$MACOS_ICON_BUNDLE" -type f -newer "$assets_car" -print -quit 2>/dev/null)" ]]; then
            return 0
        fi
    fi
    return 1
}

if needs_bundle_refresh; then
    IS_FIRST_INSTALL=0
    [[ ! -f "$APP_DIR/Contents/Info.plist" ]] && IS_FIRST_INSTALL=1
    if [[ "$IS_FIRST_INSTALL" -eq 1 ]]; then
        echo "目标应用包尚不存在，调用 package_release_macos.sh 生成单源 .app 骨架..."
    else
        echo "检测到图标、应用包骨架或访达扩展需更新，调用 package_release_macos.sh 重建单源 .app 骨架..."
    fi
    BIN_PATH="$BIN_PATH" bash "$ROOT_DIR/scripts/package_release_macos.sh" --skip-build --no-zip --no-dmg
    mkdir -p "$(dirname "$APP_DIR")"
    rm -rf "$APP_DIR"
    ditto "$ROOT_DIR/dist/XiaomiInterconnect.app" "$APP_DIR"
    touch "$APP_DIR"
    register_bundle_and_finder_sync
    if [[ "$IS_FIRST_INSTALL" -eq 1 ]]; then
        echo "已完成首次安装：${APP_DIR}"
    else
        echo "已刷新应用包骨架并同步注册信息：${APP_DIR}"
    fi
else
    echo "原地快更 $APP_DIR ..."
    VERSION="$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT_DIR/Cargo.toml" | head -1)"
    PLIST_PATH="$APP_DIR/Contents/Info.plist"
    PLIST_BUDDY="/usr/libexec/PlistBuddy"
    if [[ -n "$VERSION" && -x "$PLIST_BUDDY" ]]; then
        CURRENT_SHORT="$("$PLIST_BUDDY" -c "Print :CFBundleShortVersionString" "$PLIST_PATH" 2>/dev/null || true)"
        CURRENT_BUNDLE="$("$PLIST_BUDDY" -c "Print :CFBundleVersion" "$PLIST_PATH" 2>/dev/null || true)"
        if [[ "$CURRENT_SHORT" != "$VERSION" ]]; then
            "$PLIST_BUDDY" -c "Set :CFBundleShortVersionString $VERSION" "$PLIST_PATH"
        fi
        if [[ "$CURRENT_BUNDLE" != "$VERSION" ]]; then
            "$PLIST_BUDDY" -c "Set :CFBundleVersion $VERSION" "$PLIST_PATH"
        fi
    fi

    # 先删除旧文件解除 inode，防止 Apple Silicon 上覆盖已映射 Mach-O 触发签名缓存异常。
    mkdir -p "$APP_DIR/Contents/MacOS"
    rm -f "$APP_EXE"
    cp "$BIN_PATH" "$APP_EXE"
    chmod +x "$APP_EXE"

    SIGN_IDENTITY="$(resolve_codesign_identity)"
    echo "使用 codesign 重签（identity=${SIGN_IDENTITY}）..."
    # 必须先带 entitlements 签内层 .appex，再不带 --deep 签外层 .app，防止剥离沙盒权限。
    APPEX_PATH="$APP_DIR/$FINDER_SYNC_APPEX_REL"
    if [[ -d "$APPEX_PATH" && -f "$FINDER_SYNC_ENTITLEMENTS" ]]; then
        codesign --force --sign "$SIGN_IDENTITY" \
            --entitlements "$FINDER_SYNC_ENTITLEMENTS" \
            "$APPEX_PATH"
    fi
    codesign --force --sign "$SIGN_IDENTITY" "$APP_DIR"
    codesign --verify --deep --strict "$APP_DIR"
    register_bundle_and_finder_sync
    if [[ "$SIGN_IDENTITY" == "-" ]]; then
        echo "提示：当前使用 ad-hoc 签名，重编后可能触发 macOS 钥匙串重新授权；可运行 bash scripts/setup_macos_codesign_cert.sh 创建固定本地证书。"
    fi
fi

if [[ "$NO_LAUNCH" -eq 0 ]]; then
    if [[ "$DAEMON_ONLY" -eq 1 ]]; then
        echo "静默启动后台：$APP_DIR --daemon"
        open -g -a "$APP_DIR" --args --daemon
    else
        echo "启动应用：$APP_DIR"
        open -a "$APP_DIR"
    fi
fi

echo "完成：${APP_DIR}（${PROFILE_DIR}）"

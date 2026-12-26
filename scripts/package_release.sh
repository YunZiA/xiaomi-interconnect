#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
source "$ROOT_DIR/scripts/packaging/desktop_entries.sh"
VERSION=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT_DIR/Cargo.toml" | head -1)
if [[ -z "$VERSION" ]]; then
  echo "无法从 Cargo.toml 读取版本号" >&2
  exit 1
fi
# 支持 CI 传入 RELEASE_VERSION（如 0.1.0-nightly.20261225.da220f1）覆盖安装包命名版本；
# 本地未设置时默认沿用 Cargo.toml 中的正式版本号。
PACKAGE_VERSION="${RELEASE_VERSION:-$VERSION}"
if [[ ! "$PACKAGE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+([.-][0-9A-Za-z.-]+)?$ ]]; then
  echo "无效的发布版本号格式: $PACKAGE_VERSION" >&2
  exit 1
fi
TARGET_DIR=${CARGO_TARGET_DIR:-"$ROOT_DIR/target"}
[[ "$TARGET_DIR" == /* ]] || TARGET_DIR="$ROOT_DIR/$TARGET_DIR"
TARGET_ARGS=()
STRIP_TOOL=strip
APPIMAGE_ARCH=x86_64
if [[ $# -eq 0 ]]; then
  ARCH=$(dpkg --print-architecture 2>/dev/null || uname -m)
  case "$ARCH" in
    amd64|x86_64) ARCH=amd64 ;;
    *) echo "当前原生打包只支持 x86_64，检测到: $ARCH" >&2; exit 1 ;;
  esac
elif [[ $# -eq 2 && $1 == --target ]]; then
  case "$2" in
    aarch64-unknown-linux-gnu) ARCH=arm64; GNU_TARGET=aarch64-linux-gnu; APPIMAGE_ARCH=aarch64 ;;
    loongarch64-unknown-linux-gnu) ARCH=loong64; GNU_TARGET=loongarch64-linux-gnu; APPIMAGE_ARCH= ;;
    riscv64gc-unknown-linux-gnu) ARCH=riscv64; GNU_TARGET=riscv64-linux-gnu; APPIMAGE_ARCH= ;;
    *) echo "不支持的交叉编译目标: $2" >&2; exit 2 ;;
  esac
  TARGET_ARGS=(--locked --target "$2")
  TARGET_DIR="$TARGET_DIR/$2"
  STRIP_TOOL="${GNU_TARGET}-strip"
else
  echo "用法: ${0##*/} [--target <Rust 目标>]" >&2
  exit 2
fi

DIST_DIR=${DIST_DIR:-"$ROOT_DIR/dist"}
RELEASE_NAME="xiaomi-interconnect-${PACKAGE_VERSION}-linux-${ARCH}"
BUNDLE_DIR="$DIST_DIR/$RELEASE_NAME-bundle"
STAGE_DIR="$DIST_DIR/$RELEASE_NAME"
DEB_ROOT="$DIST_DIR/$RELEASE_NAME-deb"

rm -rf -- "$STAGE_DIR" "$DEB_ROOT" "$BUNDLE_DIR"
rm -f -- \
  "$DIST_DIR/$RELEASE_NAME.tar.gz" \
  "$DIST_DIR/$RELEASE_NAME.deb" \
  "$DIST_DIR/$RELEASE_NAME.AppImage" \
  "$DIST_DIR/$RELEASE_NAME.sha256"
mkdir -p "$DIST_DIR"

echo "构建 Linux ${ARCH} 二进制与 GPUI 客户端..."
GIT_REVISION=$(git -C "$ROOT_DIR" rev-parse --short=12 HEAD 2>/dev/null || echo source)
BUILD_ID="${CLIPBOARD_SYNC_BUILD_ID:-${PACKAGE_VERSION}+${GIT_REVISION}.$(date -u +%Y%m%d%H%M%S)}"

(cd "$ROOT_DIR" && CLIPBOARD_SYNC_BUILD_ID="$BUILD_ID" cargo build --release \
  --bin xiaomi_interconnect "${TARGET_ARGS[@]}")

mkdir -p "$BUNDLE_DIR/data/assets/desktop" "$BUNDLE_DIR/data/assets/images"
install -s --strip-program="$STRIP_TOOL" -m 0755 \
  "$TARGET_DIR/release/xiaomi_interconnect" "$BUNDLE_DIR/xiaomi_interconnect"
cp -a "$ROOT_DIR/assets/desktop/." "$BUNDLE_DIR/data/assets/desktop/"
install -m 0644 "$ROOT_DIR/assets/images/app_icon.png" \
  "$BUNDLE_DIR/data/assets/images/app_icon.png"

mkdir -p "$STAGE_DIR"
cp -a "$BUNDLE_DIR" "$STAGE_DIR/bundle"
install -m 0755 "$ROOT_DIR/scripts/packaging/install.sh" "$STAGE_DIR/install.sh"
install -m 0755 "$ROOT_DIR/scripts/packaging/uninstall.sh" "$STAGE_DIR/uninstall.sh"
install -m 0644 "$ROOT_DIR/scripts/packaging/desktop_entries.sh" "$STAGE_DIR/desktop_entries.sh"
cat > "$STAGE_DIR/README.txt" <<EOF
小米互联 Linux release ${PACKAGE_VERSION}

安装（无需 sudo，推荐）：
  ./install.sh

仅安装程序但不启用登录自启动：
  ./install.sh --no-autostart

卸载：
  ~/.local/opt/xiaomi-interconnect/uninstall.sh

本安装包会保留 ~/.local/share/clipboard-sync 中的历史和账号数据。
登录自启动时以 --hidden 启动同一进程，主窗口最小化，托盘与运行时继续工作。
EOF

tar -C "$DIST_DIR" -czf "$DIST_DIR/$RELEASE_NAME.tar.gz" "$RELEASE_NAME"

echo '生成 Debian 安装包...'
mkdir -p \
  "$DEB_ROOT/DEBIAN" \
  "$DEB_ROOT/opt/xiaomi-interconnect" \
  "$DEB_ROOT/usr/share/applications" \
  "$DEB_ROOT/usr/bin" \
  "$DEB_ROOT/usr/share/icons/hicolor/256x256/apps" \
  "$DEB_ROOT/usr/share/doc/xiaomi-interconnect" \
  "$DEB_ROOT/etc/ufw/applications.d"
cp -a "$BUNDLE_DIR/." "$DEB_ROOT/opt/xiaomi-interconnect/"
ln -s /opt/xiaomi-interconnect/xiaomi_interconnect "$DEB_ROOT/usr/bin/xiaomi-interconnect"
render_desktop_entry "$ROOT_DIR/assets/desktop/application.desktop.in" \
  /opt/xiaomi-interconnect/xiaomi_interconnect xiaomi-interconnect \
  > "$DEB_ROOT/usr/share/applications/com.xiaomi.interconnect.desktop"
render_desktop_entry "$ROOT_DIR/assets/desktop/autostart.desktop.in" \
  /opt/xiaomi-interconnect/xiaomi_interconnect xiaomi-interconnect --hidden \
  > "$DEB_ROOT/opt/xiaomi-interconnect/data/autostart.desktop"
install -m 0644 "$ROOT_DIR/assets/images/app_icon.png" \
  "$DEB_ROOT/usr/share/icons/hicolor/256x256/apps/xiaomi-interconnect.png"
install -m 0644 "$STAGE_DIR/README.txt" \
  "$DEB_ROOT/usr/share/doc/xiaomi-interconnect/README.txt"

cat > "$DEB_ROOT/etc/ufw/applications.d/xiaomi-interconnect" <<'EOF'
[Xiaomi Interconnect]
title=Xiaomi Interconnect
description=Xiaomi HyperOS Continuity KCP, mDNS discovery and MiShare TCP transfer
ports=5353,52117:52160/udp|14929:14960/tcp
EOF
# Debian 版本号规范中 `~` 表示预发布（排序低于对应正式版），将 SemVer 首个 `-` 转为 `~`。
DEB_VERSION="${PACKAGE_VERSION/-/\~}"
cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: xiaomi-interconnect
Version: ${DEB_VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Maintainer: Xiaomi Interconnect Linux Maintainers
Depends: libgtk-3-0 | libgtk-3-0t64, libglib2.0-0 | libglib2.0-0t64, libgdk-pixbuf-2.0-0 | libgdk-pixbuf-2.0-0t64, libx11-6, libxfixes3, libxrandr2, libxtst6, libsecret-1-0, libavahi-client3, libsqlite3-0, ca-certificates
Description: 小米互联 Linux 剪贴板同步服务
 Xiaomi Interconnect synchronizes trusted Xiaomi device clipboard content
 with the Linux desktop clipboard.
EOF

cat > "$DEB_ROOT/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e

# A per-user desktop entry takes precedence over the system entry.  Older
# user-bundle installs may leave one behind after the Debian package is
# installed, making the launcher show the icon but execute a missing file.
# Remove only entries that explicitly reference the old default path and no
# longer have an executable there. Also remove the known 0.1.1 override with
# mismatched WM_CLASS or missing D-Bus activation metadata, so the fixed system
# desktop entry can take effect.
for user_home in /home/*; do
  [ -d "$user_home" ] || continue
  stale_exec="$user_home/.local/opt/xiaomi-interconnect/xiaomi_interconnect"
  application_desktop="$user_home/.local/share/applications/com.xiaomi.interconnect.desktop"
  autostart_desktop="$user_home/.config/autostart/com.xiaomi.interconnect.desktop"
  rm -f -- "$user_home/.config/autostart/clipboard-sync.desktop"

  if [ -f "$application_desktop" ]; then
    stale_user_install=false
    if [ ! -x "$stale_exec" ] && grep -Fq "$stale_exec" "$application_desktop"; then
      stale_user_install=true
    fi
    system_install_entry=false
    if grep -Fq 'Exec=/opt/xiaomi-interconnect/xiaomi_interconnect' "$application_desktop" || \
       grep -Fq 'Exec="/opt/xiaomi-interconnect/xiaomi_interconnect"' "$application_desktop"; then
      system_install_entry=true
    fi
    stale_wm_class=false
    if "$system_install_entry" && \
       grep -Fxq 'StartupWMClass=Com.xiaomi.interconnect' "$application_desktop"; then
      stale_wm_class=true
    fi
    if "$stale_user_install" || "$stale_wm_class"; then
      rm -f -- "$application_desktop"
    fi
  fi

  if [ -f "$autostart_desktop" ] && \
     grep -Fq 'xiaomi_interconnect' "$autostart_desktop" && \
     grep -Fq ' --hidden' "$autostart_desktop" && \
     grep -Fxq 'X-GNOME-Autostart-enabled=true' "$autostart_desktop" && \
     ! grep -Fxq 'Hidden=true' "$autostart_desktop"; then
    temporary_autostart="${autostart_desktop}.tmp-$$"
    cp /opt/xiaomi-interconnect/data/autostart.desktop "$temporary_autostart"
    chown --reference="$autostart_desktop" "$temporary_autostart" 2>/dev/null || true
    chmod --reference="$autostart_desktop" "$temporary_autostart" 2>/dev/null || chmod 644 "$temporary_autostart"
    mv -f -- "$temporary_autostart" "$autostart_desktop"
  elif [ -f "$autostart_desktop" ] && [ ! -x "$stale_exec" ] && \
       grep -Fq "$stale_exec" "$autostart_desktop"; then
    rm -f -- "$autostart_desktop"
  fi
done

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database /usr/share/applications >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
if command -v ufw >/dev/null 2>&1; then
  if grep -Fxq 'ENABLED=yes' /etc/ufw/ufw.conf 2>/dev/null; then
    ufw allow 52117:52160/udp comment 'Xiaomi Interconnect KCP' >/dev/null 2>&1 || true
    ufw allow 14929:14960/tcp comment 'Xiaomi Interconnect TCP' >/dev/null 2>&1 || true
    ufw allow 5353/udp comment 'Xiaomi Interconnect mDNS' >/dev/null 2>&1 || true
  fi
fi
exit 0
EOF
chmod 0755 "$DEB_ROOT/DEBIAN/postinst"

cat > "$DEB_ROOT/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
for proc in /proc/[0-9]*; do
  pid=${proc##*/}
  exe=$(readlink "$proc/exe" 2>/dev/null || true)
  case "$exe" in
    /opt/xiaomi-interconnect/xiaomi_interconnect|/opt/xiaomi-interconnect/xiaomi_interconnect\ \(deleted\))
      kill -TERM "$pid" 2>/dev/null || true
      ;;
  esac
done
exit 0
EOF
chmod 0755 "$DEB_ROOT/DEBIAN/prerm"

cat > "$DEB_ROOT/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database /usr/share/applications >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
exit 0
EOF
chmod 0755 "$DEB_ROOT/DEBIAN/postrm"

dpkg-deb --build --root-owner-group "$DEB_ROOT" "$DIST_DIR/$RELEASE_NAME.deb" >/dev/null
rm -rf -- "$DEB_ROOT"

RELEASE_FILES=("$RELEASE_NAME.tar.gz" "$RELEASE_NAME.deb")
if [[ -n "$APPIMAGE_ARCH" ]]; then
  echo '生成 AppImage 独立运行包...'
  APPDIR="$DIST_DIR/$RELEASE_NAME-appdir"
  rm -rf -- "$APPDIR"
  mkdir -p \
    "$APPDIR/bundle" \
    "$APPDIR/usr/bin" \
    "$APPDIR/usr/lib" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/256x256/apps"

  cp -a "$BUNDLE_DIR/." "$APPDIR/bundle/"
  cp -f "$ROOT_DIR/assets/images/app_icon.png" "$APPDIR/xiaomi-interconnect.png"
  ln -sf xiaomi-interconnect.png "$APPDIR/.DirIcon"
  cp -f "$ROOT_DIR/assets/images/app_icon.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/xiaomi-interconnect.png"
  render_desktop_entry "$ROOT_DIR/assets/desktop/application.desktop.in" \
    "xiaomi_interconnect" "xiaomi-interconnect" \
    > "$APPDIR/com.xiaomi.interconnect.desktop"
  cp -f "$APPDIR/com.xiaomi.interconnect.desktop" "$APPDIR/usr/share/applications/"

  ln -s ../../bundle/xiaomi_interconnect "$APPDIR/usr/bin/xiaomi_interconnect"

  cat > "$APPDIR/AppRun" <<'EOF'
#!/usr/bin/env bash
set -e

HERE="$(dirname "$(readlink -f "${0}")")"
export APPDIR="${APPDIR:-$HERE}"

export PATH="${APPDIR}/bundle:${APPDIR}/bundle/lib:${APPDIR}/usr/bin:${PATH}"
export LD_LIBRARY_PATH="${APPDIR}/bundle/lib:${APPDIR}/usr/lib:${LD_LIBRARY_PATH:-}"

exec "${APPDIR}/bundle/xiaomi_interconnect" "$@"
EOF
  chmod +x "$APPDIR/AppRun"

  APPIMAGE_TOOL=""
  if command -v appimagetool >/dev/null 2>&1; then
    APPIMAGE_TOOL="appimagetool"
  elif [ -x "$DIST_DIR/appimagetool" ]; then
    APPIMAGE_TOOL="$DIST_DIR/appimagetool"
  else
    echo "正在获取 appimagetool..."
    if curl -fsSL "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage" -o "$DIST_DIR/appimagetool"; then
      chmod +x "$DIST_DIR/appimagetool"
      APPIMAGE_TOOL="$DIST_DIR/appimagetool"
    fi
  fi

  if [ -n "$APPIMAGE_TOOL" ]; then
    APPIMAGE_STAGE=$(mktemp -d "$DIST_DIR/.appimage-XXXXXXXX")
    if ARCH="$APPIMAGE_ARCH" APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGE_TOOL" --no-appstream "$APPDIR" "$APPIMAGE_STAGE/$RELEASE_NAME.AppImage" >/dev/null 2>&1 &&
      [[ -s "$APPIMAGE_STAGE/$RELEASE_NAME.AppImage" ]]; then
      chmod +x "$APPIMAGE_STAGE/$RELEASE_NAME.AppImage"
      mv -f -- "$APPIMAGE_STAGE/$RELEASE_NAME.AppImage" "$DIST_DIR/$RELEASE_NAME.AppImage"
      RELEASE_FILES+=("$RELEASE_NAME.AppImage")
    else
      echo "提示: AppImage 生成失败（可能缺少运行时依赖或网络不可达），跳过 AppImage 打包。" >&2
    fi
    rm -rf -- "$APPIMAGE_STAGE"
  else
    echo "提示: 未找到 appimagetool，跳过 AppImage 打包。" >&2
  fi
  rm -rf -- "$APPDIR"
fi
rm -rf -- "$BUNDLE_DIR"
(cd "$DIST_DIR" && sha256sum "${RELEASE_FILES[@]}" > "$RELEASE_NAME.sha256")

echo
echo 'release 打包完成：'
for file in "${RELEASE_FILES[@]}" "$RELEASE_NAME.sha256"; do
  ls -lh "$DIST_DIR/$file"
done

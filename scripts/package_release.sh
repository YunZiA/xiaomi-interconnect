#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
source "$ROOT_DIR/packaging/desktop_entries.sh"
VERSION=$(sed -n 's/^version = "\([^"]*\)"$/\1/p' "$ROOT_DIR/rust/Cargo.toml" | head -1)
if [[ -z "$VERSION" ]]; then
  echo "无法从 rust/Cargo.toml 读取版本号" >&2
  exit 1
fi
ARCH=$(dpkg --print-architecture 2>/dev/null || uname -m)
case "$ARCH" in
  amd64|x86_64) ARCH=amd64 ;;
  *) echo "当前 release 打包脚本只支持 x86_64，检测到: $ARCH" >&2; exit 1 ;;
esac

DIST_DIR=${DIST_DIR:-"$ROOT_DIR/dist"}
RELEASE_NAME="xiaomi-interconnect-${VERSION}-linux-${ARCH}"
BUNDLE_DIR="$DIST_DIR/$RELEASE_NAME-bundle"
STAGE_DIR="$DIST_DIR/$RELEASE_NAME"
DEB_ROOT="$DIST_DIR/$RELEASE_NAME-deb"

rm -rf -- "$STAGE_DIR" "$DEB_ROOT" "$BUNDLE_DIR"
mkdir -p "$DIST_DIR"

echo '构建 Rust 原生二进制与 GPUI 客户端...'
GIT_REVISION=$(git -C "$ROOT_DIR" rev-parse --short=12 HEAD 2>/dev/null || echo source)
BUILD_ID="${VERSION}+${GIT_REVISION}.$(date -u +%Y%m%d%H%M%S)"

(cd "$ROOT_DIR/rust" && CLIPBOARD_SYNC_BUILD_ID="$BUILD_ID" cargo build --release --features gpui-ui \
  --bin xiaomi_interconnect \
  --bin clipboard_sync_daemon \
  --bin xiaomi_inbound_service \
  --bin xiaomi_inbound_probe \
  --bin mishare_send)

mkdir -p "$BUNDLE_DIR/lib" "$BUNDLE_DIR/data/assets"
install -s -m 0755 "$ROOT_DIR/rust/target/release/xiaomi_interconnect" "$BUNDLE_DIR/xiaomi_interconnect"
install -s -m 0755 "$ROOT_DIR/rust/target/release/clipboard_sync_daemon" "$BUNDLE_DIR/lib/clipboard_sync_daemon"
install -s -m 0755 "$ROOT_DIR/rust/target/release/xiaomi_inbound_service" "$BUNDLE_DIR/lib/xiaomi_inbound_service"
install -s -m 0755 "$ROOT_DIR/rust/target/release/xiaomi_inbound_probe" "$BUNDLE_DIR/lib/xiaomi_inbound_probe"
install -s -m 0755 "$ROOT_DIR/rust/target/release/mishare_send" "$BUNDLE_DIR/lib/mishare_send"
ln -sf clipboard_sync_daemon "$BUNDLE_DIR/lib/xiaomi_interconnect_daemon"
cp -a "$ROOT_DIR/assets/." "$BUNDLE_DIR/data/assets/"

mkdir -p "$STAGE_DIR"
cp -a "$BUNDLE_DIR" "$STAGE_DIR/bundle"
install -m 0755 "$ROOT_DIR/packaging/install.sh" "$STAGE_DIR/install.sh"
install -m 0755 "$ROOT_DIR/packaging/uninstall.sh" "$STAGE_DIR/uninstall.sh"
install -m 0644 "$ROOT_DIR/packaging/desktop_entries.sh" "$STAGE_DIR/desktop_entries.sh"
cat > "$STAGE_DIR/README.txt" <<EOF
小米互联 Linux release ${VERSION}

安装（无需 sudo，推荐）：
  ./install.sh

仅安装程序但不启用登录自启动：
  ./install.sh --no-autostart

卸载：
  ~/.local/opt/xiaomi-interconnect/uninstall.sh

本安装包会保留 ~/.local/share/clipboard-sync 中的历史和账号数据。
登录自启动时只启动 Rust 守护进程和轻量 GTK 托盘，不加载主窗口。
EOF

tar -C "$DIST_DIR" -czf "$DIST_DIR/$RELEASE_NAME.tar.gz" "$RELEASE_NAME"

echo '生成 Debian 安装包...'
mkdir -p \
  "$DEB_ROOT/DEBIAN" \
  "$DEB_ROOT/opt/xiaomi-interconnect" \
  "$DEB_ROOT/usr/share/applications" \
  "$DEB_ROOT/usr/share/dbus-1/services" \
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
  /opt/xiaomi-interconnect/lib/clipboard_sync_daemon xiaomi-interconnect \
  > "$DEB_ROOT/opt/xiaomi-interconnect/data/autostart.desktop"
install -m 0644 "$ROOT_DIR/packaging/com.xiaomi.interconnect.service" \
  "$DEB_ROOT/usr/share/dbus-1/services/com.xiaomi.interconnect.service"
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
cat > "$DEB_ROOT/DEBIAN/control" <<EOF
Package: xiaomi-interconnect
Version: ${VERSION}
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
    stale_dbus_metadata=false
    if "$system_install_entry" && \
       ! grep -Fxq 'DBusActivatable=true' "$application_desktop"; then
      stale_dbus_metadata=true
    fi
    if "$stale_user_install" || "$stale_wm_class" || "$stale_dbus_metadata"; then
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
    /opt/xiaomi-interconnect/lib/clipboard_sync_daemon*)
      kill -TERM "$pid" 2>/dev/null || true
      ;;
    /opt/xiaomi-interconnect/lib/xiaomi_inbound_probe*)
      kill -TERM "$pid" 2>/dev/null || true
      ;;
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

echo '生成 AppImage 独立运行包...'
APPDIR="$DIST_DIR/$RELEASE_NAME-appdir"
rm -rf -- "$APPDIR"
mkdir -p \
  "$APPDIR/bundle" \
  "$APPDIR/usr/bin" \
  "$APPDIR/usr/lib" \
  "$APPDIR/usr/share/applications" \
  "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
  "$APPDIR/usr/share/dbus-1/services"

cp -a "$BUNDLE_DIR/." "$APPDIR/bundle/"
cp -f "$ROOT_DIR/assets/images/app_icon.png" "$APPDIR/xiaomi-interconnect.png"
ln -sf xiaomi-interconnect.png "$APPDIR/.DirIcon"
cp -f "$ROOT_DIR/assets/images/app_icon.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/xiaomi-interconnect.png"
render_desktop_entry "$ROOT_DIR/assets/desktop/application.desktop.in" \
  "xiaomi_interconnect" "xiaomi-interconnect" \
  > "$APPDIR/com.xiaomi.interconnect.desktop"
cp -f "$APPDIR/com.xiaomi.interconnect.desktop" "$APPDIR/usr/share/applications/"
install -m 0644 "$ROOT_DIR/packaging/com.xiaomi.interconnect.service" \
  "$APPDIR/usr/share/dbus-1/services/com.xiaomi.interconnect.service"

ln -s ../../bundle/xiaomi_interconnect "$APPDIR/usr/bin/xiaomi_interconnect"
ln -s ../../bundle/lib/clipboard_sync_daemon "$APPDIR/usr/bin/clipboard_sync_daemon"
ln -s ../../bundle/lib/mishare_send "$APPDIR/usr/bin/mishare_send"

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
elif [ -x "$ROOT_DIR/tools/appimagetool" ]; then
  APPIMAGE_TOOL="$ROOT_DIR/tools/appimagetool"
else
  mkdir -p "$ROOT_DIR/tools"
  echo "正在获取 appimagetool..."
  if curl -fsSL "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage" -o "$ROOT_DIR/tools/appimagetool"; then
    chmod +x "$ROOT_DIR/tools/appimagetool"
    APPIMAGE_TOOL="$ROOT_DIR/tools/appimagetool"
  fi
fi

if [ -n "$APPIMAGE_TOOL" ]; then
  ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1 "$APPIMAGE_TOOL" --no-appstream "$APPDIR" "$DIST_DIR/$RELEASE_NAME.AppImage" >/dev/null
  chmod +x "$DIST_DIR/$RELEASE_NAME.AppImage"
  rm -rf -- "$APPDIR"
else
  echo "提示: 未找到 appimagetool，跳过 AppImage 打包。" >&2
fi
rm -rf -- "$BUNDLE_DIR"

RELEASE_FILES=("$RELEASE_NAME.tar.gz" "$RELEASE_NAME.deb")
if [ -f "$DIST_DIR/$RELEASE_NAME.AppImage" ]; then
  RELEASE_FILES+=("$RELEASE_NAME.AppImage")
fi
(cd "$DIST_DIR" && sha256sum "${RELEASE_FILES[@]}" > "$RELEASE_NAME.sha256")

echo
echo 'release 打包完成：'
for file in "${RELEASE_FILES[@]}" "$RELEASE_NAME.sha256"; do
  ls -lh "$DIST_DIR/$file"
done

#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
DATA_HOME=${XDG_DATA_HOME:-"$HOME/.local/share"}
CONFIG_HOME=${XDG_CONFIG_HOME:-"$HOME/.config"}
INSTALL_DIR=${XIAOMI_INSTALL_DIR:-$SCRIPT_DIR}
APP_DESKTOP="$DATA_HOME/applications/com.xiaomi.interconnect.desktop"
DBUS_SERVICE="$DATA_HOME/dbus-1/services/com.xiaomi.interconnect.service"
LEGACY_APP_DESKTOP="$DATA_HOME/applications/com.example.clipboard_sync.desktop"
AUTOSTART_DESKTOP="$CONFIG_HOME/autostart/com.xiaomi.interconnect.desktop"
LEGACY_AUTOSTART_DESKTOP="$CONFIG_HOME/autostart/clipboard-sync.desktop"
ICON_CACHE="$DATA_HOME/icons/hicolor/256x256/apps/xiaomi-interconnect.png"

reload_session_bus() {
  [[ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ]] || return 0
  if command -v gdbus >/dev/null 2>&1; then
    gdbus call --session \
      --dest org.freedesktop.DBus \
      --object-path /org/freedesktop/DBus \
      --method org.freedesktop.DBus.ReloadConfig >/dev/null 2>&1 || true
  elif command -v dbus-send >/dev/null 2>&1; then
    dbus-send --session --type=method_call \
      --dest=org.freedesktop.DBus \
      /org/freedesktop/DBus org.freedesktop.DBus.ReloadConfig \
      >/dev/null 2>&1 || true
  fi
}

app_pids() {
  local proc pid exe
  for proc in /proc/[0-9]*; do
    pid=${proc##*/}
    [[ "$pid" == "$$" ]] && continue
    exe=$(readlink "$proc/exe" 2>/dev/null || true)
    case "$exe" in
      "$INSTALL_DIR/xiaomi_interconnect"|"$INSTALL_DIR/xiaomi_interconnect (deleted)"|"$INSTALL_DIR/clipboard_sync"|"$INSTALL_DIR/clipboard_sync (deleted)"|"$INSTALL_DIR/lib/clipboard_sync_daemon"|"$INSTALL_DIR/lib/clipboard_sync_daemon (deleted)"|"$INSTALL_DIR/lib/xiaomi_inbound_probe"|"$INSTALL_DIR/lib/xiaomi_inbound_probe (deleted)")
        printf '%s\n' "$pid"
        ;;
    esac
  done
}

while read -r pid; do
  [[ "$pid" == "$$" ]] && continue
  kill -TERM "$pid" 2>/dev/null || true
done < <(app_pids | sort -u)

# 兼容新旧两种 desktop 格式: 无引号 Exec=... 与旧版整体引号 Exec="..."
desktop_owned_by_this_install() {
  local file=$1
  grep -Fq "Exec=$INSTALL_DIR/xiaomi_interconnect" "$file" ||
    grep -Fq "Exec=\"$INSTALL_DIR/xiaomi_interconnect\"" "$file" ||
    grep -Fq "Exec=$INSTALL_DIR/lib/clipboard_sync_daemon" "$file" ||
    grep -Fq "Exec=\"$INSTALL_DIR/lib/clipboard_sync_daemon\"" "$file"
}

if [[ -f "$APP_DESKTOP" ]] && desktop_owned_by_this_install "$APP_DESKTOP"; then
  rm -f -- "$APP_DESKTOP"
fi
if [[ -f "$AUTOSTART_DESKTOP" ]] && desktop_owned_by_this_install "$AUTOSTART_DESKTOP"; then
  rm -f -- "$AUTOSTART_DESKTOP"
fi
if [[ -f "$LEGACY_AUTOSTART_DESKTOP" ]] && desktop_owned_by_this_install "$LEGACY_AUTOSTART_DESKTOP"; then
  rm -f -- "$LEGACY_AUTOSTART_DESKTOP"
fi
if [[ -f "$DBUS_SERVICE" ]] && \
   (grep -Fq "Exec=$INSTALL_DIR/xiaomi_interconnect" "$DBUS_SERVICE" || \
    grep -Fq "Exec=\"$INSTALL_DIR/xiaomi_interconnect\"" "$DBUS_SERVICE"); then
  rm -f -- "$DBUS_SERVICE"
fi
rm -f -- "$ICON_CACHE"
rm -f -- "$DATA_HOME/icons/hicolor/512x512/apps/xiaomi-interconnect.png"
rm -f -- "$LEGACY_APP_DESKTOP"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || true
fi
reload_session_bus

# Keep ~/.local/share/clipboard-sync so uninstalling does not delete history or
# the Xiaomi account credentials.
rm -rf -- "$INSTALL_DIR"
echo '小米互联已卸载；本地剪贴板历史和账号数据已保留。'

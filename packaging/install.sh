#!/usr/bin/env bash
set -euo pipefail

# Install the relocatable Flutter bundle for the current user.  No sudo is
# needed: the bundle goes under ~/.local/opt and desktop integration is stored
# in the current user's XDG directories.
SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$SCRIPT_DIR/desktop_entries.sh"
SOURCE_BUNDLE=${XIAOMI_BUNDLE_DIR:-"$SCRIPT_DIR/bundle"}
DATA_HOME=${XDG_DATA_HOME:-"$HOME/.local/share"}
CONFIG_HOME=${XDG_CONFIG_HOME:-"$HOME/.config"}
INSTALL_DIR=${XIAOMI_INSTALL_DIR:-"$HOME/.local/opt/xiaomi-interconnect"}
APP_DESKTOP="$DATA_HOME/applications/com.xiaomi.interconnect.desktop"
DBUS_SERVICE="$DATA_HOME/dbus-1/services/com.xiaomi.interconnect.service"
LEGACY_APP_DESKTOP="$DATA_HOME/applications/com.example.clipboard_sync.desktop"
AUTOSTART_DESKTOP="$CONFIG_HOME/autostart/com.xiaomi.interconnect.desktop"
LEGACY_AUTOSTART_DESKTOP="$CONFIG_HOME/autostart/clipboard-sync.desktop"
ICON_CACHE_DIR="$DATA_HOME/icons/hicolor/256x256/apps"

enable_autostart=true
start_after_install=true
for argument in "$@"; do
  case "$argument" in
    --no-autostart) enable_autostart=false ;;
    --no-start) start_after_install=false ;;
    --help|-h)
      cat <<'USAGE'
用法: install.sh [--no-autostart] [--no-start]

默认安装到 ~/.local/opt/xiaomi-interconnect，创建桌面入口、自启动入口，
并在安装完成后以托盘服务模式启动。可用 XIAOMI_INSTALL_DIR 覆盖安装目录。
USAGE
      exit 0
      ;;
    *)
      printf '未知参数: %s\n' "$argument" >&2
      exit 2
      ;;
  esac
done

if [[ -z "${HOME:-}" || "$HOME" != /* ]]; then
  echo '无法确定用户 HOME 目录' >&2
  exit 1
fi
if [[ ! -x "$SOURCE_BUNDLE/xiaomi_interconnect" ||
      ! -x "$SOURCE_BUNDLE/lib/clipboard_sync_daemon" ]]; then
  echo "未找到完整 release bundle: $SOURCE_BUNDLE" >&2
  exit 1
fi

app_pids() {
  local proc pid exe
  for proc in /proc/[0-9]*; do
    pid=${proc##*/}
    [[ "$pid" == "$$" ]] && continue
    exe=$(readlink "$proc/exe" 2>/dev/null || true)
    case "$exe" in
      */xiaomi_interconnect|*/xiaomi_interconnect\ \(deleted\)|*/clipboard_sync|*/clipboard_sync\ \(deleted\)|*/clipboard_sync_daemon|*/clipboard_sync_daemon\ \(deleted\)|"$INSTALL_DIR/lib/xiaomi_inbound_probe"|"$INSTALL_DIR/lib/xiaomi_inbound_probe (deleted)")
        printf '%s\n' "$pid"
        ;;
    esac
  done
}

stop_running_copy() {
  local pid exe
  while read -r pid; do
    [[ "$pid" == "$$" ]] && continue
    exe=$(readlink "/proc/$pid/exe" 2>/dev/null || true)
    kill -TERM "$pid" 2>/dev/null || true
  done < <(app_pids | sort -u)

  for _ in {1..30}; do
    if ! app_pids | grep -q .; then
      return
    fi
    sleep 0.1
  done

  while read -r pid; do
    kill -KILL "$pid" 2>/dev/null || true
  done < <(app_pids | sort -u)
}

write_atomic() {
  local destination=$1 contents=$2 temporary="${1}.tmp-$$"
  mkdir -p "$(dirname -- "$destination")"
  printf '%s' "$contents" > "$temporary"
  chmod 644 "$temporary"
  mv -f -- "$temporary" "$destination"
}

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

configure_firewall() {
  if [[ "${XIAOMI_SKIP_FIREWALL:-0}" == "1" ]]; then
    return 0
  fi
  if ! command -v ufw >/dev/null 2>&1; then
    return 0
  fi
  if ! systemctl is-active --quiet ufw 2>/dev/null && \
     ! grep -Fxq 'ENABLED=yes' /etc/ufw/ufw.conf 2>/dev/null; then
    return 0
  fi
  if grep -q '52117:52160' /etc/ufw/user.rules 2>/dev/null; then
    return 0
  fi
  echo "检测到 UFW 防火墙已启用，正在放行小米互联局域网协同端口 (52117:52160/udp, 14929:14960/tcp, 5353/udp)..."
  local ufw_cmd="ufw allow 52117:52160/udp comment 'Xiaomi Interconnect KCP' >/dev/null 2>&1 || true; ufw allow 14929:14960/tcp comment 'Xiaomi Interconnect TCP' >/dev/null 2>&1 || true; ufw allow 5353/udp comment 'Xiaomi Interconnect mDNS' >/dev/null 2>&1 || true"
  if [[ "${EUID:-$(id -u)}" -eq 0 ]]; then
    sh -c "$ufw_cmd"
  elif sudo -n true >/dev/null 2>&1; then
    sudo -n sh -c "$ufw_cmd" || true
  elif [[ -t 0 ]] && command -v sudo >/dev/null 2>&1; then
    sudo sh -c "$ufw_cmd" || true
  elif [[ -t 0 ]] && command -v pkexec >/dev/null 2>&1; then
    pkexec sh -c "$ufw_cmd" || true
  fi
}

echo "安装 小米互联 到 $INSTALL_DIR"
stop_running_copy

mkdir -p "$(dirname -- "$INSTALL_DIR")"
temporary_install="${INSTALL_DIR}.new-$$"
rm -rf -- "$temporary_install"
mkdir -p "$temporary_install"
cp -a "$SOURCE_BUNDLE/." "$temporary_install/"
install -m 0755 "$SCRIPT_DIR/uninstall.sh" "$temporary_install/uninstall.sh"
rm -rf -- "$INSTALL_DIR"
mv -- "$temporary_install" "$INSTALL_DIR"

bundled_icon=""
for candidate in \
  "$INSTALL_DIR/data/assets/images/app_icon.png" \
  "$INSTALL_DIR/assets/images/app_icon.png" \
  "$INSTALL_DIR/data/flutter_assets/assets/images/app_icon.png"; do
  if [[ -f "$candidate" ]]; then
    bundled_icon="$candidate"
    break
  fi
done

exec_path="$INSTALL_DIR/xiaomi_interconnect"
daemon_path="$INSTALL_DIR/lib/clipboard_sync_daemon"
mishare_path="$INSTALL_DIR/lib/mishare_send"
icon_cache="$ICON_CACHE_DIR/xiaomi-interconnect.png"

templates=""
for candidate in \
  "$INSTALL_DIR/data/assets/desktop" \
  "$INSTALL_DIR/assets/desktop" \
  "$INSTALL_DIR/data/flutter_assets/assets/desktop"; do
  if [[ -d "$candidate" ]]; then
    templates="$candidate"
    break
  fi
done
desktop_contents=$(render_desktop_entry "$templates/application.desktop.in" "$exec_path" "xiaomi-interconnect" "$mishare_path")
write_atomic "$APP_DESKTOP" "$desktop_contents"$'\n'
dbus_service_contents="[D-BUS Service]
Name=com.xiaomi.interconnect
Exec=$(shell_exec "$exec_path")
"
write_atomic "$DBUS_SERVICE" "$dbus_service_contents"
rm -f -- "$LEGACY_APP_DESKTOP"

for size in 16 24 32 48 64 128 256 512; do
  mkdir -p "$DATA_HOME/icons/hicolor/${size}x${size}/apps"
done
cp -f -- "$bundled_icon" "$DATA_HOME/icons/hicolor/256x256/apps/xiaomi-interconnect.png"
cp -f -- "$bundled_icon" "$DATA_HOME/icons/hicolor/512x512/apps/xiaomi-interconnect.png"
if command -v python3 >/dev/null 2>&1; then
  python3 -c '
from PIL import Image
import os, sys
src_p = sys.argv[1]
base_d = sys.argv[2]
try:
    img = Image.open(src_p)
    for s in [16, 24, 32, 48, 64, 128]:
        d = os.path.join(base_d, f"{s}x{s}/apps")
        os.makedirs(d, exist_ok=True)
        img.resize((s, s), Image.Resampling.LANCZOS).save(os.path.join(d, "xiaomi-interconnect.png"))
except Exception:
    pass
' "$bundled_icon" "$DATA_HOME/icons/hicolor" 2>/dev/null || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$DATA_HOME/icons/hicolor" >/dev/null 2>&1 || true
fi

if [[ -f "$mishare_path" ]]; then
  mkdir -p "$HOME/.local/bin"
  install -m 0755 "$mishare_path" "$HOME/.local/bin/mishare_send"
  ln -sf "$HOME/.local/bin/mishare_send" "$HOME/.local/bin/mishare-send"
  mkdir -p "$DATA_HOME/nautilus/scripts"
  cat <<'EOF' > "$DATA_HOME/nautilus/scripts/发送到小米设备 (MiShare)"
#!/usr/bin/env bash
exec "$HOME/.local/bin/mishare-send" "$@"
EOF
  chmod +x "$DATA_HOME/nautilus/scripts/发送到小米设备 (MiShare)"
fi

rm -f -- "$LEGACY_AUTOSTART_DESKTOP"
if "$enable_autostart"; then
  autostart_contents=$(render_desktop_entry "$templates/autostart.desktop.in" "$daemon_path" "xiaomi-interconnect")
  write_atomic "$AUTOSTART_DESKTOP" "$autostart_contents"$'\n'
else
  rm -f -- "$AUTOSTART_DESKTOP"
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || true
fi
# The session bus caches activation-service paths. Reload it before starting
# the new daemon so a coexisting system package cannot keep activating an
# older /opt executable instead of this higher-priority per-user install.
reload_session_bus
configure_firewall

if "$start_after_install"; then
  # Detach from an installer terminal (and from GUI archive managers) so the
  # service survives after this script exits.  Verify the executable path,
  # because an older source-tree instance may still own the GTK application ID.
  mkdir -p "$DATA_HOME/clipboard-sync"
  if command -v setsid >/dev/null 2>&1; then
    setsid -f "$daemon_path" </dev/null >"$DATA_HOME/clipboard-sync/daemon.log" 2>&1
  else
    nohup "$daemon_path" </dev/null >"$DATA_HOME/clipboard-sync/daemon.log" 2>&1 &
  fi

  running=false
  for _ in {1..30}; do
    while read -r pid; do
      [[ "$(readlink "/proc/$pid/exe" 2>/dev/null || true)" == "$daemon_path" ]] && running=true
    done < <(app_pids)
    "$running" && break
    sleep 0.1
  done
  if ! "$running"; then
    echo '安装完成，但后台服务未能启动，请直接运行安装目录中的 clipboard_sync_daemon 查看错误。' >&2
    exit 1
  fi
fi

echo '安装完成：安装后已可直接使用。'
echo "桌面入口: $APP_DESKTOP"
echo "自启动入口: $AUTOSTART_DESKTOP"

#!/usr/bin/env bash
# Debug 模式快速拉起 GPUI 主界面并直连当前常驻后台守护进程（零打包、零重签、不断连接）。
#
# 用法：
#   scripts/dev_ui.sh                        # 增量编译 Debug 二进制，替换旧 --ui 窗口并挂载到常驻后台
#   scripts/dev_ui.sh --no-build             # 跳过编译，直接复用 target/debug/xiaomi_interconnect
#   scripts/dev_ui.sh --data-dir <path>      # 透传自定义数据目录给 --ui
#   scripts/dev_ui.sh --keep-existing-ui     # 保留已打开的旧 --ui 窗口不关闭
#   scripts/dev_ui.sh --help                 # 显示帮助信息
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BINARY_NAME="xiaomi_interconnect"
BIN_PATH="$ROOT_DIR/target/debug/$BINARY_NAME"
DEFAULT_APP_DIR="/Applications/XiaomiInterconnect.app"

NO_BUILD=0
KEEP_EXISTING_UI=0
DATA_DIR=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build)
            NO_BUILD=1
            shift
            ;;
        --keep-existing-ui)
            KEEP_EXISTING_UI=1
            shift
            ;;
        --data-dir)
            [[ $# -ge 2 && -n "$2" ]] || { echo "错误：--data-dir 需要非空路径参数" >&2; exit 2; }
            DATA_DIR="$2"
            shift 2
            ;;
        --data-dir=*)
            DATA_DIR="${1#*=}"
            [[ -n "$DATA_DIR" ]] || { echo "错误：--data-dir 需要非空路径参数" >&2; exit 2; }
            shift
            ;;
        -h|--help)
            sed -n '2,9p' "$0"
            exit 0
            ;;
        *)
            echo "错误：未知参数 $1" >&2
            exit 2
            ;;
    esac
done

# 仅列出可执行文件基名为 xiaomi_interconnect 的进程 PID，避免宽泛匹配误伤 grep/编辑器/脚本自身。
list_app_pids() {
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

# 读取指定 PID 的完整命令行，并判断参数列表中是否包含某个独立 flag token。
has_flag_token() {
    local args="$1"
    local flag="$2"
    awk -v line="$args" -v flag="$flag" '
        BEGIN {
            n = split(line, parts, /[[:space:]]+/)
            for (i = 1; i <= n; i++) {
                if (parts[i] == flag) {
                    found = 1
                    break
                }
            }
            exit(found ? 0 : 1)
        }
    '
}

has_running_daemon() {
    local pid args
    while IFS= read -r pid; do
        [[ -n "$pid" ]] || continue
        args="$(ps -p "$pid" -o args= 2>/dev/null || true)"
        [[ -n "$args" ]] || continue
        if has_flag_token "$args" "--ui" \
            || has_flag_token "$args" "--mishare-confirm" \
            || has_flag_token "$args" "--mirror-window"; then
            continue
        fi
        return 0
    done < <(list_app_pids)
    return 1
}

find_ui_pids() {
    local pid args
    while IFS= read -r pid; do
        [[ -n "$pid" ]] || continue
        args="$(ps -p "$pid" -o args= 2>/dev/null || true)"
        [[ -n "$args" ]] || continue
        if has_flag_token "$args" "--mishare-confirm" \
            || has_flag_token "$args" "--mirror-window"; then
            continue
        fi
        if has_flag_token "$args" "--ui"; then
            echo "$pid"
        fi
    done < <(list_app_pids)
}

stop_pids_gracefully() {
    local pids=("$@")
    [[ "${#pids[@]}" -gt 0 ]] || return 0

    local pid
    for pid in "${pids[@]}"; do
        kill -TERM "$pid" 2>/dev/null || true
    done

    local deadline=$((SECONDS + 2))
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

# 先完成编译再关闭旧界面，避免编译失败时把正在参考的预览窗口关掉。
if [[ "$NO_BUILD" -eq 0 ]]; then
    echo "增量编译 Debug 二进制（保持现有 target/debug 缓存）..."
    cargo build --bin "$BINARY_NAME" --manifest-path "$ROOT_DIR/Cargo.toml"
fi

if [[ ! -x "$BIN_PATH" ]]; then
    echo "错误：未找到可执行文件 ${BIN_PATH}，请先去掉 --no-build 运行编译。" >&2
    exit 1
fi

if [[ "$(uname -s)" == "Darwin" && -z "$DATA_DIR" ]] && ! has_running_daemon; then
    if [[ -d "$DEFAULT_APP_DIR" ]]; then
        echo "未检测到常驻后台，正在静默拉起 ${DEFAULT_APP_DIR} --daemon ..."
        open -g -a "$DEFAULT_APP_DIR" --args --daemon
        ready=0
        for _ in $(seq 1 40); do
            if has_running_daemon; then
                ready=1
                break
            fi
            sleep 0.1
        done
        if [[ "$ready" -eq 0 ]]; then
            echo "错误：等待常驻后台启动超时，请检查 ${DEFAULT_APP_DIR} 是否可正常运行。" >&2
            exit 1
        fi
        # 给后台守护进程留出绑定本地 IPC 套接字的缓冲时间。
        sleep 0.3
    else
        echo "错误：未检测到常驻后台且 ${DEFAULT_APP_DIR} 不存在，请先运行 bash scripts/dev_install_macos.sh。" >&2
        exit 1
    fi
fi

if [[ "$KEEP_EXISTING_UI" -eq 0 ]]; then
    OLD_UI_PIDS=()
    while IFS= read -r pid; do
        [[ -n "$pid" ]] && OLD_UI_PIDS+=("$pid")
    done < <(find_ui_pids)

    if [[ "${#OLD_UI_PIDS[@]}" -gt 0 ]]; then
        echo "关闭旧 --ui 界面进程（保留后台守护进程）：${OLD_UI_PIDS[*]}"
        stop_pids_gracefully "${OLD_UI_PIDS[@]}"
    fi
fi

RUN_ARGS=("--ui" "--dev-attach")
if [[ -n "$DATA_DIR" ]]; then
    RUN_ARGS+=("--data-dir" "$DATA_DIR")
fi

echo "正在启动 Debug 界面（--dev-attach 模式，Cmd+Q 或 Ctrl+C 仅关闭调试窗口，不影响后台）..."
exec "$BIN_PATH" "${RUN_ARGS[@]}"

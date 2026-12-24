#!/usr/bin/env bash
# 在 SDK Workspace 中独立执行，使用 SDK 自己的锁文件。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
HOST="$(rustc -vV | awk '/^host: / { print $2 }')"
TARGET="${1:-$HOST}"

# 原生构建省略 --target，复用桌面应用的本机编译产物。
sdk_cargo() {
    if [[ "$TARGET" == "$HOST" ]]; then
        cargo "$@" --locked
    else
        cargo "$@" --locked --target "$TARGET"
    fi
}

python3 -B -m unittest discover -s scripts -p 'test_*.py'
sdk_cargo check -p interconnect-core
sdk_cargo test -p interconnect-core
sdk_cargo check -p interconnect-core --all-features
sdk_cargo test -p interconnect-core --all-features
python3 scripts/check_dependencies.py --target "$TARGET"

case "$TARGET" in
    *-linux-*)
        sdk_cargo check -p interconnect-driver-linux --all-targets
        sdk_cargo test -p interconnect-driver-linux
        sdk_cargo check -p interconnect-driver-linux --no-default-features --features zbus-backend --all-targets
        sdk_cargo test -p interconnect-driver-linux --no-default-features --features zbus-backend
        sdk_cargo check -p interconnect-driver-linux --all-features --all-targets
        sdk_cargo test -p interconnect-driver-linux --all-features
        ;;
    *-windows-*)
        sdk_cargo check -p interconnect-driver-windows --all-targets
        sdk_cargo test -p interconnect-driver-windows
        ;;
    *-apple-darwin)
        sdk_cargo check -p interconnect-driver-macos --all-targets
        sdk_cargo test -p interconnect-driver-macos
        ;;
esac

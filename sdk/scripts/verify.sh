#!/usr/bin/env bash
# 可独立在 SDK 仓库根运行的跨平台检查。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
TARGET="${1:-$(rustc -vV | awk '/^host: / { print $2 }')}"

cargo check --locked -p interconnect-core --target "$TARGET"
cargo test --locked -p interconnect-core --target "$TARGET"
cargo check --locked -p interconnect-core --all-features --target "$TARGET"
cargo test --locked -p interconnect-core --all-features --target "$TARGET"
python3 scripts/check_dependencies.py --target "$TARGET"

case "$TARGET" in
    *-linux-*)
        cargo check --locked -p interconnect-driver-linux --all-targets --target "$TARGET"
        cargo test --locked -p interconnect-driver-linux --target "$TARGET"
        cargo check --locked -p interconnect-driver-linux --no-default-features --features zbus-backend --all-targets --target "$TARGET"
        cargo test --locked -p interconnect-driver-linux --no-default-features --features zbus-backend --target "$TARGET"
        cargo check --locked -p interconnect-driver-linux --all-features --all-targets --target "$TARGET"
        cargo test --locked -p interconnect-driver-linux --all-features --target "$TARGET"
        ;;
    *-windows-*)
        cargo check --locked -p interconnect-driver-windows --all-targets --target "$TARGET"
        cargo test --locked -p interconnect-driver-windows --target "$TARGET"
        ;;
esac

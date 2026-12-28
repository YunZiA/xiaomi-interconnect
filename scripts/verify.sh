#!/usr/bin/env bash
# 应用测试不会运行路径依赖的单测，发布前需同时验证两个构建入口。
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
target="$(rustc -vV | awk '/^host: / { print $2 }')"

bash scripts/check_arch.sh
bash scripts/packaging/test_linux_target.sh
python3 interconnect-sdk/scripts/check_dependencies.py --target "$target" --app-manifest Cargo.toml
# 调用方传入的 libtest 参数仅作用于桌面应用，SDK 保持独立验证。
cargo test --locked --all-targets -- "$@"
bash interconnect-sdk/scripts/verify.sh

#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "${BASH_SOURCE[0]}")/linux_target.sh"
trap 'echo "Linux 打包架构检查失败（第 $LINENO 行）" >&2' ERR

for host in arm64 aarch64 amd64 x86_64; do
  configure_linux_target "$host"
  [[ ${#TARGET_ARGS[@]} -eq 0 && -z "$TARGET_SUBDIR" && "$STRIP_TOOL" == strip ]]
  [[ "$APPIMAGE_TOOL_ARCH" == "$APPIMAGE_ARCH" ]]
  case "$host" in
    arm64|aarch64) [[ "$ARCH" == arm64 && "$RPM_ARCH" == aarch64 && "$APPIMAGE_ARCH" == aarch64 && "$ELF_MACHINE" == AArch64 ]] ;;
    amd64|x86_64) [[ "$ARCH" == amd64 && "$RPM_ARCH" == x86_64 && "$APPIMAGE_ARCH" == x86_64 && "$ELF_MACHINE" == X86-64 ]] ;;
  esac
done

target=aarch64-unknown-linux-gnu
configure_linux_target amd64 --target "$target"
[[ "$ARCH" == arm64 && "$RPM_ARCH" == aarch64 && "$STRIP_TOOL" == aarch64-linux-gnu-strip ]]
[[ "$APPIMAGE_TOOL_ARCH" == x86_64 && "$APPIMAGE_ARCH" == aarch64 ]]
[[ "${TARGET_ARGS[*]}" == "--locked --target $target" && "$TARGET_SUBDIR" == "/$target" ]]

configure_linux_target amd64 --target loongarch64-unknown-linux-gnu
[[ "$ARCH" == loong64 && "$RPM_ARCH" == loongarch64 && -z "$APPIMAGE_ARCH" && "$STRIP_TOOL" == loongarch64-linux-gnu-strip ]]
configure_linux_target amd64 --target riscv64gc-unknown-linux-gnu
[[ "$ARCH" == riscv64 && "$RPM_ARCH" == riscv64 && -z "$APPIMAGE_ARCH" && "$STRIP_TOOL" == riscv64-linux-gnu-strip ]]

if configure_linux_target armv7l 2>/dev/null || configure_linux_target amd64 --target unknown 2>/dev/null; then
  echo "不支持的宿主或目标架构应当报错" >&2
  exit 1
fi

# 用本机真实 ELF 验证识别逻辑，避免仅验证包名和预期架构的映射。
if [[ "$(uname -s)" == Linux ]] && configure_linux_target "$(uname -m)" 2>/dev/null; then
  check_linux_elf /bin/sh
  if [[ "$ARCH" == arm64 ]]; then
    configure_linux_target amd64
  else
    configure_linux_target arm64
  fi
  if check_linux_elf /bin/sh 2>/dev/null; then
    echo "不应接受其他架构的 ELF" >&2
    exit 1
  fi
fi

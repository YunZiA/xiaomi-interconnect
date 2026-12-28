#!/usr/bin/env bash

# 宿主决定运行哪个 appimagetool，目标决定包名、strip 工具和 AppImage 运行时。
# 首参接受 dpkg 或 uname 的架构名，其余参数沿用 package_release.sh 的命令行。
# 各项打包参数通过同一 shell 的全局变量提供给调用方。
# shellcheck disable=SC2034
configure_linux_target() {
  local host=$1
  shift
  case "$host" in
    amd64|x86_64) ARCH=amd64; APPIMAGE_TOOL_ARCH=x86_64 ;;
    arm64|aarch64) ARCH=arm64; APPIMAGE_TOOL_ARCH=aarch64 ;;
    *) ARCH=; APPIMAGE_TOOL_ARCH= ;;
  esac

  TARGET_ARGS=()
  TARGET_SUBDIR=
  STRIP_TOOL="strip"
  if [[ $# -eq 0 ]]; then
    if [[ -z "$ARCH" ]]; then
      echo "原生打包支持 x86_64 和 ARM64，检测到: $host" >&2
      return 1
    fi
  elif [[ $# -eq 2 && $1 == --target ]]; then
    case "$2" in
      aarch64-unknown-linux-gnu) ARCH=arm64; STRIP_TOOL=aarch64-linux-gnu-strip ;;
      loongarch64-unknown-linux-gnu) ARCH=loong64; STRIP_TOOL=loongarch64-linux-gnu-strip ;;
      riscv64gc-unknown-linux-gnu) ARCH=riscv64; STRIP_TOOL=riscv64-linux-gnu-strip ;;
      *) echo "不支持的交叉编译目标: $2" >&2; return 2 ;;
    esac
    TARGET_ARGS=(--locked --target "$2")
    TARGET_SUBDIR="/$2"
  else
    echo "用法: ${0##*/} [--target <Rust 目标>]" >&2
    return 2
  fi

  configure_linux_arch "$ARCH"
}

# 原生和交叉打包共用同一组 DEB、RPM 与 ELF 架构名。
# shellcheck disable=SC2034
configure_linux_arch() {
  case "$1" in
    amd64) RPM_ARCH=x86_64; APPIMAGE_ARCH=x86_64; ELF_MACHINE=X86-64 ;;
    arm64) RPM_ARCH=aarch64; APPIMAGE_ARCH=aarch64; ELF_MACHINE=AArch64 ;;
    loong64) RPM_ARCH=loongarch64; APPIMAGE_ARCH=; ELF_MACHINE=LoongArch ;;
    riscv64) RPM_ARCH=riscv64; APPIMAGE_ARCH=; ELF_MACHINE=RISC-V ;;
    *) echo "不支持的 Linux 架构: $1" >&2; return 1 ;;
  esac
}

# AppImage 自带可独立执行的 ELF 运行时，必须与包内主程序分别校验。
check_linux_elf() {
  local machine
  machine=$(LC_ALL=C readelf -h "$1" | awk '/Machine:/ {print $NF}') || return 1
  if [[ "$machine" != "$ELF_MACHINE" ]]; then
    echo "$1 的 ELF 架构为 $machine，预期为 $ELF_MACHINE" >&2
    return 1
  fi
}

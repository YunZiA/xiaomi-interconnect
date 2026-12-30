#!/usr/bin/env bash
set -euo pipefail

# 复用同一批发布包的安装目录，避免重复编译或分别维护两套桌面入口。
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$script_dir/linux_target.sh"
deb=$1
output_dir=$(realpath "${2:-$(dirname -- "$deb")}")
name=$(basename -- "$deb" .deb)
arch=$(dpkg-deb -f "$deb" Architecture)
# DEB 已将 nightly 版本中的连字符转为 ~，RPM 同样将它排在对应正式版之前。
version=$(dpkg-deb -f "$deb" Version)
configure_linux_arch "$arch"
[[ "$name" == "xiaomi-interconnect-${version/\~/-}-linux-$arch" ]] || {
  echo "DEB 文件名与版本或架构不符: $name ($version, $arch)" >&2
  exit 1
}

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
export PACKAGE_ROOT="$work/root" LICENSE_FILE="$script_dir/../../LICENSE"
dpkg-deb -x "$deb" "$PACKAGE_ROOT"
rpmbuild -bb --target "$RPM_ARCH" --define "_topdir $work" \
  --define "_rpmfilename $name.rpm" --define "package_version $version" \
  "$script_dir/xiaomi-interconnect.spec"

rpm_file="$work/RPMS/$name.rpm"
[[ $(rpm -qp --qf '%{ARCH} %{VERSION}' "$rpm_file") == "$RPM_ARCH $version" ]]
mkdir "$work/check"
(cd "$work/check" && rpm2cpio "$rpm_file" | cpio -idm --quiet)
test -f "$work/check/opt/xiaomi-interconnect/data/installed-by-rpm"
for program in xiaomi_interconnect xiaomi-p2p-client; do
  path="opt/xiaomi-interconnect/$program"
  binary="$work/check/$path"
  cmp "$PACKAGE_ROOT/$path" "$binary"
  test -x "$binary"
  check_linux_elf "$binary"
done
mv -f -- "$rpm_file" "$output_dir/$name.rpm"

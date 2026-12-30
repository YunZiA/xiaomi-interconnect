# 两个程序已由目标架构的 strip 处理，不能再用宿主工具改写交叉编译产物。
%global __os_install_post %{nil}
%global debug_package %{nil}
%global _build_id_links none

Name: xiaomi-interconnect
Version: %{package_version}
Release: 1
Summary: 小米互联桌面客户端
License: AGPL-3.0-only
URL: https://github.com/YunZiA/xiaomi-interconnect
Requires: ca-certificates
Requires: libgtk-3.so.0()(64bit), libavahi-client.so.3()(64bit)
Requires: libX11.so.6()(64bit), libXfixes.so.3()(64bit), libXrandr.so.2()(64bit), libXtst.so.6()(64bit)
Recommends: NetworkManager, wpa_supplicant, iw, iproute, polkit

%description
非官方小米澎湃互联 Linux 客户端，支持跨端剪贴板、小米互传和通知流转。

%install
# 只复用系统安装目录、命令入口和桌面资源，排除 UFW 配置及单用户安装说明。
mkdir -p "%{buildroot}/usr/share"
cp -a "$PACKAGE_ROOT/opt" "%{buildroot}/"
# DEB 与 RPM 共用安装目录和二进制，更新器按包内标记选择原安装格式。
touch "%{buildroot}/opt/%{name}/data/installed-by-rpm"
cp -a "$PACKAGE_ROOT/usr/bin" "%{buildroot}/usr/"
cp -a "$PACKAGE_ROOT/usr/share/applications" "$PACKAGE_ROOT/usr/share/icons" "%{buildroot}/usr/share/"
install -Dm644 "$LICENSE_FILE" "%{buildroot}/usr/share/licenses/%{name}/LICENSE"

%files
%defattr(-,root,root,0755)
/opt/%{name}
/usr/bin/%{name}
/usr/share/applications/com.xiaomi.interconnect.desktop
/usr/share/icons/hicolor/256x256/apps/%{name}.png
%license /usr/share/licenses/%{name}

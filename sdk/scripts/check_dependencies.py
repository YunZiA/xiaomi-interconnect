#!/usr/bin/env python3
"""审计独立 Core 实际依赖图，并核对应用与 Core 的公共类型依赖解析。"""

import argparse
import pathlib
import re
import subprocess
import sys


SDK_MANIFEST = pathlib.Path(__file__).resolve().parents[1] / "Cargo.toml"
FORBIDDEN = {
    "bluer", "zbus", "rusqlite", "libsqlite3-sys", "arboard", "notify-rust",
    "tray-icon", "x11rb", "wayland-client", "libloading", "image",
    "interconnect-driver-linux", "interconnect-driver-windows", "windows", "iana-time-zone",
    "x25519-dalek", "curve25519-dalek", "curve25519-dalek-derive",
}
FORBIDDEN_PREFIXES = ("gpui", "wgpu", "wayland-", "x11-")
WINDOWS_FORBIDDEN_FEATURES = (
    "Devices_", "Storage_Streams", "Win32_UI_", "Win32_Graphics_",
    "Win32_Media_", "Win32_NetworkManagement_WiFi",
)
PUBLIC_TYPES = {"tokio", "prost", "bytes", "p256", "uuid", "serde", "serde_json"}
TREE_LINE = re.compile(r"^([\w-]+) v([^\s|]+).*?\|([^\n]*)$")


def cargo_tree(manifest, target, package, *, all_features=False, depth=None, kinds="normal"):
    command = [
        "cargo", "tree", "--locked", "--manifest-path", str(manifest),
        "--target", target, "-p", package, "-e", kinds,
        "--prefix", "none", "--format", "{p}|{f}",
    ]
    if all_features:
        command.append("--all-features")
    if depth is not None:
        command.extend(["--depth", str(depth)])
    output = subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE).stdout
    result = {}
    for line in output.splitlines():
        match = TREE_LINE.match(line)
        if not match:
            raise ValueError(f"无法解析 Cargo 依赖行: {line}")
        name, version, features = match.groups()
        features = features.removesuffix(" (*)").strip()
        if features == "(*)":
            features = ""
        result.setdefault(name, {}).setdefault(version, set()).update(
            feature for feature in features.split(",") if feature
        )
    return result


def audit_core(target):
    for all_features in (False, True):
        graph = cargo_tree(SDK_MANIFEST, target, "interconnect-core", all_features=all_features, kinds="normal,build")
        errors = [
            name for name in graph
            if name in FORBIDDEN or name.startswith(FORBIDDEN_PREFIXES)
        ]
        if not all_features and "sha1" in graph:
            errors.append("sha1（未启用 account-enrol）")
        for features in graph.get("windows-sys", {}).values():
            errors.extend(f"windows-sys/{feature}" for feature in features
                          if feature.startswith(WINDOWS_FORBIDDEN_FEATURES))
        if errors:
            raise RuntimeError("Core 存在禁止的依赖或 feature: " + ", ".join(sorted(errors)))
        print(f"Core {target} {'all-features' if all_features else 'default'}：依赖边界通过")


def audit_zbus_driver(target):
    if "-linux-" not in target:
        return
    command = ["cargo", "tree", "--locked", "--manifest-path", str(SDK_MANIFEST),
               "--target", target, "-p", "interconnect-driver-linux", "--no-default-features",
               "--features", "zbus-backend", "-e", "normal,build", "--prefix", "none", "--format", "{p}|{f}"]
    graph = subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE).stdout
    packages = {line.split(" ", 1)[0] for line in graph.splitlines()}
    forbidden = packages & {"bluer", "dbus", "dbus-tokio", "dbus-crossroads", "libdbus-sys"}
    if forbidden or "zbus" not in packages:
        raise RuntimeError(f"zbus 驱动依赖边界失败: {sorted(forbidden)}")
    print(f"Linux zbus-only {target}：无 bluer/libdbus-sys 依赖")


def audit_app(manifest, target):
    app = cargo_tree(manifest, target, "xiaomi_interconnect", depth=1)
    core = cargo_tree(manifest, target, "interconnect-core", depth=1)
    # 只比较穿越 Core 公共契约且双方直接使用的类型；独立的桌面传递依赖可保留合理重复版本。
    for name in sorted(PUBLIC_TYPES & app.keys() & core.keys()):
        app_versions, core_versions = set(app[name]), set(core[name])
        if app_versions != core_versions or len(app_versions) != 1:
            raise RuntimeError(f"公共类型依赖 {name} 解析不一致: app={app_versions}, core={core_versions}")
        print(f"公共类型 {name}: {next(iter(app_versions))}")
    duplicates = subprocess.run([
        "cargo", "tree", "--locked", "--manifest-path", str(manifest),
        "--target", target, "-d", "-e", "normal",
    ], check=True, text=True, stdout=subprocess.PIPE).stdout
    duplicate_roots = [line for line in duplicates.splitlines()
                       if re.match(r"^[\w-]+ v\S+", line)]
    print(f"应用 normal 依赖重复版本审计（{len(duplicate_roots)} 个解析条目）：")
    for line in duplicate_roots:
        print(f"  {line}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", required=True)
    parser.add_argument("--app-manifest", type=pathlib.Path)
    args = parser.parse_args()
    audit_core(args.target)
    audit_zbus_driver(args.target)
    if args.app_manifest:
        audit_app(args.app_manifest.resolve(), args.target)


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        print(f"依赖门禁失败: {error}", file=sys.stderr)
        sys.exit(1)

#!/usr/bin/env python3
"""检查 SDK 的目录边界、Core 依赖图以及两份锁文件中的公共类型版本。"""

import argparse
import json
import pathlib
import re
import subprocess
import sys


SDK_MANIFEST = pathlib.Path(__file__).resolve().parents[1] / "Cargo.toml"
FORBIDDEN = {
    "bluer", "zbus", "rusqlite", "libsqlite3-sys", "arboard", "notify-rust",
    "tray-icon", "x11rb", "wayland-client", "libloading", "image",
    "interconnect-driver-linux", "interconnect-driver-windows", "interconnect-driver-macos",
    "windows", "objc2", "objc2-app-kit", "objc2-user-notifications", "cocoa",
    "iana-time-zone",
    "x25519-dalek", "curve25519-dalek", "curve25519-dalek-derive",
}
FORBIDDEN_PREFIXES = ("gpui", "wgpu", "wayland-", "x11-")
WINDOWS_FORBIDDEN_FEATURES = (
    "Devices_", "Storage_Streams", "Win32_UI_", "Win32_Graphics_",
    "Win32_Media_", "Win32_NetworkManagement_WiFi",
)
PUBLIC_TYPES = {"tokio", "prost", "bytes", "p256", "uuid", "serde", "serde_json"}
ALLOWED_MANIFEST_PRERELEASES = {
    ("xiaomi_interconnect", "rsa", "=0.10.0-rc.19"),
}
ALLOWED_LOCK_PRERELEASES = {
    ("rsa", "0.10.0-rc.19"),
    # Windows smb 0.10.2 经 sspi 0.16.1 引入，仅允许上游同版锁文件中的传递依赖。
    ("picky", "7.0.0-rc.17"),
}
TREE_LINE = re.compile(r"^([\w-]+) v([^\s|]+).*?\|([^\n]*)$")
LOCK_PACKAGE_SPLIT = re.compile(r"(?m)^\[\[package\]\]\s*$")
LOCK_NAME_RE = re.compile(r'(?m)^name\s*=\s*"([^"]+)"')
LOCK_VERSION_RE = re.compile(r'(?m)^version\s*=\s*"([^"]+)"')
LOCK_DEPS_RE = re.compile(r"(?ms)^dependencies\s*=\s*\[(.*?)\]")
LOCK_QUOTED_RE = re.compile(r'"([^"]+)"')


def configure_utf8_stdio():
    """统一将标准输出与错误流切换为 UTF-8，避免 Windows 非交互管道默认 cp1252 无法输出中文。"""
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")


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
    output = subprocess.run(
        command, check=True, text=True, encoding="utf-8", stdout=subprocess.PIPE
    ).stdout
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


def cargo_metadata_no_deps(manifest):
    # --no-deps 仍包含成员声明的可选依赖、开发依赖和其他平台依赖。
    output = subprocess.check_output(
        [
            "cargo", "metadata", "--locked", "--no-deps", "--format-version", "1",
            "--manifest-path", str(manifest),
        ],
        text=True,
        encoding="utf-8",
    )
    return json.loads(output)


def parse_lock_packages(lock_path):
    """仅用标准库解析 Cargo.lock 中的 [[package]] 条目（兼容 Python 3.9，无需 tomllib）。"""
    text = pathlib.Path(lock_path).read_text(encoding="utf-8")
    packages = []
    versions_by_name = {}
    for block in LOCK_PACKAGE_SPLIT.split(text)[1:]:
        name_match = LOCK_NAME_RE.search(block)
        version_match = LOCK_VERSION_RE.search(block)
        if not (name_match and version_match):
            continue
        name = name_match.group(1)
        version = version_match.group(1)
        deps_match = LOCK_DEPS_RE.search(block)
        deps = LOCK_QUOTED_RE.findall(deps_match.group(1)) if deps_match else []
        packages.append({"name": name, "version": version, "dependencies": deps})
        versions_by_name.setdefault(name, set()).add(version)
    return packages, versions_by_name


def collect_external_dependency_reqs(metadata):
    """提取工作区全部成员包的非路径外部依赖及其版本约束集合。"""
    reqs = {}
    for package in metadata["packages"]:
        for dependency in package["dependencies"]:
            if dependency.get("path"):
                continue
            reqs.setdefault(dependency["name"], set()).add(dependency["req"])
    return reqs


def extract_direct_lock_versions(lock_path, workspace_package_names):
    """从 Cargo.lock 提取指定工作区包在 dependencies 列表中实际解析到的直接依赖版本。"""
    packages, versions_by_name = parse_lock_packages(lock_path)
    resolved = {}
    for package in packages:
        if package["name"] not in workspace_package_names:
            continue
        for raw_dep in package["dependencies"]:
            parts = raw_dep.split()
            if not parts:
                continue
            dep_name = parts[0]
            if len(parts) >= 2 and not parts[1].startswith("("):
                version = parts[1]
            else:
                candidates = versions_by_name.get(dep_name, set())
                if len(candidates) != 1:
                    raise RuntimeError(
                        f"{lock_path} 中 {package['name']} 的直接依赖 {dep_name} 版本不唯一: {sorted(candidates)}"
                    )
                version = next(iter(candidates))
            resolved.setdefault(dep_name, set()).add(version)
    return resolved


def is_prerelease_version(version_or_req):
    """剥离 SemVer `+build` 构建元数据后，判断是否包含 `-` 预发布标识。"""
    return "-" in version_or_req.split("+", 1)[0]


def audit_shared_dependencies(app_manifest):
    """自动扫描主仓与 SDK 全部同名非路径外部依赖，校验版本约束与锁文件直接解析版本一致。"""
    app_metadata = cargo_metadata_no_deps(app_manifest)
    sdk_metadata = cargo_metadata_no_deps(SDK_MANIFEST)

    app_reqs = collect_external_dependency_reqs(app_metadata)
    sdk_reqs = collect_external_dependency_reqs(sdk_metadata)
    shared = sorted(set(app_reqs) & set(sdk_reqs))

    req_errors = []
    for name in shared:
        if len(app_reqs[name]) != 1 or len(sdk_reqs[name]) != 1 or app_reqs[name] != sdk_reqs[name]:
            req_errors.append(
                f"{name}（主仓={sorted(app_reqs[name])}, SDK={sorted(sdk_reqs[name])}）"
            )
    if req_errors:
        raise RuntimeError("双 Workspace 共享依赖版本约束漂移: " + "; ".join(req_errors))

    app_pkg_names = {pkg["name"] for pkg in app_metadata["packages"]}
    sdk_pkg_names = {pkg["name"] for pkg in sdk_metadata["packages"]}
    app_lock = pathlib.Path(app_manifest).parent / "Cargo.lock"
    sdk_lock = SDK_MANIFEST.parent / "Cargo.lock"

    app_direct = extract_direct_lock_versions(app_lock, app_pkg_names | sdk_pkg_names)
    sdk_direct = extract_direct_lock_versions(sdk_lock, sdk_pkg_names)

    lock_errors = []
    for name in shared:
        app_vers = app_direct.get(name, set())
        sdk_vers = sdk_direct.get(name, set())
        if len(app_vers) != 1 or len(sdk_vers) != 1 or app_vers != sdk_vers:
            lock_errors.append(
                f"{name}（根 Cargo.lock={sorted(app_vers)}, SDK Cargo.lock={sorted(sdk_vers)}）"
            )
    if lock_errors:
        raise RuntimeError("双 Workspace 锁文件直接依赖解析版本漂移: " + "; ".join(lock_errors))
    print(f"双 Workspace 共享依赖一致性通过（{len(shared)} 项同名外部依赖）")


def audit_prerelease_dependencies(app_manifest):
    """检查双 Workspace 清单与锁文件中的预发布版本，仅放行白名单项并豁免 SemVer `+build` 元数据。"""
    errors = []

    def check_manifest(metadata, allowed):
        for package in metadata["packages"]:
            pkg_name = package["name"]
            for dependency in package["dependencies"]:
                if dependency.get("path"):
                    continue
                dep_name = dependency["name"]
                req = dependency["req"]
                if is_prerelease_version(req) and (pkg_name, dep_name, req) not in allowed:
                    errors.append(f"Cargo.toml {pkg_name} -> {dep_name} {req}")

    def check_lock(lock_path, allowed):
        packages, _ = parse_lock_packages(lock_path)
        for package in packages:
            name = package["name"]
            version = package["version"]
            if is_prerelease_version(version) and (name, version) not in allowed:
                errors.append(f"{lock_path.name} {name} {version}")

    sdk_metadata = cargo_metadata_no_deps(SDK_MANIFEST)
    check_manifest(sdk_metadata, set())
    check_lock(SDK_MANIFEST.parent / "Cargo.lock", set())

    if app_manifest is not None:
        app_metadata = cargo_metadata_no_deps(app_manifest)
        check_manifest(app_metadata, ALLOWED_MANIFEST_PRERELEASES)
        check_lock(pathlib.Path(app_manifest).parent / "Cargo.lock", ALLOWED_LOCK_PRERELEASES)

    if errors:
        raise RuntimeError("发现白名单外的预发布依赖: " + ", ".join(sorted(set(errors))))
    print("预发布依赖白名单门禁通过")


def audit_workspace():
    metadata = cargo_metadata_no_deps(SDK_MANIFEST)
    root = SDK_MANIFEST.parent
    if pathlib.Path(metadata["workspace_root"]).resolve() != root:
        raise RuntimeError("互联 SDK 必须保留独立的 Cargo Workspace")
    for package in metadata["packages"]:
        if not pathlib.Path(package["manifest_path"]).resolve().is_relative_to(root):
            raise RuntimeError(f"SDK 成员位于 Workspace 外部: {package['name']}")
        for dependency in package["dependencies"]:
            path = dependency.get("path")
            if path and not pathlib.Path(path).resolve().is_relative_to(root):
                raise RuntimeError(f"SDK 路径依赖越界: {package['name']} -> {dependency['name']}")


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
    graph = subprocess.run(
        command, check=True, text=True, encoding="utf-8", stdout=subprocess.PIPE
    ).stdout
    packages = {line.split(" ", 1)[0] for line in graph.splitlines()}
    forbidden = packages & {"bluer", "dbus", "dbus-tokio", "dbus-crossroads", "libdbus-sys"}
    if forbidden or "zbus" not in packages:
        raise RuntimeError(f"zbus 驱动依赖边界失败: {sorted(forbidden)}")
    print(f"Linux zbus-only {target}：无 bluer/libdbus-sys 依赖")


def audit_public_types(app, core, standalone):
    # 比较 Core 对外暴露的直接依赖，允许桌面应用的其他传递依赖使用不同版本。
    for name in sorted(PUBLIC_TYPES & core.keys()):
        versions = {
            "应用中的 Core": sorted(core[name]),
            "独立 SDK": sorted(standalone.get(name, {})),
        }
        if name in app:
            versions["应用"] = sorted(app[name])
        expected = versions["应用中的 Core"]
        if len(expected) != 1 or any(actual != expected for actual in versions.values()):
            raise RuntimeError(f"公共类型依赖 {name} 解析不一致: {versions}")
        print(f"公共类型 {name}: {expected[0]}")


def audit_app(manifest, target):
    app = cargo_tree(manifest, target, "xiaomi_interconnect", depth=1)
    core = cargo_tree(manifest, target, "interconnect-core", depth=1)
    # 在应用清单下选择 Core 仍然使用应用锁文件，必须再从 SDK 清单独立解析一次。
    standalone = cargo_tree(SDK_MANIFEST, target, "interconnect-core", depth=1, all_features=True)
    audit_public_types(app, core, standalone)
    duplicates = subprocess.run([
        "cargo", "tree", "--locked", "--manifest-path", str(manifest),
        "--target", target, "-d", "-e", "normal",
    ], check=True, text=True, encoding="utf-8", stdout=subprocess.PIPE).stdout
    duplicate_roots = [line for line in duplicates.splitlines()
                       if re.match(r"^[\w-]+ v\S+", line)]
    print(f"应用 normal 依赖重复版本审计（{len(duplicate_roots)} 个解析条目）：")
    for line in duplicate_roots:
        print(f"  {line}")


def main():
    configure_utf8_stdio()
    parser = argparse.ArgumentParser()
    parser.add_argument("--target", required=True)
    parser.add_argument("--app-manifest", type=pathlib.Path)
    args = parser.parse_args()
    audit_workspace()
    audit_core(args.target)
    audit_zbus_driver(args.target)
    if args.app_manifest:
        app_manifest = args.app_manifest.resolve()
        audit_app(app_manifest, args.target)
        audit_shared_dependencies(app_manifest)
        audit_prerelease_dependencies(app_manifest)
    else:
        audit_prerelease_dependencies(None)


if __name__ == "__main__":
    try:
        main()
    except UnicodeError:
        raise
    except (RuntimeError, ValueError, subprocess.CalledProcessError) as error:
        print(f"依赖门禁失败: {error}", file=sys.stderr)
        sys.exit(1)

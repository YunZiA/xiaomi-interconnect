"""验证依赖检查能区分应用与 SDK 的两次独立解析。"""

import io
import json
import pathlib
import tempfile
import unittest
from unittest.mock import patch

import check_dependencies as audit


class DependencyAuditTests(unittest.TestCase):
    def test_optional_path_dependency_cannot_escape_sdk(self):
        root = audit.SDK_MANIFEST.parent
        metadata = {
            "workspace_root": str(root),
            "packages": [{
                "name": "example-sdk",
                "manifest_path": str(root / "example-sdk" / "Cargo.toml"),
                "dependencies": [{
                    "name": "example-app",
                    "path": str(root.parent / "example-app"),
                    "optional": True,
                }],
            }],
        }
        with patch.object(audit.subprocess, "check_output", return_value=json.dumps(metadata)):
            with self.assertRaisesRegex(RuntimeError, "路径依赖越界"):
                audit.audit_workspace()

    def test_independent_lock_drift_fails_even_when_app_and_core_agree(self):
        app_manifest = pathlib.Path("desktop/Cargo.toml")

        def graph(manifest, target, package, **options):
            version = "1.0.1" if manifest == audit.SDK_MANIFEST else "1.0.0"
            return {"uuid": {version: set()}}

        with patch.object(audit, "cargo_tree", graph):
            with self.assertRaisesRegex(RuntimeError, "uuid.*独立 SDK"):
                audit.audit_app(app_manifest, "x86_64-unknown-linux-gnu")

    def test_app_cannot_use_a_different_public_type(self):
        core = {"prost": {"1.0.0": set()}}
        app = {"prost": {"1.1.0": set()}}
        with self.assertRaisesRegex(RuntimeError, "prost"):
            audit.audit_public_types(app, core, core)

    def test_private_dependencies_can_differ(self):
        app = {"image": {"1.0.0": set()}}
        core = {"rand": {"1.0.0": set()}}
        standalone = {"rand": {"1.1.0": set()}}
        audit.audit_public_types(app, core, standalone)

    def test_core_forbids_macos_driver_and_objc2_dependencies(self):
        for forbidden in (
            "interconnect-driver-macos",
            "objc2",
            "objc2-app-kit",
            "objc2-user-notifications",
            "cocoa",
        ):
            with patch.object(audit, "cargo_tree", return_value={forbidden: {"0.1.0": set()}}):
                with self.assertRaisesRegex(RuntimeError, forbidden):
                    audit.audit_core("aarch64-apple-darwin")

    def test_configure_utf8_stdio_allows_chinese_on_cp1252_pipe(self):
        raw_out = io.BytesIO()
        raw_err = io.BytesIO()
        stdout_pipe = io.TextIOWrapper(raw_out, encoding="cp1252")
        stderr_pipe = io.TextIOWrapper(raw_err, encoding="cp1252")
        with (
            patch.object(audit.sys, "stdout", stdout_pipe),
            patch.object(audit.sys, "stderr", stderr_pipe),
            patch.object(audit, "cargo_tree", return_value={}),
        ):
            audit.configure_utf8_stdio()
            audit.audit_core("x86_64-pc-windows-msvc")
            stdout_pipe.flush()
        decoded = raw_out.getvalue().decode("utf-8")
        self.assertIn("依赖边界通过", decoded)

    def test_shared_dependency_req_drift_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = pathlib.Path(tmp)
            app_manifest = root_dir / "Cargo.toml"
            sdk_manifest = root_dir / "sdk" / "Cargo.toml"
            app_meta = {
                "packages": [{
                    "name": "xiaomi_interconnect",
                    "dependencies": [{"name": "rand", "req": "^0.10", "path": None}],
                }],
            }
            sdk_meta = {
                "packages": [{
                    "name": "interconnect-core",
                    "dependencies": [{"name": "rand", "req": "^0.9", "path": None}],
                }],
            }

            def fake_meta(manifest):
                return app_meta if pathlib.Path(manifest) == app_manifest else sdk_meta

            with (
                patch.object(audit, "SDK_MANIFEST", sdk_manifest),
                patch.object(audit, "cargo_metadata_no_deps", side_effect=fake_meta),
            ):
                with self.assertRaisesRegex(RuntimeError, "版本约束漂移.*rand"):
                    audit.audit_shared_dependencies(app_manifest)

    def test_shared_dependency_lock_drift_ignores_transitive_old_versions_and_catches_direct_drift(self):
        with tempfile.TemporaryDirectory() as tmp:
            root_dir = pathlib.Path(tmp)
            sdk_dir = root_dir / "sdk"
            sdk_dir.mkdir()
            app_manifest = root_dir / "Cargo.toml"
            sdk_manifest = sdk_dir / "Cargo.toml"

            app_meta = {
                "packages": [{
                    "name": "xiaomi_interconnect",
                    "dependencies": [
                        {"name": "rand", "req": "^0.10", "path": None},
                        {"name": "windows", "req": "^0.62", "path": None},
                    ],
                }],
            }
            sdk_meta = {
                "packages": [
                    {
                        "name": "interconnect-core",
                        "dependencies": [
                            {"name": "rand", "req": "^0.10", "path": None},
                            {"name": "windows-sys", "req": "^0.61", "path": None},
                        ],
                    },
                    {
                        "name": "interconnect-driver-windows",
                        "dependencies": [
                            {"name": "windows", "req": "^0.62", "path": None},
                        ],
                    },
                ],
            }

            # 根 Cargo.lock 同时含 gpui 传递引入的 rand 0.8 / windows 0.57，不得误报。
            (root_dir / "Cargo.lock").write_text(
                '\n'.join([
                    '[[package]]',
                    'name = "xiaomi_interconnect"',
                    'version = "0.1.0"',
                    'dependencies = ["rand 0.10.0", "windows 0.62.2", "gpui"]',
                    '[[package]]',
                    'name = "gpui"',
                    'version = "0.3.0"',
                    'dependencies = ["rand 0.8.5", "windows 0.57.0"]',
                    '[[package]]',
                    'name = "rand"',
                    'version = "0.8.5"',
                    '[[package]]',
                    'name = "rand"',
                    'version = "0.10.0"',
                    '[[package]]',
                    'name = "windows"',
                    'version = "0.57.0"',
                    '[[package]]',
                    'name = "windows"',
                    'version = "0.62.2"',
                ]),
                encoding="utf-8",
            )
            sdk_lock = sdk_dir / "Cargo.lock"
            sdk_lock.write_text(
                '\n'.join([
                    '[[package]]',
                    'name = "interconnect-core"',
                    'version = "0.1.0"',
                    'dependencies = ["rand", "windows-sys"]',
                    '[[package]]',
                    'name = "interconnect-driver-windows"',
                    'version = "0.1.0"',
                    'dependencies = ["windows"]',
                    '[[package]]',
                    'name = "rand"',
                    'version = "0.10.0"',
                    '[[package]]',
                    'name = "windows"',
                    'version = "0.62.2"',
                    '[[package]]',
                    'name = "windows-sys"',
                    'version = "0.61.2"',
                ]),
                encoding="utf-8",
            )

            def fake_meta(manifest):
                return app_meta if pathlib.Path(manifest) == app_manifest else sdk_meta

            with (
                patch.object(audit, "SDK_MANIFEST", sdk_manifest),
                patch.object(audit, "cargo_metadata_no_deps", side_effect=fake_meta),
            ):
                audit.audit_shared_dependencies(app_manifest)

                # SDK 锁文件中 rand 漂移为 0.10.1 时必须被拦截。
                sdk_lock.write_text(
                    sdk_lock.read_text(encoding="utf-8").replace('0.10.0', '0.10.1'),
                    encoding="utf-8",
                )
                with self.assertRaisesRegex(RuntimeError, "直接依赖解析版本漂移.*rand"):
                    audit.audit_shared_dependencies(app_manifest)

    def test_prerelease_whitelist_and_build_metadata_exemption(self):
        self.assertFalse(audit.is_prerelease_version("1.2.0+spec-1.1.0"))
        self.assertFalse(audit.is_prerelease_version("0.11.1+wasi-snapshot-preview1"))
        self.assertTrue(audit.is_prerelease_version("0.10.0-rc.19"))
        self.assertTrue(audit.is_prerelease_version("=0.10.0-rc.19"))
        self.assertTrue(audit.is_prerelease_version("1.0.0-alpha.1+build.42"))

        with tempfile.TemporaryDirectory() as tmp:
            root_dir = pathlib.Path(tmp)
            sdk_dir = root_dir / "sdk"
            sdk_dir.mkdir()
            app_manifest = root_dir / "Cargo.toml"
            sdk_manifest = sdk_dir / "Cargo.toml"

            app_meta = {
                "packages": [{
                    "name": "xiaomi_interconnect",
                    "dependencies": [
                        {"name": "rsa", "req": "=0.10.0-rc.19", "path": None},
                        {"name": "toml", "req": "^1.2.0+spec-1.1.0", "path": None},
                    ],
                }],
            }
            sdk_meta = {
                "packages": [{
                    "name": "interconnect-core",
                    "dependencies": [{"name": "rand", "req": "^0.10", "path": None}],
                }],
            }
            (root_dir / "Cargo.lock").write_text(
                '\n'.join([
                    '[[package]]',
                    'name = "rsa"',
                    'version = "0.10.0-rc.19"',
                    '[[package]]',
                    'name = "toml"',
                    'version = "1.2.0+spec-1.1.0"',
                    '[[package]]',
                    'name = "wasi"',
                    'version = "0.11.1+wasi-snapshot-preview1"',
                ]),
                encoding="utf-8",
            )
            sdk_lock = sdk_dir / "Cargo.lock"
            sdk_lock.write_text(
                '\n'.join([
                    '[[package]]',
                    'name = "wasi"',
                    'version = "0.11.1+wasi-snapshot-preview1"',
                ]),
                encoding="utf-8",
            )

            def fake_meta(manifest):
                return app_meta if pathlib.Path(manifest) == app_manifest else sdk_meta

            with (
                patch.object(audit, "SDK_MANIFEST", sdk_manifest),
                patch.object(audit, "cargo_metadata_no_deps", side_effect=fake_meta),
            ):
                # 白名单内的 rsa 0.10.0-rc.19 与 +build 元数据放行。
                audit.audit_prerelease_dependencies(app_manifest)

                # SDK 锁文件引入任意预发布版本必须失败。
                sdk_lock.write_text(
                    '[[package]]\nname = "foo"\nversion = "0.2.0-beta.1"\n',
                    encoding="utf-8",
                )
                with self.assertRaisesRegex(RuntimeError, "预发布依赖.*foo 0.2.0-beta.1"):
                    audit.audit_prerelease_dependencies(app_manifest)

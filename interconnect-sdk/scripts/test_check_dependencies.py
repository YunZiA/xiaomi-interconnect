"""验证依赖检查能区分应用与 SDK 的两次独立解析。"""

import io
import json
import pathlib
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

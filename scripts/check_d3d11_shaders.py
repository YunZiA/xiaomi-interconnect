#!/usr/bin/env python3
"""校验 Windows D3D11 预编译着色器（.cso）格式、DXBC RDEF 编译器标识与 Cargo.lock 校验和。

供 `scripts/check_arch.sh`、`scripts/gen_gpui_shaders.ps1` 与
`.github/workflows/build-windows-shaders.yml` 共用，确保 16 个着色器文件完整、
结构合法且与锁定版本的 `gpui_renderer_d3d11` 一致；开启 `--require-microsoft-fxc` 时，
额外强制要求所有 `.cso` 均由微软 Windows SDK 原生 `fxc.exe` 编译而非 Wine `vkd3d-shader`。
"""

from __future__ import annotations

import argparse
import re
import struct
import sys
import tempfile
from pathlib import Path

SHADER_MODULES = (
    "quad",
    "opaque_quad",
    "shadow",
    "path_tile",
    "underline",
    "monochrome_sprite",
    "subpixel_sprite",
    "polychrome_sprite",
)
SHADER_STAGES = ("vs", "ps")

MICROSOFT_FXC_MARKER = "Microsoft (R) HLSL Shader Compiler"


def parse_dxbc_metadata(raw: bytes) -> dict[str, object]:
    """解析 DXBC 容器头与 chunk 表，提取字节大小、chunk 列表与 RDEF 编译器标识。"""
    if len(raw) < 32 or raw[:4] != b"DXBC":
        raise ValueError("缺少有效 DXBC 魔数或文件长度不足 32 字节")

    declared_size = struct.unpack_from("<I", raw, 24)[0]
    if declared_size != len(raw):
        raise ValueError(
            f"DXBC 头声明长度（{declared_size}）与实际文件长度（{len(raw)}）不一致"
        )

    chunk_count = struct.unpack_from("<I", raw, 28)[0]
    table_end = 32 + chunk_count * 4
    if table_end > len(raw):
        raise ValueError(f"DXBC chunk 偏移表越界（chunk_count={chunk_count}）")

    offsets = struct.unpack_from(f"<{chunk_count}I", raw, 32)
    chunks: list[str] = []
    creator: str | None = None

    for off in offsets:
        if off + 8 > len(raw):
            raise ValueError(f"DXBC chunk 头越界（offset={off}）")
        tag = raw[off : off + 4].decode("ascii", errors="replace")
        chunk_size = struct.unpack_from("<I", raw, off + 4)[0]
        data_start = off + 8
        data_end = data_start + chunk_size
        if data_end > len(raw):
            raise ValueError(
                f"DXBC chunk `{tag}` 数据越界（offset={off}, size={chunk_size}, total={len(raw)}）"
            )
        chunks.append(tag)
        if tag == "RDEF" and chunk_size >= 28:
            chunk_data = raw[data_start:data_end]
            creator_off = struct.unpack_from("<I", chunk_data, 24)[0]
            if creator_off < chunk_size:
                nul_idx = chunk_data.find(b"\x00", creator_off)
                if nul_idx == -1:
                    nul_idx = chunk_size
                creator = chunk_data[creator_off:nul_idx].decode("ascii", errors="replace")

    return {
        "size": len(raw),
        "chunks": chunks,
        "creator": creator,
    }


def read_lock_checksum(cargo_lock: Path) -> str:
    """从 Cargo.lock 提取 gpui_renderer_d3d11 包的 checksum。"""
    if not cargo_lock.is_file():
        raise ValueError(f"找不到 Cargo.lock: {cargo_lock}")
    lock_text = cargo_lock.read_text(encoding="utf-8")
    match = re.search(
        r'\[\[package\]\]\s+name = "gpui_renderer_d3d11"\s+version = "[^"]+"\s+source = "[^"]+"\s+checksum = "([0-9a-f]+)"',
        lock_text,
    )
    if not match:
        raise ValueError(f"Cargo.lock 中未找到 gpui_renderer_d3d11 包条目: {cargo_lock}")
    return match.group(1)


def verify_shader_dir(
    shader_dir: Path,
    cargo_lock: Path,
    cargo_config: Path | None = None,
    require_microsoft_fxc: bool = False,
) -> list[dict[str, object]]:
    """校验目录内全部 16 个 .cso 文件与 CRATE_CHECKSUM，返回每项元数据。"""
    if cargo_config is not None:
        if not cargo_config.is_file():
            raise ValueError(f"缺少 Cargo 配置文件: {cargo_config}")
        cfg_text = cargo_config.read_text(encoding="utf-8")
        if "GPUI_SHADERS_DIR" not in cfg_text or "assets/windows/gpui_d3d11_shaders" not in cfg_text:
            raise ValueError(
                f"{cargo_config} 必须配置 GPUI_SHADERS_DIR 指向 assets/windows/gpui_d3d11_shaders"
            )

    results: list[dict[str, object]] = []
    non_ms_errors: list[str] = []

    for mod in SHADER_MODULES:
        for stage in SHADER_STAGES:
            name = f"{mod}_{stage}.cso"
            path = shader_dir / name
            if not path.is_file():
                raise ValueError(f"缺少 Windows D3D11 预编译着色器: {path}")
            meta = parse_dxbc_metadata(path.read_bytes())
            creator = meta["creator"]
            if require_microsoft_fxc:
                creator_str = creator if isinstance(creator, str) else ""
                if (
                    MICROSOFT_FXC_MARKER not in creator_str
                    or "vkd3d" in creator_str.lower()
                ):
                    non_ms_errors.append(
                        f"{name}: RDEF creator={creator_str!r}（非微软原生 fxc.exe 产物）"
                    )
            results.append(
                {
                    "name": name,
                    "size": meta["size"],
                    "creator": creator or "<unknown>",
                }
            )

    if non_ms_errors:
        joined = "\n  ".join(non_ms_errors)
        raise ValueError(
            "检测到非微软原生 fxc.exe 编译的 D3D11 着色器，请通过 "
            "scripts/gen_gpui_shaders.ps1 或 .github/workflows/build-windows-shaders.yml 重新生成：\n  "
            + joined
        )

    checksum_file = shader_dir / "CRATE_CHECKSUM"
    if not checksum_file.is_file():
        raise ValueError(f"缺少 {checksum_file}")
    expected_checksum = checksum_file.read_text(encoding="utf-8").strip()
    actual_checksum = read_lock_checksum(cargo_lock)
    if actual_checksum != expected_checksum:
        raise ValueError(
            f"gpui_renderer_d3d11 校验和已变更（Cargo.lock={actual_checksum}, "
            f"CRATE_CHECKSUM={expected_checksum}），请使用 scripts/gen_gpui_shaders.ps1 "
            "或 .github/workflows/build-windows-shaders.yml 重新生成 .cso 并更新 CRATE_CHECKSUM"
        )

    return results


def _build_synthetic_dxbc(creator: str) -> bytes:
    """构造仅包含最小 RDEF chunk 的合成 DXBC 字节流，供 --self-test 自检使用。"""
    creator_bytes = creator.encode("ascii") + b"\x00"
    rdef_header = struct.pack("<IIIIIII", 0, 0, 0, 0, 0, 0, 28)
    rdef_data = rdef_header + creator_bytes
    rdef_chunk = b"RDEF" + struct.pack("<I", len(rdef_data)) + rdef_data
    chunk_offset = 36
    total_size = chunk_offset + len(rdef_chunk)
    header = (
        b"DXBC"
        + (b"\x00" * 16)
        + struct.pack("<III", 1, total_size, 1)
        + struct.pack("<I", chunk_offset)
    )
    return header + rdef_chunk


def run_self_test() -> None:
    """运行内置自检，验证微软 fxc.exe 产物放行、vkd3d-shader 拦截、截断与校验和失配检测。"""
    fake_checksum = "0" * 64
    fake_lock = (
        '[[package]]\n'
        'name = "gpui_renderer_d3d11"\n'
        'version = "0.3.0"\n'
        'source = "registry+https://github.com/rust-lang/crates.io-index"\n'
        f'checksum = "{fake_checksum}"\n'
    )

    with tempfile.TemporaryDirectory(prefix="xi-d3d11-selftest-") as tmp:
        root = Path(tmp)
        lock_path = root / "Cargo.lock"
        lock_path.write_text(fake_lock, encoding="utf-8")

        # 1. 微软原生 fxc.exe 产物：默认模式与严格模式均通过。
        ms_dir = root / "ms"
        ms_dir.mkdir()
        ms_dxbc = _build_synthetic_dxbc("Microsoft (R) HLSL Shader Compiler 10.1")
        for mod in SHADER_MODULES:
            for stage in SHADER_STAGES:
                (ms_dir / f"{mod}_{stage}.cso").write_bytes(ms_dxbc)
        (ms_dir / "CRATE_CHECKSUM").write_text(fake_checksum + "\n", encoding="utf-8")
        verify_shader_dir(ms_dir, lock_path, cargo_config=None, require_microsoft_fxc=False)
        verify_shader_dir(ms_dir, lock_path, cargo_config=None, require_microsoft_fxc=True)

        # 2. Wine vkd3d-shader 产物：默认结构校验通过，严格模式必须失败。
        vk_dir = root / "vkd3d"
        vk_dir.mkdir()
        vk_dxbc = _build_synthetic_dxbc("vkd3d-shader 2.1 (Wine bundled)")
        for mod in SHADER_MODULES:
            for stage in SHADER_STAGES:
                (vk_dir / f"{mod}_{stage}.cso").write_bytes(vk_dxbc)
        (vk_dir / "CRATE_CHECKSUM").write_text(fake_checksum + "\n", encoding="utf-8")
        verify_shader_dir(vk_dir, lock_path, cargo_config=None, require_microsoft_fxc=False)
        try:
            verify_shader_dir(vk_dir, lock_path, cargo_config=None, require_microsoft_fxc=True)
        except ValueError as err:
            if "vkd3d" not in str(err).lower():
                raise AssertionError(f"严格模式错误信息未指明 vkd3d: {err}") from err
        else:
            raise AssertionError("严格模式未拦截 vkd3d-shader 合成产物")

        # 3. 截断 DXBC 必须失败。
        try:
            parse_dxbc_metadata(ms_dxbc[:-4])
        except ValueError:
            pass
        else:
            raise AssertionError("截断 DXBC 未被拦截")

        # 4. CRATE_CHECKSUM 失配必须失败。
        (ms_dir / "CRATE_CHECKSUM").write_text("1" * 64 + "\n", encoding="utf-8")
        try:
            verify_shader_dir(ms_dir, lock_path, cargo_config=None, require_microsoft_fxc=True)
        except ValueError as err:
            if "校验和已变更" not in str(err):
                raise AssertionError(f"校验和失配错误信息异常: {err}") from err
        else:
            raise AssertionError("CRATE_CHECKSUM 失配未被拦截")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="校验 Windows D3D11 预编译 .cso 着色器与 Cargo.lock 校验和"
    )
    parser.add_argument(
        "--shader-dir",
        type=Path,
        default=Path("assets/windows/gpui_d3d11_shaders"),
        help="预编译 .cso 着色器目录（默认 assets/windows/gpui_d3d11_shaders）",
    )
    parser.add_argument(
        "--cargo-lock",
        type=Path,
        default=Path("Cargo.lock"),
        help="Cargo.lock 路径（默认 Cargo.lock）",
    )
    parser.add_argument(
        "--cargo-config",
        type=Path,
        default=Path(".cargo/config.toml"),
        help=".cargo/config.toml 路径（默认 .cargo/config.toml）",
    )
    parser.add_argument(
        "--skip-cargo-config",
        action="store_true",
        help="跳过 .cargo/config.toml 的 GPUI_SHADERS_DIR 配置校验",
    )
    parser.add_argument(
        "--require-microsoft-fxc",
        action="store_true",
        help="严格要求全部 .cso 均由微软原生 fxc.exe 编译（拒绝 vkd3d-shader）",
    )
    parser.add_argument(
        "--print-summary",
        action="store_true",
        help="以 Markdown 表格打印 16 个 .cso 的大小与 DXBC RDEF 编译器标识",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="运行内置自检后退出",
    )
    args = parser.parse_args()

    try:
        if args.self_test:
            run_self_test()
            print("check_d3d11_shaders.py 自检通过。")
            return 0

        cargo_config = None if args.skip_cargo_config else args.cargo_config
        results = verify_shader_dir(
            shader_dir=args.shader_dir,
            cargo_lock=args.cargo_lock,
            cargo_config=cargo_config,
            require_microsoft_fxc=args.require_microsoft_fxc,
        )
        if args.print_summary:
            checksum = (args.shader_dir / "CRATE_CHECKSUM").read_text(encoding="utf-8").strip()
            print("### GPUI Windows D3D11 Shaders 校验摘要\n")
            print(f"- `CRATE_CHECKSUM`: `{checksum}`\n")
            print("| 文件 | 大小 (Bytes) | DXBC RDEF Creator |")
            print("| --- | ---: | --- |")
            for item in results:
                print(f"| `{item['name']}` | {item['size']} | `{item['creator']}` |")
        return 0
    except Exception as err:
        print(f"[门禁失败] {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())

#!/usr/bin/env python3
"""校验 Windows PE32/PE32+ 可执行文件已嵌入 RT_ICON、RT_GROUP_ICON(ID=1) 与 RT_VERSION 资源。

供 `scripts/package_release_win.sh`、`scripts/package_release.ps1` 与 `scripts/check_arch.sh` 调用，
防止交叉编译或本地打包产物因资源脚本未生效而丢失应用图标。
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

RT_ICON = 3
RT_GROUP_ICON = 14
RT_VERSION = 16


def _rva_to_offset(rva: int, sections: list[tuple[int, int, int, int]]) -> int:
    for v_addr, v_size, raw_ptr, raw_size in sections:
        span = max(v_size, raw_size)
        if v_addr <= rva < v_addr + span:
            offset = raw_ptr + (rva - v_addr)
            if offset < raw_ptr + raw_size:
                return offset
    raise ValueError(f"无法将资源表 RVA 0x{rva:x} 映射到任何 PE 节文件偏移")


def _parse_resource_dir(data: bytes, rsrc_base: int, rel_offset: int) -> list[tuple[int, bool, int]]:
    pos = rsrc_base + rel_offset
    if pos + 16 > len(data):
        raise ValueError("PE 资源目录头越界")
    num_named, num_id = struct.unpack_from("<HH", data, pos + 12)
    total = num_named + num_id
    entries_start = pos + 16
    if entries_start + total * 8 > len(data):
        raise ValueError("PE 资源目录项越界")
    entries: list[tuple[int, bool, int]] = []
    for idx in range(total):
        name_or_id, offset_to_data = struct.unpack_from("<II", data, entries_start + idx * 8)
        is_dir = bool(offset_to_data & 0x8000_0000)
        child_rel = offset_to_data & 0x7FFF_FFFF
        entries.append((name_or_id, is_dir, child_rel))
    return entries


def verify_pe_icon_bytes(data: bytes) -> None:
    """校验 PE 字节流包含有效的 RT_ICON、RT_GROUP_ICON(ID=1) 与 RT_VERSION 资源。"""
    if len(data) < 0x40 or data[:2] != b"MZ":
        raise ValueError("不是有效的 DOS/PE 可执行文件（缺少 MZ 头）")

    e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
    if e_lfanew + 24 > len(data) or data[e_lfanew : e_lfanew + 4] != b"PE\x00\x00":
        raise ValueError("不是有效的 PE 可执行文件（缺少 PE 签名）")

    coff = e_lfanew + 4
    num_sections = struct.unpack_from("<H", data, coff + 2)[0]
    size_opt = struct.unpack_from("<H", data, coff + 16)[0]
    opt = coff + 20
    if opt + size_opt > len(data) or size_opt < 96:
        raise ValueError("PE Optional Header 截断或长度异常")

    magic = struct.unpack_from("<H", data, opt)[0]
    if magic == 0x10B:  # PE32
        dir_count_off = opt + 92
        data_dirs_off = opt + 96
    elif magic == 0x20B:  # PE32+
        dir_count_off = opt + 108
        data_dirs_off = opt + 112
    else:
        raise ValueError(f"未知 PE Optional Header Magic: 0x{magic:x}")

    num_rva_and_sizes = struct.unpack_from("<I", data, dir_count_off)[0]
    if num_rva_and_sizes <= 2 or data_dirs_off + 24 > opt + size_opt:
        raise ValueError("PE 缺少 IMAGE_DIRECTORY_ENTRY_RESOURCE 数据目录")

    rsrc_rva, rsrc_size = struct.unpack_from("<II", data, data_dirs_off + 2 * 8)
    if rsrc_rva == 0 or rsrc_size == 0:
        raise ValueError("PE 未嵌入任何资源表（Resource Data Directory 为空）")

    sec_table = opt + size_opt
    if sec_table + num_sections * 40 > len(data):
        raise ValueError("PE 节表越界")

    sections: list[tuple[int, int, int, int]] = []
    for i in range(num_sections):
        sec = sec_table + i * 40
        v_size, v_addr, raw_size, raw_ptr = struct.unpack_from("<IIII", data, sec + 8)
        sections.append((v_addr, v_size, raw_ptr, raw_size))

    rsrc_base = _rva_to_offset(rsrc_rva, sections)
    root_entries = _parse_resource_dir(data, rsrc_base, 0)

    type_subdirs: dict[int, int] = {}
    for type_id, is_dir, child_rel in root_entries:
        if (type_id & 0x8000_0000) == 0 and is_dir:
            type_subdirs[type_id] = child_rel

    if RT_ICON not in type_subdirs:
        raise ValueError("PE 资源表缺少 RT_ICON（类型 3）")
    if RT_GROUP_ICON not in type_subdirs:
        raise ValueError("PE 资源表缺少 RT_GROUP_ICON（类型 14）")
    if RT_VERSION not in type_subdirs:
        raise ValueError("PE 资源表缺少 RT_VERSION（类型 16）")

    icon_entries = _parse_resource_dir(data, rsrc_base, type_subdirs[RT_ICON])
    if not icon_entries:
        raise ValueError("PE 资源表 RT_ICON 子目录为空")

    group_entries = _parse_resource_dir(data, rsrc_base, type_subdirs[RT_GROUP_ICON])
    group_ids = [eid for eid, _is_dir, _rel in group_entries if (eid & 0x8000_0000) == 0]
    if 1 not in group_ids:
        raise ValueError(f"PE 资源表 RT_GROUP_ICON 缺少默认图标 ID 1（当前 ID: {group_ids}）")

    version_entries = _parse_resource_dir(data, rsrc_base, type_subdirs[RT_VERSION])
    if not version_entries:
        raise ValueError("PE 资源表 RT_VERSION 子目录为空")


def _build_synthetic_pe64(rsrc_payload: bytes) -> bytes:
    """构造最小 PE32+ 内存镜像供自检测试使用。"""
    dos = bytearray(0x80)
    dos[0:2] = b"MZ"
    struct.pack_into("<I", dos, 0x3C, 0x80)

    rsrc_rva = 0x2000 if rsrc_payload else 0
    rsrc_size = len(rsrc_payload)
    num_sections = 1 if rsrc_payload else 0

    opt_size = 112 + 16 * 8  # PE32+ 标准头 + 16 个数据目录
    coff = struct.pack("<HHIIIHH", 0x8664, num_sections, 0, 0, 0, opt_size, 0x0022)

    opt = bytearray(opt_size)
    struct.pack_into("<H", opt, 0, 0x20B)  # PE32+
    struct.pack_into("<I", opt, 108, 16)  # NumberOfRvaAndSizes
    struct.pack_into("<II", opt, 112 + 2 * 8, rsrc_rva, rsrc_size)

    raw_ptr = 0x400
    sec = bytearray()
    if rsrc_payload:
        sec_hdr = bytearray(40)
        sec_hdr[0:5] = b".rsrc"
        struct.pack_into("<IIII", sec_hdr, 8, len(rsrc_payload), rsrc_rva, len(rsrc_payload), raw_ptr)
        sec.extend(sec_hdr)

    pe = bytearray(dos + b"PE\x00\x00" + coff + opt + sec)
    if rsrc_payload:
        if len(pe) < raw_ptr:
            pe.extend(b"\x00" * (raw_ptr - len(pe)))
        pe.extend(rsrc_payload)
    return bytes(pe)


def _build_rsrc_section(type_to_ids: dict[int, list[int]]) -> bytes:
    """按类型 ID -> 二级整数 ID 列表构造最小 PE 资源节字节流。"""
    sorted_types = sorted(type_to_ids.keys())
    root_size = 16 + 8 * len(sorted_types)
    subdirs = bytearray()
    root_entries = bytearray()
    cur_rel = root_size
    for t_id in sorted_types:
        ids = sorted(type_to_ids[t_id])
        root_entries.extend(struct.pack("<II", t_id, 0x8000_0000 | cur_rel))
        sub_hdr = struct.pack("<IIHHHH", 0, 0, 0, 0, 0, len(ids))
        sub_entries = b"".join(struct.pack("<II", item_id, 0) for item_id in ids)
        subdirs.extend(sub_hdr + sub_entries)
        cur_rel += len(sub_hdr) + len(sub_entries)
    root_hdr = struct.pack("<IIHHHH", 0, 0, 0, 0, 0, len(sorted_types))
    return root_hdr + bytes(root_entries) + bytes(subdirs)


def run_self_test() -> None:
    # 1. 无资源表必须报错
    empty_pe = _build_synthetic_pe64(b"")
    try:
        verify_pe_icon_bytes(empty_pe)
    except ValueError:
        pass
    else:
        raise AssertionError("无资源表的 PE 应校验失败")

    # 2. 仅有 RT_VERSION 缺少 RT_GROUP_ICON 必须报错
    ver_only_pe = _build_synthetic_pe64(_build_rsrc_section({RT_VERSION: [1]}))
    try:
        verify_pe_icon_bytes(ver_only_pe)
    except ValueError:
        pass
    else:
        raise AssertionError("缺少 RT_GROUP_ICON 的 PE 应校验失败")

    # 3. 同时包含 RT_ICON、RT_GROUP_ICON(ID=1) 与 RT_VERSION 应通过
    valid_pe = _build_synthetic_pe64(
        _build_rsrc_section({RT_ICON: [1, 2], RT_GROUP_ICON: [1], RT_VERSION: [1]})
    )
    verify_pe_icon_bytes(valid_pe)


def _configure_utf8_stdio() -> None:
    """统一将标准输出与错误流切换为 UTF-8，避免 Windows 非交互管道默认 cp1252 无法输出中文。"""
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="backslashreplace")


def main() -> int:
    _configure_utf8_stdio()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", nargs="?", type=Path, help="待校验的 Windows PE 可执行文件路径")
    parser.add_argument("--self-test", action="store_true", help="运行内存合成 PE 校验自检")
    args = parser.parse_args()

    if args.self_test:
        run_self_test()
        print("check_pe_icon.py 自检通过")
        return 0

    if args.exe is None:
        parser.error("请提供 PE 可执行文件路径或传入 --self-test")

    if not args.exe.is_file():
        print(f"找不到待校验的 PE 文件：{args.exe}", file=sys.stderr)
        return 2

    try:
        verify_pe_icon_bytes(args.exe.read_bytes())
    except ValueError as err:
        print(f"PE 图标资源校验失败（{args.exe}）：{err}", file=sys.stderr)
        return 1

    print(f"PE 图标资源校验通过：{args.exe}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

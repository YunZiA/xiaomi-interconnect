#!/usr/bin/env python3
"""Rebuild ``assets/images/app_icon.png`` and ``app_icon.ico`` from ``app_icon.svg``.

The renderer is chosen from whatever is available on the host, so the script
works on Windows, Linux and macOS:

1. ``cairosvg`` Python package (``pip install cairosvg``) — recommended on Windows.
2. ``rsvg-convert`` (librsvg command line).
3. ``magick`` / ``convert`` (ImageMagick).

Run with no arguments to rebuild the bundled PNG and ICO in place.
"""

from __future__ import annotations

import argparse
import io
import shutil
import struct
import subprocess
import sys
from pathlib import Path

ASSETS_DIR = Path(__file__).resolve().parent.parent / "assets" / "images"


def render_with_cairosvg(source: Path, target: Path, size: int) -> bool:
    try:
        import cairosvg  # type: ignore
    except ImportError:
        return False
    cairosvg.svg2png(
        url=str(source),
        write_to=str(target),
        output_width=size,
        output_height=size,
    )
    return True


def render_with_command(command: list[str], target: Path) -> bool:
    try:
        subprocess.run(command, check=True, capture_output=True)
    except (OSError, subprocess.CalledProcessError):
        return False
    return target.is_file()


def render_with_rsvg(source: Path, target: Path, size: int) -> bool:
    rsvg = shutil.which("rsvg-convert")
    if not rsvg:
        return False
    return render_with_command(
        [rsvg, "--width", str(size), "--height", str(size), "-o", str(target), str(source)],
        target,
    )


def render_with_imagemagick(source: Path, target: Path, size: int) -> bool:
    for name in ("magick", "convert"):
        tool = shutil.which(name)
        if not tool:
            continue
        # ImageMagick 7 uses `magick <in> <out>`; version 6 uses `convert`.
        args = [tool, str(source)] if name == "magick" else [tool]
        args += ["-background", "none", "-resize", f"{size}x{size}", str(target)]
        if name == "convert":
            args = [tool, "-background", "none", "-resize", f"{size}x{size}", str(source), str(target)]
        if render_with_command(args, target):
            return True
    return False


def _encode_dib_icon_frame(image) -> bytes:
    """将 RGBA 图像编码为标准 32 位 BGRA BITMAPINFOHEADER DIB 帧（含 1bpp AND 掩码）。"""
    w, h = image.size
    rgba = image.convert("RGBA")
    pixels = rgba.load()

    # XOR 位图：自底向上、每像素 BGRA（4 字节）。
    xor_bytes = bytearray(w * h * 4)
    # AND 掩码：1bpp、自底向上、每行按 4 字节（DWORD）对齐；alpha == 0 置 1 表示透明。
    and_stride = ((w + 31) // 32) * 4
    and_bytes = bytearray(and_stride * h)

    xor_offset = 0
    for row in range(h):
        src_y = h - 1 - row
        and_row_base = row * and_stride
        for x in range(w):
            r, g, b, a = pixels[x, src_y]
            xor_bytes[xor_offset] = b
            xor_bytes[xor_offset + 1] = g
            xor_bytes[xor_offset + 2] = r
            xor_bytes[xor_offset + 3] = a
            xor_offset += 4
            if a == 0:
                and_bytes[and_row_base + (x // 8)] |= 0x80 >> (x % 8)

    header = struct.pack(
        "<IIIHHIIIIII",
        40,  # biSize (BITMAPINFOHEADER)
        w,  # biWidth
        h * 2,  # biHeight（XOR + AND 双倍高度）
        1,  # biPlanes
        32,  # biBitCount
        0,  # biCompression (BI_RGB)
        len(xor_bytes) + len(and_bytes),  # biSizeImage
        0,  # biXPelsPerMeter
        0,  # biYPelsPerMeter
        0,  # biClrUsed
        0,  # biClrImportant
    )
    return header + bytes(xor_bytes) + bytes(and_bytes)


def _encode_png_icon_frame(image) -> bytes:
    """将 256×256 RGBA 图像编码为 PNG 载荷。"""
    buf = io.BytesIO()
    image.convert("RGBA").save(buf, format="PNG")
    return buf.getvalue()


def write_windows_ico(png_path: Path) -> bool:
    """由 PNG 源图生成标准 Windows 混合 ICO（16~64 为 32 位 BGRA DIB，256 为 PNG，wPlanes=1）。"""
    try:
        from PIL import Image  # type: ignore
    except ImportError:
        return False

    ico_path = png_path.with_suffix(".ico")
    dib_sizes = (16, 24, 32, 48, 64)
    png_sizes = (256,)
    resample = getattr(getattr(Image, "Resampling", Image), "LANCZOS")

    frames: list[tuple[int, bytes]] = []
    with Image.open(png_path) as source:
        rgba = source.convert("RGBA")
        for dim in dib_sizes:
            resized = rgba.resize((dim, dim), resample)
            frames.append((dim, _encode_dib_icon_frame(resized)))
        for dim in png_sizes:
            resized = rgba.resize((dim, dim), resample)
            frames.append((dim, _encode_png_icon_frame(resized)))

    # ICONDIR (6 字节) + N * ICONDIRENTRY (16 字节) + 各帧数据
    header = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = bytearray()
    payloads = bytearray()
    for dim, data in frames:
        b_dim = 0 if dim >= 256 else dim
        entries.extend(struct.pack("<BBBBHHII", b_dim, b_dim, 0, 0, 1, 32, len(data), offset))
        payloads.extend(data)
        offset += len(data)

    ico_path.write_bytes(header + bytes(entries) + bytes(payloads))
    print(f"已生成 Windows 图标 {ico_path}（{len(frames)} 个尺寸）")
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--source", type=Path, default=ASSETS_DIR / "app_icon.svg")
    parser.add_argument("--target", type=Path, default=ASSETS_DIR / "app_icon.png")
    parser.add_argument("--size", type=int, default=256, help="输出边长（像素），默认 256")
    parser.add_argument(
        "--ico-only",
        action="store_true",
        help="跳过 SVG 渲染，直接由 --target PNG 重建同路径 .ico",
    )
    args = parser.parse_args()

    source: Path = args.source
    target: Path = args.target

    if args.ico_only:
        if not target.is_file():
            print(f"找不到 PNG 源文件：{target}", file=sys.stderr)
            return 2
        if not write_windows_ico(target):
            print("未安装 Pillow，无法生成 Windows .ico", file=sys.stderr)
            return 2
        return 0

    if not source.is_file():
        print(f"找不到源文件：{source}", file=sys.stderr)
        return 2

    target.parent.mkdir(parents=True, exist_ok=True)
    if target.exists():
        target.unlink()

    backends = (
        ("cairosvg", lambda: render_with_cairosvg(source, target, args.size)),
        ("rsvg-convert", lambda: render_with_rsvg(source, target, args.size)),
        ("ImageMagick", lambda: render_with_imagemagick(source, target, args.size)),
    )
    for name, render in backends:
        if render():
            print(f"已用 {name} 生成 {target} ({args.size}x{args.size})")
            if not write_windows_ico(target):
                print("未安装 Pillow，跳过 Windows .ico 生成", file=sys.stderr)
            return 0

    print(
        "未找到可用的 SVG 渲染后端。任选其一后重试：\n"
        "  - Windows/Linux/macOS: pip install cairosvg\n"
        "  - Linux: apt install librsvg2-bin\n"
        "  - 任意平台: 安装 ImageMagick 后确保 magick 在 PATH 中",
        file=sys.stderr,
    )
    return 2


if __name__ == "__main__":
    sys.exit(main())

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
import shutil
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


def write_windows_ico(png_path: Path) -> bool:
    """Create the multi-size ICO consumed by build.rs, when Pillow is available."""
    try:
        from PIL import Image  # type: ignore
    except ImportError:
        return False
    ico_path = png_path.with_suffix(".ico")
    sizes = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
    with Image.open(png_path) as image:
        image.convert("RGBA").save(ico_path, format="ICO", sizes=sizes)
    print(f"已生成 Windows 图标 {ico_path}")
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--source", type=Path, default=ASSETS_DIR / "app_icon.svg")
    parser.add_argument("--target", type=Path, default=ASSETS_DIR / "app_icon.png")
    parser.add_argument("--size", type=int, default=256, help="输出边长（像素），默认 256")
    args = parser.parse_args()

    source: Path = args.source
    target: Path = args.target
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

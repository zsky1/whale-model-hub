#!/usr/bin/env python3
"""把 PNG 转换为 ICO（内嵌 PNG，Vista+ 支持），无需第三方库。
用法: python png_to_ico.py input.png output.ico [size]
"""
import struct
import sys

# Windows 控制台默认可能是 cp1252，直接输出中文会抛 UnicodeEncodeError。
try:
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
except Exception:
    pass


def png_to_ico(src: str, dst: str, size: int = 256) -> None:
    with open(src, "rb") as f:
        png = f.read()
    if png[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("输入不是有效的 PNG")

    # ICONDIR: reserved=0, type=1(icon), count=1
    header = struct.pack("<HHH", 0, 1, 1)
    # ICONDIRENTRY: width, height (0 means 256), colorcount, reserved,
    #               planes, bitcount, bytes-in-res, offset
    w = 0 if size >= 256 else size
    h = 0 if size >= 256 else size
    entry = struct.pack(
        "<BBBBHHII",
        w, h, 0, 0, 1, 32, len(png), 6 + 16,
    )
    with open(dst, "wb") as f:
        f.write(header)
        f.write(entry)
        f.write(png)
    print(f"生成 {dst} ({len(png)} bytes PNG, icon {size}x{size})")


if __name__ == "__main__":
    if len(sys.argv) < 3:
        print("用法: python png_to_ico.py input.png output.ico [size]")
        sys.exit(1)
    sz = int(sys.argv[3]) if len(sys.argv) > 3 else 256
    png_to_ico(sys.argv[1], sys.argv[2], sz)

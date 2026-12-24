#!/usr/bin/env python3
"""把白色背景的圆角方母版转成透明圆角的多尺寸 Windows .ico。

母版（AI 生成）是深色圆角方卡贴在纯白底上，四角为不透明白色，
直接缩放会得到带白角的图标。这里分三步：

1. 几何 alpha：按母版实测的圆角半径，对母版每个像素计算圆角方覆盖度，
   作为 alpha（四角严格 0），不再用亮度猜透明度——否则浅色的奶油色字母会被判成半透明。
2. 反白还原：该像素颜色是 `P = a·C + (1−a)·255` 的混合结果，
   按几何 a 反解出真实颜色 C，去除圆弧上的白色描边。
3. 面积平均降采样：按源像素预乘值平均，各尺寸边缘自动保持抗锯齿。

输入的 raw 文件是 PowerShell（GDI+）预缩放到 512 的 BGRA 原始字节，
用来避开纯 Python 解码 PNG 的性能问题；输出为多尺寸 32bpp DIB 条目的 ICO，
以及一张透明背景的 PNG 预览。

用法：
    python scripts/make_icon.py --raw build/icon512.bgra --size 512 --output crates/app/assets/DeskWords.ico
"""

from __future__ import annotations

import argparse
import struct
import zlib

SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)
# 母版圆角半径相对边长的比例（实测 2048 px 母版：y=0 处暗区起于 x≈399，y≈400 才满宽）
DEFAULT_RADIUS_RATIO = 0.195



def load_raw(
    path: str, size: int, stride: int, radius_ratio: float
) -> list[tuple[float, float, float, float]]:
    """读取 BGRA 原始像素，按圆角几何反解出预乘 (r, g, b, alpha)。"""
    data = open(path, "rb").read()

    def bgra(x: int, y: int) -> tuple[float, float, float]:
        # 最外一列/行用内邻像素替代：GDI+ 缩放在图像边界会重采样出偏亮的 1px 边，
        # 直接保留会在图标四周留下浅色描边。
        cx = x
        cy = y
        if cx == 0:
            cx = 1
        elif cx == size - 1:
            cx = size - 2
        if cy == 0:
            cy = 1
        elif cy == size - 1:
            cy = size - 2
        p = cy * stride + cx * 4
        return float(data[p + 2]), float(data[p + 1]), float(data[p])

    radius = size * radius_ratio
    pixels: list[tuple[float, float, float, float]] = []
    for y in range(size):
        for x in range(size):
            coverage = rounded_coverage(x, y, size, radius)
            if coverage <= 0.0:
                pixels.append((0.0, 0.0, 0.0, 0.0))
                continue
            r, g, b = bgra(x, y)
            if coverage >= 1.0:
                pixels.append((r, g, b, 1.0))
                continue
            # P = a·C + (1−a)·255 → C = (P − (1−a)·255) / a
            inv = (1.0 - coverage) * 255.0
            cr = min(255.0, max(0.0, (r - inv) / coverage))
            cg = min(255.0, max(0.0, (g - inv) / coverage))
            cb = min(255.0, max(0.0, (b - inv) / coverage))
            # 存预乘值，降采样时直接平均即可得到正确边缘
            pixels.append((cr * coverage, cg * coverage, cb * coverage, coverage))
    return pixels


def rounded_coverage(x: int, y: int, size: int, radius: float, samples: int = 8) -> float:
    """目标像素落在圆角方内的覆盖率（仅角落需要超采样）。"""
    r = radius
    if r <= 0.0:
        return 1.0
    inner_lo = r
    inner_hi = size - r
    if inner_lo <= x + 1 and x <= inner_hi and inner_lo <= y + 1 and y <= inner_hi:
        return 1.0
    hits = 0
    step = 1.0 / samples
    for j in range(samples):
        py = y + (j + 0.5) * step
        for i in range(samples):
            px = x + (i + 0.5) * step
            cx = px
            cy = py
            if px < r:
                cx = r
            elif px > size - r:
                cx = size - r
            if py < r:
                cy = r
            elif py > size - r:
                cy = size - r
            dx = px - cx
            dy = py - cy
            if dx * dx + dy * dy <= r * r:
                hits += 1
    return hits / float(samples * samples)


def resample(
    src: list[tuple[float, float, float, float]],
    src_size: int,
    dst_size: int,
) -> list[tuple[int, int, int, int]]:
    """面积平均降采样（源为预乘值），输出 RGBA 整数像素。"""
    ratio = src_size / float(dst_size)
    samples = max(1, min(4, int(round(ratio))))
    total = float(samples * samples)
    out: list[tuple[int, int, int, int]] = []
    for y in range(dst_size):
        y0 = y * ratio
        for x in range(dst_size):
            x0 = x * ratio
            sr = sg = sb = sa = 0.0
            for j in range(samples):
                sy = int(y0 + (j + 0.5) * ratio / samples)
                if sy >= src_size:
                    sy = src_size - 1
                base = sy * src_size
                for i in range(samples):
                    sx = int(x0 + (i + 0.5) * ratio / samples)
                    if sx >= src_size:
                        sx = src_size - 1
                    pr, pg, pb, pa = src[base + sx]
                    sr += pr
                    sg += pg
                    sb += pb
                    sa += pa
            alpha = sa / total
            if alpha <= 0.0:
                out.append((0, 0, 0, 0))
                continue
            # 预乘值除回 alpha 得到直通颜色
            out.append(
                (
                    int(round(min(255.0, sr / sa))),
                    int(round(min(255.0, sg / sa))),
                    int(round(min(255.0, sb / sa))),
                    int(round(min(1.0, alpha) * 255.0)),
                )
            )
    return out


def dib_entry(pixels: list[tuple[int, int, int, int]], size: int) -> bytes:
    """生成 32bpp BGRA 的 DIB 条目（含 BITMAPINFOHEADER 与全 0 AND 掩码）。"""
    mask_row = int(-(-size // 32)) * 4
    xor_size = size * size * 4
    mask_size = mask_row * size
    header = struct.pack(
        "<IiiHHIIiiII",
        40,
        size,
        size * 2,
        1,
        32,
        0,
        xor_size + mask_size,
        0,
        0,
        0,
        0,
    )
    body = bytearray()
    for y in range(size - 1, -1, -1):
        row = y * size
        for x in range(size):
            r, g, b, a = pixels[row + x]
            body += bytes((b, g, r, a))
    return header + bytes(body) + bytes(mask_size)


def write_ico(path: str, images: list[tuple[int, list[tuple[int, int, int, int]]]]) -> int:
    entries = [(size, dib_entry(pixels, size)) for size, pixels in images]
    count = len(entries)
    offset = 6 + 16 * count
    head = struct.pack("<HHH", 0, 1, count)
    directory = bytearray()
    for size, dib in entries:
        dim = 0 if size >= 256 else size
        directory += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(dib), offset)
        offset += len(dib)
    blob = head + bytes(directory) + b"".join(dib for _, dib in entries)
    with open(path, "wb") as handle:
        handle.write(blob)
    return len(blob)


def write_png(path: str, pixels: list[tuple[int, int, int, int]], size: int) -> int:
    raw = bytearray()
    for y in range(size):
        raw.append(0)
        row = y * size
        for x in range(size):
            r, g, b, a = pixels[row + x]
            raw += bytes((r, g, b, a))

    def chunk(tag: bytes, payload: bytes) -> bytes:
        return (
            struct.pack(">I", len(payload))
            + tag
            + payload
            + struct.pack(">I", zlib.crc32(tag + payload) & 0xFFFFFFFF)
        )

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    blob = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + chunk(b"IEND", b"")
    )
    with open(path, "wb") as handle:
        handle.write(blob)
    return len(blob)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--raw", required=True, help="GDI+ 预缩放后的 BGRA 原始像素文件")
    parser.add_argument("--size", type=int, required=True, help="raw 文件边长")
    parser.add_argument("--output", required=True, help="输出 .ico 路径")
    parser.add_argument("--preview", default=None, help="输出 256 px 透明 PNG 预览路径")
    parser.add_argument(
        "--radius-ratio",
        type=float,
        default=DEFAULT_RADIUS_RATIO,
        help="圆角半径 / 边长，默认 0.195（2048 px 母版实测）",
    )
    args = parser.parse_args()

    src = load_raw(args.raw, args.size, args.size * 4, args.radius_ratio)
    images = [(size, resample(src, args.size, size)) for size in SIZES]
    total = write_ico(args.output, images)
    print(f"wrote {args.output} ({len(SIZES)} sizes, {total:,} bytes)")
    if args.preview:
        preview = dict(images)[256]
        size = write_png(args.preview, preview, 256)
        print(f"wrote {args.preview} (256x256 RGBA, {size:,} bytes)")


if __name__ == "__main__":
    main()

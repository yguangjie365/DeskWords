#!/usr/bin/env python3
"""把白色背景的圆角方母版转成透明圆角的多尺寸 Windows .ico。

母版（AI 生成）是深色圆角方卡贴在纯白底上，四角为不透明白色，
直接缩放会得到带白角/白边的图标。这里只做两件事，且避开一切“除法反解”：

* **alpha 只由几何决定**：按母版实测圆角半径（相对边长 0.196）对每个目标像素
  做 8×8 超采样，得到抗锯齿的圆角覆盖度。四角严格 0，直边严格 1，
  不存在“半透明浅色边”。
* **颜色只从内侧不透明区取样**：把目标像素映射回源图时，坐标被夹取到
  `[inset, size − inset]`，因此永远不会读到母版自身那圈发白/带外发光的边缘，
  也就不需要 `C = (P − (1−a)·255) / a` 这种在低 alpha 下会放大噪声的运算。

历史教训（两次返工的原因）：

1. 直接缩放母版 → 四角白色方块。
2. 几何 alpha + 反白公式 → 边缘半透明浅灰（深色壁纸上显示为白边）；
   根因是母版边缘并非“纯色卡 + 纯白”的二值混合，反白假设不成立。
3. 离白度当 alpha → 奶油色字母被判成半透明，且低 alpha 处除法放大噪声。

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

SIZES = (16, 20, 24, 32, 40, 48, 64, 96, 128, 256)
# 母版圆角半径 / 边长：2048 px 母版实测 402 px（y=0 处暗区起于 x≈399，y≈400 满宽，
# 对角线首像素 119 px，与半径 402 的圆弧预测 117.7 一致）。
RADIUS_RATIO = 0.196
# 取样时向内夹取的源像素数：跳过母版自身 1–2 px 的软边与外发光。
SOURCE_INSET = 2.0
# 边界带宽度（相对边长）：该带内的颜色替换为卡内基色，去除母版的浅色描边/边缘高光。
# 2048 px 母版的亮环位于 x≈76–100（3.7%–4.9%），因此带宽取 6.5% 才能完全覆盖，
# 且参考点落在更深的纯卡面区域。
EDGE_BAND = 0.065


def load_source(path: str, size: int, stride: int) -> list[tuple[float, float, float]]:
    """读取 BGRA 原始像素为 (r, g, b) 列表（颜色只取内侧，无需要 alpha）。"""
    data = open(path, "rb").read()
    colors: list[tuple[float, float, float]] = [(0.0, 0.0, 0.0)] * (size * size)
    for y in range(size):
        row = y * stride
        base = y * size
        for x in range(size):
            p = row + x * 4
            colors[base + x] = (float(data[p + 2]), float(data[p + 1]), float(data[p]))
    return colors


def rounded_coverage(x: int, y: int, size: int, radius: float, samples: int = 8) -> float:
    """像素落在圆角方内的覆盖率（只有四角需要超采样）。"""
    r = radius
    if r <= 0.0:
        return 1.0
    if r <= x + 0 and x + 1 <= size - r and r <= y + 0 and y + 1 <= size - r:
        return 1.0
    hits = 0
    step = 1.0 / samples
    for j in range(samples):
        py = y + (j + 0.5) * step
        cy = min(max(py, r), size - r)
        for i in range(samples):
            px = x + (i + 0.5) * step
            cx = min(max(px, r), size - r)
            dx = px - cx
            dy = py - cy
            if dx * dx + dy * dy <= r * r:
                hits += 1
    return hits / float(samples * samples)


def rounded_sdf(px: float, py: float, size: int, radius: float) -> float:
    """圆角矩形的有符号距离：<0 在内、0 在边界、>0 在外。"""
    half = size / 2.0
    qx = abs(px - half) - (half - radius)
    qy = abs(py - half) - (half - radius)
    ax = max(qx, 0.0)
    ay = max(qy, 0.0)
    return (ax * ax + ay * ay) ** 0.5 + min(max(qx, qy), 0.0) - radius


def clamp_inside(px: float, py: float, size: int, radius: float, depth: float) -> tuple[float, float]:
    """把点沿指向画布中心的方向推进，使其位于边界内侧至少 `depth` 像素。"""
    half = size / 2.0
    dx = half - px
    dy = half - py
    dist = (dx * dx + dy * dy) ** 0.5
    if dist <= 0.0:
        return px, py
    need = -rounded_sdf(px, py, size, radius) + depth
    if need <= 0.0:
        return px, py
    step = min(need, dist * 0.9)
    return px + dx / dist * step, py + dy / dist * step


def sample_color(
    src: list[tuple[float, float, float]], src_size: int, px: float, py: float
) -> tuple[float, float, float]:
    """按源图坐标取样；越界点先夹进图像与圆角内部，边界带内的颜色替换为内部基色。

    母版自带一圈浅色描边/边缘高光（约在边界内 1–2.5% 处），在深色壁纸上表现为白边。
    因此边界带内的取样点向内推进 `EDGE_BAND`，用卡内基色覆盖该亮圈。
    """
    limit = SOURCE_INSET
    px = min(max(px, limit), src_size - limit)
    py = min(max(py, limit), src_size - limit)
    radius = src_size * RADIUS_RATIO
    cx = min(max(px, radius), src_size - radius)
    cy = min(max(py, radius), src_size - radius)
    dx = px - cx
    dy = py - cy
    dist = (dx * dx + dy * dy) ** 0.5
    if dist > radius and dist > 0.0:
        scale = radius * 0.98 / dist
        px = cx + dx * scale
        py = cy + dy * scale

    band = src_size * EDGE_BAND
    depth = -rounded_sdf(px, py, src_size, radius)
    if depth < band:
        rx, ry = clamp_inside(px, py, src_size, radius, band)
        sx = int(min(max(rx, 0.0), src_size - 1))
        sy = int(min(max(ry, 0.0), src_size - 1))
        ref = src[sy * src_size + sx]
        # 带内几乎全部替换为基色，只在带宽外缘留很窄的过渡，避免把亮环按比例残留
        feather = max(band * 0.15, 1.0)
        t = min(1.0, max(0.0, (band - depth) / feather))
        sx = int(min(max(px, 0.0), src_size - 1))
        sy = int(min(max(py, 0.0), src_size - 1))
        base = src[sy * src_size + sx]
        return (
            base[0] * (1.0 - t) + ref[0] * t,
            base[1] * (1.0 - t) + ref[1] * t,
            base[2] * (1.0 - t) + ref[2] * t,
        )
    sx = int(min(max(px, 0.0), src_size - 1))
    sy = int(min(max(py, 0.0), src_size - 1))
    return src[sy * src_size + sx]


def render(
    src: list[tuple[float, float, float]], src_size: int, dst_size: int
) -> list[tuple[int, int, int, int]]:
    """按几何圆角生成 alpha，颜色从圆角内部取样，输出 RGBA 整数像素。"""
    ratio = src_size / float(dst_size)
    samples = max(1, min(4, int(round(ratio))))
    total = float(samples * samples)
    radius = dst_size * RADIUS_RATIO
    out: list[tuple[int, int, int, int]] = []
    for y in range(dst_size):
        y0 = y * ratio
        for x in range(dst_size):
            coverage = rounded_coverage(x, y, dst_size, radius)
            if coverage < 0.02:
                out.append((0, 0, 0, 0))
                continue
            x0 = x * ratio
            sr = sg = sb = 0.0
            for j in range(samples):
                py = y0 + (j + 0.5) * ratio / samples
                for i in range(samples):
                    px = x0 + (i + 0.5) * ratio / samples
                    cr, cg, cb = sample_color(src, src_size, px, py)
                    sr += cr
                    sg += cg
                    sb += cb
            out.append(
                (
                    int(round(min(255.0, sr / total))),
                    int(round(min(255.0, sg / total))),
                    int(round(min(255.0, sb / total))),
                    int(round(coverage * 255.0)),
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
    args = parser.parse_args()

    src = load_source(args.raw, args.size, args.size * 4)
    images = [(size, render(src, args.size, size)) for size in SIZES]
    total = write_ico(args.output, images)
    print(f"wrote {args.output} ({len(SIZES)} sizes, {total:,} bytes)")
    if args.preview:
        preview = dict(images)[256]
        size = write_png(args.preview, preview, 256)
        print(f"wrote {args.preview} (256x256 RGBA, {size:,} bytes)")


if __name__ == "__main__":
    main()

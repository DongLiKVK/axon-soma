#!/usr/bin/env python3
"""Generate Tauri v2 PNG/ICO icon assets from apps/soma-desktop/ui/favicon.svg.

Uses pure Python 3 standard library only (zero third-party dependencies).
Faithfully rasterizes the rounded-square neural-soma glyph from favicon.svg
with 4x4 supersampled anti-aliasing.
"""

from __future__ import annotations

import argparse
import math
import struct
import sys
import zlib
from pathlib import Path

ROOT_ICONS_DIR = Path(__file__).resolve().parent.parent / "icons"

PNG_TARGETS: dict[str, int] = {
    "32x32.png": 32,
    "128x128.png": 128,
    "128x128@2x.png": 256,
    "icon.png": 512,
}

ICO_FRAMES: tuple[int, ...] = (16, 20, 24, 32, 40, 48, 64, 128, 256)

# Gradient stops from apps/soma-desktop/ui/favicon.svg:
# x1=12%, y1=6% -> x2=88%, y2=94%
# 0% #7bb5ff, 52% #5b8ff2, 100% #436fe4
GRAD_P0 = (0.12 * 64.0, 0.06 * 64.0)
GRAD_P1 = (0.88 * 64.0, 0.94 * 64.0)
GRAD_DX = GRAD_P1[0] - GRAD_P0[0]
GRAD_DY = GRAD_P1[1] - GRAD_P0[1]
GRAD_LEN_SQ = GRAD_DX * GRAD_DX + GRAD_DY * GRAD_DY

STOP_0 = (0x7B, 0xB5, 0xFF)
STOP_1 = (0x5B, 0x8F, 0xF2)
STOP_2 = (0x43, 0x6F, 0xE4)

SHEEN_CX = 0.28 * 64.0
SHEEN_CY = 0.18 * 64.0
SHEEN_R = 0.72 * 64.0
SHEEN_MAX_ALPHA = 0.20

# Vector primitives in 64x64 viewBox coordinates (Concept #4: Minimalist Neuron).
ROUND_RX = 16.5
RING_CENTER = (26.7, 36.8)
RING_RADIUS = 7.7
RING_STROKE_HALF = 4.0 * 0.5
DENDRITE_HALF = 2.9 * 0.5
DENDRITES = (
    ((21.6, 30.7), (16.5, 23.5)),
    ((33.3, 41.1), (40.5, 45.3)),
)
AXON_HALF = 3.6 * 0.5
AXON_CTRL = (
    (32.8, 31.5),
    (38.4, 27.2),
    (39.5, 19.7),
    (47.5, 15.5),
)
NODES = (
    (26.7, 36.8, 3.1),
    (15.5, 21.9, 2.4),
    (42.1, 46.4, 2.4),
    (49.6, 14.4, 3.7),
)


def _cubic_bezier_segments(
    p0: tuple[float, float],
    p1: tuple[float, float],
    p2: tuple[float, float],
    p3: tuple[float, float],
    steps: int = 24,
) -> tuple[tuple[tuple[float, float], tuple[float, float]], ...]:
    pts: list[tuple[float, float]] = []
    for i in range(steps + 1):
        t = i / steps
        mt = 1.0 - t
        x = (
            mt * mt * mt * p0[0]
            + 3.0 * mt * mt * t * p1[0]
            + 3.0 * mt * t * t * p2[0]
            + t * t * t * p3[0]
        )
        y = (
            mt * mt * mt * p0[1]
            + 3.0 * mt * mt * t * p1[1]
            + 3.0 * mt * t * t * p2[1]
            + t * t * t * p3[1]
        )
        pts.append((x, y))
    return tuple((pts[i], pts[i + 1]) for i in range(steps))


AXON_SEGMENTS = _cubic_bezier_segments(*AXON_CTRL, steps=24)
# Precompute bounding box for fast rejection inside the 4x4 supersampling loop.
AXON_MIN_X = min(min(a[0], b[0]) for a, b in AXON_SEGMENTS) - AXON_HALF
AXON_MAX_X = max(max(a[0], b[0]) for a, b in AXON_SEGMENTS) + AXON_HALF
AXON_MIN_Y = min(min(a[1], b[1]) for a, b in AXON_SEGMENTS) - AXON_HALF
AXON_MAX_Y = max(max(a[1], b[1]) for a, b in AXON_SEGMENTS) + AXON_HALF
GLYPH_MIN_X = min(min(nx - nr for nx, _ny, nr in NODES), RING_CENTER[0] - RING_RADIUS - RING_STROKE_HALF)
GLYPH_MAX_X = max(max(nx + nr for nx, _ny, nr in NODES), RING_CENTER[0] + RING_RADIUS + RING_STROKE_HALF)
GLYPH_MIN_Y = min(min(ny - nr for _nx, ny, nr in NODES), RING_CENTER[1] - RING_RADIUS - RING_STROKE_HALF)
GLYPH_MAX_Y = max(max(ny + nr for _nx, ny, nr in NODES), RING_CENTER[1] + RING_RADIUS + RING_STROKE_HALF)


def _clamp01(v: float) -> float:
    if v <= 0.0:
        return 0.0
    if v >= 1.0:
        return 1.0
    return v


def _lerp_color(c0: tuple[int, int, int], c1: tuple[int, int, int], t: float) -> tuple[float, float, float]:
    return (
        c0[0] + (c1[0] - c0[0]) * t,
        c0[1] + (c1[1] - c0[1]) * t,
        c0[2] + (c1[2] - c0[2]) * t,
    )


def _gradient_rgb(x: float, y: float) -> tuple[float, float, float]:
    t = _clamp01(((x - GRAD_P0[0]) * GRAD_DX + (y - GRAD_P0[1]) * GRAD_DY) / GRAD_LEN_SQ)
    if t <= 0.52:
        r, g, b = _lerp_color(STOP_0, STOP_1, t / 0.52)
    else:
        r, g, b = _lerp_color(STOP_1, STOP_2, (t - 0.52) / 0.48)
    d = math.hypot(x - SHEEN_CX, y - SHEEN_CY)
    if d < SHEEN_R:
        sheen = SHEEN_MAX_ALPHA * (1.0 - d / SHEEN_R)
        inv = 1.0 - sheen
        r = r * inv + 255.0 * sheen
        g = g * inv + 255.0 * sheen
        b = b * inv + 255.0 * sheen
    return (r, g, b)


def _in_rounded_rect(x: float, y: float) -> bool:
    half = 32.0
    inner = half - ROUND_RX
    dx = max(abs(x - half) - inner, 0.0)
    dy = max(abs(y - half) - inner, 0.0)
    return (dx * dx + dy * dy) <= (ROUND_RX * ROUND_RX)


def _dist_to_segment(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    vx = bx - ax
    vy = by - ay
    wx = px - ax
    wy = py - ay
    c1 = vx * wx + vy * wy
    if c1 <= 0.0:
        return math.hypot(px - ax, py - ay)
    c2 = vx * vx + vy * vy
    if c2 <= c1:
        return math.hypot(px - bx, py - by)
    t = c1 / c2
    return math.hypot(px - (ax + t * vx), py - (ay + t * vy))


def _is_white_glyph(x: float, y: float) -> bool:
    if x < GLYPH_MIN_X or x > GLYPH_MAX_X or y < GLYPH_MIN_Y or y > GLYPH_MAX_Y:
        return False

    ring_dist = abs(math.hypot(x - RING_CENTER[0], y - RING_CENTER[1]) - RING_RADIUS)
    if ring_dist <= RING_STROKE_HALF:
        return True

    for nx, ny, nr in NODES:
        dx = x - nx
        dy = y - ny
        if dx * dx + dy * dy <= nr * nr:
            return True

    for (ax, ay), (bx, by) in DENDRITES:
        if _dist_to_segment(x, y, ax, ay, bx, by) <= DENDRITE_HALF:
            return True

    if AXON_MIN_X <= x <= AXON_MAX_X and AXON_MIN_Y <= y <= AXON_MAX_Y:
        for (ax, ay), (bx, by) in AXON_SEGMENTS:
            if _dist_to_segment(x, y, ax, ay, bx, by) <= AXON_HALF:
                return True

    return False


def _render_rgba(size: int) -> bytes:
    """Render an RGBA bitmap at `size x size` with supersampled anti-aliasing."""
    samples = 6 if size <= 64 else 4
    inv_samples = 1.0 / (samples * samples)
    scale = 64.0 / size
    offsets = tuple((i + 0.5) / samples for i in range(samples))

    out = bytearray(size * size * 4)
    idx = 0
    for py in range(size):
        for px in range(size):
            r_sum = 0.0
            g_sum = 0.0
            b_sum = 0.0
            a_sum = 0.0
            for oy in offsets:
                sy = (py + oy) * scale
                for ox in offsets:
                    sx = (px + ox) * scale
                    if not _in_rounded_rect(sx, sy):
                        continue
                    a_sum += 1.0
                    if _is_white_glyph(sx, sy):
                        r_sum += 255.0
                        g_sum += 255.0
                        b_sum += 255.0
                    else:
                        gr, gg, gb = _gradient_rgb(sx, sy)
                        r_sum += gr
                        g_sum += gg
                        b_sum += gb

            if a_sum > 0.0:
                alpha = a_sum * inv_samples
                out[idx] = min(255, max(0, round(r_sum / a_sum)))
                out[idx + 1] = min(255, max(0, round(g_sum / a_sum)))
                out[idx + 2] = min(255, max(0, round(b_sum / a_sum)))
                out[idx + 3] = min(255, max(0, round(alpha * 255.0)))
            idx += 4
    return bytes(out)


def _png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)


def _encode_png(size: int, rgba: bytes) -> bytes:
    stride = size * 4
    raw = bytearray()
    for row in range(size):
        raw.append(0)  # filter type 0 (None)
        start = row * stride
        raw.extend(rgba[start : start + stride])

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def _encode_ico(frames: list[tuple[int, bytes]]) -> bytes:
    """Encode a multi-resolution ICO file containing embedded PNG frames."""
    count = len(frames)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = bytearray()
    payloads = bytearray()
    for size, png_bytes in frames:
        dim = 0 if size >= 256 else size
        entries.extend(
            struct.pack(
                "<BBBBHHII",
                dim,  # width
                dim,  # height
                0,  # color count
                0,  # reserved
                1,  # planes
                32,  # bpp
                len(png_bytes),
                offset,
            )
        )
        payloads.extend(png_bytes)
        offset += len(png_bytes)
    return header + bytes(entries) + bytes(payloads)


def _verify_png(path: Path, expected_size: int) -> None:
    if not path.is_file():
        raise AssertionError(f"missing PNG icon: {path}")
    data = path.read_bytes()
    if len(data) < 33 or data[:8] != b"\x89PNG\r\n\x1a\n":
        raise AssertionError(f"invalid PNG signature: {path}")
    ihdr_len = struct.unpack(">I", data[8:12])[0]
    ihdr_type = data[12:16]
    if ihdr_type != b"IHDR" or ihdr_len != 13:
        raise AssertionError(f"invalid PNG IHDR chunk: {path}")
    width, height, bit_depth, color_type = struct.unpack(">IIBB", data[16:26])
    if (width, height) != (expected_size, expected_size):
        raise AssertionError(
            f"unexpected PNG dimensions for {path}: got {width}x{height}, expected {expected_size}x{expected_size}"
        )
    if bit_depth != 8 or color_type != 6:
        raise AssertionError(f"unexpected PNG format for {path}: depth={bit_depth}, color_type={color_type}")


def _verify_ico(path: Path, expected_sizes: tuple[int, ...]) -> None:
    if not path.is_file():
        raise AssertionError(f"missing ICO icon: {path}")
    data = path.read_bytes()
    if len(data) < 6:
        raise AssertionError(f"ICO file too short: {path}")
    reserved, ico_type, count = struct.unpack("<HHH", data[:6])
    if reserved != 0 or ico_type != 1 or count != len(expected_sizes):
        raise AssertionError(
            f"invalid ICO header for {path}: reserved={reserved}, type={ico_type}, count={count}"
        )
    for i, expected in enumerate(expected_sizes):
        base = 6 + i * 16
        w_byte, h_byte, _colors, _res, planes, bpp, size_bytes, offset = struct.unpack(
            "<BBBBHHII", data[base : base + 16]
        )
        width = 256 if w_byte == 0 else w_byte
        height = 256 if h_byte == 0 else h_byte
        if (width, height) != (expected, expected):
            raise AssertionError(
                f"ICO frame {i} dimension mismatch: got {width}x{height}, expected {expected}x{expected}"
            )
        if planes != 1 or bpp != 32:
            raise AssertionError(f"ICO frame {i} unexpected planes/bpp: {planes}/{bpp}")
        if offset + size_bytes > len(data):
            raise AssertionError(f"ICO frame {i} overflows file bounds")
        frame = data[offset : offset + size_bytes]
        if frame[:8] != b"\x89PNG\r\n\x1a\n":
            raise AssertionError(f"ICO frame {i} is not embedded PNG data")
        fw, fh = struct.unpack(">II", frame[16:24])
        if (fw, fh) != (expected, expected):
            raise AssertionError(
                f"ICO embedded PNG frame {i} mismatch: got {fw}x{fh}, expected {expected}x{expected}"
            )


def generate(icons_dir: Path) -> None:
    icons_dir.mkdir(parents=True, exist_ok=True)
    rendered_png: dict[int, bytes] = {}
    needed_sizes = sorted(set(PNG_TARGETS.values()) | set(ICO_FRAMES))
    for sz in needed_sizes:
        rendered_png[sz] = _encode_png(sz, _render_rgba(sz))

    for filename, sz in PNG_TARGETS.items():
        (icons_dir / filename).write_bytes(rendered_png[sz])

    ico_frames = [(sz, rendered_png[sz]) for sz in ICO_FRAMES]
    (icons_dir / "icon.ico").write_bytes(_encode_ico(ico_frames))


def check(icons_dir: Path) -> None:
    for filename, sz in PNG_TARGETS.items():
        _verify_png(icons_dir / filename, sz)
    _verify_ico(icons_dir / "icon.ico", ICO_FRAMES)


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate or verify Axon Soma Tauri v2 icons.")
    parser.add_argument("--check", action="store_true", help="Verify existing icon assets only.")
    parser.add_argument("--icons-dir", type=Path, default=ROOT_ICONS_DIR)
    args = parser.parse_args()

    try:
        if args.check:
            check(args.icons_dir)
            print(f"OK: verified {len(PNG_TARGETS)} PNG icons and icon.ico in {args.icons_dir}")
        else:
            generate(args.icons_dir)
            check(args.icons_dir)
            print(f"OK: generated and verified {len(PNG_TARGETS)} PNG icons and icon.ico in {args.icons_dir}")
    except AssertionError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

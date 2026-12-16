#!/usr/bin/env python3
"""Generates xReveal's accent app icons (#305) — the runtime sources, not the shipped ones.

The Look tab's Accent tints the app icon while xReveal runs (Windows: WM_SETICON, macOS: the
Dock). Violet is the shipped icon and stays byte-identical, so the runtime sources here are:

  assets/icon/xreveal-<accent>.svg   the five accent icon sources (the recipe below applied to
                                     the base SVG's geometry; canonical inputs for
                                     scripts/make-icons.sh, which renders on a Mac)
  assets/icons/<accent>.ico          seven PNG entries, 16-256, for the Windows runtime
  assets/icons/<accent>.png          a 512 px image for the macOS Dock
  assets/icons/violet.png            today's icon, rasterised with its exact colours

Run from the repo root:  python scripts/make-accent-icons.py

The recipe is today's icon generalised (ticket #301): the tile takes the accent as its dark
gradient (the swatch × 0.42 at the top, × 0.25 at the bottom) and the letters stay light (the
swatch lightened halfway to white — on violet that is exactly today's #d4c6ff).
"""

import struct
import sys
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

# The drawer's dark-theme swatches (src/theme.rs accent_colour).
SWATCHES = {
    "blue": 0x6AA9FF,
    "teal": 0x4FD1C5,
    "green": 0x7BD88F,
    "amber": 0xF0B35A,
    "pink": 0xF28CB1,
}

# Today's icon, exactly (assets/icon/xreveal.svg): tile stops and the lavender letters.
VIOLET = {"top": 0x4A3585, "bottom": 0x2A1D4D, "glyph": 0xD4C6FF}


def shade(c, f):
    """A channel darkened by a factor."""
    return min(255, int(c * f + 0.5))


def lighten(c, t):
    """A channel lightened a fraction toward white."""
    return min(255, int(c + (255 - c) * t + 0.5))


def rgb(v):
    return ((v >> 16) & 255, (v >> 8) & 255, v & 255)


def recipe(swatch):
    """The #301 recipe for one accent: tile gradient stops and the light letters."""
    r, g, b = rgb(swatch)
    top = bytes(shade(c, 0.42) for c in (r, g, b))
    bottom = bytes(shade(c, 0.25) for c in (r, g, b))
    glyph = bytes(lighten(c, 0.5) for c in (r, g, b))
    return top, bottom, glyph


# The base SVG's geometry (assets/icon/xreveal.svg), viewBox 1024: an inset rounded square and
# the XL as two slanted quads and two rectangles.
TILE = (100, 100, 924, 924, 185)  # x1, y1, x2, y2, corner radius
X_QUADS = [
    ((246, 356), (336, 356), (512, 668), (422, 668)),
    ((422, 356), (512, 356), (336, 668), (246, 668)),
]
X_RECTS = [(572, 356, 660, 668), (572, 584, 782, 668)]  # x1, y1, x2, y2


def in_tile(x, y):
    x1, y1, x2, y2, r = TILE
    if x < x1 or x > x2 or y < y1 or y > y2:
        return False
    dx = abs(x - 512) - (x2 - x1) / 2 + r
    dy = abs(y - 512) - (y2 - y1) / 2 + r
    if dx <= 0 and dy <= 0:
        return True
    if dx < 0:
        dx = 0
    if dy < 0:
        dy = 0
    return dx * dx + dy * dy <= r * r


def in_glyph(x, y):
    if x < 246 or x > 782 or y < 356 or y > 668:
        return False
    for x1, y1, x2, y2 in X_RECTS:
        if x1 <= x <= x2 and y1 <= y <= y2:
            return True
    for quad in X_QUADS:
        n = 0
        m = len(quad)
        for i in range(m):
            (ax, ay), (bx, by) = quad[i], quad[(i + 1) % m]
            if (ay > y) != (by > y):
                xi = ax + (y - ay) * (bx - ax) / (by - ay)
                if xi > x:
                    n += 1
        if n % 2 == 1:
            return True
    return False


def render(size, top, bottom, glyph):
    """The icon as straight-RGBA bytes, box-filtered over a supersampled grid."""
    s = 8 if size <= 32 else (6 if size <= 64 else (4 if size <= 256 else 3))
    n = s * s
    scale = 1024 / size
    out = bytearray(size * size * 4)
    # Precompute the x coordinates of every subsample column.
    xs = []
    for px in range(size):
        xs.append(tuple((px + (i + 0.5) / s) * scale for i in range(s)))
    for py in range(size):
        for px in range(size):
            at = (py * size + px) * 4
            rsum = gsum = bsum = asum = 0
            for y in ((py + (i + 0.5) / s) * scale for i in range(s)):
                if not (100 <= y <= 924):
                    continue
                t = (y - 100) / 824
                tr = top[0] + (bottom[0] - top[0]) * t
                tg = top[1] + (bottom[1] - top[1]) * t
                tb = top[2] + (bottom[2] - top[2]) * t
                for x in xs[px]:
                    if in_glyph(x, y):
                        rsum += glyph[0]; gsum += glyph[1]; bsum += glyph[2]; asum += 255
                    elif in_tile(x, y):
                        rsum += tr; gsum += tg; bsum += tb; asum += 255
            if asum:
                # Un-premultiply the box filter so edges keep their colour.
                k = asum / 255
                out[at] = int(rsum / k + 0.5)
                out[at + 1] = int(gsum / k + 0.5)
                out[at + 2] = int(bsum / k + 0.5)
                out[at + 3] = int(asum / n + 0.5)
    return bytes(out)


def png_bytes(size, rgba):
    """A complete PNG file (what .ico entries must hold)."""
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    stride = size * 4
    raw = b"".join(b"\x00" + rgba[y * stride:(y + 1) * stride] for y in range(size))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


def write_png(path, size, rgba):
    path.write_bytes(png_bytes(size, rgba))


def write_ico(path, pngs):
    """One .ico holding PNG images, packed the way scripts/make-icons.sh packs xreveal.ico."""
    sizes = [s for s, _ in pngs]
    header = struct.pack("<HHH", 0, 1, len(pngs))
    offset = 6 + 16 * len(pngs)
    entries, data = b"", b""
    for size, png in pngs:
        side = 0 if size >= 256 else size  # 0 means 256 in an .ico directory entry
        entries += struct.pack("<BBBBHHII", side, side, 0, 0, 1, 32, len(png), offset + len(data))
        data += png
    path.write_bytes(header + entries + data)


def write_svg(path, top, bottom, glyph):
    colours = lambda c: "#%02x%02x%02x" % (c[0], c[1], c[2])
    path.write_text(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024">\n'
        f"  <!-- The {path.stem.split('-')[1]} accent icon (#305): today's recipe (#301), generated by\n"
        f"       scripts/make-accent-icons.py. The violet original is assets/icon/xreveal.svg. -->\n"
        f"  <defs>\n"
        f'    <linearGradient id="tile" x1="0" y1="0" x2="0" y2="1">\n'
        f'      <stop offset="0" stop-color="{colours(top)}"/>\n'
        f'      <stop offset="1" stop-color="{colours(bottom)}"/>\n'
        f"    </linearGradient>\n"
        f"  </defs>\n"
        f'  <rect x="100" y="100" width="824" height="824" rx="185" fill="url(#tile)"/>\n'
        f'  <g fill="{colours(glyph)}">\n'
        f'    <polygon points="246,356 336,356 512,668 422,668"/>\n'
        f'    <polygon points="422,356 512,356 336,668 246,668"/>\n'
        f'    <rect x="572" y="356" width="88" height="312"/>\n'
        f'    <rect x="572" y="584" width="210" height="84"/>\n'
        f"  </g>\n"
        f"</svg>\n"
    )


def main():
    out = ROOT / "assets" / "icons"
    out.mkdir(parents=True, exist_ok=True)
    svg_dir = ROOT / "assets" / "icon"
    ico_sizes = (16, 24, 32, 48, 64, 128, 256)

    for accent, swatch in SWATCHES.items():
        top, bottom, glyph = recipe(swatch)
        write_svg(svg_dir / f"xreveal-{accent}.svg", top, bottom, glyph)
        pngs = []
        for size in ico_sizes:
            pngs.append((size, png_bytes(size, render(size, top, bottom, glyph))))
            print(f"{accent}: {size}px done")
        write_ico(out / f"{accent}.ico", pngs)
        write_png(out / f"{accent}.png", 512, render(512, top, bottom, glyph))
        print(f"{accent}: wrote {out / (accent + '.ico')} and {out / (accent + '.png')}")

    # The violet runtime image, with today's exact colours (the shipped .icns/.ico stay the
    # committed originals, so violet remains byte-identical).
    violet = (rgb(VIOLET["top"]), rgb(VIOLET["bottom"]), rgb(VIOLET["glyph"]))
    write_png(out / "violet.png", 512, render(512, *violet))
    print(f"violet: wrote {out / 'violet.png'}")


if __name__ == "__main__":
    sys.exit(main())

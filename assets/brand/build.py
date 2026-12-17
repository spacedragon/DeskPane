#!/usr/bin/env python3
"""Regenerate every DeskPane icon from one geometry. macOS only.

    python3 assets/brand/build.py

Uses swiftc (SVG rendering) and iconutil (icns); no third-party packages.
"""
import math, pathlib, shutil, struct, subprocess, tempfile

HERE = pathlib.Path(__file__).resolve().parent
BLUE, WHITE, GREY = "#2563EB", "#FFFFFF", "#71717A"
ACTIVE, WARNING = "#22C55E", "#F59E0B"
n = lambda v: f"{v:.2f}".rstrip("0").rstrip(".")


def screen(x, y, w, h, r):
    """A screen with a round right side: the letter D."""
    R, cx = h / 2, x + w - h / 2
    return (f"M{n(x+r)} {n(y)}H{n(cx)}A{n(R)} {n(R)} 0 0 1 {n(cx)} {n(y+h)}H{n(x+r)}"
            f"A{n(r)} {n(r)} 0 0 1 {n(x)} {n(y+h-r)}V{n(y+r)}A{n(r)} {n(r)} 0 0 1 {n(x+r)} {n(y)}Z")


def pointer(x, y, s):
    """Pointer with rounded tips; (x, y) is its top-left tip."""
    pts = [(0, 0), (16, 5.9), (9, 9), (5.9, 16)]
    out = []
    for i, p in enumerate(pts):
        a, b = pts[i - 1], pts[(i + 1) % 4]
        if i == 2:  # inner notch stays sharp
            out.append(f"{'L' if out else 'M'}{n(x+p[0]*s)} {n(y+p[1]*s)}")
            continue
        q = []
        for o in (a, b):
            d = math.dist(p, o)
            t = 1.5 / d
            q.append((x + (p[0] + (o[0] - p[0]) * t) * s, y + (p[1] + (o[1] - p[1]) * t) * s))
        out.append(f"{'L' if out else 'M'}{n(q[0][0])} {n(q[0][1])}Q{n(x+p[0]*s)} {n(y+p[1]*s)} {n(q[1][0])} {n(q[1][1])}")
    return "".join(out) + "Z"


def mark(x, y, w, h, r, px, py, s, fill):
    return f'<path fill-rule="evenodd" fill="{fill}" d="{screen(x, y, w, h, r)}{pointer(px, py, s)}"/>'


def svg(body, box="0 0 1024 1024", title="DeskPane"):
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{box}" width="{box.split()[2]}" '
            f'height="{box.split()[3]}"><title>{title}</title>{body}</svg>\n')


LARGE = mark(274, 254, 492, 516, 60, 400, 410, 14.6, WHITE)
SMALL = mark(212, 192, 620, 640, 72, 360, 372, 20, WHITE)


def tile(inset, radius, ground, glyph):
    side = 1024 - 2 * inset
    return f'<rect x="{inset}" y="{inset}" width="{side}" height="{side}" rx="{radius}" fill="{ground}"/>{glyph}'


def badge(color):
    return (f'<circle cx="772" cy="772" r="228" fill="{WHITE}"/>'
            f'<circle cx="772" cy="772" r="172" fill="{color}"/>')


SVGS = {
    "deskpane-mark.svg": svg(mark(1, 0, 24, 26, 3, 6.6, 7.1, 0.77, BLUE), "0 0 26 26"),
    "deskpane-mark-mono.svg": svg(mark(1, 0, 24, 26, 3, 6.6, 7.1, 0.77, "currentColor"), "0 0 26 26"),
    "deskpane-icon-macos.svg": svg(tile(100, 186, BLUE, LARGE)),
    "deskpane-icon-windows.svg": svg(tile(0, 208, BLUE, SMALL)),
    "tray-idle.svg": svg(tile(0, 208, BLUE, SMALL), title="DeskPane"),
    "tray-active.svg": svg(tile(0, 208, BLUE, SMALL) + badge(ACTIVE), title="DeskPane controlled"),
    "tray-paused.svg": svg(tile(0, 208, GREY, SMALL), title="DeskPane paused"),
    "tray-warning.svg": svg(tile(0, 208, BLUE, SMALL) + badge(WARNING), title="DeskPane warning"),
}


def main():
    for name, text in SVGS.items():
        (HERE / name).write_text(text, encoding="utf-8")
    with tempfile.TemporaryDirectory() as tmp:
        tmp = pathlib.Path(tmp)
        tool = tmp / "render"
        subprocess.run(["swiftc", "-O", HERE / "render.swift", "-o", tool], check=True)

        def png(source, size):
            out = tmp / f"{source}-{size}.png"
            subprocess.run([tool, HERE / source, out, str(size)], check=True)
            return out

        iconset = tmp / "DeskPane.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                suffix = "@2x" if scale == 2 else ""
                shutil.copy(png("deskpane-icon-macos.svg", size * scale),
                            iconset / f"icon_{size}x{size}{suffix}.png")
        subprocess.run(["iconutil", "-c", "icns", iconset, "-o", HERE / "DeskPane.icns"], check=True)
        shutil.copy(png("deskpane-icon-macos.svg", 1024), HERE / "DeskPane-1024.png")

        def ico(source, target, sizes):
            blobs = [png(source, s).read_bytes() for s in sizes]
            data, offset = struct.pack("<HHH", 0, 1, len(sizes)), 6 + 16 * len(sizes)
            for s, blob in zip(sizes, blobs):
                data += struct.pack("<BBBBHHII", s % 256, s % 256, 0, 0, 1, 32, len(blob), offset)
                offset += len(blob)
            (HERE / target).write_bytes(data + b"".join(blobs))

        ico("deskpane-icon-windows.svg", "DeskPane.ico", (16, 20, 24, 32, 40, 48, 64, 128, 256))
        for state in ("idle", "active", "paused", "warning"):
            ico(f"tray-{state}.svg", f"tray-{state}.ico", (16, 20, 24, 32, 40, 48))


if __name__ == "__main__":
    main()

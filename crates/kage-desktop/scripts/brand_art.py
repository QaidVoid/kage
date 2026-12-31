#!/usr/bin/env python3
"""Regenerate every piece of the kage brand art with ImageMagick and FFmpeg.

The mark is a nekomata, a shadow cat with two tails that end in lantern
flames. The full cat serves from 32 pixels up. Smaller places get the head
between the two flames. Pass a directory to write there instead of the
repository.
"""

import math
from pathlib import Path
import struct
import subprocess
import sys
import tempfile

ROOT = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parents[3]
DESKTOP = ROOT / "crates" / "kage-desktop"
BRAND = DESKTOP / "assets" / "brand"
HICOLOR = DESKTOP / "assets" / "icons" / "hicolor"
PUBLIC = ROOT / "docs" / "public"

LANTERN, FUR, FUR_TOP, PAW, UNDER = "#f2a65a", "#231e2e", "#3d3550", "#352e46", "#17131f"
TILE = "#0f0e13"
WORKING_FRAMES, WORKING_FPS = 24, 12

HEAD = (
    "M150 196 C146 172 146 128 154 92 C157 78 170 76 180 86 L226 134 C246 130 266 130 286 134"
    " L332 86 C342 76 355 78 358 92 C366 128 366 172 362 196 C372 214 376 232 374 250"
    " C370 296 324 318 256 318 C188 318 142 296 138 250 C136 232 140 214 150 196Z"
)
CHEEK = "M138 250 C136 232 140 214 150 196 C146 172 146 128 154 92 C157 78 170 76 180 86"
EAR = "M168 112 C164 134 163 154 165 172 C176 158 190 148 206 142Z"
NOSE = "M244 268 L268 268 C268 276 261 281 256 281 C251 281 244 276 244 268Z"
BODY = (
    "M206 300 C186 334 172 372 170 412 C169 436 180 446 204 446 L308 446"
    " C332 446 343 436 342 412 C340 372 326 334 306 300Z"
)
CHIN = "M210 298 C226 326 286 326 302 298 L306 306 C290 344 222 344 206 306Z"
FOOT = "M206 446 C200 420 214 408 230 408 C246 408 256 420 252 446Z"
TAIL = (
    "M206 446 C120 462 58 432 46 360 C36 300 72 262 62 200 C64 190 88 188 94 198"
    " C108 262 72 300 82 352 C94 400 138 420 196 410Z"
)
TAIL_LIT = "M94 200 C108 262 72 300 82 352"
SHORT_TAIL = (
    "M214 330 C130 352 70 330 58 270 C54 246 60 224 62 200 C64 190 88 188 94 198"
    " C94 226 90 244 96 262 C106 292 144 304 196 290Z"
)
SHORT_TAIL_LIT = "M94 200 C94 226 90 244 96 262"
FLAME = (
    "M78 204 C44 202 34 174 48 148 C56 132 70 122 72 92 C94 110 98 128 104 144"
    " C118 172 110 202 78 204Z"
)
CORE = "M78 196 C60 194 56 178 64 164 C70 154 76 148 78 132 C90 146 98 160 98 174 C98 188 90 196 78 196Z"
MIRROR = 'transform="translate(512 0) scale(-1 1)"'


def both(art):
    return f"{art}<g {MIRROR}>{art}</g>"


def stops(*pairs):
    return "".join(
        f'<stop offset="{at}" stop-color="{color}" stop-opacity="{alpha}"/>'
        for at, color, alpha in pairs
    )


def gradients():
    def linear(name, x1, y1, x2, y2, *pairs):
        return (
            f'<linearGradient id="{name}" x1="{x1}" y1="{y1}" x2="{x2}" y2="{y2}"'
            f' gradientUnits="userSpaceOnUse">{stops(*pairs)}</linearGradient>'
        )

    return "<defs>" + "".join([
        linear("flame", 0, 92, 0, 204, (0, "#ffe9c8", 1), (0.4, "#f5ab58", 1), (1, "#c2692a", 1)),
        linear("eye", 0, 184, 0, 266, (0, "#ffd9a0", 1), (0.45, LANTERN, 1), (1, "#cf6d2b", 1)),
        linear("fur", 0, 80, 0, 400, (0, FUR_TOP, 1), (0.5, FUR, 1), (1, FUR, 1)),
        linear("cheek", 128, 0, 196, 0, (0, LANTERN, 1), (1, LANTERN, 0)),
        linear("tail", 0, 200, 0, 380, (0, LANTERN, 1), (1, LANTERN, 0)),
        '<radialGradient id="glow" cx="78" cy="160" r="190" gradientUnits="userSpaceOnUse">'
        + stops((0, LANTERN, 0.5), (0.5, "#c2692a", 0.17), (1, TILE, 0))
        + "</radialGradient>",
    ]) + "</defs>"


def lit(path, paint, width):
    return (
        f'<path d="{path}" fill="none" stroke="url(#{paint})" stroke-width="{width}"'
        ' stroke-linecap="round"/>'
    )


def fire(turn=""):
    return (
        f'<g {turn}><path d="{FLAME}" fill="url(#flame)"/>'
        f'<path d="{CORE}" fill="#ffe9c8" fill-opacity="0.85"/></g>'
    )


def head(eyes, edge):
    return (
        f'<path d="{HEAD}" fill="url(#fur)"/>'
        + both(lit(CHEEK, "cheek", edge) + f'<path d="{EAR}" fill="#6b4538"/>')
        + f'<path d="{NOSE}" fill="#9a6455"/>'
        + eyes
    )


def open_eyes(width, height):
    left, top = 197 - width / 2, 228 - height / 2
    shine = "".join(
        f'<circle cx="{x + width * 0.2:.1f}" cy="{top + width * 0.42:.1f}" r="{width * 0.19:.1f}"'
        ' fill="#fff4e0"/>'
        for x in (197, 315)
    )
    return both(
        f'<rect x="{left}" y="{top}" width="{width}" height="{height}" rx="{width / 2}"'
        ' fill="url(#eye)"/>'
    ) + shine


def full_cat():
    return (
        both(f'<path d="{TAIL}" fill="{FUR}"/>' + lit(TAIL_LIT, "tail", 6))
        + f'<path d="{BODY}" fill="{FUR}"/><path d="{CHIN}" fill="{UNDER}"/>'
        + both(f'<path d="{FOOT}" fill="{PAW}"/>')
        + head(open_eyes(42, 72), 7)
        + both(fire())
    )


def head_cat(eyes=None, turns=("", "")):
    grown = 'transform="translate(256 200) scale(1.16) translate(-256 -200)"'
    tails = both(f'<path d="{SHORT_TAIL}" fill="{FUR}"/>' + lit(SHORT_TAIL_LIT, "tail", 9))
    return (
        tails
        + f"<g {grown}>{head(eyes or open_eyes(54, 82), 10)}</g>"
        + fire(turns[0])
        + f"<g {MIRROR}>{fire(turns[1])}</g>"
    )


def document(box, art, size=""):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{box}"{size} role="img"'
        f' aria-label="kage">{gradients()}{art}</svg>\n'
    )


FULL_BOX = "12 42.5 488 463.6"
HEAD_BOX = "16 -18 480 456"


def tile(art, box=512, corner=112):
    shape = f'<rect width="{box}" height="{box}" rx="{corner}"'
    return document(
        f"0 0 {box} {box}",
        f'<clipPath id="tile">{shape}/></clipPath><g clip-path="url(#tile)">{shape} fill="{TILE}"/>'
        + both(f'<rect width="{box}" height="{box}" fill="url(#glow)"/>')
        + f"{art}</g>",
    )


def raster(svg, target, size, work):
    source = work / "source.svg"
    source.write_text(svg)
    subprocess.run(
        ["magick", "-background", "none", "-density", str(96 * max(1, 4 * size / 512)),
         f"RSVG:{source}", "-resize", f"{size}x{size}", "-strip", f"PNG32:{target}"],
        check=True,
    )


def windows_icon(pngs, target):
    """Pack the images as PNG entries, which Windows reads since Vista."""
    images = [(int(png.parts[-3].split("x")[0]), png.read_bytes()) for png in pngs]
    offset = 6 + 16 * len(images)
    header, body = struct.pack("<HHH", 0, 1, len(images)), b""
    for size, data in images:
        header += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
        body += data
    target.write_bytes(header + body)


def working(work):
    """The head at work: narrowed eyes that follow a line, and living flames."""
    for index in range(WORKING_FRAMES):
        at = math.tau * index / WORKING_FRAMES
        look = 15 * max(-1, min(1, -1.7 * math.cos(at)))
        eyes = "".join(
            f'<path d="M{x - 27} 216 L{x + 27} 216 L{x + 27} 236 Q{x + 27} 262 {x} 262'
            f' Q{x - 27} 262 {x - 27} 236 Z" fill="{LANTERN}"/>'
            for x in (197 + look, 315 + look)
        )
        turns = [
            f'transform="translate(78 204) rotate({7 * math.sin(2 * at + lag):.2f})'
            f' scale({1 - 0.06 * math.sin(3 * at + lag):.3f} {1 + 0.13 * math.sin(3 * at + lag):.3f})'
            ' translate(-78 -204)"'
            for lag in (0, 2)
        ]
        frame = work / "frame.svg"
        frame.write_text(document(HEAD_BOX, head_cat(eyes, turns), ' width="88" height="84"'))
        subprocess.run(
            ["magick", "-background", "none", f"RSVG:{frame}",
             f"PNG32:{work / f'frame-{index:03}.png'}"],
            check=True,
        )
    subprocess.run(
        ["ffmpeg", "-loglevel", "error", "-y", "-framerate", str(WORKING_FPS),
         "-i", str(work / "frame-%03d.png"), "-plays", "0", "-f", "apng",
         str(BRAND / "kage-mark-working.png")],
        check=True,
    )


def main():
    for folder in (BRAND, PUBLIC, DESKTOP / "web"):
        folder.mkdir(parents=True, exist_ok=True)
    mark, small = document(FULL_BOX, full_cat()), document(HEAD_BOX, head_cat())
    icon = tile(f'<g transform="translate(256 262) scale(0.92) translate(-256 -262)">{full_cat()}</g>')
    small_icon = tile(f'<g transform="translate(256 256) scale(0.96) translate(-256 -206)">{head_cat()}</g>')
    (BRAND / "kage-mark.svg").write_text(mark)
    (BRAND / "kage-head.svg").write_text(small)
    (BRAND / "kage-icon.svg").write_text(icon)
    (PUBLIC / "kage-mark.svg").write_text(mark)
    (PUBLIC / "kage-head.svg").write_text(small)
    for favicon in (PUBLIC / "favicon.svg", DESKTOP / "web" / "favicon.svg"):
        favicon.write_text(small_icon)
    with tempfile.TemporaryDirectory(dir=BRAND) as directory:
        work = Path(directory)
        raster(icon, BRAND / "kage-icon.png", 1024, work)
        ladder = []
        for size in (16, 32, 48, 64, 128, 256, 512):
            target = HICOLOR / f"{size}x{size}" / "apps" / "kage.png"
            target.parent.mkdir(parents=True, exist_ok=True)
            raster(small_icon if size < 32 else icon, target, size, work)
            ladder.append(target)
        windows_icon(ladder[:-1], DESKTOP / "assets" / "kage.ico")
        working(work)


if __name__ == "__main__":
    main()

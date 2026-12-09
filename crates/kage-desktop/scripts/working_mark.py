#!/usr/bin/env python3
"""Regenerate the shared working mark with ImageMagick and FFmpeg."""

import math
from pathlib import Path
import subprocess
import tempfile
from xml.etree import ElementTree as xml

BRAND = Path(__file__).resolve().parents[1] / "assets" / "brand"
TARGET = BRAND.parents[3] / "target"
SVG = "http://www.w3.org/2000/svg"
FRAMES = 66
FPS = 30


def tag(name):
    return f"{{{SVG}}}{name}"


def main():
    xml.register_namespace("", SVG)
    art = xml.parse(BRAND / "kage-mark-shadow.svg").getroot()
    art.attrib.update(viewBox="-20 -14 280 268", width="88", height="84")
    gradient = art.find(f".//{tag('linearGradient')}")
    gradient[0].set("offset", "0.5")
    art.find(tag("g")).set("stroke-width", "56")
    for child in list(art)[3:]:
        art.remove(child)
    for eye in (
        "M70 138 L100 150 L100 162 Q100 176 85 176 Q70 176 70 162 Z",
        "M186 138 L156 150 L156 162 Q156 176 171 176 Q186 176 186 162 Z",
    ):
        xml.SubElement(art, tag("path"), {
            "d": eye, "fill": "#f2a65a", "stroke": "#f2a65a",
            "stroke-width": "8", "stroke-linejoin": "round",
        })
    TARGET.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=TARGET) as directory:
        work = Path(directory)
        for index in range(FRAMES):
            angle = math.tau * (index / FRAMES - 0.25)
            dx, dy = 130 * math.cos(angle), 130 * math.sin(angle)
            gradient.attrib.update(x1=f"{128-dx:.1f}", y1=f"{132-dy:.1f}",
                                   x2=f"{128+dx:.1f}", y2=f"{132+dy:.1f}")
            svg = work / "frame.svg"
            xml.ElementTree(art).write(svg)
            subprocess.run(["magick", "-background", "none", f"RSVG:{svg}",
                            f"PNG32:{work / f'frame-{index:03}.png'}"], check=True)
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-framerate", str(FPS),
                        "-i", str(work / "frame-%03d.png"), "-plays", "0",
                        "-f", "apng", str(BRAND / "kage-mark-working.png")], check=True)


if __name__ == "__main__":
    main()

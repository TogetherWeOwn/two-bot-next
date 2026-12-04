#!/usr/bin/env python3
"""Rebuild the checked-in emoji assets with FFmpeg (librsvg) and Pillow."""

import io
from pathlib import Path
import subprocess
from tempfile import NamedTemporaryFile

from PIL import Image

from provision_music_emojis import ANIMATED, ASSETS

DIRECTORY = Path(__file__).resolve().parents[1] / "assets" / "music-emojis"


def raster(definitions, glyph):
    svg = ('<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 24 24">'
           f'<defs>{definitions}</defs><use href="#{glyph}" stroke-linecap="round"'
           ' stroke-linejoin="round"/></svg>')
    with NamedTemporaryFile(suffix=".svg") as source:
        source.write(svg.encode("utf-8"))
        source.flush()
        result = subprocess.run(
            ["ffmpeg", "-v", "error", "-i", source.name, "-frames:v", "1",
             "-f", "image2pipe", "-c:v", "png", "pipe:1"],
            stdout=subprocess.PIPE, check=True,
        )
    with Image.open(io.BytesIO(result.stdout)) as image:
        return image.convert("RGBA")


def gif_frame(image):
    # Reserve one palette index for transparency. GIF stores one bit of alpha.
    indexed = image.convert("RGB").quantize(colors=255, dither=Image.Dither.NONE)
    transparent = image.getchannel("A").point(lambda alpha: 255 if alpha < 128 else 0)
    indexed.paste(255, mask=transparent)
    return indexed


def main():
    source = (DIRECTORY / "stencils.svg").read_text(encoding="utf-8")
    definitions = source.split("<defs>", 1)[1].split("</defs>", 1)[0]
    for name in ASSETS:
        if name != ANIMATED:
            raster(definitions, name).save(DIRECTORY / f"{name}.png", optimize=True)
    frames = [
        gif_frame(raster(definitions.replace('href="#pose_0"', f'href="#pose_{pose}"'), "nt_playing_still"))
        for pose in range(8)
    ]
    frames[0].save(DIRECTORY / f"{ANIMATED}.gif", save_all=True, append_images=frames[1:],
                   duration=160, loop=0, disposal=2, transparency=255, optimize=False)


if __name__ == "__main__":
    main()

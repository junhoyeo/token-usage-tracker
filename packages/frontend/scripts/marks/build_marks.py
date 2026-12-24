"""Build src/lib/mosaic/marks.generated.json: the shape and the brand colours of every mark.

The home page and /capital draw model and company marks as mosaics, and funding rounds as bars in the
company's colour (src/lib/mosaic/marks.ts). The server has no image decoder, so both are sampled here
from the images the site already shows.

Shape: the opaque part of an SVG mark, or what stands out from the flat background of a company
picture. It is cropped to its bounds and centred in a 96 x 96 bitmap of 1 bit per pixel, so all marks
fill it equally. A mark with several colours has one more bitmap per colour.

Colours: the strong hues of the image, strongest first, brightened when they are too dark for a black
page. A black and white mark, such as xAI's, has none.

Run it again after adding or replacing an image in public/assets/v2/models or public/assets/v2/orgs.

Usage (from packages/frontend):
  uv run --with pillow==13.0.0 --with resvg-py==0.5.0 python scripts/marks/build_marks.py
"""
import base64
import colorsys
import io
import json
from pathlib import Path

import resvg_py
from PIL import Image, ImageChops, ImageColor

SIZE = 96
FRONTEND = Path(__file__).resolve().parents[2]
PUBLIC = FRONTEND / "public"
OUT = FRONTEND / "src" / "lib" / "mosaic" / "marks.generated.json"

# Brands whose own image is black and white, by the image that carries the mark.
COLORS = {
    "openai": ["#10b981"],  # GPT in this product's charts and terminal UI (profile/modelColors.ts)
    "anthropic": ["#d97757"],  # the colour of its Claude mark
}
HUES = 24
MIN_VALUE = 0.65
# Hues closer than this are one colour.
MIN_HUE_STEP = 12 / 360


def draw_svg(svg: str) -> Image.Image:
    png = bytes(resvg_py.svg_to_bytes(svg_string=svg, width=768, height=768))
    return Image.open(io.BytesIO(png)).convert("RGBA")


def cut_out(picture: Image.Image) -> Image.Image:
    """The mark in a company picture: everything that differs from its corner in any channel."""
    picture = picture.convert("RGB")
    background = Image.new("RGB", picture.size, picture.getpixel((2, 2)))
    red, green, blue = ImageChops.difference(picture, background).split()
    mark = picture.convert("RGBA")
    mark.putalpha(ImageChops.lighter(ImageChops.lighter(red, green), blue))
    return mark


def hue_distance(a: float, b: float) -> float:
    return min(abs(a - b), 1 - abs(a - b))


def brand_colors(image: Image.Image) -> list[str]:
    """Up to four strong hues that differ clearly, strongest first."""
    small = image.convert("RGBA").resize((96, 96), Image.Resampling.BOX)
    hues = [[0.0, 0.0, 0.0, 0.0] for _ in range(HUES)]
    pixels = small.load()
    for x in range(small.width):
        for y in range(small.height):
            *rgb, alpha = (channel / 255 for channel in pixels[x, y])
            hue, saturation, value = colorsys.rgb_to_hsv(*rgb)
            if saturation < 0.35 or value < 0.25:
                continue
            weight = saturation * value * alpha
            entry = hues[int(hue * HUES + 0.5) % HUES]
            for i, amount in enumerate((1, *rgb)):
                entry[i] += amount * weight
    total = sum(entry[0] for entry in hues)
    if total < 0.02 * small.width * small.height:
        return []
    colors: list[tuple[float, float, float]] = []
    for weight, *rgb in sorted((entry for entry in hues if entry[0] > 0.12 * total), key=lambda entry: -entry[0]):
        color = colorsys.rgb_to_hsv(*(channel / weight for channel in rgb))
        if all(hue_distance(color[0], other[0]) > MIN_HUE_STEP for other in colors):
            colors.append(color)
    return [
        "#" + "".join(f"{round(channel * 255):02x}" for channel in colorsys.hsv_to_rgb(h, s, max(v, MIN_VALUE)))
        for h, s, v in colors[:4]
    ]


def fit(mark: Image.Image) -> Image.Image:
    """The mark cropped to its ink and centred in the bitmap. Its alpha is 0 or 255."""
    alpha = mark.getchannel("A")
    peak = alpha.getextrema()[1]
    ink = alpha.point(lambda value: 255 if value * 2 > peak else 0)
    box = ink.getbbox()
    width, height = box[2] - box[0], box[3] - box[1]
    scale = SIZE / max(width, height)
    size = (max(1, round(width * scale)), max(1, round(height * scale)))
    at = ((SIZE - size[0]) // 2, (SIZE - size[1]) // 2)
    square = Image.new("RGB", (SIZE, SIZE))
    square.paste(mark.convert("RGB").crop(box).resize(size, Image.Resampling.BOX), at)
    shape = Image.new("L", (SIZE, SIZE))
    shape.paste(ink.crop(box).resize(size, Image.Resampling.BOX), at)
    square.putalpha(shape.point(lambda value: 255 if value >= 128 else 0))
    return square


def color_layers(square: Image.Image, colors: list[str]) -> list[Image.Image]:
    """One bitmap per colour: the pixels of the mark whose hue is closest to it."""
    hues = [colorsys.rgb_to_hsv(*(channel / 255 for channel in ImageColor.getrgb(color)))[0] for color in colors]
    layers = [Image.new("1", square.size) for _ in colors]
    pixels = square.load()
    for x in range(SIZE):
        for y in range(SIZE):
            *rgb, alpha = pixels[x, y]
            if alpha:
                hue = colorsys.rgb_to_hsv(*(channel / 255 for channel in rgb))[0]
                closest = min(range(len(hues)), key=lambda i: hue_distance(hue, hues[i]))
                layers[closest].putpixel((x, y), 1)
    return layers


def encode(bitmap: Image.Image) -> str:
    return base64.b64encode(bitmap.convert("1").tobytes()).decode()


def main() -> None:
    models = [(path, draw_svg(path.read_text())) for path in sorted(PUBLIC.glob("assets/v2/models/*.svg"))]
    orgs = [(path, Image.open(path)) for path in sorted(PUBLIC.glob("assets/v2/orgs/*.webp"))]
    marks: dict[str, dict[str, object]] = {}
    for path, image in [*models, *orgs]:
        square = fit(cut_out(image) if path.suffix == ".webp" else image)
        colors = COLORS.get(path.stem) or brand_colors(image)
        mark: dict[str, object] = {"colors": colors, "shape": encode(square.getchannel("A"))}
        if len(colors) > 1:
            mark["layers"] = [encode(layer) for layer in color_layers(square, colors)]
        marks[f"/{path.relative_to(PUBLIC).as_posix()}"] = mark
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(json.dumps(marks, indent=2) + "\n")
    print(f"{OUT.name}: {len(marks)} marks, {OUT.stat().st_size:,} bytes")


if __name__ == "__main__":
    main()

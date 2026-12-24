"""Build the web fonts in src/app/fonts from the upstream Cal Sans variable font.

Source: https://github.com/calcom/sans, fonts/calsans-cossui/CalSansVF.ttf (SIL OFL 1.1). This is
the product cut: no stylistic sets, and the optical size axis peaks at 32 px.

What changes from upstream:
- SHRP and YTAS are fixed at their defaults and GEOM is cut to 25..50. The site uses 25 (UI text)
  and 50 (headlines). opsz (8..32) and wght (400..700) stay whole.
- "I" loses two contours that are hidden inside its stem (see drop_hidden_serifs).
- The glyphs are split in two files. The Latin file is preloaded. A browser only downloads the
  extended file for text that needs it, such as a Polish or Vietnamese name.

Usage (from packages/frontend):
  uv run --with 'fonttools[woff]==4.62.1' python scripts/fonts/build_cal_sans.py

The output is reproducible: the same commit gives the same bytes.
"""
import hashlib
import urllib.request
from io import BytesIO
from itertools import product
from pathlib import Path

from fontTools import subset
from fontTools.pens.recordingPen import DecomposingRecordingPen
from fontTools.ttLib import TTFont
from fontTools.ttLib.tables._g_l_y_f import GlyphCoordinates
from fontTools.varLib import instancer

COMMIT = "cc23b13301b221fbd1b94eb17ae4eb7272d88c51"  # v2.020
BASE = f"https://raw.githubusercontent.com/calcom/sans/{COMMIT}"
FONT_SHA256 = "53f62e00f6007c1596e15b3a02b07efc8e4c6857b0677d95c62d6bf2e15179df"
OUT = Path(__file__).resolve().parents[2] / "src" / "app" / "fonts"

# Basic Latin and Latin-1, typographic punctuation, currency, arrows and the math signs the UI uses.
LATIN = (
    "U+0020-007E,U+00A0-00FF,U+0131,U+0152-0153,U+02C6,U+02DA,U+02DC,U+2010-2015,U+2018-201E,"
    "U+2020-2022,U+2026,U+2030,U+2032-2033,U+2039-203A,U+2044,U+20A9,U+20AC,U+20BF,U+2116,U+2122,"
    "U+2190-2199,U+2212,U+2215,U+2248,U+2260,U+2264-2265,U+25CF,U+2713"
)
# Latin Extended, combining marks and Vietnamese. src/app/fonts/index.ts declares the same range.
LATIN_EXT = "U+0100-036F,U+1E00-1EFF"


def fetch(path: str) -> bytes:
    with urllib.request.urlopen(f"{BASE}/{path}") as response:
        return response.read()


def codepoints(ranges: str) -> set[int]:
    return set(subset.parse_unicodes(ranges.replace("U+", "")))


def drop_hidden_serifs(font: TTFont) -> None:
    """Keep only the stem of "I", and the accents of the letters that repeat its outline.

    Upstream draws "I" as a stem and two serifs, which show only at GEOM 0. From 25 up they sit a
    hair inside the stem, and browsers then draw both ends of the letter thicker than its middle.
    """
    axes = font["fvar"].axes
    corners = [dict(zip((axis.axisTag for axis in axes), at)) for at in product(*((a.minValue, a.maxValue) for a in axes))]
    for name in ("I", "Imacron", "Iogonek"):
        glyph = font["glyf"][name]
        stem, _, serifs = (end + 1 for end in glyph.endPtsOfContours[:3])
        for corner in corners:
            pen = DecomposingRecordingPen(font.getGlyphSet(location=corner))
            font.getGlyphSet(location=corner)[name].draw(pen)
            drawn = [point for _, args in pen.value for point in args]
            for axis in (0, 1):
                stem_values = [point[axis] for point in drawn[:stem]]
                serif_values = [point[axis] for point in drawn[stem:serifs]]
                if min(serif_values) < min(stem_values) or max(serif_values) > max(stem_values):
                    raise SystemExit(f"the serifs of {name} show at {corner}")

        glyph.coordinates = GlyphCoordinates(glyph.coordinates[:stem] + glyph.coordinates[serifs:])
        glyph.flags = glyph.flags[:stem] + glyph.flags[serifs:]
        glyph.endPtsOfContours = [stem - 1] + [end - (serifs - stem) for end in glyph.endPtsOfContours[3:]]
        glyph.numberOfContours = len(glyph.endPtsOfContours)
        for variation in font["gvar"].variations[name]:
            del variation.coordinates[stem:serifs]


def write_subset(source: bytes, characters: set[int], target: Path) -> None:
    options = subset.Options()
    options.layout_features = ["*"]
    options.flavor = "woff2"
    font = TTFont(BytesIO(source), recalcTimestamp=False)
    subsetter = subset.Subsetter(options)
    subsetter.populate(unicodes=characters)
    subsetter.subset(font)
    font.flavor = "woff2"
    font.save(target)
    print(f"{target.name}: {target.stat().st_size:,} bytes, {len(characters)} characters")


def main() -> None:
    data = fetch("fonts/calsans-cossui/CalSansVF.ttf")
    digest = hashlib.sha256(data).hexdigest()
    if digest != FONT_SHA256:
        raise SystemExit(f"unexpected upstream font: sha256 {digest}")

    upstream = TTFont(BytesIO(data), recalcTimestamp=False)
    font = instancer.instantiateVariableFont(upstream, {"SHRP": 0, "YTAS": 720, "GEOM": (25, 50)})
    drop_hidden_serifs(font)
    buffer = BytesIO()
    font.save(buffer)
    source = buffer.getvalue()

    available = set(font.getBestCmap())
    latin = codepoints(LATIN) & available
    extended = (codepoints(LATIN_EXT) & available) - latin

    OUT.mkdir(parents=True, exist_ok=True)
    write_subset(source, latin, OUT / "cal-sans-latin.woff2")
    write_subset(source, extended, OUT / "cal-sans-latin-ext.woff2")
    (OUT / "OFL.txt").write_bytes(fetch("OFL.txt"))


if __name__ == "__main__":
    main()

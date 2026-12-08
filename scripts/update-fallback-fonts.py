#!/usr/bin/env python3
"""Download and rebuild the embedded fallback fonts in src/render/fonts/.

The PNG renderer draws each cell with JetBrains Mono (or --font) and, for a
character it lacks, falls back along this chain (issue #19; see CLAUDE.md,
"Fallback fonts"):

  1. DejaVuSansMono-Fallback.ttf: every codepoint DejaVu Sans Mono has and
     JetBrains Mono lacks: geometric shapes (the ◐◓◑◒ spinner), arrows,
     dingbats, math, extra Latin/Greek/Cyrillic. Generated subset.
  2. DejaVuSans-Fallback.ttf: symbols (U+2000-U+2BFF) that neither font above
     has, Braille spinners (⠋⠙⠹) and ⟳ among them. Generated subset.
  3. NotoColorEmoji-COLRv1.ttf: Noto Color Emoji, vector color glyphs
     (COLRv1), embedded unmodified from a googlefonts/noto-emoji release.

Usage (needs fontTools: `pip install fonttools`; downloads from GitHub):

    python3 scripts/update-fallback-fonts.py            # the pinned versions
    python3 scripts/update-fallback-fonts.py --noto-emoji v2027-01-01-unicode19_0

Rerun after updating JetBrains Mono (the DejaVu subsets track what it lacks),
or to take a newer DejaVu or Noto Color Emoji release. Afterwards update the
pinned versions below and in CLAUDE.md, and the Noto Color Emoji sha256 this
prints into `embedded_files_match_their_releases` (src/render/fonts.rs).
"""

import argparse
import hashlib
import io
import shutil
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont

REPO = Path(__file__).resolve().parent.parent
FONTS = REPO / "src" / "render" / "fonts"
PRIMARY = FONTS / "JetBrainsMono-Regular.ttf"
SYMBOLS = range(0x2000, 0x2C00)

DEJAVU_VERSION = "2.37"
NOTO_EMOJI_TAG = "v2026-09-24-unicode18_0"


def fetch(url: str) -> bytes:
    print(f"fetching {url}")
    req = urllib.request.Request(url, headers={"User-Agent": "tu-font-update"})
    with urllib.request.urlopen(req) as resp:
        return resp.read()


def cmap(font: Path | TTFont) -> set[int]:
    return set((font if isinstance(font, TTFont) else TTFont(font)).getBestCmap())


def write_subset(src: Path, codepoints: set[int], dest: Path) -> None:
    opts = subset.Options()
    # ab_glyph ignores hinting and layout tables, and tu shapes nothing with
    # these fonts (only emoji, with the emoji font's own tables).
    opts.hinting = False
    opts.layout_features = []
    opts.drop_tables += ["GSUB", "GPOS", "GDEF", "kern", "FFTM"]
    opts.name_IDs = ["*"]  # keep copyright and license records
    opts.notdef_outline = True
    opts.glyph_names = False
    font = subset.load_font(str(src), opts)
    subsetter = subset.Subsetter(opts)
    subsetter.populate(unicodes=sorted(codepoints))
    subsetter.subset(font)
    # The subsetter keeps the cmap entry of every glyph it retains, including
    # glyphs kept only as components of requested ones (∼ inside ≄), which
    # would map codepoints the primary font already has. Map only what was
    # asked for; component glyphs stay, unmapped.
    for table in font["cmap"].tables:
        table.cmap = {u: g for u, g in table.cmap.items() if u in codepoints}
    subset.save_font(font, str(dest), opts)
    report(dest, f"{len(codepoints)} codepoints")


def report(path: Path, what: str) -> None:
    sha = hashlib.sha256(path.read_bytes()).hexdigest()
    print(f"  {path.relative_to(REPO)}: {what}, {path.stat().st_size} bytes, sha256 {sha}")


def update_dejavu(version: str, work: Path) -> None:
    tag = "version_" + version.replace(".", "_")
    name = f"dejavu-fonts-ttf-{version}"
    url = f"https://github.com/dejavu-fonts/dejavu-fonts/releases/download/{tag}/{name}.zip"
    with zipfile.ZipFile(io.BytesIO(fetch(url))) as z:
        for member in ["ttf/DejaVuSansMono.ttf", "ttf/DejaVuSans.ttf", "LICENSE"]:
            (work / Path(member).name).write_bytes(z.read(f"{name}/{member}"))
    mono_src, sans_src = work / "DejaVuSansMono.ttf", work / "DejaVuSans.ttf"
    primary = cmap(PRIMARY)
    mono = cmap(mono_src) - primary
    sans = {c for c in cmap(sans_src) - primary - mono if c in SYMBOLS}
    write_subset(mono_src, mono, FONTS / "DejaVuSansMono-Fallback.ttf")
    write_subset(sans_src, sans, FONTS / "DejaVuSans-Fallback.ttf")
    shutil.copy(work / "LICENSE", FONTS / "DejaVu-LICENSE.txt")
    report(FONTS / "DejaVu-LICENSE.txt", "license")


def update_noto_emoji(tag: str) -> None:
    # The COLRv1 build lives in 2D/fonts/ (it was fonts/ before 2025): if the
    # download 404s, look for Noto-COLRv1.ttf in that release's tree.
    base = f"https://raw.githubusercontent.com/googlefonts/noto-emoji/{tag}/2D/fonts"
    data = fetch(f"{base}/Noto-COLRv1.ttf")
    license_text = fetch(f"{base}/LICENSE")
    # Check the download before it replaces the embedded font.
    parsed = TTFont(io.BytesIO(data), lazy=True)
    if "COLR" not in parsed or parsed["COLR"].version != 1 or "GSUB" not in parsed:
        sys.exit(f"{tag}: Noto-COLRv1.ttf is not a COLRv1 font with GSUB (emoji sequences)")
    if b"Open Font License" not in license_text:
        sys.exit(f"{tag}: LICENSE is not the OFL")
    font = FONTS / "NotoColorEmoji-COLRv1.ttf"
    font.write_bytes(data)
    report(font, f"{len(cmap(parsed))} codepoints")
    (FONTS / "NotoColorEmoji-OFL.txt").write_bytes(license_text)
    report(FONTS / "NotoColorEmoji-OFL.txt", "license")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--dejavu", default=DEJAVU_VERSION, help="DejaVu release, e.g. 2.37")
    parser.add_argument(
        "--noto-emoji", default=NOTO_EMOJI_TAG, help="googlefonts/noto-emoji release tag"
    )
    parser.add_argument("--only", choices=["dejavu", "emoji"], help="update just one source")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        if args.only in (None, "dejavu"):
            update_dejavu(args.dejavu, Path(tmp))
        if args.only in (None, "emoji"):
            update_noto_emoji(args.noto_emoji)


if __name__ == "__main__":
    main()

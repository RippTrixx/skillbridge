#!/usr/bin/env python3
"""Render terminal output with 24-bit ANSI colors to a PNG, the way a dark
terminal shows it (used for assets/terminal.png).

    skillbridge init | tee ...   # captured on a real tty, e.g. with `script`
    python3 tools/ansi2png.py out.ans assets/terminal.png [--rows N]

Understands SGR 0, 1, 22, 38;2;r;g;b, 48;2;r;g;b, 39 and 49; other escapes are
skipped. `▀`/`▄`/`█` are drawn as exact half/full cells, other characters
with DejaVu Sans Mono. 9x18 px cells, 2-cell margin, background #0d0f14.
--rows keeps only the first N lines. Needs Pillow.
"""
import re
import sys

from PIL import Image, ImageDraw, ImageFont

CW, CH = 9, 18
BG = (13, 15, 20)
FG = (204, 208, 216)
FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"
SGR = re.compile(r"\x1b\[([0-9;]*)m")
OTHER = re.compile(r"\x1b(\[[0-9;?]*[A-Za-ln-z]|\][^\x07]*\x07|[()][A-Z0-9])")


def parse(text):
    """[(row, col, char, fg, bg, bold)]"""
    cells = []
    fg, bg, bold = None, None, False
    text = OTHER.sub("", text.replace("\r\n", "\n").replace("\r", ""))
    for row, line in enumerate(text.split("\n")):
        col, pos = 0, 0
        for m in list(SGR.finditer(line)) + [None]:
            end = m.start() if m else len(line)
            for ch in line[pos:end]:
                cells.append((row, col, ch, fg, bg, bold))
                col += 1
            if not m:
                break
            pos = m.end()
            codes = [int(c) if c else 0 for c in m.group(1).split(";")]
            i = 0
            while i < len(codes):
                c = codes[i]
                if c == 0:
                    fg, bg, bold = None, None, False
                elif c == 1:
                    bold = True
                elif c == 22:
                    bold = False
                elif c == 39:
                    fg = None
                elif c == 49:
                    bg = None
                elif c in (38, 48) and i + 4 < len(codes) and codes[i + 1] == 2:
                    rgb = tuple(codes[i + 2:i + 5])
                    if c == 38:
                        fg = rgb
                    else:
                        bg = rgb
                    i += 4
                i += 1
    return cells


def render(text, out, rows=None):
    cells = parse(text)
    if rows is not None:
        cells = [c for c in cells if c[0] < rows]
    while cells and cells[-1][2] == " ":
        cells.pop()
    nrows = max(c[0] for c in cells) + 1
    ncols = max(c[1] for c in cells) + 1
    img = Image.new("RGB", ((ncols + 4) * CW, (nrows + 4) * CH), BG)
    d = ImageDraw.Draw(img)
    font = ImageFont.truetype(FONT, 15)
    bold_font = ImageFont.truetype(FONT.replace("Mono.ttf", "Mono-Bold.ttf"), 15)
    ox, oy = 2 * CW, 2 * CH
    for row, col, ch, fg, bg, bold in cells:
        x, y = ox + col * CW, oy + row * CH
        if bg:
            d.rectangle([x, y, x + CW - 1, y + CH - 1], fill=bg)
        f = fg or FG
        if ch == "▀":
            d.rectangle([x, y, x + CW - 1, y + CH // 2 - 1], fill=f)
        elif ch == "▄":
            d.rectangle([x, y + CH // 2, x + CW - 1, y + CH - 1], fill=f)
        elif ch != " ":
            d.text((x, y), ch, font=bold_font if bold else font, fill=f)
    img.save(out)
    return img.size


if __name__ == "__main__":
    args = sys.argv[1:]
    rows = None
    if "--rows" in args:
        k = args.index("--rows")
        rows = int(args[k + 1])
        del args[k:k + 2]
    src, dst = args
    print(dst, render(open(src, encoding="utf-8", errors="replace").read(), dst, rows))

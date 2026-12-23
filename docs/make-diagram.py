#!/usr/bin/env python3
"""Generate docs/how-it-works.svg with Recursive embedded and every card sized from real ink bounds.

Usage: docs/make-diagram.py [OUT.svg]   (default: docs/how-it-works.svg next to this script)
       `just diagram` runs it. Needs uharfbuzz, fontTools and brotli (see CONTRIBUTING.md).

Edit the wording below and rerun this instead of moving text in the SVG manually, because manual
edits break the equal padding it measures. Text runs are shaped with HarfBuzz on the vendored
docs/fonts/recursive-latin.woff2 (SIL OFL 1.1, see docs/recursive-OFL.txt), ink bounds come from
the real glyph extents, and three subset static faces (sans 400, sans 600, mono 600) are embedded.

With the same uharfbuzz, fontTools and brotli versions a rerun gives the same bytes. To check the
result, open the SVG in a browser in light and dark mode.
"""
import base64
import io
import os
import sys

try:
    import uharfbuzz as hb
    from fontTools import subset
    from fontTools.ttLib import TTFont
    from fontTools.varLib import instancer
    import brotli  # fontTools needs it to read and write woff2
except ImportError as e:
    sys.exit(f"make-diagram.py needs the Python packages uharfbuzz, fonttools and brotli ({e}). Install them into a venv: "
             "python3 -m venv .venv && .venv/bin/pip install uharfbuzz fonttools brotli, then PATH=.venv/bin:$PATH just diagram")

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "fonts", "recursive-latin.woff2")
OUT = next((a for a in sys.argv[1:] if not a.startswith("--")), os.path.join(HERE, "how-it-works.svg"))

# Grove's sans is MONO 0, its mono MONO 1, both CASL 0 and upright. CRSV 0 keeps the
# single-storey a and g out (upright text draws the same at Grove's 0.5).
FIXED = {"CASL": 0, "CRSV": 0, "slnt": 0}
FACES = {  # name --> (css family, weight, MONO)
    "sans400": ("RC Recursive", 400, 0),
    "sans600": ("RC Recursive", 600, 0),
    "mono600": ("RC Recursive Mono", 600, 1),
}
# class --> (face, size)
STYLES = {
    "t": ("sans600", 15),  # card title
    "s": ("sans400", 13),  # subtitle, arrow labels, side note
    "b": ("sans400", 13),  # body
    "c": ("mono600", 13),  # every command, `rad carry` everywhere
    "k": ("sans600", 13),  # the outcome
}

src = TTFont(SRC, recalcTimestamp=False)
src.flavor = None
SRC_MODIFIED = src["head"].modified
_buf = io.BytesIO()
src.save(_buf)
hb_face = hb.Face(_buf.getvalue())
hb_fonts = {}
for name, (_, wght, mono) in FACES.items():
    f = hb.Font(hb_face)
    f.set_variations({**FIXED, "wght": wght, "MONO": mono})
    hb_fonts[name] = f
UPEM = src["head"].unitsPerEm
used = {name: set() for name in FACES}


def shape(text, cls):
    """Advance and ink box (x0, x1, top, bottom; y down, baseline 0) of a run at the origin."""
    face, size = STYLES[cls]
    used[face].update(text)
    font = hb_fonts[face]
    b = hb.Buffer()
    b.add_str(text)
    b.guess_segment_properties()
    hb.shape(font, b, {})
    k = size / UPEM
    x = 0
    ink = None
    for info, pos in zip(b.glyph_infos, b.glyph_positions):
        e = font.get_glyph_extents(info.codepoint)
        if e and e.width:
            gx0 = (x + pos.x_offset + e.x_bearing) * k
            gx1 = gx0 + e.width * k
            top = -(pos.y_offset + e.y_bearing) * k
            bot = top - e.height * k
            box = (gx0, gx1, top, bot)
            ink = box if ink is None else (min(ink[0], gx0), max(ink[1], gx1), min(ink[2], top), max(ink[3], bot))
        x += pos.x_advance
    return x * k, ink


def union(*bs):
    return (min(b[0] for b in bs), max(b[1] for b in bs), min(b[2] for b in bs), max(b[3] for b in bs))


def shifted(b, dx, dy):
    return (b[0] + dx, b[1] + dx, b[2] + dy, b[3] + dy)


def line(runs):
    """Lay runs on one line, a space apart. Returns (advance, ink, [(cls, text, dx)])."""
    x = 0
    ink = None
    placed = []
    for i, (cls, text) in enumerate(runs):
        if i:
            x += shape(" ", cls)[0]
        adv, b = shape(text, cls)
        placed.append((cls, text, x))
        b = shifted(b, x, 0)
        ink = b if ink is None else union(ink, b)
        x += adv
    return x, ink, placed


class Block:
    """Lines at given baseline offsets, with their union ink box relative to (0, first baseline)."""

    def __init__(self, items):
        self.items = []  # (dx, dy, placed)
        self.ink = None
        for dx, dy, runs in items:
            _, b, placed = line(runs)
            self.items.append((dx, dy, placed))
            b = shifted(b, dx, dy)
            self.ink = b if self.ink is None else union(self.ink, b)


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


P = 14  # padding to ink, every side of every card
LH = 19  # body line pitch
TITLE_GAP = 22  # title baseline to the next baseline

out = []
probe = {"cards": {}}


def emit_block(block, ox, oy):
    for dx, dy, placed in block.items:
        for cls, text, x in placed:
            out.append(f'<text class="{cls}" x="{ox + dx + x:.2f}" y="{oy + dy:.2f}">{esc(text)}</text>')


A = Block([
    (0, 0, [("t", "Grove"), ("s", "your carrier, in a phone or laptop browser")]),
    (0, TITLE_GAP, [("b", "You merge a patch, and Grove signs the Merge")]),
    (0, TITLE_GAP + LH, [("b", "with your Radicle CLI's private key.")]),
    (0, TITLE_GAP + 2 * LH, [("b", "Grove cannot advance the default branch without rad carry.")]),
])
B = Block([
    (0, 0, [("t", "Seed nodes")]),
    (0, TITLE_GAP, [("b", "replicate the Merge to the Radicle CLI's node,")]),
    (0, TITLE_GAP + LH, [("b", "and the new commits to the other nodes seeding the repo.")]),
])

# Your computer: a header line, two steps side by side joined by an arrow, and the side note
STEP_ARROW = 44  # room between the two steps for the arrow
s1 = Block([
    (0, 0, [("c", "rad carry")]),
    (0, LH, [("b", "checks the Merge")]),
    (0, 2 * LH, [("b", "against its rules")]),
])
s2 = Block([
    (0, 0, [("c", "git push rad")]),
    (0, LH, [("k", "the default branch advances")]),
])
head = Block([(0, 0, [("t", "Your computer"), ("s", "with the Radicle CLI's node")])])
note = Block([(0, 0, [("s", "Waiting or refused?"), ("c", "rad carry status"), ("s", "says why.")])])

STEPS_GAP = 26  # header baseline to the steps' first baseline
NOTE_GAP = 30  # last step baseline to the note baseline
s2_dx = s1.ink[1] - s2.ink[0] + STEP_ARROW
DY = {"s1": STEPS_GAP, "s2": STEPS_GAP, "note": STEPS_GAP + 2 * LH + NOTE_GAP}
C_parts = [(head, 0, 0), (s1, 0, DY["s1"]), (s2, s2_dx, DY["s2"]), (note, 0, DY["note"])]
C_ink = union(*[shifted(b.ink, dx, dy) for b, dx, dy in C_parts])


def card_size(ink):
    return ink[1] - ink[0] + 2 * P, ink[3] - ink[2] + 2 * P


wA, hA = card_size(A.ink)
wB, hB = card_size(B.ink)
wC, hC = card_size(C_ink)

M = 20  # canvas margin
GAP = 44  # vertical room between cards for an arrow and its label
W = round(max(wA, wB, wC) + 2 * M)
cx = W / 2


def place(ink, w, top):
    """Card corner centred on the canvas, and the text origin that puts the ink P inside."""
    x = cx - w / 2
    return (x, top), (x + P - ink[0], top + P - ink[2])


(axA, ayA), (oxA, oyA) = place(A.ink, wA, M)
(axB, ayB), (oxB, oyB) = place(B.ink, wB, ayA + hA + GAP)
(axC, ayC), (oxC, oyC) = place(C_ink, wC, ayB + hB + GAP)
H = round(ayC + hC + M)

LANE = 64  # in goes down left of centre, out goes up right of it
x_in = round(cx - LANE) + 0.75  # a 1.5 stroke centred on a pixel boundary + 0.75
x_out = round(cx + LANE) + 0.75
STROKE = 1.5
HEAD_L, HEAD_W = 8, 4.5


def label(text, x, y_mid, side):
    _, ink, placed = line([("s", text)])
    ty = y_mid - (ink[2] + ink[3]) / 2  # centre the label's ink on the gap
    tx = x - 9 - ink[1] if side == "left" else x + 9 - ink[0]
    for cls, t, dx in placed:
        out.append(f'<text class="{cls}" x="{tx + dx:.2f}" y="{ty:.2f}">{esc(t)}</text>')


def v_arrow(x, y_from, y_to, text, side):
    """A vertical arrow between card edges. The shaft starts on the outer side of the 1px border
    and the tip stops on it, so the arrow touches each card without crossing its border."""
    d = 1 if y_to > y_from else -1
    start = y_from + d * 0.5
    tip = y_to - d * 0.5
    base = tip - d * HEAD_L
    out.append(f'<path class="arrow" d="M{x} {start} V{base + d}"/>')
    out.append(f'<path class="head" d="M{x} {tip} L{x - HEAD_W} {base} L{x + HEAD_W} {base} Z"/>')
    label(text, x, (y_from + y_to) / 2, side)


def card(name, x, y, w, h):
    out.append(f'<rect class="card" x="{x:.2f}" y="{y:.2f}" width="{w:.2f}" height="{h:.2f}" rx="6"/>')
    probe["cards"][name] = [x, y, w, h]


card("grove", axA, ayA, wA, hA)
emit_block(A, oxA, oyA)
card("seeds", axB, ayB, wB, hB)
emit_block(B, oxB, oyB)
card("computer", axC, ayC, wC, hC)
for b, dx, dy in C_parts:
    emit_block(b, oxC + dx, oyC + dy)

# The arrow between the two steps, centred in its room on the commands' line
_cmd = shape("rad carry", "c")[1]
ay = round(oyC + DY["s1"] + (_cmd[2] + _cmd[3]) / 2) + 0.75
ax0 = oxC + s1.ink[1] + 10
ax1 = oxC + s2_dx + s2.ink[0] - 10
out.append(f'<path class="arrow" d="M{ax0:.2f} {ay} H{ax1 - HEAD_L + 1:.2f}"/>')
out.append(f'<path class="head" d="M{ax1:.2f} {ay} L{ax1 - HEAD_L:.2f} {ay - HEAD_W} L{ax1 - HEAD_L:.2f} {ay + HEAD_W} Z"/>')

v_arrow(x_in, ayA + hA, ayB, "signed Merge", "left")
v_arrow(x_in, ayB + hB, ayC, "fetched", "left")
v_arrow(x_out, ayC, ayB + hB, "announced", "right")

for nm, (x, y, w, h) in probe["cards"].items():
    for xa in ((x_in,) if nm == "grove" else (x_in, x_out)):
        assert x + 12 < xa < x + w - 12, (nm, xa)


def subset_woff2(font, text, extra_features=()):
    opts = subset.Options()
    opts.flavor = "woff2"
    opts.layout_features = ["kern", "liga", "calt", "ccmp", "locl", "mark", "mkmk", *extra_features]
    opts.name_IDs = [0, 1, 2, 13, 14]  # keep the copyright and family names (the OFL is named in the SVG comment)
    opts.hinting = False
    s = subset.Subsetter(opts)
    s.populate(text=text)
    s.subset(font)
    b = io.BytesIO()
    font.flavor = "woff2"
    # fontTools stamps the save time into head.modified, so pin it to the source font's, because
    # a rerun must give the same bytes
    font.recalcTimestamp = False
    font["head"].modified = SRC_MODIFIED
    font.save(b)
    return b.getvalue()


def face_woff2(name):
    _, wght, mono = FACES[name]
    f = instancer.instantiateVariableFont(TTFont(SRC), {**FIXED, "wght": wght, "MONO": mono})
    return subset_woff2(f, "".join(sorted(used[name])))


faces_css = ""
for name, (fam, wght, _) in FACES.items():
    data = face_woff2(name)
    faces_css += (f'@font-face{{font-family:"{fam}";font-weight:{wght};'
                  f'src:url(data:font/woff2;base64,{base64.b64encode(data).decode()}) format("woff2")}}\n')

desc = ("You merge a patch in Grove, your carrier, in a phone or laptop browser. Grove signs the Merge "
        "with your Radicle CLI's private key, but Grove cannot advance the default branch without rad carry. Seed nodes replicate the Merge to "
        "the Radicle CLI's node on your computer, and rad carry checks it against its rules, then "
        "runs git push rad. The default branch advances and is announced to the other nodes seeding the repository. If a Merge "
        "waits or is refused, rad carry status says why.")

css = f"""{faces_css}svg{{--bg:#e8eee9;--panel:#f5f8f5;--line:#bdcbc1;--fg:#182019;--dim:#4f6258;--code:#0f4560;--accent:#0c6844}}
@media (prefers-color-scheme:dark){{svg{{--bg:#0c1210;--panel:#121a17;--line:#37453d;--fg:#d6e2da;--dim:#8a9a90;--code:#cfc2a6;--accent:#5fd39a}}}}
text{{font-family:"RC Recursive";font-size:13px;font-weight:400;font-kerning:normal;fill:var(--fg)}}
.t{{font-size:15px;font-weight:600}}
.s{{fill:var(--dim)}}
.c{{font-family:"RC Recursive Mono";font-weight:600;fill:var(--code)}}
.k{{font-weight:600;fill:var(--accent)}}
.bg{{fill:var(--bg)}}
.card{{fill:var(--panel);stroke:var(--line);stroke-width:1}}
.arrow{{fill:none;stroke:var(--accent);stroke-width:{STROKE}}}
.head{{fill:var(--accent)}}"""

disp_w = round(W * 16 / 13)  # 13-unit body text shows at GitHub's 16px
disp_h = round(H * 16 / 13)
svg = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" width="{disp_w}" height="{disp_h}" role="img" aria-labelledby="t d">
<title id="t">How rad carry works</title>
<desc id="d">{desc}</desc>
<!-- Generated so every card's padding comes from the font's real glyph bounds.
     Font: Recursive, Copyright 2020 The Recursive Project Authors (https://github.com/arrowtype/recursive),
     licensed under the SIL Open Font License 1.1, see docs/recursive-OFL.txt. Embedded as subset static
     instances (MONO 0 at weights 400 and 600, MONO 1 at 600, CASL 0, CRSV 0, upright), so the picture
     renders the same wherever it is shown. Colours are Grove's light and dark tokens. -->
<style>
{css}
</style>
<rect class="bg" width="{W}" height="{H}" rx="8"/>
""" + "\n".join(out) + "\n</svg>\n"

with open(OUT, "w") as fh:
    fh.write(svg)
print(f"wrote {OUT} ({len(svg.encode())} bytes)")

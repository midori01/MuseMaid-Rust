import math
import os
import sys

from PIL import Image, ImageDraw, ImageFont

path = sys.argv[1]
down_mbps, up_mbps, ping, jitter = (float(x) for x in sys.argv[2:6])
timestamp, footer = sys.argv[6:8]

def _font(size, bold=False):
    name = "DejaVuSans-Bold.ttf" if bold else "DejaVuSans.ttf"
    font_dir = os.environ.get("MUSEMAID_FONT_DIR", "")
    candidates = [
        os.path.join(font_dir, name) if font_dir else "",
        os.path.expanduser(os.path.join("~/musemaid-deploy/fonts", name)),
        "/usr/share/fonts/truetype/dejavu/" + name,
        "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf"
        if bold else "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    ]
    for p in candidates:
        if os.path.exists(p):
            return ImageFont.truetype(p, size)
    return ImageFont.load_default()

W, H = 1200, 628
img = Image.new("RGB", (W, H), (10, 18, 38))
d = ImageDraw.Draw(img, "RGBA")
for y in range(H):
    ratio = y / H
    d.line([(0, y), (W, y)],
           fill=(int(10 + 14 * ratio), int(18 + 26 * ratio), int(38 + 44 * ratio)))
for cx, cy, r, a in [(1050, -80, 320, 26), (1120, 560, 260, 20), (-60, 600, 240, 16)]:
    d.ellipse([cx - r, cy - r, cx + r, cy + r], outline=(90, 160, 255, a), width=2)

white = (240, 246, 255); muted = (148, 170, 205); purple = (167, 139, 250)
teal = (45, 212, 191); amber = (251, 191, 36)

d.text((56, 44), "SPEEDTEST", font=_font(44, bold=True), fill=white)
d.text((58, 100), "by Cloudflare", font=_font(24), fill=muted)
tw = d.textlength(timestamp, font=_font(22))
d.text((W - 56 - tw, 52), timestamp, font=_font(22), fill=muted)

cx, cy, r = 300, 360, 185
start, sweep = 150, 240
def angle_for(mbps):
    frac = math.log10(max(mbps, 0.1) + 1) / math.log10(1001)
    return start + sweep * min(frac, 1.0)
d.arc([cx - r, cy - r, cx + r, cy + r], start=start, end=start + sweep,
      fill=(52, 72, 110), width=26)
d.arc([cx - r, cy - r, cx + r, cy + r], start=start, end=angle_for(down_mbps),
      fill=purple, width=26)
for tick in (0, 10, 50, 100, 250, 500, 1000):
    ang = math.radians(angle_for(tick))
    x1, y1 = cx + (r - 30) * math.cos(ang), cy + (r - 30) * math.sin(ang)
    x2, y2 = cx + (r - 46) * math.cos(ang), cy + (r - 46) * math.sin(ang)
    d.line([(x1, y1), (x2, y2)], fill=muted, width=3)
    label = str(tick)
    lw = d.textlength(label, font=_font(20))
    lx, ly = cx + (r - 78) * math.cos(ang), cy + (r - 78) * math.sin(ang)
    d.text((lx - lw / 2, ly - 12), label, font=_font(20), fill=muted)
ang = math.radians(angle_for(down_mbps))
d.line([(cx, cy), (cx + (r - 58) * math.cos(ang), cy + (r - 58) * math.sin(ang))],
       fill=white, width=6)
d.ellipse([cx - 13, cy - 13, cx + 13, cy + 13], fill=white)
down_text = f"{down_mbps:.1f}"
dw = d.textlength(down_text, font=_font(72, bold=True))
d.text((cx - dw / 2, cy + 44), down_text, font=_font(72, bold=True), fill=white)
unit = "Mbps DOWNLOAD"
uw = d.textlength(unit, font=_font(22, bold=True))
d.text((cx - uw / 2, cy + 128), unit, font=_font(22, bold=True), fill=purple)

x = 620
rows = [("DOWNLOAD", f"{down_mbps:.2f}", "Mbps", purple),
        ("UPLOAD", f"{up_mbps:.2f}", "Mbps", teal),
        ("PING", f"{ping:.0f}", "ms", amber),
        ("JITTER", f"{jitter:.0f}", "ms", amber)]
y = 176
for label, value, unit, color in rows:
    d.rounded_rectangle([x, y, x + 524, y + 84], radius=14,
                        fill=(255, 255, 255, 14), outline=(120, 160, 220, 60))
    d.ellipse([x + 26, y + 32, x + 46, y + 52], fill=color)
    d.text((x + 64, y + 28), label, font=_font(24, bold=True), fill=muted)
    vw = d.textlength(value, font=_font(46, bold=True))
    d.text((x + 524 - 96 - vw, y + 16), value, font=_font(46, bold=True), fill=white)
    d.text((x + 524 - 84, y + 38), unit, font=_font(22), fill=muted)
    y += 100

d.text((56, H - 48), footer, font=_font(21), fill=muted)
img.save(path, "PNG")

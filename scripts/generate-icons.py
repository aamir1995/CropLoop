#!/usr/bin/env python3
"""Generate placeholder CropLoop icons (binary assets are not committed;
CI runs this before building). Replace with real branding before beta."""
from PIL import Image, ImageDraw
import os

OUT = os.path.join(os.path.dirname(__file__), "..", "src-tauri", "icons")
os.makedirs(OUT, exist_ok=True)

def draw(size):
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    r = size // 6
    d.rounded_rectangle([0, 0, size - 1, size - 1], radius=r, fill=(24, 24, 32, 255))
    m, t, l = size // 5, max(2, size // 16), size // 4
    amber = (245, 176, 65, 255)
    for x, y, dx, dy in [(m, m, 1, 1), (size - m, m, -1, 1),
                         (m, size - m, 1, -1), (size - m, size - m, -1, -1)]:
        d.line([x, y, x + dx * l, y], fill=amber, width=t)
        d.line([x, y, x, y + dy * l], fill=amber, width=t)
    c = size // 2
    d.ellipse([c - t, c - t, c + t, c + t], fill=(220, 60, 60, 255))
    return img

for name, size in [("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256)]:
    draw(size).save(os.path.join(OUT, name))
draw(256).save(os.path.join(OUT, "icon.ico"),
               sizes=[(16, 16), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
print("icons written to", OUT)

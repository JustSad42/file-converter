"""Draws the app icon (assets/icon.ico). Run once by the installer."""

from pathlib import Path

from PIL import Image, ImageDraw

S = 1024
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
d = ImageDraw.Draw(img)

# rounded square with a vertical teal -> blue gradient
grad = Image.new("RGBA", (S, S))
gd = ImageDraw.Draw(grad)
top, bottom = (24, 178, 160), (52, 102, 230)
for y in range(S):
    t = y / (S - 1)
    gd.line([(0, y), (S, y)], fill=tuple(round(a + (b - a) * t) for a, b in zip(top, bottom)) + (255,))
mask = Image.new("L", (S, S), 0)
ImageDraw.Draw(mask).rounded_rectangle((40, 40, S - 40, S - 40), radius=220, fill=255)
img.paste(grad, (0, 0), mask)

# two curved-ish arrows (convert symbol)
w = 70
white = (255, 255, 255, 255)
d.arc((230, 230, 794, 794), start=200, end=340, fill=white, width=w)
d.polygon([(770, 330), (820, 470), (680, 440)], fill=white)
d.arc((230, 230, 794, 794), start=20, end=160, fill=white, width=w)
d.polygon([(254, 694), (204, 554), (344, 584)], fill=white)

out = Path(__file__).resolve().parent / "assets" / "icon.ico"
out.parent.mkdir(exist_ok=True)
img.save(out, sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)])
print(f"Icon written to {out}")

# Installer wizard artwork (Inno Setup): side banner and small corner image, at 100% and 200% scale.
def wizard_art():
    from PIL import ImageFont
    assets = out.parent
    icon = img
    for scale in (1, 2):
        w, h = 164 * scale, 314 * scale
        side = Image.new("RGB", (w, h))
        sd = ImageDraw.Draw(side)
        for y in range(h):
            t = y / (h - 1)
            sd.line([(0, y), (w, y)], fill=tuple(round(a + (b - a) * t) for a, b in zip(top, bottom)))
        logo = icon.resize((96 * scale, 96 * scale), Image.LANCZOS)
        side.paste(logo, ((w - logo.width) // 2, 70 * scale), logo)
        try:
            font = ImageFont.truetype("segoeuib.ttf", 17 * scale)
        except OSError:
            font = ImageFont.load_default()
        for i, line in enumerate(("File", "Converter")):
            tw = sd.textlength(line, font=font)
            sd.text(((w - tw) / 2, (184 + i * 24) * scale), line, fill="white", font=font)
        side.save(assets / f"wizard-side{'' if scale == 1 else '@2x'}.bmp")
        s = 55 * scale
        small = Image.new("RGB", (s, s), (255, 255, 255))
        small.paste(icon.resize((s, s), Image.LANCZOS), (0, 0), icon.resize((s, s), Image.LANCZOS))
        small.save(assets / f"wizard-small{'' if scale == 1 else '@2x'}.bmp")
    print("Wizard artwork written")


wizard_art()

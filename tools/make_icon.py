"""Generates assets/resonate.ico (and a PNG preview) for the Windows exe icon.

The mark matches the in-app logo: concentric teal rings and a centre dot on a
dark rounded square. Run from the crate root:  python tools/make_icon.py
"""

from PIL import Image, ImageDraw

ACCENT = (70, 226, 196)
BG = (21, 24, 29)
BORDER = (42, 48, 56)
SUPERSAMPLE = 4


def draw(size: int) -> Image.Image:
    w = size * SUPERSAMPLE
    img = Image.new("RGBA", (w, w), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle(
        [0, 0, w - 1, w - 1],
        radius=int(w * 0.22),
        fill=BG + (255,),
        outline=BORDER + (255,),
        width=max(1, int(w * 0.006)),
    )
    cx = cy = w / 2
    # Two rings + centre dot, matching the app logo.
    for radius_frac, alpha in ((0.34, 255), (0.19, 150)):
        r = w * radius_frac
        d.ellipse(
            [cx - r, cy - r, cx + r, cy + r],
            outline=ACCENT + (alpha,),
            width=max(2, int(w * 0.075)),
        )
    r = w * 0.045
    d.ellipse([cx - r, cy - r, cx + r, cy + r], fill=ACCENT + (255,))
    return img.resize((size, size), Image.LANCZOS)


def main() -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256]
    master = draw(256)
    master.save("assets/resonate.ico", format="ICO", sizes=[(s, s) for s in sizes])
    master.save("assets/resonate.png")
    print("wrote assets/resonate.ico", sizes)


if __name__ == "__main__":
    main()

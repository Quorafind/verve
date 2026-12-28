"""离线生成每页共用的九张原尺寸 PNG，计时期间只提供静态字节。"""

from struct import pack
import zlib

WIDTH, HEIGHT = 292, 200
TILES = [(f"tile-{i}.png", 20 + 300 * (i % 3), 112 + 208 * (i // 3),
          (44 + 21 * i, 164 - 12 * i, 201 - 14 * i)) for i in range(9)]
SUN = (255, 228, 138)


def chunk(tag, data):
    return pack(">I", len(data)) + tag + data + pack(">I", zlib.crc32(tag + data))


def landscape(index, sky):
    raw = bytearray()
    for y in range(HEIGHT):
        raw.append(0)
        for x in range(WIDTH):
            if y >= 148:
                color = (35, 89, 116) if (x + y * 5 + index) % 64 < 52 else sky
            elif y > 87 + abs((x + 19 * index) % 160 - 80):
                color = (22, 57, 73)
            elif y > 80 + abs((x + 32 * index) % 100 - 50):
                color = (70, 109, 132)
            elif (x - 72) ** 2 + (y - 56) ** 2 < 30 ** 2:
                color = SUN
            else:
                color = sky
            raw.extend(color)
    header = pack(">IIBBBBB", WIDTH, HEIGHT, 8, 2, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


def fixture(template):
    images = {name: landscape(i, sky) for i, (name, _, _, sky) in enumerate(TILES)}
    markup = "".join(
        f'<img src="{name}" width="{WIDTH}" height="{HEIGHT}" '
        f'style="position:absolute;display:block;left:{x}px;top:{y}px">'
        for name, x, y, _ in TILES
    )
    # Rune 脚本等待 Page TAB 才会点击，确保进入静置阶段前每页都已读到正确尺寸。
    gate = f"""
let retries = 0;
function checkGallery() {{
  const images = document.querySelectorAll('img');
  let valid = images.length === {len(TILES)};
  for (let i = 0; i < images.length; ++i) {{
    const img = images[i];
    if (!img.complete || img.naturalWidth !== {WIDTH} || img.naturalHeight !== {HEIGHT})
      valid = false;
  }}
  if (valid) document.title = 'Page TAB';
  else if (++retries < 400) setTimeout(checkGallery, 20);
  else fetch('gallery-error-TAB');
}}
checkGallery();
"""
    return (template.replace("Page TAB", "Loading gallery").replace("Projects", "Gallery")
            .replace("CARDS", markup).replace("</script>", gate + "</script>")), images


def probes(width, height):
    coverage = len(TILES) * WIDTH * HEIGHT / (width * height)
    if coverage < 0.7 or any(x + WIDTH > width or y + HEIGHT > height for _, x, y, _ in TILES):
        raise ValueError(f"图集越界或覆盖率不足 70%（视口 {width}×{height}）")
    points = []
    for _, x, y, sky in TILES:
        points.extend([(x + 18, y + 20, sky), (x + 72, y + 56, SUN)])
    return coverage, points

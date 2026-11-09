#!/usr/bin/env python
r"""从手机 App 那份燕子剪影生成桌面壳的图标集（`desktop/src-tauri/icons/`）。

为什么要有这个脚本：图标不是手画的，是从手机 App 仓那份 `assets/icon/app_icon.png`
派生出来的，源文件一改就得能重跑，否则两份会漂（和前端那三份副本同一个道理）。

跑法（源图位置**不写死**，不然只在那一台机器上成立）：
    python desktop\\make_icons.py --src=<那份 app_icon.png>
    set TWA_ICON_SRC=<那份 app_icon.png> && python desktop\\make_icons.py

三条踩过才知道的规矩，写在代码里：
1. 源图是**纯白底不透明**（角点 alpha=255），直接塞进 ICO 会在深色任务栏上变成一个白方块 →
   先从四边泛洪把够得着的近白像素抠成透明，够不着的（鸟眼睛那块白）保留不透明。
2. **剪影不能裸用**：16/24px 下只剩几个点，尾叉与翅缘整条消失 → 做成圆角徽章（蓝底 + 白色鸟），
   这是 macOS/iOS 那套 `app_icon_*.png` 帮不上忙的原因——那里面是模板默认标，不是这只燕子。
3. ICO 里 ≥256 那一档在目录项里**宽高要写成 0**（0 表示 256），且 payload 必须是未压缩的
   `BITMAPINFOHEADER` + BGRA + AND 掩码；PNG-in-ICO 会被 `RC.EXE` 拒（`error RC2176 old DIB`）。
"""

import os
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw


def _src_path() -> Path:
    """源图从哪儿来：`--src=` 参数优先，其次 `TWA_ICON_SRC`；都没有就明确要，不猜别的仓在哪。"""
    for a in sys.argv[1:]:
        if a.startswith("--src="):
            return Path(a[len("--src="):]).expanduser()
    env = os.environ.get("TWA_ICON_SRC")
    if env:
        return Path(env).expanduser()
    raise SystemExit("得指源图：--src=<手机 App 那份 app_icon.png>，或设 TWA_ICON_SRC。")


SRC = _src_path()
OUT = Path(__file__).resolve().parent / "src-tauri" / "icons"
CANVAS = 1024
BLUE = (31, 95, 168, 255)
CORNER_RADIUS = 0.185   # 圆角占边长比例，与主流应用图标一致
BIRD_FILL = 0.72        # 鸟在徽章里的占比：再小一点 16px 就糊，再大就没呼吸了
ICO_SIZES = (16, 24, 32, 48, 64, 128, 256)


def knock_out_background(im: Image.Image) -> Image.Image:
    """四边泛洪抠背景；被鸟身围住的白（眼睛）不会被泛洪够到，所以保留。"""
    w, h = im.size
    px = im.load()
    corner = px[0, 0]

    def near_bg(p):
        return all(abs(p[i] - corner[i]) <= 12 for i in range(3)) and p[3] > 0

    seen = [bytearray(w) for _ in range(h)]
    frontier = []
    for x in range(w):
        for y in (0, h - 1):
            if not seen[y][x] and near_bg(px[x, y]):
                seen[y][x] = 1
                frontier.append((x, y))
    for y in range(h):
        for x in (0, w - 1):
            if not seen[y][x] and near_bg(px[x, y]):
                seen[y][x] = 1
                frontier.append((x, y))
    while frontier:
        x, y = frontier.pop()
        for nx, ny in ((x + 1, y), (x - 1, y), (x, y + 1), (x, y - 1)):
            if 0 <= nx < w and 0 <= ny < h and not seen[ny][nx] and near_bg(px[nx, ny]):
                seen[ny][nx] = 1
                frontier.append((nx, ny))
    out = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    op = out.load()
    for y in range(h):
        for x in range(w):
            if not seen[y][x]:
                op[x, y] = px[x, y]
    bb = out.getbbox()
    if bb is None:
        raise SystemExit(f"{SRC} 抠完是空的——源图底色或阈值变了，先看一眼再说")
    return out.crop(bb)


def badge(bird: Image.Image) -> Image.Image:
    """蓝底圆角方块 + 白色燕子剪影。"""
    img = Image.new("RGBA", (CANVAS, CANVAS), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle([0, 0, CANVAS - 1, CANVAS - 1], radius=int(CANVAS * CORNER_RADIUS), fill=BLUE)
    inner = int(CANVAS * BIRD_FILL)
    b = bird.resize((inner, inner), Image.LANCZOS)
    white = Image.new("RGBA", (inner, inner), (255, 255, 255, 255))
    img.alpha_composite(Image.composite(white, b, b.getchannel("A")),
                       ((CANVAS - inner) // 2, (CANVAS - inner) // 2))
    return img


def dib(im: Image.Image) -> bytes:
    """未压缩 32bpp BMP DIB：头 + 自底向上 BGRA + 全 0 的 AND 掩码（= 全靠 alpha 通道）。"""
    w, h = im.size
    px = im.load()
    rows = [b"".join(bytes((px[x, y][2], px[x, y][1], px[x, y][0], px[x, y][3])) for x in range(w))
            for y in range(h - 1, -1, -1)]
    xor = b"".join(rows)
    and_row = ((w + 31) // 32) * 4
    mask = b"\x00" * (and_row * h)
    header = struct.pack("<IiiHHIIiiII", 40, w, 2 * h, 1, 32, 0, len(xor) + len(mask), 0, 0, 0, 0)
    return header + xor + mask


def write_ico(mark: Image.Image, path: Path) -> None:
    blobs = [dib(mark.resize((s, s), Image.LANCZOS)) for s in ICO_SIZES]
    base = 6 + 16 * len(ICO_SIZES)
    offset = base
    entries = b""
    for s, blob in zip(ICO_SIZES, blobs):
        # 256 在目录项里写作 0，这是格式规定不是笔误
        entries += struct.pack("<BBBBHHLL", 0 if s >= 256 else s, 0 if s >= 256 else s, 0, 0, 1, 32, len(blob), offset)
        offset += len(blob)
    path.write_bytes(struct.pack("<HHH", 0, 1, len(ICO_SIZES)) + entries + b"".join(blobs))


def read_ico_sizes(path: Path):
    """自己解析目录项来验货：宽 0 表示 256，payload 头 4 字节必须是 40（BITMAPINFOHEADER）。
    不这么查的话，"PNG-in-ICO 被 RC 拒"那类问题要等编译才暴露。"""
    data = path.read_bytes()
    reserved, kind, count = struct.unpack("<HHH", data[:6])
    if (reserved, kind) != (0, 1):
        raise SystemExit("不是合法的 ICON 文件头")
    out = []
    for i in range(count):
        w, h, _c, _r, _planes, bpp, size, off = struct.unpack("<BBBBHHLL", data[6 + 16 * i: 22 + 16 * i])
        dim = 256 if w == 0 else w
        hdr = struct.unpack("<I", data[off:off + 4])[0]
        if hdr != 40 or bpp != 32:
            raise SystemExit(f"第 {i} 档不是 32bpp 的 BITMAPINFOHEADER（hdr={hdr} bpp={bpp}）——RC 会拒")
        out.append(f"{dim}x{256 if h == 0 else h}@{bpp}")
    return out


def main() -> None:
    if not SRC.is_file():
        raise SystemExit(f"找不到源图 {SRC}——手机 App 那个仓还在吗？")
    OUT.mkdir(parents=True, exist_ok=True)
    mark = badge(knock_out_background(Image.open(SRC).convert("RGBA")))
    write_ico(mark, OUT / "icon.ico")
    for name, s in (("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256), ("icon.png", 512)):
        mark.resize((s, s), Image.LANCZOS).save(OUT / name)
    check = read_ico_sizes(OUT / "icon.ico")
    print(f"icon.ico {(OUT / 'icon.ico').stat().st_size} bytes，目录项解析出 {len(check)} 档：{check}")
    print("PNG:", ", ".join(p.name for p in sorted(OUT.glob('*.png'))))
    if "--preview" in sys.argv:
        mark.resize((128, 128), Image.LANCZOS).save(OUT.parent / "icon-preview-128.png")
        print("预览写到 desktop/src-tauri/icon-preview-128.png（看完删掉，别提交）")


if __name__ == "__main__":
    main()

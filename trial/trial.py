#!/usr/bin/env python3
"""Measures what a hardware encoder really does with Pane's quality requests.

  trial.py OUT NAME ENCODER [ARGS...]

ENCODER is run as `ENCODER ARGS FRAMES WIDTH HEIGHT PLAN OUT.hevc OUT.csv`. FRAMES holds raw pictures
(BGRA, or NV12 if ENCODER's name contains "nv12"), PLAN one line per frame to encode:
`picture key qp background_qp x y w h` (w = 0: no region). The CSV holds `bytes,ms` per frame.
Pages are generated; nothing on the screen is used. CODEC=h264 for the other codec.
"""
import json, os, random, subprocess, sys
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw, ImageFont

W, H = 1920, 1080
WORDS = "the quick reader opened window settings while remote desktop kept every letter sharp and clear".split()


def page(seed, height=H):
    """A web page like picture: text of several sizes and colors, boxes, one photo-like area."""
    rnd = random.Random(seed)
    img = Image.new("RGB", (W, height), (250, 250, 252))
    d = ImageDraw.Draw(img)
    d.rectangle((0, 0, 260, height), fill=(32, 36, 44))
    y = 20
    while y < height - 30:
        size = rnd.choice([13, 14, 14, 15, 15, 22])
        font = ImageFont.load_default(size)
        text = " ".join(rnd.choice(WORDS) for _ in range(28 if size < 20 else 9))
        d.text((300, y), text, font=font, fill=rnd.choice([(30, 30, 34), (30, 30, 34), (20, 90, 200), (170, 40, 40)]))
        d.text((24, y), rnd.choice(WORDS), font=ImageFont.load_default(14), fill=(210, 214, 222))
        y += size + 9
    g = np.random.default_rng(seed).normal(0, 1, (30, 45, 3))
    photo = Image.fromarray(np.uint8(np.clip(128 + 45 * g, 0, 255))).resize((420, 280), Image.BICUBIC)
    img.paste(photo, (1450, 60))
    return np.asarray(img)


def luma(rgb):
    r, g, b = (rgb[..., i].astype(np.float32) for i in range(3))
    return 16 + 219 / 255 * (0.2126 * r + 0.7152 * g + 0.0722 * b)


def nv12(rgb):
    y = luma(rgb)
    f = rgb.astype(np.float32)
    f = (f[0::2, 0::2] + f[1::2, 0::2] + f[0::2, 1::2] + f[1::2, 1::2]) / 4
    l = 0.2126 * f[..., 0] + 0.7152 * f[..., 1] + 0.0722 * f[..., 2]
    cb = 128 + 224 / 255 * (f[..., 2] - l) / 1.8556
    cr = 128 + 224 / 255 * (f[..., 0] - l) / 1.5748
    return np.rint(y).astype(np.uint8).tobytes() + np.rint(np.stack([cb, cr], -1)).astype(np.uint8).tobytes()


def bgra(rgb):
    return np.dstack([rgb[..., ::-1], np.full((H, W, 1), 255, np.uint8)]).tobytes()


def psnr(a, b):
    mse = float(np.mean((a.astype(np.float32) - b) ** 2))
    return round(10 * np.log10(255 ** 2 / max(mse, 1e-3)), 1)


def run(out, encoder, name, pictures, plan):
    """Encodes and decodes; returns luma per frame, and `[bytes, ms]` per frame."""
    raw, planf, hevc, csv = (out / f"{name}.{e}" for e in ("raw", "plan", "hevc", "csv"))
    pack = nv12 if "nv12" in Path(encoder[0]).name else bgra
    with raw.open("wb") as f:
        for p in pictures:
            f.write(pack(p))
    planf.write_text("".join(" ".join(map(str, p)) + "\n" for p in plan))
    subprocess.run([*encoder, str(raw), str(W), str(H), str(planf), str(hevc), str(csv)], check=True)
    raw.unlink()
    dec = subprocess.run(
        ["ffmpeg", "-v", "error", "-f", os.environ.get("CODEC", "hevc"), "-i", str(hevc), "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"],
        check=True, stdout=subprocess.PIPE).stdout
    size = W * H * 3 // 2
    assert len(dec) == size * len(plan), f"{name}: decoded {len(dec) / size} of {len(plan)} frames"
    ys = [np.frombuffer(dec, np.uint8, W * H, i * size).reshape(H, W) for i in range(len(plan))]
    return ys, [[float(v) for v in l.split(",")] for l in csv.read_text().split()]


def main():
    out, name, encoder = Path(sys.argv[1]), sys.argv[2], sys.argv[3:]
    out.mkdir(parents=True, exist_ok=True)
    whole = (0, 0, 0, 0)
    a, b = page(1), page(2)
    ya, yb = luma(a), luma(b)
    r = {"name": name}

    # 1. Does a QP number mean the same as elsewhere? Every frame replaces the whole page.
    qps = [14, 18, 22, 26, 30, 34, 38, 42, 46, 50]
    # Always a new one, since some encoders remember more than the previous picture.
    pages = [a] + [page(100 + i) for i in range(len(qps))]
    ys, st = run(out, encoder, "sweep", pages, [(0, 1, 26, 26, *whole)] + [(i + 1, 0, q, q, *whole) for i, q in enumerate(qps)])
    r["sweep"] = {q: {"db": psnr(ys[i + 1], luma(pages[i + 1])), "kB": round(st[i + 1][0] / 1000, 1)} for i, q in enumerate(qps)}

    # 2. Two qualities in one frame. Each half should match what the whole-frame QP gave.
    x = 960
    ys, _ = run(out, encoder, "split", [a, b], [(0, 1, 26, 26, *whole), (1, 0, 20, 40, 0, 0, x, H), (0, 0, 20, 20, *whole), (1, 0, 40, 40, *whole)])
    ys2, _ = run(out, encoder, "split20", [a, b], [(0, 1, 26, 26, *whole), (1, 0, 20, 20, *whole)])
    ys3, _ = run(out, encoder, "split40", [a, b], [(0, 1, 26, 26, *whole), (1, 0, 40, 40, *whole)])
    r["split"] = {"fine": psnr(ys[1][:, :x - 64], yb[:, :x - 64]), "fine_alone": psnr(ys2[1][:, :x - 64], yb[:, :x - 64]),
                  "coarse": psnr(ys[1][:, x + 64:], yb[:, x + 64:]), "coarse_alone": psnr(ys3[1][:, x + 64:], yb[:, x + 64:])}

    # 3. Typing: small changes at QP 18, the rest allowed to be coarse. The rest must not get worse.
    pics, plan, cur = [a], [(0, 1, 26, 26, *whole), (0, 0, 18, 18, *whole)], a.copy()
    boxes = []
    for i in range(1, 25):
        bx, by = 300 + i * 53 % 1000, 40 + i * 137 % 960
        cur = cur.copy(); cur[by:by + 22, bx:bx + 90] = b[by:by + 22, bx:bx + 90]
        pics.append(cur); boxes.append((bx, by)); plan.append((i, 0, 18, 30, bx, by, 90, 22))
    ys, st = run(out, encoder, "typing", pics, plan)
    box = [psnr(ys[i + 2][y:y + 22, x:x + 90], luma(pics[i + 1])[y:y + 22, x:x + 90]) for i, (x, y) in enumerate(boxes)]
    last = luma(pics[-1])
    r["typing"] = {"new_text_db_min": min(box), "kB_median": round(float(np.median([s[0] for s in st[2:]])) / 1000, 2),
                   "page_db_before": psnr(ys[1], ya), "page_db_after": psnr(ys[-1], last),
                   "ms_median": round(float(np.median([s[1] for s in st[2:]])), 2)}

    # 4. Nothing changes at all.
    ys, st = run(out, encoder, "still", [a], [(0, 1, 26, 26, *whole), (0, 0, 18, 18, *whole)] + [(0, 0, 18, 18, *whole)] * 8)
    r["still"] = {"kB": [round(s[0] / 1000, 2) for s in st], "db": [psnr(ys[1], ya), psnr(ys[-1], ya)]}

    # Flat colors come back as they should: Y, Cb and Cr, worst error of each.
    patches = [(0, 0, 0), (255, 255, 255), (24, 24, 24), (128, 128, 128), (255, 0, 0), (0, 255, 0), (0, 0, 255), (30, 120, 220), (250, 200, 40)]
    img = np.zeros((H, W, 3), np.uint8)
    for i, c in enumerate(patches):
        img[:, i * 192:(i + 1) * 192] = c
    want = np.frombuffer(nv12(img), np.uint8)
    run(out, encoder, "colors", [img], [(0, 1, 14, 14, *whole)])
    raw = subprocess.run(["ffmpeg", "-v", "error", "-f", os.environ.get("CODEC", "hevc"), "-i", str(out / "colors.hevc"), "-f", "rawvideo",
                          "-pix_fmt", "nv12", "-"], capture_output=True, check=True).stdout
    got = np.frombuffer(raw, np.uint8)
    at = lambda a, i: (int(a[540 * W + i * 192 + 96]), *(int(v) for v in a[H * W + 270 * W + i * 192 + 96:][:2]))
    r["color_error"] = [max(abs(at(got, i)[k] - at(want, i)[k]) for i in range(len(patches))) for k in range(3)]

    # What the stream says about itself. Reordering would make phones hold pictures back.
    probe = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "stream=has_b_frames,color_range,color_space,color_transfer,color_primaries",
                            "-of", "csv=p=0", str(out / "colors.hevc")], capture_output=True, text=True, check=True).stdout
    r["stream"] = probe.strip()

    # Half size, for encoders that know SHRINK.
    if os.environ.get("SHRINK_TEST"):
        raw, plan, vid = (out / f"half.{e}" for e in ("raw", "plan", "hevc"))
        raw.write_bytes(bgra(a)); plan.write_text("0 1 14 14 0 0 0 0\n")
        subprocess.run([*encoder, str(raw), str(W), str(H), str(plan), str(vid), str(out / "half.csv")], check=True, env={**os.environ, "SHRINK": "2"})
        dec = subprocess.run(["ffmpeg", "-v", "error", "-f", os.environ.get("CODEC", "hevc"), "-i", str(vid), "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"],
                             check=True, stdout=subprocess.PIPE).stdout
        got = np.frombuffer(dec, np.uint8, W * H // 4).reshape(H // 2, W // 2)
        r["half_db"] = psnr(got, ya.reshape(H // 2, 2, W // 2, 2).mean((1, 3)))

    # 5. Scrolling by whole pixels at a fixed QP.
    long = page(3, H + 60 * 24)
    pics = [long[i * 24:i * 24 + H] for i in range(60)]
    ys, st = run(out, encoder, "scroll", pics, [(i, int(i == 0), 30, 30, *whole) for i in range(60)])
    ms = sorted(s[1] for s in st[1:])
    r["scroll"] = {"db": round(float(np.mean([psnr(y, luma(p)) for y, p in zip(ys[1:], pics[1:])])), 1),
                   "kB": round(float(np.mean([s[0] for s in st[1:]])) / 1000, 1), "ms_median": ms[len(ms) // 2], "ms_worst": ms[-1]}
    (out / "result.json").write_text(json.dumps(r, indent=1))
    print(json.dumps(r))


main()

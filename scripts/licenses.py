#!/usr/bin/env python3
"""Collects the licenses of everything that is built into the PC programs and into the Android app.

licenses.py          writes both files
licenses.py --check  fails if they are out of date
"""
import json, pathlib, re, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
NAMES = re.compile(r"^(licen[cs]e|copying|copyright|notice|unlicense)", re.I)
RULE = "=" * 78

ANDROID = """AndroidX and Jetpack Compose (The Android Open Source Project), Kotlin and its libraries
(JetBrains), Guava's ListenableFuture (Google), ZXing (ZXing authors), Dagger (Google), JSpecify: Apache License 2.0, printed below."""
FONT = """Bricolage Grotesque, a font

""" + (ROOT / "scripts/OFL-1.1.txt").read_text().strip()
MIT = """Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the
following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial
portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO
EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR
THE USE OR OTHER DEALINGS IN THE SOFTWARE."""


def crates(roots, target):
    out = subprocess.run(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target],
        cwd=ROOT, check=True, capture_output=True, text=True).stdout
    meta = json.loads(out)
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    todo = [i for i, p in packages.items() if p["name"] in roots]
    seen = set()
    while todo:
        i = todo.pop()
        if i in seen:
            continue
        seen.add(i)
        for dep in nodes[i]["deps"]:
            if any(k["kind"] is None for k in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    return sorted((packages[i] for i in seen if packages[i]["source"]), key=lambda p: (p["name"], p["version"]))


def texts(package):
    folder = pathlib.Path(package["manifest_path"]).parent
    found = [f for f in sorted(folder.iterdir()) if f.is_file() and NAMES.match(f.name)]
    # Where there is a choice, the shortest that is enough.
    spdx = package["license"] or ""
    if " OR " in spdx.replace("/", " OR ") and "MIT" in spdx:
        found = [f for f in found if "mit" in f.name.lower()] or found
    # C libraries that come along.
    if package["name"].endswith("-sys"):
        found += [f for f in sorted(folder.glob("*/*")) if f.is_file() and NAMES.match(f.name)]
    return ["\n".join(l.rstrip() for l in f.read_text(errors="replace").strip().splitlines()) for f in found]


def write(title, extra, packages):
    groups, none, apache = {}, [], None
    for p in packages:
        name = f"{p['name']} {p['version']}"
        found = texts(p)
        if not found:
            none.append(f"{name}: {p['license']}, {', '.join(p['authors']) or p['repository']}")
        for text in found:
            if "Apache License" in text[:200] and "END OF TERMS" in text:
                apache = text
            groups.setdefault(text, []).append(name)
    parts = [title, *extra]
    if none:
        parts.append("These come without a license text of their own:\n" + "\n".join(none) + "\n\nThe MIT license:\n\n" + MIT)
    if extra and not any(t == apache for t in groups) and apache:
        groups[apache] = ["Apache License 2.0"]
    for text, names in sorted(groups.items(), key=lambda g: g[1]):
        parts.append(", ".join(sorted(set(names))) + "\n\n" + text)
    return f"\n\n{RULE}\n".join(parts) + "\n"


def nvidia():
    parts = []
    for name in ["nvEncodeAPI.h", "dynlink_cuda.h"]:
        head = (ROOT / "crates/pane-host-video/csrc/ffnvcodec" / name).read_text().split("*/")[0]
        parts.append(name + "\n" + "\n".join(l.strip(" */") for l in head.splitlines()).strip())
    return parts


pc = write("Pane for the PC is under the GNU General Public License 3.0. It contains the following.",
           nvidia(), crates({"paned", "pane-im", "pane-app"}, "x86_64-unknown-linux-gnu"))
android = write("Pane for Android is under the GNU General Public License 3.0. It contains the following.",
                [ANDROID, FONT], crates({"pane-android-core"}, "aarch64-linux-android"))
old = False
for path, text in [("packaging/THIRD-PARTY.txt", pc), ("android/app/src/main/assets/licenses.txt", android)]:
    path = ROOT / path
    if "--check" in sys.argv:
        if not path.exists() or path.read_text() != text:
            old = True
            print(f"{path.relative_to(ROOT)} is out of date, run scripts/licenses.py")
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        print(path.relative_to(ROOT), len(text) // 1024, "KB")
sys.exit(old)

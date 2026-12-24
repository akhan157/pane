#!/bin/bash
# colors.sh OUT: streams known colors and compares what arrives. "Y" must equal "want".
HERE=$(dirname "$(realpath "$0")"); mkdir -p "$1"; OUT=$(realpath "$1")
APP="env GSK_RENDERER=cairo python3 $HERE/colors_app.py" OUTPUTS=1 setsid "$HERE/emulator.sh" "$OUT" 40 </dev/null >/dev/null 2>&1 &
sleep 3
MODE=mirror "$HERE/target/release/pane-bench" look "$("$HERE/emulator.sh" "$OUT" link)" "$OUT"
pkill -f "paned serve 127.0.0.1:48991"
cd "$OUT" && ffmpeg -v error -y -i video.hevc -update 1 last.png &&
    ffmpeg -v error -y -i video.hevc -f rawvideo -pix_fmt yuv420p last.yuv && python3 -I "$HERE/colors_read.py"

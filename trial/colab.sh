#!/usr/bin/env bash
# colab.sh GPU: runs the trial with Pane's own Nvidia encoder on a Colab GPU (T4, L4, G4), then releases it.
# COLAB names the command line tool if it is not in the PATH.
set -euo pipefail
cd "$(dirname "$0")"
GPU=$1
COLAB=${COLAB:-colab}
SESSION=${SESSION:-pane-trial}
JOB=$(mktemp --suffix=.py)
# A session costs money until it is stopped, so this also runs when interrupted.
trap 'rm -f "$JOB"; "$COLAB" stop -s "$SESSION"' EXIT
trap 'exit 130' INT TERM
python3 - "$JOB" "$GPU" <<'P'
import glob, os, sys
job, gpu = sys.argv[1:]
csrc = "../crates/pane-host-video/csrc/"
files = {n: open(n).read() for n in ("trial.py", "nvenc.c", "nvenc_dmabuf.c")}
files |= {n: open(csrc + n).read() for n in ("nvenc_encode.c", "nvenc_encode.h", "vaapi_encode.h", "ffnvcodec/nvEncodeAPI.h", "ffnvcodec/dynlink_cuda.h")}
open(job, "w").write(f"""
import subprocess, os
os.makedirs('/content/t/ffnvcodec', exist_ok=True); os.chdir('/content/t')
for n, s in {files!r}.items(): open(n, 'w').write(s)
def sh(c):
    r = subprocess.run(c, shell=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True); print(r.stdout[-3500:], flush=True)
sh('nvidia-smi --query-gpu=name,driver_version --format=csv,noheader')
# Colab only registers Mesa.
open('nv.json', 'w').write('{{"file_format_version":"1.0.0","ICD":{{"library_path":"/usr/lib64-nvidia/libEGL_nvidia.so.0"}}}}')
os.environ.update(LD_LIBRARY_PATH='/usr/lib64-nvidia', __EGL_VENDOR_LIBRARY_FILENAMES='/content/t/nv.json')
sh('apt-get install -qq -y libegl-dev libgles-dev >/dev/null 2>&1; gcc -O2 -I. nvenc.c nvenc_encode.c -o nvenc -ldl')
# Screen buffers exist only where the driver runs with modeset, which Colab's T4 does not.
if open('/sys/module/nvidia_drm/parameters/modeset').read().strip() == 'Y':
  sh('mkdir -p /dev/dri; mknod -m666 /dev/dri/card0 c 226 0; mknod -m666 /dev/dri/renderD128 c 226 128; apt-get install -qq -y libgbm-dev >/dev/null 2>&1; '
   'gcc -O2 -I. nvenc_dmabuf.c nvenc_encode.c -o dmabuf -ldl -Wl,--allow-shlib-undefined -L/usr/lib/x86_64-linux-gnu -lgbm -lEGL && GBM_BACKENDS_PATH=/usr/lib64-nvidia/gbm ./dmabuf')
for c in ('hevc', 'h264'): sh(f'SHRINK_TEST=1 CODEC={{c}} python3 trial.py {{c}} {gpu}-{{c}} ./nvenc {{c}} 2>&1 | sort | uniq -c')
""")
P
# SESSION may name one that is already running.
"$COLAB" sessions | grep -qF "[$SESSION]" || "$COLAB" new --gpu "$GPU" -s "$SESSION"
"$COLAB" exec -s "$SESSION" --timeout 300 -f "$JOB"

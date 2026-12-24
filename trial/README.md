# Encoder trial

`trial.py` generates pages of text, encodes them the way Pane would and measures what comes out.
The encoder part differs: `trial_vaapi` (an example of `pane-host-video`), `nvenc.c`, `amf_nv12.cpp`. The first
two drive the very code Pane ships. `colab.sh GPU` runs the Nvidia one on Google Colab.

December 2026, 1920x1080 HEVC. dB is luma PSNR, higher is sharper.

| | New page, QP 18 | QP 30 | QP 42 | Typing: new text, per change | Scrolling | Time |
|---|---|---|---|---|---|---|
| RX 6600 XT, VA-API | 48.5 dB, 370 kB | 37.7, 205 | 26.3, 72 | 43.8 dB, 0.98 kB | 38.6 dB, 5.3 kB | 3.8 ms |
| UHD 770, VA-API | 47.9 dB, 302 kB | 35.0, 158 | 23.0, 41 | 46.3 dB, 0.88 kB | 39.2 dB, 5.1 kB | 5.7 ms |
| Tesla T4, NVENC P4 | 48.6 dB, 350 kB | 38.2, 185 | 28.1, 68 | 44.4 dB, 0.99 kB | 39.2 dB, 7.3 kB | 5.0 ms |
| Tesla T4, NVENC P4, H.264 | 47.4 dB, 373 kB | 36.9, 185 | 27.3, 61 | 38.6 dB, 1.05 kB | 36.7 dB, 5.0 kB | 4.8 ms |
| RTX PRO 6000 Blackwell, P4 | 48.5 dB, 343 kB | 39.1, 160 | 28.9, 57 | 44.8 dB, 0.96 kB | 38.7 dB, 4.9 kB | 2.3 ms |
| RX 6600 XT, AMF, one QP per frame | 48.5 dB, 374 kB | 37.7, 204 | 26.4, 71 | 44.4 dB, 1.93 kB | 38.7 dB, 5.4 kB | 3.5 ms |

- A region gets the same quality as a whole frame at that QP, everywhere except AMF.
- Unchanged parts never got worse.
- On Nvidia, for both codecs: flat colors come back exactly, streams declare no reordering, and a picture
  shrunk to half its size matches the averaged original (50 dB).
- `nvenc_dmabuf.c` checks that a screen buffer is read in place correctly. It has not run yet: Colab's driver
  has no `modeset` and hands out no such buffers.
- The Blackwell row is from an earlier test program with the same settings.
- AMF was tested on Linux with AMD's 25.10 driver package.

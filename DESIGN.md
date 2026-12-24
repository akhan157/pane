# Design for 0.3 and 0.4

Decisions, why, and what is still unproven. How things work today is in ARCHITECTURE.md.

## Two programs on the PC

`paned` does the work and has no window. The PC app is a separate program that talks to it over a
local socket (named pipe on Windows) that only the same user can open. Closing or crashing the app
never touches a running session. The terminal commands use the same socket.

- The daemon owns all state. The app asks for it and is told about changes: status, devices,
  pairing requests, received files, settings.
- App: Slint. It is Rust, needs no browser engine, looks the same on both systems and has a tray icon.
  Qt/Kirigami would look more native on KDE but brings Qt to Windows. Tauri needs a web view.
  Slint's free license asks for a visible attribution.

## One daemon, thin layers per system

Shared: protocol, connection, pairing, flow control, quality decisions, session logic, sound coding.

| Layer | Linux (exists) | Windows |
|---|---|---|
| Screen, changed regions | KWin screencast, PipeWire | DXGI Desktop Duplication; Windows.Graphics.Capture as fallback |
| Encoder | VA-API, NVENC | AMF, then NVENC and oneVPL |
| Input | uinput, KWin | SendInput |
| Text and focus | pane-im, AT-SPI | Unicode SendInput, UI Automation |
| Sound | PipeWire | WASAPI loopback |
| Clipboard | ext-data-control | Win32 clipboard with delayed rendering |
| Extra screen | KWin virtual output | Virtual Display Driver (MIT), an existing driver |
| Separate desktop | nested KWin | none |

The boundary is "a frame on the GPU plus the regions that changed" and "encode this at these
qualities". No GPU type leaks into shared code. What a system lacks is reported to the phone, which
hides it. Static choice at build time: no plugins, no cost per frame.

Windows needs a small service so that the lock screen and administrator prompts can be seen and
used. The service only starts the real host in the user's session and restarts it there.

## Extra screen on Windows

Only a driver can add monitors. SudoVDA has the better interface, but there is no build of it with a
signature Windows trusts: programs that ship it add its maker's own root certificate to the PC. The
Virtual Display Driver is signed with a public certificate, so Windows takes it as it is. The installer
trusts that maker only while it hands the driver to Windows.

The driver's own way of adding monitors restarts it and is open to every program. Pane does not use it.
`PaneScreen`, a small service, creates a software device with the driver's ID, which Windows removes
together with the process that made it. So no crash can leave a screen behind that nobody sees. The
service runs as the system, starts on demand, reads one line of numbers from whoever sits at the PC, and
ends after a minute without use. It holds the monitor for as long as the daemon is connected to it.

All monitors of this driver share one process and its settings. While another program has one, Pane does
not offer the extra screen; the phone can show that monitor instead. The settings folder of another
program is put back afterwards, also after a crash.

One monitor has a mode for every size the phone is known to have. Folding and turning change the mode
(40 ms here), and windows stay. A monitor of its own for each size would take its windows along when it
goes. For the text size Pane uses the call behind Windows' own settings. It is not documented, so the
monitor also claims a physical size that makes Windows recommend about the right one (100, 125, 150 or
200 %). On narrow screens Windows limits it.

The extra screen becomes the main one, or programs would open where nobody looks. Windows remembers
that for each set of monitors, along with what is changed in its settings later.

## Quality per region on each encoder

Measured with `trial/` (results there). Pane asks for an exact QP for the changed region and one for
the rest.

| Encoder | How | Result |
|---|---|---|
| AMD, VA-API | constant QP and regions | exact |
| Intel, VA-API | ICQ and regions; plain constant QP writes a broken stream | exact |
| Nvidia, NVENC | constant QP and a delta map | exact |
| AMD, AMF | one QP per frame, the finer of the two | text as sharp, about 1 kB more per small change |

AMF ignores its importance map in constant QP mode, so it is not used. To confirm on Windows with
the current driver. The boundary therefore stays as it is, plus a flag for encoders that cannot do
regions. Direct3D 12 encoding is worth a look on AMD but nothing depends on it.

## Android in general

Nothing in the app is tied to one device. Decisions follow what the device reports, never its name:
decoder support and limits, refresh rates, window size, input devices. Resolution is capped by the
decoder, not by the screen. HEVC is preferred, H.264 is the fallback.

The app names its decoders with their largest picture, hardware first. The PC uses the first one and
scales a larger screen down on the graphics card. KWin only makes screens whose width is a multiple of
8, so an extra screen or separate desktop can be up to 7 pixels narrower than the device; it is shown
pixel for pixel rather than stretched.

## Graphics cards

Support is per brand, never per model. On first start Pane encodes a test picture, measures what
the quality controls really do and picks a method. Shared code never sees a brand.

| Brand | Linux | Windows |
|---|---|---|
| AMD | VA-API, works | AMF or Direct3D 12; Windows 11 VM with the card passed through |
| Intel | VA-API, works (UHD 770) | oneVPL or Direct3D 12; Windows 11 VM with the chip passed through |
| Nvidia | NVENC, encoder tested on Colab (T4); reading KWin's buffers in place untested | NVENC; one session on a rented PC at the end |

One set of generated pages (text, scrolling, still) and one set of measurements for all of them:
sharpness, size, encoding time, effect of each quality step, unchanged areas staying untouched. No
real screen content is used. A brand counts as supported once it passed on real hardware.

Windows is tested in a virtual machine with its own disk file; the graphics card is handed to it for the
encoder and delay runs, by a script that also gives it back.

Colab shows encoder quality and speed. It does not show Windows capture, drivers or delay to a phone.

## Proof before building

1. Encoder trial: Intel on Linux, Nvidia on Colab, AMF on Linux if it runs, then AMD and Intel in the VM.
2. Clipboard: do Klipper and common Android keyboards fetch at once?

## Release

For everyone, free and open source under GPL-3.0. Works without accounts or our own servers.

- PC: Windows 11, and Linux with KDE Plasma 6 on Wayland. Android 11 and later.
- Must work without Tailscale at home. Away from home, setup guides the user to Tailscale.
- Signed Windows installer, Linux packages, Android through GitHub and Google Play. Updates are
  announced in the app and never installed unasked.
- No tracking. Test results from other graphics cards are sent only if the user chooses to.
- No code from other projects unless its license allows it, and then credited.
- Before the first public release: security review, check that the name is free, remove personal
  details from the repository and its history.

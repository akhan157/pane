# Pane

A KDE Wayland desktop on an Android phone, built for reading, typing and browsing over any network.
The PC runs `paned`; the phone runs the app in `android/`.

## Using it

- `scripts/install-host.sh` builds and installs the PC side (`~/.local/lib/pane`, user service `pane`).
- "Pane" in the launcher opens the PC app: who is connected, pairing, devices, settings, and a tray
  icon. In a terminal, `paned pair` shows a one-time code, `paned clients` lists phones and
  `paned revoke NAME` removes one.
- `scripts/build-android-ndk.sh && cd android && ./gradlew assembleRelease` builds the app. It is
  signed with `android/pane.jks` (not in git). Without that key, phones must uninstall the app
  before they can install a new build.

On Windows (in development) `packaging/windows/build.ps1` makes an installer and `test.ps1` tries it out.
Switching Pane on starts `pane-app --serve` at login, which keeps `paned` running without a window.

Three ways to connect: **PC's screen** mirrors a monitor, **Extra screen** adds a monitor of the
phone's exact size, **Separate desktop** starts a second Plasma session nobody sees on the PC. It
keeps running for 30 minutes after the phone leaves.

## How it works

**Picture.** KWin hands out frames as GPU buffers with a list of what changed; nothing is captured or
sent while the screen is still. VA-API, or NVENC on Nvidia cards, converts and encodes them as HEVC (H.264 as a fallback).
The card that draws the desktop also encodes. If it cannot read KWin's buffers, frames are copied instead.
Quality is set per region and frame: changes get what the link can carry at once, and are sharpened
as soon as the motion stops. Unchanged regions are never encoded coarser than they are shown.

**Network.** One QUIC connection. Each frame is its own stream, so a lost packet delays only its frame;
on lossy paths Reed-Solomon packets repair small losses without waiting for a round trip. The number
of frames under way follows the measured rate and round trip instead of a fixed limit. Frames that
are never acknowledged time out, so the link cannot freeze the picture. The app reconnects by itself and
moves between Wi-Fi and mobile data.

**Pointer and sound.** The phone draws the pointer itself and moves it without waiting for the PC.
Sound is 96 kbit/s Opus in 10 ms datagrams, sent only while something plays. The phone's buffer
adapts to jitter, from about 10 ms upwards.

**Input.** On the main desktop: uinput, or KWin's own interface if uinput is not accessible. On a
separate desktop only that desktop's compositor, so it cannot reach the main one. Text goes through
an input method (`pane-im`) where there is one, which allows any language and autocorrect, and is
typed as keys elsewhere. Separate desktops always use `pane-im`. The main one does if you choose
"Pane keyboard" in System Settings > Virtual Keyboard; otherwise AT-SPI reports text fields.

**Trust.** Both sides have an Ed25519 key and check the other's (mutual TLS). A phone gets in with a
one-time token or when someone at the PC allows it after comparing a six-digit code. Before that it
gets nothing: no picture, no input, no clipboard. Content marked as a password is not synced.

**PC app.** `paned` owns all state and has no window. The app connects to a socket that only the same
user can open, is sent the whole state after every change, and asks for changes. Closing it changes
nothing for a phone. `--config-dir DIR` tries both out next to an installed Pane.

**Decoder.** The phone watches its own decoder. If a picture has gone in and not come out after 250 ms,
it asks for a whole new one, which pushes out what the decoder held back; after 1.5 s it starts the
decoder afresh.

**Files** go through Taildrop, by way of the `tailscale` program. Tailscale writes what arrives into the
hidden folder `Downloads/.pane-arriving`. Only files it reports as complete move on to Downloads, and
they never replace one that is there. Unfinished ones are deleted; Tailscale delivers them again. On the
phone Pane hands the chosen files to the Tailscale app.

**Copied images** are only announced. Whoever wants one opens a stream and asks for it by number; it may
be up to 32 MB. The phone also asks when Pane is left, because Android soon takes the network from an app
in the background, and Android 13 and later ask at once to show a preview. Images have the lowest
priority and slow down as soon as the round trip grows: while one is sent, typing takes about 1 to 3 ms
longer (LTE and weak link, median). The PC gives photos to programs as PNG too.

**Separate desktops** have their own shell and browser configuration, no lock screen and no "Shut
down" or "Restart". "Sleep" is still offered and puts the whole PC to sleep. Sound and files are
shared with the main desktop, so they are a second workspace, not a security boundary.

**Who gets in.** Every device and the PC have a key of their own, and a connection is encrypted and tied
to both. A pairing link carries the PC's key and a secret that works once: this is the safest way. A device
that found the PC on the network has to be allowed there, and both screens show six digits. Each side works
them out from both keys and two random numbers, and the PC commits to its own before it learns the other.
Someone in between, who needs keys of their own, therefore has one chance in a million per attempt, and
attempts are at least three seconds apart. If nothing appears on the PC, the phone may be talking to an
impostor of the same name, which can also pretend to have asked. So the phone wants to know from its user
whether the PC asked, and exchanges nothing before. An address that is refused several times has to wait
up to ten minutes before the PC asks about it again.

PCs announce their address and key on the local network, and anyone there can announce the same. The phone
therefore only tries such an address in addition to those it knows, and remembers it once the PC has proven
its key there.

A device that was allowed has full control, like someone sitting at the PC, until it is removed.

## Code

| Path | What |
|---|---|
| `crates/pane-proto` | messages |
| `crates/pane-transport` | QUIC, pairing, flow control, repair, discovery |
| `crates/pane-host-video` | capture, encoding, quality, virtual screens, separate desktops |
| `crates/pane-host-audio`, `pane-audio` | recording; Opus and the jitter buffer |
| `crates/pane-host-input`, `pane-im` | input, clipboard, text fields |
| `crates/pane-secure-desktop` | lock screen and administrator prompts of Windows |
| `crates/paned` | the daemon |
| `crates/pane-app`, `pane-control` | the window and tray icon on the PC (Slint); its messages to the daemon |
| `crates/pane-client`, `pane-android-core` | client logic; Android decoding, sound and JNI |
| `bench` | benchmark and end-to-end checks on hidden desktops (`run.sh`, `matrix.sh`, `colors.sh`, `emulator.sh`, `pc_app.py`) |

Capture, encoding, input, text fields, clipboard, sound and the desktop prompts are the parts that
differ per system. In each crate they sit in one module, `linux`, chosen at build time; everything else
is shared and knows no Linux types. `other.rs` next to it answers "not supported yet" and shows what a
new system has to provide. The checks on GitHub build and test the shared code on Windows.

Extra screens on Windows need an administrator, so they have a small service of their own
(`pane-host-video/src/windows/extra/helper.rs`, `paned screen-helper`). `packaging/windows/driver.ps1`
gets the driver and checks that it is the one we know.

Windows keeps the page for the password and administrator prompts on a desktop that programs of the user
cannot reach. `crates/pane-secure-desktop` gets there: a service (`paned secure-helper`) checks that the
installed `paned.exe` is asking and starts a helper (`paned secure-hands`) in the session of the user. It
runs as the system without its privileges, copies the picture into shared memory and presses keys. The
daemon itself stays a program of the user. While the page for the password is in front, keys always go
through. Prompts, and windows of programs that run as administrator, take them only if that was chosen
when installing: other programs of the user can make the daemon do things, so this weakens what the
prompts are for. The helper checks that for each input, and drops what was meant for the other desktop:
a password must not end up in a program because the PC was unlocked meanwhile. Text from the phone names
the field it was written for, and is dropped for the same reason if another desktop came in front since.

Changing a message in `pane-proto` needs a new `PROTOCOL_VERSION`.

## Measurements

`bench/matrix.sh`, 1920x1080, RX 6600 XT, simulated links. Time from drawing on the PC to the frame
being completely received (median, without the phone's decoding and display). Sunshine ran with KWin
capture at 20/15/8/3 Mbit/s.

| Scene, link | Pane | Sunshine |
|---|---|---|
| Typing, LAN | 17.6 ms | 22.8 ms |
| Typing, 5G (40 ms round trip) | 41.0 ms, 0.07 Mbit/s | 45.0 ms, 1.6 Mbit/s |
| Typing, LTE (60 ms, 0.5% loss) | 50.4 ms | 58.8 ms |
| Typing, weak (90 ms, 5 Mbit/s, 1% loss) | 67.0 ms | 71.2 ms |
| Scrolling, LAN | 16.0 ms, 43.6 dB, 99% of frames | 16.5 ms, 29 dB, 99% |
| Scrolling, 5G | 42.4 ms, 43.2 dB, 99% | 38.0 ms, 27.5 dB, 100% |
| Scrolling, LTE | 52.6 ms, 34.3 dB, 92% | 47.1 ms, 23.5 dB, 98% |
| Scrolling, weak | 71.5 ms, 22.3 dB, 69% | 64.4 ms, 20 dB, 99% |

Pane favours sharp text; while scrolling on bad links Sunshine is a few milliseconds faster and
smoother but much blurrier. Encoding takes about 4 ms whatever the quality. A Vulkan encoder
would use the same hardware block, so there is none.

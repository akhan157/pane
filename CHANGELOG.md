# Changes

The PC and the app have to be of the same version, unless it says otherwise here.

## 0.4.1 (27 December 2026)

- Linux: another program of the same user could make Pane stop noticing text fields (RUSTSEC-2026-0724, in
  the library for D-Bus).
- Windows: when a prompt can only be answered on the PC, the phone says so.

## 0.4.0 (25 December 2026)

First beta for Windows 11. Linux and Android get fixes. Update the PC and the phone together.

- Windows 11: the PC's screen, an extra screen in the shape of the phone, mouse, keyboard, sound, text and
  images in the clipboard, files. The installer is not signed, so Windows warns about it. Tested in a virtual
  machine only, and the processor makes the picture, not the graphics card.
- Windows: the phone shows the lock screen. It can answer administrator prompts if you choose that when installing.
- The picture keeps running when you return to the app while it connects.
- The right pointer is shown after returning to the app, and no picture is lost when the pointer moves right after it.
- A turned monitor is mirrored in its real shape.
- Phones and tablets whose name is not plain ASCII can be paired.
- Less work for the phone's battery and the PC's processor.

## 0.3.0 (24 December 2026)

First public beta, for Linux and Android.

The app has a new ID, so Android sees it as a different app: remove the old one and pair again.

- App for the PC: pairing with a QR code, who is connected, allowing and removing devices, settings, tray icon.
- Files in both directions with Tailscale's Taildrop.
- Images in the clipboard, in both directions.
- Android in general: phones, foldables and tablets from Android 11, landscape, hardware keyboard and mouse.
- The app no longer needs Google Play services: it scans pairing codes itself.
- The PC app and the phone app say when there is a new version.
- Both say what is missing if the PC cannot show its screen.
- Nvidia cards on Linux (experimental).
- Packages for Arch, Fedora, Debian and Ubuntu.
- Safer pairing: both sides work out the code to compare themselves.

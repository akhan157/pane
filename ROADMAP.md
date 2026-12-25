# Roadmap

Goal: the best way to read, type and browse on your own PC from any Android phone or tablet, over any
network. The PC runs Linux (KDE Plasma, Wayland) or Windows.

Every release has to keep the numbers in ARCHITECTURE.md: sharp text, nothing sent while the screen is
still, and no added delay.

How: DESIGN.md.

## First

- [x] Encoder trial on all brands: see trial/README.md. Intel on Linux works since then.
- [x] Split capture, encoding, input, sound, clipboard and screens from the shared daemon. Linux
      measures the same before and after.

## 0.3 Everyday use, any Android device

- [x] PC app (Linux first, same code on Windows later). It replaces the terminal for: on/off and
      status, who is connected, pairing with a QR code, allowing or removing devices, start at login,
      and settings. Lives in the system tray.
- [x] Files through Taildrop: "Send to phone" in Dolphin and in the PC app, "Send file to PC" in the
      Android app (opens the share sheet), a notification when a file arrives
      and a list of received files in the PC app.
- [x] Images in the clipboard, both ways. Announced on copy, sent on paste where the system allows it.
      Entries marked as passwords are never synced.
- [x] Android in general: small phones, large phones, foldables, tablets, landscape, 60 to 144 Hz,
      devices without HEVC or low-latency decoding, hardware keyboard and mouse. Android 11 and later.
- [x] Find out whether the picture can freeze on the phone while frames still arrive; fix it if so.

## Public beta: Linux and Android

- [ ] Nvidia on Linux. The encoder is built and tested. Marked as experimental until someone has run it on a
      real desktop with an Nvidia card, above all reading its screen buffers without a copy.
- [x] Packages for the common distributions with Plasma 6, tested on clean systems.
- [x] Clear messages when something is missing on the PC.
- [x] Security review, fuzzing of everything read from the network, automatic checks of dependencies.
- [x] License notices, privacy policy, how to report a vulnerability, changes per version.
- [x] Notices about new versions. Guide with pictures.
- [x] No personal details in the repository, its history included.

## 0.4 Windows

- [x] Host that works on any PC: capture, mouse, keyboard and text in any script, encoding on the processor.
- [x] The PC tells the phone what its system lacks, and the app hides it.
- [x] Monitors turned on their side or upside down.
- [x] Sound; text and images in the clipboard, without what password managers mark.
- [x] Text field detection, through UI Automation.
- [x] Extra screen in the shape of the phone, with an existing signed driver.
- [x] Installer with firewall rule; start at login, back after a crash, upgrades while running.
- [x] The download page explains the warning Windows shows, as the installer is not signed.
- [x] Lock screen; administrator prompts for those who choose it.

Separate desktop stays Linux only: Windows has no clean way to run a second hidden session.

## 0.5 Windows on the graphics card

- [ ] Encoding on the graphics card: AMD, Intel, Nvidia. Compared with Linux on the same card. It counts
      only if text is as sharp, a still screen sends nothing, and the delay is within 3 ms.
- [ ] A signed installer, through a free program for open source.

Help is welcome, above all from people who have these cards: see CONTRIBUTING.md.

## 1.0 Public release

- [ ] Everything under "Release" in DESIGN.md. Nvidia on Windows tested in a rented session.

## Later

- Smoother scrolling on bad connections. Kept only if text does not get blurrier.
- Waking the PC. Data saver switch. macOS host. Viewer for Windows and Linux.

## Not planned

Our own file transfer, a browser viewer, HDR, game controllers.

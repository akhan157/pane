# Using Pane

## Connect the first time

1. Install Pane on the PC and on the phone, in the same version. See [Install](../README.md#install).
2. Open "Pane" on the PC and choose "Pair a phone".
3. Open Pane on the phone, choose "Scan a code" and point it at the PC. Check the name and choose
   "Add and connect".

<img src="pair.png" width="560" alt="Pane on the PC, showing a code to scan">

If both are on the same Wi-Fi you can skip the code: the PC appears in the app by itself. Tap it, and the
PC asks whether to let the phone in. Only allow it if both show the same number. The phone then asks you to
confirm that it was your PC, because on a shared Wi-Fi another device could use its name.

To connect from anywhere, install [Tailscale](https://tailscale.com) on the PC and the phone and sign in to
the same account on both. Pane finds the way by itself, also when you leave the Wi-Fi while connected.

## Choose what you see

<img src="home.png" width="400" alt="The app's first page, with a PC and three ways to connect">

- **PC's screen** shows what is on the PC's monitor.
- **Extra screen** adds the phone to the PC as another monitor, in the phone's shape.
- **Separate desktop** (Linux only) opens a desktop nobody sees on the monitor. It stays open for 30 minutes after you
  leave, with everything in it.

## Point and type

| | Trackpad | Touch |
|---|---|---|
| Click | Tap anywhere, the pointer stays where it is | Tap the place |
| Scroll | Two fingers | One finger, or two |
| Select or move | Hold, then drag | Hold, then drag |
| Right click | Tap with two fingers, or hold and let go | The same |
| Middle click | Tap with three fingers | The same |
| Zoom | Pinch | Pinch |

<img src="typing.png" width="400" alt="Typing into a text on the PC">

The keyboard opens when you tap into a text field, or with the button at the edge. The row above it has the
keys a phone lacks. A mouse and a keyboard connected to the phone work as well.

The dots at the edge open the menu: trackpad or touch, sound, connection numbers, and the way out.

<img src="menu.png" width="400" alt="The menu while connected">

## Copy, paste and files

Copy text or an image on one side and paste it on the other. What a password manager marks as a password
is never sent.

Files use Tailscale's Taildrop. To send one to the phone, right-click it in Dolphin (Linux) or choose "Send files" in
Pane. To send one to the PC, share it to Tailscale on the phone; it lands in the PC's Downloads folder.

## The lock screen on Windows

When the PC is locked, your phone shows the lock screen: press a key or tap, type your password, press Enter.
Administrator prompts can only be answered on the PC itself, unless you ticked "Administrator prompts" when
installing. To change that, run the installer again.

## When something is wrong

- **"Something is missing".** Pane on the PC says what to install or change. The phone shows the same text.
- **The PC does not answer.** Is it on and awake? Is "Let phones connect" on in Pane on the PC? If a firewall is
  active, [let Pane through](../README.md#install). Away from home, Tailscale has to be connected on both.
- **The PC is not in the list.** Some networks keep devices apart, guest Wi-Fi for example. Use the code.
- **A file does not reach the phone.** Tailscale on the phone needs a folder for received files. Open it there,
  tap your picture or initial, then "Permissions", "Taildrop directory access", "Pick a different directory".
  Android does not allow the Downloads folder itself, but one inside it. This is only needed once, and what you
  tried to send meanwhile arrives by itself.
- **Versions do not match.** Update Pane on both sides.
- **The picture is broken or black.** Settings in the app has a switch for an older kind of video.
- **Windows blocks the installer.** See [why, and what you can do](../README.md#windows).
- **Anything else.** On Linux, `journalctl --user -u pane` says what happened. On Windows, look in the folder
  `%LOCALAPPDATA%\pane`. The log can contain names and addresses of
  your devices, so look through it before you share it.

# Pane

Use your own PC from an Android phone or tablet, over any network. Made for reading, typing and
browsing: sharp text, little delay, and next to no data while nothing moves.

<img src="docs/typing.png" width="400" alt="Typing into a text on the PC from a phone"> <img src="docs/home.png" width="400" alt="The app's first page">

**Today:** Linux with KDE Plasma 6 on Wayland, and Android 11 or later. **Planned:** Windows 11.

- Mirror a monitor, add an extra screen the size of your phone, or open a separate desktop.
- Connects directly at home and through Tailscale elsewhere, and switches between them by itself.
- Send files both ways with Tailscale's Taildrop, from the app, the phone or a right click in Dolphin.
- Text and images you copy on one side can be pasted on the other.
- No account and no server. Every phone has to be paired with the PC first.

## Install

`packaging/build.sh` makes a package for the system it runs on: Arch, Fedora 43, Debian 13 and Ubuntu
26.04. On Fedora, AMD and Intel cards also need `ffmpeg-libs` and `mesa-va-drivers-freeworld` (AMD) or
`intel-media-driver` (Intel) from RPM Fusion, because Fedora's own packages cannot encode this kind of video.
If a firewall is active, let Pane through: `sudo ufw allow Pane`, or
`sudo firewall-cmd --permanent --add-service=pane && sudo firewall-cmd --reload`.

Or from source, for the current user only:

    scripts/install-host.sh                 # PC: builds, installs and starts the service
    scripts/build-android-ndk.sh            # phone: native library, then the app
    (cd android && ./gradlew assembleRelease)

Then open "Pane" on the PC, choose "Pair a phone" and scan the code with the app. The [guide](docs/GUIDE.md) shows the rest.

## More

[Guide](docs/GUIDE.md) · [How it works](ARCHITECTURE.md) · [Privacy](PRIVACY.md) · [Security](SECURITY.md) · [Changes](CHANGELOG.md) ·
[Contributing](CONTRIBUTING.md) · [Design of what comes next](DESIGN.md) · [Roadmap](ROADMAP.md)

License: [GPL-3.0](LICENSE), with parts by [others](packaging/THIRD-PARTY.txt)

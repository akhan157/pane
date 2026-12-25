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

This is a beta. Download the package for your PC and the app for your phone from
[Releases](https://github.com/akhan157/pane/releases/latest), both of the same version.

| System | Install the downloaded file |
|---|---|
| Arch, CachyOS | `sudo pacman -U ./pane-*-x86_64.pkg.tar.zst` |
| Fedora 43 | `sudo dnf install ./pane-*.fc43.x86_64.rpm` |
| Debian 13 | `sudo apt install ./pane_*debian13_amd64.deb` |
| Ubuntu 26.04 | `sudo apt install ./pane_*ubuntu26.04_amd64.deb` |
| Android 11 or later | Open `Pane-*.apk` on the phone and allow the installation |

Then open "Pane" on the PC, choose "Pair a phone" and scan the code with the app. The [guide](docs/GUIDE.md) shows the rest.

On Fedora, AMD and Intel cards also need `ffmpeg-libs` and `mesa-va-drivers-freeworld` (AMD) or
`intel-media-driver` (Intel) from RPM Fusion, because Fedora's own packages cannot encode this kind of video.
If a firewall is active, let Pane through: `sudo ufw allow Pane`, or
`sudo firewall-cmd --permanent --add-service=pane && sudo firewall-cmd --reload`.

### From source

`packaging/build.sh` makes the package for the system it runs on. Or, for the current user only:

    scripts/install-host.sh                 # PC: builds, installs and starts the service
    scripts/build-android-ndk.sh            # phone: native library, then the app
    (cd android && ./gradlew assembleRelease)

## More

[Guide](docs/GUIDE.md) · [How it works](ARCHITECTURE.md) · [Privacy](PRIVACY.md) · [Security](SECURITY.md) · [Changes](CHANGELOG.md) ·
[Contributing](CONTRIBUTING.md) · [Design of what comes next](DESIGN.md) · [Roadmap](ROADMAP.md)

License: [GPL-3.0](LICENSE), with parts by [others](packaging/THIRD-PARTY.txt)

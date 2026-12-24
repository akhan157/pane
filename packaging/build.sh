#!/usr/bin/env bash
# Builds a package for the distribution this runs on, into target/packages. FFmpeg differs too much
# between them for one package that fits all.
#   packaging/build.sh [--no-build]
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$ROOT"
OUT=$ROOT/target/packages
WORK=$ROOT/target/package-work
STAGE=$WORK/root
ABOUT="Use this PC from a phone or tablet"
URL=https://github.com/akhan157/pane
# shellcheck disable=SC1091
. /etc/os-release
# After that file, which has a VERSION of its own.
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

[ "${1:-}" = --no-build ] || cargo build --release --locked -p paned -p pane-im -p pane-app
rm -rf "$WORK"
mkdir -p "$OUT" "$STAGE"

LIB=/usr/lib/pane
put() { install -Dm"$1" "$2" "$STAGE$3"; }
fill() {
    sed "s#@LIB@#$LIB#" "packaging/$1" >"$WORK/filled"
    put "$2" "$WORK/filled" "$3"
}
for bin in paned pane-im pane-app; do
    put 755 "target/release/$bin" "$LIB/$bin"
    strip --strip-unneeded "$STAGE$LIB/$bin"
done
mkdir -p "$STAGE/usr/bin"
# KWin compares the real path of a program with its launcher entry, so these are only links.
ln -s ../lib/pane/paned "$STAGE/usr/bin/paned"
ln -s ../lib/pane/pane-app "$STAGE/usr/bin/pane-app"
for file in io.github.akhan157.pane.host.desktop io.github.akhan157.pane.app.desktop pane-im.desktop; do
    fill "$file" 644 "/usr/share/applications/$file"
done
fill io.github.akhan157.pane.send.desktop 755 /usr/share/kio/servicemenus/io.github.akhan157.pane.send.desktop
fill pane.service 644 /usr/lib/systemd/user/pane.service
put 644 crates/pane-app/ui/icon-lit.svg /usr/share/icons/hicolor/scalable/apps/io.github.akhan157.pane.app.svg
put 644 packaging/pane-firewalld.xml /usr/lib/firewalld/services/pane.xml

case "$ID ${ID_LIKE:-}" in
*debian* | *ubuntu*)
    put 644 packaging/pane.ufw /etc/ufw/applications.d/pane
    put 644 LICENSE /usr/share/doc/pane/copyright
    put 644 packaging/THIRD-PARTY.txt /usr/share/doc/pane/THIRD-PARTY.txt
    mkdir -p "$WORK/debian" "$STAGE/DEBIAN"
    # Finds the packages behind the libraries, with the versions they need at least.
    printf 'Source: pane\n\nPackage: pane\nArchitecture: any\n' >"$WORK/debian/control"
    LIBS=$(cd "$WORK" && dpkg-shlibdeps -O "root$LIB/paned" "root$LIB/pane-im" "root$LIB/pane-app" |
        sed -n 's/^shlibs:Depends=//p')
    echo /etc/ufw/applications.d/pane >"$STAGE/DEBIAN/conffiles"
    cat >"$STAGE/DEBIAN/control" <<EOF
Package: pane
Version: $VERSION-1~$ID$VERSION_ID
Architecture: $(dpkg --print-architecture)
Maintainer: akhan157 <akhan157@users.noreply.github.com>
Section: net
Priority: optional
Homepage: $URL
Installed-Size: $(du -ks "$STAGE" | cut -f1)
Depends: $LIBS, libegl1, libwayland-client0, libxkbcommon0, fonts-dejavu-core | fonts-noto-core, curl, dbus-daemon, xdg-utils, xdg-user-dirs
Recommends: kwin-wayland (>= 4:6), plasma-workspace, libkscreen-bin, va-driver-all, wl-clipboard
Suggests: tailscale
Description: $ABOUT
 Sharp text and little delay, over any network. For KDE Plasma 6 on Wayland.
 The app for Android connects to it.
EOF
    dpkg-deb --root-owner-group --build "$STAGE" "$OUT/pane_$VERSION-1~$ID${VERSION_ID}_$(dpkg --print-architecture).deb"
    ;;
*fedora* | *rhel*)
    put 644 LICENSE /usr/share/licenses/pane/LICENSE
    put 644 packaging/THIRD-PARTY.txt /usr/share/licenses/pane/THIRD-PARTY.txt
    cat >"$WORK/pane.spec" <<EOF
Name: pane
Version: $VERSION
Release: 1%{?dist}
Summary: $ABOUT
License: GPL-3.0-only
URL: $URL
Requires: libglvnd-egl, libwayland-client, libxkbcommon, font(:lang=en), curl, dbus-daemon, xdg-utils, xdg-user-dirs
Recommends: kwin, plasma-workspace, libkscreen, wl-clipboard
%global debug_package %{nil}
%global __os_install_post %{nil}

%description
Sharp text and little delay, over any network. For KDE Plasma 6 on Wayland.
The app for Android connects to it. AMD and Intel cards need ffmpeg-libs and
the freeworld video drivers from RPM Fusion.

%install
cp -a $STAGE/. %{buildroot}/

%files
%license /usr/share/licenses/pane/LICENSE
%license /usr/share/licenses/pane/THIRD-PARTY.txt
/usr/bin/paned
/usr/bin/pane-app
$LIB
/usr/lib/systemd/user/pane.service
/usr/lib/firewalld/services/pane.xml
/usr/share/applications/*.desktop
/usr/share/icons/hicolor/scalable/apps/io.github.akhan157.pane.app.svg
/usr/share/kio/servicemenus/io.github.akhan157.pane.send.desktop
EOF
    rpmbuild -bb --define "_topdir $WORK/rpm" --define "_rpmdir $OUT" --define "_build_name_fmt %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" "$WORK/pane.spec"
    ;;
*arch*)
    put 644 packaging/pane.ufw /etc/ufw/applications.d/pane
    put 644 LICENSE /usr/share/licenses/pane/LICENSE
    put 644 packaging/THIRD-PARTY.txt /usr/share/licenses/pane/THIRD-PARTY.txt
    # The version of FFmpeg this was built with, or it would not start after the next big one.
    AVCODEC=$(ldd "target/release/paned" | sed -n 's/.*libavcodec\.so\.\([0-9]*\) .*/\1/p' | head -1)
    cat >"$WORK/PKGBUILD" <<EOF
pkgname=pane
pkgver=$VERSION
pkgrel=1
pkgdesc="$ABOUT"
arch=(x86_64)
url=$URL
license=(GPL-3.0-only)
depends=(ffmpeg "libavcodec.so=$AVCODEC-64" libpipewire libva libglvnd wayland libxkbcommon fontconfig ttf-font curl gcc-libs dbus xdg-utils xdg-user-dirs)
optdepends=('kwin: the desktop it shows'
            'libkscreen: extra screens and separate desktops'
            'libva-mesa-driver: AMD cards'
            'intel-media-driver: Intel cards'
            'nvidia-utils: Nvidia cards'
            'tailscale: from anywhere, and files')
backup=(etc/ufw/applications.d/pane)
options=(!debug !strip)
package() { cp -a "$STAGE/." "\$pkgdir/"; }
EOF
    # makepkg does not run as root, and in a clean container there is nobody else.
    if [ "$(id -u)" = 0 ]; then
        chown -R nobody "$WORK" "$OUT"
        (cd "$WORK" && setpriv --reuid=nobody --regid=nobody --clear-groups env HOME="$WORK" PKGDEST="$OUT" makepkg -f --nodeps)
    else
        (cd "$WORK" && PKGDEST="$OUT" makepkg -f --nodeps)
    fi
    ;;
*)
    echo "No package for $ID yet. scripts/install-host.sh installs it for one user." >&2
    exit 1
    ;;
esac
ls -l "$OUT"

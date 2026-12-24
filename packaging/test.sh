#!/usr/bin/env bash
# Installs a package on a clean system (as root, in a container), tries it and removes it again.
#   packaging/test.sh DIR_WITH_PACKAGE
set -euo pipefail
cd "$1"
if command -v apt-get >/dev/null; then
    apt-get update -q
    apt-get install -yq --no-install-recommends ./pane_*.deb
    # Only this test uses X11.
    apt-get install -yq --no-install-recommends xvfb xauth libx11-xcb1 libxcursor1 libxi6 libxrandr2 \
        libxkbcommon-x11-0 desktop-file-utils systemd libkscreen-bin weston >/dev/null
    remove() { apt-get purge -yq pane; }
elif command -v dnf >/dev/null; then
    dnf install -yq --setopt=install_weak_deps=False ./pane-*.rpm
    dnf install -yq --setopt=install_weak_deps=False xorg-x11-server-Xvfb desktop-file-utils systemd libkscreen weston
    remove() { dnf remove -yq pane; }
else
    pacman -Syu --noconfirm
    pacman -U --noconfirm ./pane-*.pkg.tar.zst
    pacman -S --noconfirm xorg-server-xvfb desktop-file-utils libkscreen weston
    remove() { pacman -Rn --noconfirm pane; }
fi
fail() { echo "FAILED: $*" >&2; exit 1; }

for bin in paned pane-im pane-app; do
    if ldd "/usr/lib/pane/$bin" | grep "not found"; then fail "$bin misses a library"; fi
done
command -v kscreen-doctor || fail "the package that should have it does not"
desktop-file-validate /usr/share/applications/{io.github.akhan157.pane.host,io.github.akhan157.pane.app,pane-im}.desktop
if grep -r "@LIB@" /usr/lib/systemd/user/pane.service /usr/share/applications /usr/share/kio; then fail "a path is missing"; fi
systemd-analyze verify --user /usr/lib/systemd/user/pane.service || echo "(only a warning: no user session here)"

export HOME=/tmp/pane-home XDG_RUNTIME_DIR=/tmp/pane-run
mkdir -p $HOME $XDG_RUNTIME_DIR
chmod 700 $XDG_RUNTIME_DIR
paned help
paned serve --no-mdns 127.0.0.1:47999 >/tmp/service.log 2>&1 &
SERVICE=$!
sleep 3
kill -0 $SERVICE || fail "the service ended"
paned pair | grep -o "pane://" || fail "no link"
paned clients
timeout 6 xvfb-run -a pane-app >/tmp/app.log 2>&1 && CODE=0 || CODE=$?
cat /tmp/app.log
[ $CODE = 124 ] || fail "the app ended by itself with $CODE"
kill $SERVICE
wait $SERVICE || fail "the service did not stop cleanly"
cat /tmp/service.log
# There is no graphics card here.
grep -q "The graphics card cannot make video yet" /tmp/service.log || fail "it does not say that the encoder is missing"

weston --backend=headless --socket=wayland-9 >/tmp/weston.log 2>&1 &
WESTON=$!
sleep 2
WAYLAND_DISPLAY=wayland-9 XDG_CURRENT_DESKTOP=weston timeout 4 paned serve --no-mdns 127.0.0.1:47999 >/tmp/other.log 2>&1 || true
kill $WESTON || cat /tmp/weston.log
cat /tmp/other.log
grep -q "this is another desktop" /tmp/other.log || fail "it does not say that this desktop will not do"

remove
if find /usr /etc -path /usr/share/doc -prune -o \( -iname "*pane-im*" -o -name "paned" -o -name "io.github.akhan157.pane*" -o -name "pane.service" \) -print | grep .; then
    fail "left something behind"
fi
echo "OK"

#!/bin/bash
# emulator.sh OUT [SECS]: a private desktop for an Android emulator to connect to (default 1 h).
# Pairing links for it: emulator.sh OUT link. NAME=... hides what this PC is called, for pictures.
set -u
HERE=$(dirname "$(realpath "$0")"); BIN=${BIN:-$HERE/../target/release}; PORT=48991
mkdir -p "$1"; OUT=$(realpath "$1")
if [ "${2:-}" = link ]; then
    "$BIN/paned" pair --config-dir "$OUT/config" --port $PORT | grep -om1 'pane://[^ ]*' | sed -E "s#//[^:]+:#//10.0.2.2:#; s#([?&])ts=[^&]*&?#\1#${NAME:+; s#([?&]name=)[^&]*#\1$NAME#}"
elif [ -z "${MASKED:-}" ]; then
    # Input made with uinput would land on the real desktop.
    MASKED=1 exec unshare --user --map-current-user --keep-caps --mount "$0" "$@"
elif [ -z "${INSIDE:-}" ]; then
    mount --bind /dev/null /dev/uinput && [ "$(stat -c%t:%T /dev/uinput)" = 1:3 ] || exit 1
    # Pictures for others should not show what this PC is called.
    if [ -n "${NAME:-}" ]; then
        echo "$NAME" >"$OUT/hostname"; mount --bind "$OUT/hostname" /etc/hostname || exit 1
    fi
    export INSIDE=1 KWIN_WAYLAND_NO_PERMISSION_CHECKS=1
    # Nothing started in here may open the user's own profiles.
    export HOME=$OUT/home XDG_CACHE_HOME=$OUT/cache
    export XDG_CONFIG_HOME=$OUT/config XDG_DATA_HOME=$OUT/data XDG_STATE_HOME=$OUT/state
    mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME"
    mkdir -p "$HOME/Downloads"
    # Never the real one: it would take files that were sent to the user.
    export PANE_TAILSCALE=$OUT/tailscale/tailscale PATH=$OUT/tailscale:$PATH
    # Away from the real desktop's sockets, and short enough for one.
    export PIPEWIRE_RUNTIME_DIR=$XDG_RUNTIME_DIR XDG_RUNTIME_DIR=$(mktemp -d /tmp/pane-emu.XXXX)
    trap 'rm -rf "$XDG_RUNTIME_DIR"' EXIT
    unset WAYLAND_DISPLAY DISPLAY AT_SPI_BUS_ADDRESS
    timeout -k 3 "${2:-3600}" dbus-run-session kwin_wayland --virtual --no-lockscreen --width 1920 --height 1080 \
        --output-count "${OUTPUTS:-2}" --socket pane-emu-$$ --exit-with-session "$0 $OUT" >"$OUT/log" 2>&1
else
    export XDG_CURRENT_DESKTOP=KDE XDG_SESSION_TYPE=wayland
    ${SETUP:-true}
    cp "$HERE/../ARCHITECTURE.md" "$OUT/notes.md"; ${APP:-kwrite "$OUT/notes.md"} >"$OUT/app" 2>&1 &
    RUST_LOG=${RUST_LOG:-info,paned=debug} "$BIN/paned" serve 127.0.0.1:$PORT --no-mdns \
        --config-dir "$OUT/config" --im-socket "$XDG_RUNTIME_DIR/im" >"$OUT/host" 2>&1
fi

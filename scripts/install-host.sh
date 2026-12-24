#!/usr/bin/env bash
# Builds the PC side and installs it for the current user:
#   ~/.local/lib/pane, a systemd user service and launcher entries.
#   install-host.sh [--no-start]
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
LIB=$HOME/.local/lib/pane
APPS=${XDG_DATA_HOME:-$HOME/.local/share}/applications
ICONS=${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/scalable/apps
UNITS=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user

(cd "$ROOT" && cargo build --release -p paned -p pane-im -p pane-app)
MENUS=${XDG_DATA_HOME:-$HOME/.local/share}/kio/servicemenus
mkdir -p "$LIB" "$APPS" "$MENUS" "$UNITS" "$ICONS" "$HOME/.local/bin"
for bin in paned pane-im pane-app; do
    # Replaces the file instead of writing into one that may be running.
    install -m755 "$ROOT/target/release/$bin" "$LIB/$bin.new"
    mv "$LIB/$bin.new" "$LIB/$bin"
done
ln -sf "$LIB/paned" "$HOME/.local/bin/paned"
for file in io.github.akhan157.pane.host.desktop io.github.akhan157.pane.app.desktop pane-im.desktop; do
    sed "s#@LIB@#$LIB#" "$ROOT/packaging/$file" >"$APPS/$file"
done
# "Send to a device" in the file manager, which only trusts it if it is executable.
sed "s#@LIB@#$LIB#" "$ROOT/packaging/io.github.akhan157.pane.send.desktop" >"$MENUS/io.github.akhan157.pane.send.desktop"
chmod +x "$MENUS/io.github.akhan157.pane.send.desktop"
install -m644 "$ROOT/crates/pane-app/ui/icon-lit.svg" "$ICONS/io.github.akhan157.pane.app.svg"
# What versions up to 0.2 called these files.
rm -f "$APPS"/dev.pane.{host,app,pair}.desktop "$MENUS/dev.pane.send.desktop" "$ICONS/dev.pane.app.svg"
AUTOSTART=${XDG_CONFIG_HOME:-$HOME/.config}/autostart
if [ -e "$AUTOSTART/dev.pane.app.desktop" ]; then
    sed "s/dev\.pane\.app/io.github.akhan157.pane.app/" "$AUTOSTART/dev.pane.app.desktop" \
        >"$AUTOSTART/io.github.akhan157.pane.app.desktop"
    rm "$AUTOSTART/dev.pane.app.desktop"
fi
sed "s#@LIB@#$LIB#" "$ROOT/packaging/pane.service" >"$UNITS/pane.service"
# KWin reads from this cache which programs may capture the screen.
kbuildsycoca6 >/dev/null 2>&1 || true
systemctl --user daemon-reload
systemctl --user enable pane.service
if [ "${1:-}" != --no-start ]; then
    systemctl --user restart pane.service
    # Pane saves these files now. Two receivers would each get some of them.
    systemctl --user disable --now taildrop-receive.service 2>/dev/null || true
fi
echo "Installed. Open \"Pane\" from the launcher to pair a phone."

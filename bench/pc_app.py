#!/usr/bin/env python3
"""Uses the PC app on a hidden desktop the way a person would, through its accessible names.

  export APP="$PWD/bench/pc_app.py" SETUP="$PWD/bench/pc_app.py setup"
  OUTPUTS=1 bench/emulator.sh OUT 80; cat OUT/app

Pictures of every page end up in OUT. The app runs with a configuration of its own, so the installed
service and the login settings are not touched.
"""
import http.server, json, os, re, shutil, subprocess, sys, threading, time

import gi
gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, Gio, GLib

HERE = os.path.dirname(os.path.realpath(__file__))
BIN = os.environ.get("BIN", f"{HERE}/../target/release")
CONFIG = os.environ["XDG_CONFIG_HOME"]
OUT = os.path.dirname(CONFIG)
TS = os.path.dirname(os.environ["PANE_TAILSCALE"])
DAEMON = "paned serve 127.0.0.1:48991"


def nodes(node):
    yield node
    for i in range(node.get_child_count()):
        if child := node.get_child_at_index(i):
            yield from nodes(child)


def shown():
    try:
        desktop = Atspi.get_desktop(0)
        apps = [desktop.get_child_at_index(i) for i in range(desktop.get_child_count())]
        return [n for app in apps if app and app.get_name() == "pane-app" for n in nodes(app) if n.get_name()]
    except GLib.GError:  # it changed while being read
        return []


def until(what, test, seconds=6):
    end = time.time() + seconds
    while time.time() < end:
        try:
            result = test()
        except GLib.GError:  # gone since it was found
            result = None
        if result:
            print("ok  ", what, flush=True)
            return result
        time.sleep(0.1)
    raise SystemExit(f"FAIL {what}; on screen: {[n.get_name() for n in shown()]}")


def says(text):
    until(f"says {text!r}", lambda: any(re.search(text, n.get_name()) for n in shown()))


def press(name):
    find = lambda: [n for n in shown() if n.get_name() == name and n.get_role_name() != "label"]
    until(f"press {name!r}", find)[0].do_action(0)
    time.sleep(0.4)


def maximize():
    """And back, the second time."""
    subprocess.run(["busctl", "--user", "call", "org.kde.kglobalaccel", "/component/kwin", "org.kde.kglobalaccel.Component",
                    "invokeShortcut", "s", "Window Maximize"], check=True)
    time.sleep(0.8)


def picture(name):
    time.sleep(0.6)
    subprocess.run(["spectacle", "-bnfo", f"{OUT}/{name}.png"], timeout=15, stderr=subprocess.DEVNULL)


def phone():
    cmd = [f"{BIN}/paned", "pair", "--config-dir", CONFIG, "--port", "48991"]
    uri = re.search(r"pane://\S+", subprocess.run(cmd, capture_output=True, text=True).stdout)[0]
    uri = re.sub(r"//[^:]+:", "//127.0.0.1:", re.sub(r"&?(token|ts)=[^&]*", "", uri))
    os.makedirs(f"{OUT}/look", exist_ok=True)
    return subprocess.Popen([f"{HERE}/target/release/pane-bench", "look", uri, f"{OUT}/look"],
                            env={**os.environ, "MODE": "mirror"}, text=True, bufsize=1,
                            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def ended():
    return open(f"{OUT}/host").read().count("Session ended")


def click(client, name):
    """Through the stream, as a finger on the phone would."""
    node = next(n for n in shown() if n.get_name() == name and n.get_role_name() != "label")
    box = node.get_extents(Atspi.CoordType.WINDOW)
    # KWin puts a first window in the middle: 800 x 620 below a title bar of 28.
    x, y = 560 + box.x + box.width / 4, 244 + box.y + box.height / 2
    print(f"click {x / 1920} {y / 1080}", file=client.stdin)


def key(client, code):
    print(f"key {code}", file=client.stdin)


def settings():
    try:
        return json.load(open(f"{CONFIG}/settings.json"))
    except FileNotFoundError:
        return {"share_clipboard": True}


TAILSCALE = """#!/bin/sh
cd %s || exit 1
case "$1 $2" in
"status --json") cat status ;;
"file get")
    for to; do :; done
    while [ -z "$(ls inbox)" ]; do sleep 0.1; done
    for f in inbox/*; do
        cp "$f" "$to/"
        echo "wrote ${f#inbox/} as $to/${f#inbox/} ($(($(wc -c <"$f"))) bytes)"
        rm "$f"
    done ;;
"file cp") sleep 2; cp "$3" out/ ;;
esac
"""


NOTIFICATIONS = """<node><interface name='org.freedesktop.Notifications'>
<method name='Notify'><arg type='s'/><arg type='u'/><arg type='s'/><arg type='s'/><arg type='s'/><arg type='as'/>
  <arg type='a{sv}'/><arg type='i'/><arg type='u' direction='out'/></method>
<method name='CloseNotification'><arg type='u'/></method>
<signal name='ActionInvoked'><arg type='u'/><arg type='s'/></signal>
<signal name='NotificationClosed'><arg type='u'/><arg type='u'/></signal>
</interface></node>"""


def notifications():
    """Shows none, but keeps a record, and presses what is written to TS/press."""
    shown_ids = []

    def call(bus, _sender, path, name, method, args, reply):
        if method == "Notify":
            shown_ids.append(len(shown_ids) + 1)
            log(f"shown {args[3]} | {args[4]} | {args[5]}")
            reply.return_value(GLib.Variant("(u)", (shown_ids[-1],)))
        else:
            log(f"closed {args[0]}")
            reply.return_value(None)

    def log(line):
        with open(f"{TS}/notifications", "a") as f:
            f.write(line + "\n")

    def look():
        if os.path.exists(f"{TS}/press"):
            key = open(f"{TS}/press").read()
            os.remove(f"{TS}/press")
            bus.emit_signal(None, "/org/freedesktop/Notifications", "org.freedesktop.Notifications",
                            "ActionInvoked", GLib.Variant("(us)", (shown_ids[-1], key)))
        return True

    bus = Gio.bus_get_sync(Gio.BusType.SESSION)
    bus.register_object("/org/freedesktop/Notifications", Gio.DBusNodeInfo.new_for_xml(NOTIFICATIONS).interfaces[0], call)
    Gio.bus_own_name_on_connection(bus, "org.freedesktop.Notifications", 0)
    GLib.timeout_add(100, look)
    GLib.MainLoop().run()


def notified(text):
    until(f"notified {text!r}", lambda: text in open(f"{TS}/notifications").read())


def press_notification(key):
    with open(f"{TS}/press.new", "w") as f:
        f.write(key)
    os.rename(f"{TS}/press.new", f"{TS}/press")


def opened(path):
    until(f"opened {os.path.basename(path)}", lambda: os.path.exists(f"{TS}/opened") and path in open(f"{TS}/opened").read().splitlines())
    os.remove(f"{TS}/opened")


def fake_tailscale():
    for name in ("inbox", "out"):
        os.makedirs(f"{TS}/{name}", exist_ok=True)
    peer = {"DNSName": "test-phone.example.", "Online": True, "TaildropTarget": 1, "TailscaleIPs": ["100.64.0.9"]}
    with open(f"{TS}/status", "w") as f:
        json.dump({"BackendState": "Running", "Peer": {"a": peer}}, f)
    with open(f"{TS}/tailscale.new", "w") as f:
        f.write(TAILSCALE % TS)
    os.chmod(f"{TS}/tailscale.new", 0o755)
    os.rename(f"{TS}/tailscale.new", f"{TS}/tailscale")
    # Stands in for the programs that would open a file.
    with open(f"{TS}/xdg-open", "w") as f:
        f.write(f'#!/bin/sh\nprintf "%s\\n" "$1" >>{TS}/opened\n')
    os.chmod(f"{TS}/xdg-open", 0o755)
    open(f"{TS}/notifications", "w").close()
    subprocess.Popen([sys.executable, __file__, "notifications"], stdin=subprocess.DEVNULL)
    with open(f"{TS}/photo", "w") as f:
        f.write("x" * 5000)


def files(command):
    """Arriving, sending from the file manager, and choosing files in the app."""
    downloads = f"{os.environ['HOME']}/Downloads"
    os.rename(f"{TS}/photo", f"{TS}/inbox/Holiday photo.jpg")
    says("Holiday photo.jpg")
    says("Just now")
    until("the file is whole", lambda: open(f"{downloads}/Holiday photo.jpg").read() == "x" * 5000)
    picture("7-received")
    notified("A file has arrived | Holiday photo.jpg")
    press_notification("open")
    opened(f"{downloads}/Holiday photo.jpg")
    press("Open Holiday photo.jpg")
    opened(f"{downloads}/Holiday photo.jpg")
    press("Show all in folder")
    opened(downloads)
    subprocess.run([*command, "--send", f"{TS}/status", f"{TS}/tailscale"], timeout=5, check=True)
    says("Send 2 files")
    says("test-phone")
    picture("8-send")
    press("Send test-phone")
    says("Sending file 1 of 2")
    picture("9-sending")
    says("Sent 2 files to test-phone")
    until("both went out", lambda: sorted(os.listdir(f"{TS}/out")) == ["status", "tailscale"])
    press("Close")
    until("the note is gone", lambda: not any("Sent 2 files" in n.get_name() for n in shown()))
    subprocess.run([*command, "--send", f"{TS}/status"], timeout=5, check=True)
    says("Send “status”")
    press("Send test-phone")
    says("Sending 1 file")
    press("Stop")
    until("stopped", lambda: not any("Sending" in n.get_name() for n in shown()))


def main():
    time.sleep(1.5)
    subprocess.Popen(["/usr/lib/at-spi2-registryd"], stderr=subprocess.DEVNULL)
    subprocess.run("busctl --user set-property org.a11y.Bus /org/a11y/bus org.a11y.Status IsEnabled b true", shell=True)
    # A copy, to be replaced below as an update would.
    class Releases(http.server.BaseHTTPRequestHandler):
        """What GitHub does when asked for the newest release."""
        asked = []

        def do_GET(self):
            self.asked.append(dict(self.headers))
            self.send_response(302)
            self.send_header("Location", "https://github.com/akhan157/pane/releases/tag/v99.1.0")
            self.end_headers()

        def log_message(self, *_):
            pass

    web = http.server.HTTPServer(("127.0.0.1", 0), Releases)
    threading.Thread(target=web.serve_forever, daemon=True).start()
    os.environ["PANE_RELEASES"] = f"http://127.0.0.1:{web.server_port}/"
    program = f"{OUT}/pane-app"
    shutil.copy(f"{BIN}/pane-app", program)
    command = [program, "--config-dir", CONFIG]
    app = subprocess.Popen(command)
    says("Nobody is connected")
    says("No phone is paired")
    says("Pane 99.1.0 is out")
    until("asked once, without a word about this PC",
          lambda: len(Releases.asked) == 1 and set(Releases.asked[0]) == {"Host", "User-Agent", "Accept"})
    maximize()  # Only what is in view can be pressed.
    says("Source code and licenses")
    picture("1-update")
    press("Tell me about new versions")
    until("no more about it", lambda: not any("99.1.0" in n.get_name() for n in shown()))
    until("remembered", lambda: open(f"{CONFIG}/updates").read().startswith("off"))
    maximize()
    picture("1-empty")
    press("Pair a phone")
    says("another 60 minutes")
    picture("2-pair")
    press("Copy as link")
    link = subprocess.run(["wl-paste"], capture_output=True, text=True, timeout=5).stdout
    until("link is on the clipboard", lambda: link.startswith("pane://"))
    code = subprocess.run(["zbarimg", "-q", "--raw", f"{OUT}/2-pair.png"], capture_output=True, text=True).stdout
    until("a camera reads the same link", lambda: code.strip() == link.strip())
    press("Back")

    client = phone()
    says("Let “.*” in")
    picture("3-asking")
    notified("Allow a new device to control this PC?")
    press("Allow")
    until("the question goes away", lambda: "closed 1" in open(f"{TS}/notifications").read())
    says("is connected")
    picture("4-connected")
    press("Let phones connect")
    says("This ends the connection")
    press("Keep on")
    click(client, "Share the clipboard")
    until("a click switches a setting", lambda: not settings()["share_clipboard"])
    client.stdin.flush()
    SPACE, ENTER, TAB = 57, 28, 15
    for _ in range(5):  # Pair a phone, Disconnect, Remove, Send files, Let phones connect
        key(client, TAB)
    key(client, SPACE)
    says("This ends the connection")
    picture("6-focus")
    key(client, SPACE)
    key(client, TAB)
    key(client, ENTER)
    says("Nobody is connected")
    press("Remove")
    says("has to be paired again")
    picture("5-remove")
    press("Remove")
    says("No phone is paired")
    until("phone is out", lambda: ended() == 1)
    client = phone()
    says("Let “.*” in")
    press_notification("allow")
    says("is connected")
    press("Remove")
    press("Remove")
    # The phone would leave by itself after six seconds.
    until("phone is out again", lambda: ended() == 2, seconds=2)

    files(command)
    ticks = lambda: sum(map(int, open(f"/proc/{app.pid}/stat").read().split()[13:15]))
    before = ticks()
    time.sleep(3)
    used = ticks() - before
    until(f"idle: {used} ticks in 3 s", lambda: used <= 1)
    shutil.copy(f"{BIN}/pane-app", program + ".new")
    os.replace(program + ".new", program)
    subprocess.run([*command, "--pair"], timeout=5, check=True)
    says("point its camera")
    until("still the first one", lambda: app.poll() is None)
    link = lambda: os.readlink(f"/proc/{app.pid}/exe")
    until("runs the old program", lambda: link().endswith(" (deleted)"))
    until("has started the new one by itself", lambda: link() == program, 25)
    says("Nobody is connected")
    app.terminate()
    print("RESULT ok")


if sys.argv[1:] == ["setup"]:
    sys.exit(fake_tailscale())
if sys.argv[1:] == ["notifications"]:
    sys.exit(notifications())
try:
    main()
finally:
    subprocess.run(["pkill", "-f", f"{HERE}/pc_app.py notifications"])
    subprocess.run(["pkill", "-f", DAEMON])

"""A window with one text field. Writes the field's text to argv[1] whenever it changes."""
import sys
import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk

def start(app):
    win = Gtk.ApplicationWindow(application=app, title="check")
    entry = Gtk.Entry(margin_top=60, margin_start=40, margin_end=40, valign=Gtk.Align.START)
    save = lambda *_: open(sys.argv[1], "w").write(entry.get_text())
    entry.connect("changed", save)
    entry.connect("activate", lambda *_: open(sys.argv[1] + ".enter", "w").write("yes"))
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    box.append(entry)
    area = Gtk.Box(vexpand=True)
    box.append(area)
    click = Gtk.GestureClick()
    click.connect("pressed", lambda _g, _n, x, y: open(sys.argv[1] + ".click", "w").write("yes"))
    area.add_controller(click)
    win.set_child(box)
    win.maximize()
    win.present()
    entry.grab_focus()

app = Gtk.Application()
app.connect("activate", start)
app.run()

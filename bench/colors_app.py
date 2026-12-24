import gi
gi.require_version("Gtk","4.0")
from gi.repository import Gtk,Gdk
C=["#000000","#202020","#404040","#606060","#808080","#c0c0c0","#ffffff","#ff0000","#00ff00","#0000ff","#3e5a6d","#607b8c"]
def go(app):
    w=Gtk.ApplicationWindow(application=app); b=Gtk.Box(homogeneous=True)
    p=Gtk.CssProvider(); p.load_from_string("".join(f".c{i}{{background:{c}}}" for i,c in enumerate(C)))
    Gtk.StyleContext.add_provider_for_display(Gdk.Display.get_default(),p,900)
    for i in range(len(C)):
        x=Gtk.Box(hexpand=True,vexpand=True); x.add_css_class(f"c{i}"); b.append(x)
    w.set_child(b); w.fullscreen(); w.present()
a=Gtk.Application(); a.connect("activate",go); a.run()

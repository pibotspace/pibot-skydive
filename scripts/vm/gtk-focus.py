#!/usr/bin/env python3
# Test window for the Linux probe (GTK 3, publishes AT-SPI): focuses a password entry, a plain
# entry or a multi-line text view, by the first argument: password | plain | text.
import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk  # noqa: E402

mode = sys.argv[1] if len(sys.argv) > 1 else "plain"
win = Gtk.Window(title=f"skydive {mode}")
win.set_default_size(420, 240)
win.move(160, 140)
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
plain = Gtk.Entry()
secret = Gtk.Entry()
secret.set_visibility(False)
view = Gtk.TextView()
view.set_size_request(400, 140)
for w in (plain, secret, view):
    box.pack_start(w, False, False, 0)
win.add(box)
win.connect("destroy", Gtk.main_quit)
win.show_all()
target = {"password": secret, "plain": plain, "text": view}[mode]
GLib.idle_add(lambda: (win.present(), target.grab_focus(), False)[-1])
Gtk.main()

# Privacy

Pane has no accounts, no servers of its own and no statistics. Its makers receive nothing about you, your devices or
what you do with them.

**What travels between your PC and your phone:** the picture, sound, what you type and point at, and what
you copy if sharing the clipboard is on. It goes directly from one to the other, encrypted, and only to
devices you have allowed. Entries that a password manager marks as secret are not copied over. If you use
Tailscale, your data may pass through its relays, which cannot read it.

**On your own network** the PC announces its name, address and the fingerprint of its key, so that your
phone can find it. `paned serve --no-mdns` turns that off.

**What is stored on the PC:** the names and keys of allowed devices and when they last connected, your
settings, the names of the last files received, and a log in the system journal with device names, addresses
and connection numbers. No pictures, text or keystrokes. On Windows all of this, the log
included, is in `%LOCALAPPDATA%\pane`. It stays when Pane is uninstalled, so that a reinstall knows your phones;
delete the folder to be rid of it.

**What is stored on the phone:** the names, addresses and keys of your PCs, your settings and the last picture
of each desktop for the home screen. "Show desktops on the home screen" turns the pictures off and deletes
them. None of it is included in Android's backups.

**The camera** is only used while you scan a pairing code, and its pictures never leave the phone's memory.

**New versions:** once a day, the app and the PC app ask GitHub which version of Pane is the newest. GitHub
sees your internet address, as with any website, but nothing about your devices. "Tell me about new
versions" turns this off. An app that came from a store does not ask.

**Files** are sent by Tailscale's Taildrop, under Tailscale's privacy policy.

Removing the app from the phone deletes everything it stored. On the PC, that is `~/.config/pane`.

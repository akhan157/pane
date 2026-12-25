# Security

A device you allow has the same control over the PC as someone sitting in front of it. Please report
anything that lets someone else get there, or that crashes or leaks something, **privately**: on GitHub,
under "Security", "Report a vulnerability". Please do not open a public issue for it.

You can expect a first answer within a week. Only the newest version gets fixes. There is no reward
except being named, if you like.

[Who gets in](ARCHITECTURE.md) describes how pairing works and what it cannot protect against.

On Windows, two small services of Pane run with the rights of the system, and only while they are needed.
Neither can be reached over the network.

- `PaneScreen` adds the extra screen. Programs on the same PC can ask it, and requests consist of numbers.
- `PaneSecureDesktop` shows the lock screen to your devices and passes on what you type there. It only
  answers the installed `paned.exe`.

A harmful program that already runs under your account can take over `paned.exe`, as it can take over
your other programs. Through it, it could then see the lock screen and press keys there. It still needs
your password to unlock the PC, but it could reveal what you are typing into the password field.

When installing, you can also choose to answer administrator prompts from your phone. It is off unless
you do, and counts for everyone who uses the PC. With it, a harmful program that already runs under your
account could use Pane to press "Yes" itself, or to control programs that run as administrator. An
account without administrator rights does not protect from that: it could read the password that an
administrator types into a prompt. Leave it off if you rely on those prompts.

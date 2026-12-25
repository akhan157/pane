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

When installing, you can also choose to answer administrator prompts from your phone. It is off unless
you do. With it, a harmful program that already runs under your account could use Pane to press "Yes"
itself. Leave it off if you rely on those prompts, or work with an account that has to enter a password.

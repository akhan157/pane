# Security

A device you allow has the same control over the PC as someone sitting in front of it. Please report
anything that lets someone else get there, or that crashes or leaks something, **privately**: on GitHub,
under "Security", "Report a vulnerability". Please do not open a public issue for it.

You can expect a first answer within a week. Only the newest version gets fixes. There is no reward
except being named, if you like.

[Who gets in](ARCHITECTURE.md) describes how pairing works and what it cannot protect against.

On Windows, one part of Pane runs with the rights of the system: the service `PaneScreen`, which adds the
extra screen. It takes requests only from programs on the same PC, and these consist of numbers.

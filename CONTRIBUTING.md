# Contributing

## Where help is wanted

Everything open to take is marked
[help wanted](https://github.com/akhan157/pane/issues?q=is%3Aissue%20state%3Aopen%20label%3A%22help%20wanted%22).
Smaller tasks to start with are marked
[good first issue](https://github.com/akhan157/pane/issues?q=is%3Aissue%20state%3Aopen%20label%3A%22good%20first%20issue%22).
Leave a comment before you start, so that two people do not do the same.

- **Encoding on the graphics card on Windows**, for AMD, Nvidia and Intel. The biggest gap, and it needs
  someone who has the card.
- **Trying Pane on real hardware**: Windows 11 on any PC, Nvidia cards on Linux, and phones and tablets of
  all kinds. No programming needed: tell us
  [how it went](https://github.com/akhan157/pane/issues/new?template=hardware.yml), also if all is well.

[ROADMAP.md](ROADMAP.md) has the rest, and what is not planned. [ARCHITECTURE.md](ARCHITECTURE.md) describes
how Pane works, [DESIGN.md](DESIGN.md) why.

## Reporting a bug

Bug reports help most with the output of `paned probe`, the log (`journalctl --user -u pane`, on Windows in
`%LOCALAPPDATA%\pane`), and your card, system and phone. Look through them for names and addresses first.

## Changing something

Before larger changes, please open an issue. A change should come with a test, and pass what CI runs:

    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    scripts/licenses.py --check
    (cd android && ./gradlew testDebugUnitTest lintDebug)

Anything that could affect delay or the amount of data has to be measured, with `bench/run.sh`.
Contributions are under the [GPL-3.0](LICENSE), like everything else here.

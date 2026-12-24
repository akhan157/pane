# Contributing

Bug reports help most with the output of `paned probe`, `journalctl --user -u pane`, and your card,
distribution, Plasma version and phone. Look through them for names and addresses first.

Before larger changes, please open an issue. A change should come with a test, and pass what CI runs:

    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    scripts/licenses.py --check
    (cd android && ./gradlew testDebugUnitTest lintDebug)

Anything that could affect delay or the amount of data has to be measured, with `bench/run.sh`.
Contributions are under the [GPL-3.0](LICENSE), like everything else here.

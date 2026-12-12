# Design Concerns & Technical Debt

Items that aren't bugs but represent fragility, suboptimal patterns, or deferred decisions worth revisiting. Each entry is a self-contained per-concern doc with priority, context, risk, mitigation options, and re-evaluation triggers — pick one when its trigger condition fires (a related bug surfaces, an upstream change lands, a sprint has slack).

## Architecture

- [Zenoh idiom audit against zenoh 1.9.0 (2026-07-12)](zenoh-idiom-audit.md) — its fixes landed; what remains is the "don't fix these" list and the accepted smells
- [A poll-only network backend can't confirm its screen actions (no such backend yet)](poll-only-screen-verify.md)
- [MAC enrichment doesn't check the address's IP family](enrich-no-family-check.md)

## Testing

- [Intermittent test failures (a session screencast test, a GUI callbacks test)](intermittent-tests.md)
- [Reads of a client's mirror that an rpc's answer can outrun (the window's fetch after creating a profile; two session tests that sleep)](mirror-reads-behind-an-rpc.md)
- [Stream detectors not yet field-validated (krdp, RustDesk, PipeWire, logind)](stream-detector-validation.md)
- [An LG C3 may ignore CEC `<Standby>` just after waking (unconfirmed)](cec-standby-ignored-after-wake.md)

## Build & CI

- [CI test-ci pipeline depends on `cargo llvm-cov show-env` workaround](test-ci-cargo-llvm-cov-show-env.md)
- [Stray `.profraw` files outside `target/` from instrumented binaries](profraw-stray-files-outside-target.md)
- [zenoh pins an lz4_flex with a decompression advisory (unreachable: compression is off)](lz4-flex-advisory.md)

## CLI

- [CLI `pair` gets no vendor schema defaults](cli-pair-vendor-fields.md)
- [The CLI handles a closed pipe itself, not through SIGPIPE (until Rust's `on_broken_pipe` stabilizes)](cli-closed-pipe.md)

## GUI

- [Slint `unstable-winit-030` feature dependency](slint-unstable-winit-030.md)
- [Slint `ComboBox` dropdown clipped by the window](slint-combobox-popup-clipped.md)
- [Slint compiler/runtime gotchas hit building the GUI (all worked around)](slint-gotchas.md)
- [`ThemedSwitch` writes its own value, so a switch can stop following its setting (found in CtrlAssist's copy; five uses here unchecked)](themed-switch-own-value.md)
- [A level control holds the level it asked for when the TV settles on another (a clamped write; unobserved)](control-holds-a-level-the-tv-adjusted.md)
- [What a click on the tray's icon does was read, not clicked (the window's left click on Plasma, a double click on GNOME's AppIndicator extension)](tray-clicks-unobserved.md)

## Packaging & deployment

- [Packaged greeter socket access — solved via a daemon group ACL (Fedora, Ubuntu and NixOS)](greeter-packaged-socket-access.md)
- [The daemon takes its sleep and shutdown inhibitors separately (systemd#33834 workaround for Ubuntu 24.04 bases)](logind-combined-inhibitor.md)

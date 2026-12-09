# Tray notification settings: a `tray.toml` that doesn't parse

The tray persists its notification switches to `tray.toml` as top-level keys, one per switch of `NotificationSettings` (`tisvlay-protocol`'s `rpc.rs`), plus a `version`. A switch the file leaves out is on (the file is read as a partial over the defaults, `SettingsFile` in `tisvlay-tray`'s `notify.rs`), so a hand edit may hold only the switch it turns off. A file that doesn't parse at all (a syntax error, a switch that isn't `true` or `false`) is still handled worse than a refusal:

- **At startup** the tray falls back to the defaults (`load_settings(..).unwrap_or_default()` in `tisvlay-tray`), silently: every switch on, nothing logged.
- **On reload** it refuses the file (`store-unreadable`), which at least says so.
- **On the next settings write** (a toggle in the GUI), the store treats the unparsed file as an edit nobody reloaded and moves it aside to `tray.toml.edited` before writing the defaults over it (`keep_unreloaded_edit` in `tisvlay-runtime`'s `fs.rs`).

Hand-editing the file is a supported path (the GUI's **Config** button opens it). A misspelled switch is the quiet case: it is an unknown key, ignored, and the switch it meant stays on. That is [strict-decoding.md](strict-decoding.md)'s question of how the stores treat fields they don't expect.

**Path:** log the parse error at startup, at least; refusing unknown keys follows whatever the strict-decoding work decides for the stores.

**Trigger:** a user reports a hand edit of `tray.toml` that the tray ignored or replaced, or the strict-decoding work picks a policy for the stores.

The D-Bus-era items once filed here (a shared trait over the per-service clients, converging their proxy property caches) went with the served D-Bus stack.

# Tray notification settings: a key `tray.toml` doesn't know

The tray persists its notification switches to `tray.toml` as top-level keys, one per switch of `NotificationSettings` (`tisvlay-protocol`'s `rpc.rs`), plus a `version`. The file is strict about the switches, by the maintainer's decision: it holds every one, and a file that leaves one out or misspells it doesn't parse (the error names the missing switch). What the tray does with a file it can't parse:

- **At startup** it starts from the defaults, every switch on, and logs a warning with the parse error and the file (`run` in `tisvlay-tray`'s `lib.rs`). The file is left as it is.
- **On reload** it refuses the file (`store-unreadable`), with the same parse error.
- **On the next settings write** (a toggle in the GUI), the store treats the unparsed file as an edit nobody reloaded and moves it aside to `tray.toml.edited`, with a warning, before writing a whole file (`keep_unreloaded_edit` in `tisvlay-runtime`'s `fs.rs`).

What is left open is the other direction. A key that isn't a switch, beside all the switches, is ignored: the persisted form flattens the switches next to `version`, and serde can't refuse unknown fields through a flatten. A misspelled switch is caught only because the switch it meant is then missing. That is [strict-decoding.md](strict-decoding.md)'s question of how the stores treat fields they don't expect.

**Path:** whatever the strict-decoding work decides for the stores; for this file it means a persisted form that names its keys, or a check of the parsed table's keys against the switches.

**Trigger:** the strict-decoding work picks a policy for the stores, or a user reports a stray key in `tray.toml` that hid a mistake.

The D-Bus-era items once filed here (a shared trait over the per-service clients, converging their proxy property caches) went with the served D-Bus stack.

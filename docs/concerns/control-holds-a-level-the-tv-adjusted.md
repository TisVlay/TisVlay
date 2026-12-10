## A control holds the level it asked for when the TV settles on another

**Priority**: low
**Found by**: the 2026-12 workspace review

### Context

The tray's scroll and the window's level rows keep a written level on screen until the TV reports that same level (the `Reconciler` in `tisvlay-runtime`). The gate exists because a TV reports levels on the way to the one asked for: on an LG TV the backlight write's reply comes before the panel's ramp, and without the gate each ramp report became the base of the next scroll step.

A write the TV refuses releases the gate, and the control goes back to the TV's level. A write the TV accepts and then adjusts, by clamping it to a limit or rounding it, doesn't: the level asked for never arrives, so the control stays on it until the user moves that control again.

Opening the gate at the first report after the write's ack was considered and not built. An ack means the backend's call returned, not that the TV has settled, so the first report after it can be a ramp step. A report from before the ack can also reach a client after it, because the reply and the state sample travel separately. A ramp step and a clamped final level look the same to a client without waiting to see whether more reports follow, which would be a new timer.

One thing to settle on hardware before any of the options: [docs/lg/webos.md](../lg/webos.md) notes that TisVlay's own backlight writes don't appear to produce subscription updates, which contradicts the ramp reports described above. If that note is the true one, a backlight gate doesn't reopen after a write at all.

### Risk

Low. No supported TV is known to clamp a level inside the range its capability advertises. The symptom would be a slider in the window showing a level the TV doesn't hold, or the tray's next scroll step starting from it.

### Mitigation options

- **Leave it** (chosen). The gate's protection against ramp reports matters on every backlight scroll; the clamp case is unobserved.
- **The set rpcs reply with the level the TV holds**, read back by the backend after the write, and the client aims its gate at that. A wire change and one more round trip per write, and it needs a check that an LG backlight read-back gives the target and not a ramp step.
- **Open the gate on ack for volume only**, which an LG TV applies at once. A per-attribute rule in the clients, or a capability saying which attributes ack when settled.

### Re-evaluation triggers

- A TV or backend is found that clamps or rounds a level it accepted.
- A control is reported stuck on a level the TV doesn't show.

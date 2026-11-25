# The tray's scroll wheel counted in notches

A scroll over the tray icon steps at least once per report from the status-notifier host. A wheel's notch arrives as a burst of reports that add up to a little more than one notch of 120, by an amount that varies (168 to 204 was measured on one wheel, its reports up to 0.2 s apart), so one click of the wheel can step twice, and a touchpad's fine scroll steps on every report.

CtrlAssist's tray, copied from this one, adds reports up until they reach a notch, steps once, keeps the remainder toward the next, drops the remainder when the direction turns, and forgets it after the wheel has been still for 0.3 s: its `crates/ctrlassist-tray/src/tray.rs`, the `wheel` and `turned` fields and the scroll handler.

**Path forward.** Copy the accumulator into `tray.rs`'s scroll handler.

**Trade-offs.** One duration, the stillness after which a part-turned notch is forgotten, which is the user's hand and not a timeout on anything. Small.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

# `ThemedSwitch` writes its own value

`ThemedSwitch` in `widgets.slint` sets `root.checked = !root.checked` when activated and then fires `toggled`, on the std `Switch`'s contract, and its comment says callers re-sync through the model. In Slint, setting a property removes the binding it had, so after one toggle the switch no longer follows the value it was bound to.

CtrlAssist's copy had the same widget and found what that costs: a switch turned on in the window and then turned off from the tray stayed on, and a change the daemon refused left the switch flipped, because re-showing a snapshot that hadn't changed re-synced nothing. Its fix made `checked` an input the switch never writes: activating it only fires `toggled(!checked)`, and the value shown is always the model's (its commit `0ae3cb1`, "switches follow their value, changes land in order, a silent window is refused").

There are five uses here: the settings pane's notification switches, a profile's boolean fields, and three in the TV detail. Each has its own re-sync, which wasn't read for whether it runs when the model's value is unchanged, the case that failed in CtrlAssist.

**Risk.** Medium if any use fails to re-sync on a refused or outside change: the window then shows a setting as other than it is. Not seen here.

**Mitigation.** The re-sync each caller does.

**Closes when.** Each of the five uses has been tried against a refused change and a change made from the tray or the CLI, or the switch is given CtrlAssist's contract.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

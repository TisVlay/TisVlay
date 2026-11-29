# List rows updated in place, so focus and scroll survive a change

The window hands Slint a new `VecModel::from(...)` for a list each time its data changes, about fifty places. Slint then destroys and makes again every component a `for` builds from that model: a detail being looked at scrolls back to its top and the control with keyboard focus is gone, after every change the daemon reports and after every change made in a form. Focus restoration by id hides part of this.

CtrlAssist's window, copied from this one, replaces the rows' data in the model Slint already has wherever the new rows are the same things as before, and makes a new model only when they aren't: `sync(current, new, same)` in its `crates/ctrlassist-gui-app/src/models.rs`, about thirty lines.

**Path forward.** Copy `sync` and use it at each list whose rows have an identity (a TV's UUID, a profile's name). Start with the lists behind detail panes that scroll, where the loss is most visible.

**Trade-offs.** Each call site has to say when two rows are the same thing. Where the focus restoration already masks the rebuild, the gain is the scroll position and less work per update; it isn't known how much of the window's behavior leans on a rebuild happening. CtrlAssist itself still has three lists it hasn't converted.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

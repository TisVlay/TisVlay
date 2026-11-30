# Optional help on the shared `Group` widget

A pane's groups have titles and no place to say what a group is for. CtrlAssist's copy of `widgets.slint` gives `Group` an optional help text: when set, the title gets an "i" that opens it, reachable by keys as any focusable is, and closed by the Escape chain.

**Path forward.** Copy the property and the "i" from CtrlAssist's `crates/ctrlassist-gui/ui/widgets.slint` (its commit `8edd729`, "help behind an i on each pane's groups"). It overlaps the contextual-help overlay ([its follow-ups](contextual-help-followups.md)): decide whether a group's help is the overlay's or a popover of its own before copying.

**Trade-offs.** A second help affordance beside the overlay's pencil and info marks, which that idea already calls dense. Small and self-contained in the widget.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

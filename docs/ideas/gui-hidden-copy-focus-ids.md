# Ids of their own for a detail's hidden copy

Where a detail is laid out twice, once for the wide window and once for the narrow one, with one of the two hidden, both copies carry the same focus ids. Focus restored by id can then land on the hidden copy, and the keyboard is in a control nobody can see. CtrlAssist hit this in its Setups pane and gave each copy ids of its own.

Whether the TV details here have a second, hidden copy with the same ids wasn't checked.

**Path forward.** Look for a component instantiated twice under complementary `visible` conditions with focusable children that take their ids from the same data; where one is found, prefix the ids by the copy.

**Trade-offs.** None beyond the look. If no pane has the shape, this closes with nothing to do.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

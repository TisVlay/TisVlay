# The tray's serving link opened on the session's token, with no retry loop

The tray serves its settings on a client-mode link into the user router, opened fail-fast and reopened in a supervised loop with backoff, so that it serves again after the session service restarts. A client-mode link has no hub to wait for: opening one with no hub fails at once, which is why there is a loop.

CtrlAssist's tray, copied from this one, has no loop and no timer. It already holds a connect-only peer session on which it sees the hub's liveliness token; it opens the serving session when the token appears and drops it when the token goes. The token is the event the loop was polling for. A spike there also closed and reopened the hub on the same socket with the serving session left alone, and the window saw everything it served again within 2.5 s, so the link may not even need reopening across a restart; a longer absence wasn't measured.

**Path forward.** Open the tray's serving session from the mirror's availability edge for the session service (the token on the user socket's consuming link), drop it on the edge down, and delete the supervised loop and its backoff constants. CtrlAssist: `crates/ctrlassist-tray/src/lib.rs` (the serving session's task) and its `docs/plans/gui.md`, "The daemon's zenoh role".

**Trade-offs.** One fewer supervised task and two fewer durations. It ties serving to the token being seen, so a token missed (a link that dies silently, see [link-recovery follow-ups](link-recovery-followups.md)) leaves the tray not serving until the link recovers, where the loop would have retried regardless. Worth doing with the [shared supervised-task helper](supervised-task-helper.md), which this removes a caller of.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

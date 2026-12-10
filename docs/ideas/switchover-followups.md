# Switchover follow-ups (v0.3.0 zenoh stack)

Small items deferred at the v0.3.0 switchover, grouped here because each is too small for its own spec. Trigger: any of them blocking a release polish pass, or slack time.

## Mock backend ships unconditionally

The v0.2 daemon gated the mock vendor behind a `mock` cargo feature that packaging enabled deliberately ("Mock (testing)" for field debugging). The zenoh daemon registers `tisvlay-mock` unconditionally — same end state as the packages shipped anyway, but it is no longer a choice. Decide whether that stays deliberate (document it) or gets a feature gate back for minimal builds.

## IPC performance harness

The switchover carried no numbers — the enqueue-ack volume-lag bug on the C3 *felt* like transport latency until it was traced to daemon-side queue depth, and eyeballs can't tell transport QoS from a daemon flaw. A small harness can. The original "zenoh vs the old D-Bus stack" framing is now unrunnable (that stack is deleted), so the value is intra-zenoh: settings-rpc round-trip latency under scroll bursts (the coalescer's pacing), state-fanout latency (daemon publish → client mirror), and cold-start hydration time (open → caches drained). Trigger: a perceived-latency report, or a change to the coalescer / cache config that wants a before/after.

## Fresh consolidated design doc

The retired D-Bus architecture doc, `docs/design.md`, is gone from the tree (git history keeps it, last at `cbb3ee27`). The topology/key-space/persistence consolidation this item originally asked for now lives in [docs/architecture.md](../architecture.md), which is the durable architecture reference. What remains open is folding the **stock-profile and pairing flows** (still only in code and that retired doc) into a durable home — a section in architecture.md, say — if a reader ever needs them narrated.

# A wake nothing answered, and a notification for a TV in trouble

Two follow-ups from [ideas/automation-followups.md](../ideas/automation-followups.md), decided by the maintainer:

1. A wake that gets no answer at all makes the TV **Unreachable**. **Unresponsive** is kept for a TV that answered and didn't comply.
2. The tray notifies when a TV becomes unreachable or unresponsive, behind a new switch in its settings, on by default.

Why: a TV switched off at the mains reads Unresponsive each time a profile tries to wake it, which says the TV misbehaved when it wasn't there to behave at all. And the two states that want a look are shown only to someone already looking.

## What the code does today

Every place a wake ends, in `tisvlay-world`'s `systems/facts.rs` unless said otherwise:

| Where | What happened | Today |
|-------|---------------|-------|
| `Connected`, on a wake dial, snapshot in the off class | the TV answered and stayed off | `action_failed`: Unresponsive (profile's only) |
| `PowerOnDone`, read-back in the off class | the same, over a live link | `action_failed` |
| `PowerOnDone`, no read-back (`power: None`) | the TV couldn't say | counted as taken (`action_took`) |
| `ConnectFailed` at the end of a wake's budget, persistent branch | network TV, cause `NoAnswer`: enters or is in an `Outage`. Local-device TV, cause `Device`: the adapter can't be opened | `action_failed`, and the plain redial goes on |
| `ConnectFailed` at the end of a wake's budget, give-up branch | cause `Refused` (the TV turned the dial down, or the config can't be dialed), or a local-device TV with cause `NoAnswer` | `action_failed`, nothing dials |
| `reconcile_connections`, a held wake past `WAKE_HOLD_LIMIT` | the wake was never sent: its route or device stayed away | `action_failed` |
| `verify_dispatch` (`dispatch.rs`), no link and no dial left | a screen-on rode a wake dial that gave up | `action_failed` |

So for a network TV off at the mains, the wake dial ends `NoAnswer`, the TV enters an `Outage` (which alone would read Unreachable) and is marked `Unresponsive` on top, which outranks it.

What a failed dial's cause is, per backend (`DialFailureCause::of` in `events.rs`):

- **Network (LG).** `wake_and_connect` fails only when its deadline passes with no live link (`wake.rs`): `RequestTimeout`, `ConnectionClosed`, `Connection` or `Io`, all `NoAnswer`. A TV that connects and stays off hands over the link, and the world reads its snapshot. A rejected key is `Refused`.
- **CEC.** `wake_and_connect` opens the adapter (a failure there is `Device`), runs its send-and-poll window and hands over the link either way; the connect flow's first `get_state` then asks the TV's power. A TV that reports standby connects, with an off snapshot. A TV that isn't on the bus fails that query, and `map_cec_err` (`link.rs`) sorts the failure: a reply that never came is `linux_cec::Error::Timeout` → `RequestTimeout` → `NoAnswer`, and a frame nobody acknowledged is `TxError::Nack` → `Error::Backend` → `Refused`. The second is backwards: no acknowledgement is the bus's own word for nobody there.
- **Mock.** `set_unreachable` fails dials with an I/O error (`NoAnswer`), `key_rejected` and `refuse_connect` are `Refused`, `device_unavailable` is `Device`, and `local_device` in its config makes it a local-device TV. Its wake is its connect.

## Decisions

### 1. The world

**A wake has three ends, and each says one thing.** It landed. The TV answered and is still off: Unresponsive, as today, when a profile asked. Or nothing answered: Unreachable.

**"Nothing answered" is a wake that ended without a link, for any cause but `Refused`,** and a held wake that expired:

- The dial's budget ran out with cause `NoAnswer` or `Device`. The first is the TV's silence, the second is the adapter the wake would have gone through: either way nothing was said to the TV that it could have heard.
- A held wake expired. It was never sent. The TV is already Unreachable there by `Link.waiting_for`, so this only stops marking it Unresponsive.
- A screen-on that rode such a wake dies with it, on `event/dispatch-failed` as today, without marking the TV Unresponsive.

A dial the TV turned down (`Refused`) stays Unresponsive: it answered.

**The level is a marker, `Unanswered`,** beside `Unresponsive` and `Outage`. A network TV whose wake goes unanswered is in an `Outage` at the same moment, which is already a level. A local-device TV has none: after its budget nothing dials (cause `NoAnswer`), or the dial goes on behind an adapter that can't be opened, which `Link.waiting_for` doesn't report (it reads a missing device node, not an unopenable one). The marker is set in both transports so the rule is one rule, and `derive_automation` reads Unreachable from `eligible && (waiting || outage || unanswered)`.

**It is left when the TV answers:** a dial connects, or a dial is turned down (the same answer that ends an `Outage`). Nothing times it out. For a network TV the outage's redial finds the TV again by itself. For a local-device TV whose dial gave up, the next wake, a `reconnect`, or its device returning dials again, as today. Unmanaging doesn't remove it: like `Outage` it is a fact about the TV, not about a profile's action, and an unmanaged TV reads Unmanaged whatever else holds.

**Whoever asked.** `Unresponsive` is a profile's only, because a person who asked is answered there and then. `Unanswered` is set by anyone's wake, as an `Outage` is entered by anyone's: that the TV can't be reached is true for the next profile action too.

**The two states don't fight** because one wake has one end. Unresponsive still outranks Unreachable when both markers are on a TV (an earlier blank that didn't take, then a wake nothing answered), and still lasts until an action takes effect; that order is unchanged.

**An in-place wake with no read-back stays "couldn't say".** This is the CEC case that needs care: a TV on a live CEC connection (the adapter holds it through standby) that is then switched off at the mains. Its wake ends with a power query that failed, which is also what a TV busy coming on does, and the two can't be told apart from one failed query. Counting it as no answer would mark a slow TV Unreachable for the seconds until it reports, and notify each time. It reads neither state today, and still won't. See For review.

**CEC's `Nack` becomes `Error::Connection`,** so a wake dial to a TV that isn't on the bus is `NoAnswer`, and the TV Unreachable. The dial budget is unaffected: a local-device TV gives up after three dials for `NoAnswer` and `Refused` alike.

**The wire.** No key, payload, rpc or decode rule changes for this part: `automation` keeps its five values. Which value a client sees in these cases changes, so it is a `feat`, and the doc comments on `payload::Automation` change with it.

### 2. The tray

**A fifth switch, `tv_automation`,** in `NotificationSettings` and its patch (`tisvlay-protocol`), the SDK's `NotificationCategory`, the tray's gate, the window's **NOTIFY ME ABOUT** group, and `tray.toml`. On by default like the rest. This is a wire change (the settings payload gains a required field): a `feat`.

**`tray.toml` reads a missing switch as its default.** The file's four keys are required today, so adding a fifth would make every existing file unparsable: the tray would start on the defaults without a word, and move the file aside at the next toggle ([ideas/notification-subsystem-followups.md](../ideas/notification-subsystem-followups.md)). The persisted form is read as a partial (the existing patch type over the defaults), which is that doc's first option. The wire body stays a full snapshot, decoded strictly.

**When it notifies.** The tray keeps, for each TV, what its automation last was and what it last told the user (`AutomationNews` in `state.rs`, fed each rebuilt view). It tells the user when all of these hold:

- the TV's automation is `unreachable` or `unresponsive`;
- it got there from `automated`, or from the other of the two after having been told of that one (the notification is replaced);
- for `unreachable`: the link is down, no dial is in flight and it waits for nothing (`!connected && !reconnecting && waiting_for == None`).

**What doesn't notify:**

- **The state at the tray's first look,** and at each first look after the daemon comes back or its state finishes arriving: only a change between two hydrated views of a TV in both counts, as for the connection toasts.
- **A state reached from `paused` or `unmanaged`:** a TV that became unreachable while a stream armed it, or that was in trouble when it was managed again. It stays untold for as long as that state lasts, including after the stream ends.
- **Repeats.** One notification per stay in a state. Leaving it and coming back is a new stay.
- **An outage the first redial ends.** A dropped link is redialed at once, and the link reads `reconnecting` until that dial ends. The notification waits for it: a dial that connects takes the TV back to `automated` with nothing shown, and one that fails leaves the link down and idle, which is when it shows. The later redials of the same outage toggle `reconnecting` and nothing else, so they repeat nothing. The event that removes the need for a grace period is the first redial's failure.
- **A TV waiting for the PC's own network or adapter** (`waiting_for` set). That is the PC's side, it passes by itself at each boot and each wake from sleep while the network comes up, and the desktop says so itself. If a dial then fails with the network back, that notifies.
- **With the switch off,** nothing shows, and turning it on mid-stay doesn't show the stay under way.

**A return from the state withdraws the notification** and announces nothing: the TV connecting has its own toast. The same when the TV is removed, or the daemon goes away. The notifier keeps the desktop's handle for each TV's notification so it can replace or close it.

**Its text and icon.** "*name* is unreachable" with "Its automation waits until the TV answers again.", and "*name* is unresponsive" with "The last action a profile took on it didn't take effect.", under the icons the tray already composes for the two states. Whole sentences with a `{0}` placeholder and no `format!`, ready for gettext. The window's row follows [i18n.md](../i18n.md) (`@tr`, then `just i18n-extract`).

**The SDK's `TvInfo` gains `reconnecting`,** which the mirror already holds, for the third condition.

## Steps

Each is a commit that passes the gate, with its tests.

1. **`feat(world)`: a wake nothing answered makes the TV unreachable.** The `Unanswered` marker, its set and clear sites, `derive_automation`, the verify's no-link branch; doc comments in `components.rs` and `payload.rs`. Tests in `tisvlay-world/tests/it/automation.rs` on the mock: a profile's wake to a network TV nothing answers ends unreachable and never unresponsive, and automated again when a dial lands; the same for a local-device TV, which stays unreachable with nothing dialing until a `reconnect` lands; a person's unanswered wake does the same; a wake the TV answers and stays off through is unresponsive; a wake dial the TV turns down is unresponsive; a held wake that expires leaves the TV unreachable and not unresponsive; a screen-on riding an unanswered wake fails on `dispatch-failed` without unresponsive.
2. **`fix(cec)`: no acknowledgement on the bus is no answer.** `map_cec_err`, with a unit test beside the existing map tests; `docs/cec/protocol.md`.
3. **`feat(tray)`: the `tv_automation` switch.** Protocol, SDK category, tray gate, partial `tray.toml`, the window's row and its projections, `docs/configs/tray.toml`, the tray screenshots' config, `.pot`. Tests: the settings round trip and a partial file in `tisvlay-tray/tests/settings.rs`; the window's key-contract test picks the new key up.
4. **`feat(tray)`: notify when a TV becomes unreachable or unresponsive.** `TvInfo.reconnecting`, `AutomationNews`, the notifier's replace and withdraw, the wiring in `follow_services`. Tests: unit tests of `AutomationNews` for each rule above; the notifier's gate; one orchestration test on a real daemon with the mock (an outage notifies once its redial fails, and the return withdraws it).
5. **`docs`: the guide and the architecture.** `automation.md`, `gui-tray.md`, troubleshooting if it says otherwise, `architecture.md` § The world and § Clients, the two items out of the ideas doc and its path forward, the ideas index, the notification follow-up doc, CLAUDE.md's follow-ups line. `just docs-gen` if a generated partial moves.

Verification at the end: the full gate (`prek run -a`), `nix build .#checks.x86_64-linux.vm`, `nix build` of the default package.

Not verifiable here, and said so in the PR: anything on a real TV or a real desktop. That is how an LG off at the mains fails its wake dial, whether a CEC TV off at the mains fails to acknowledge or times out, and how Plasma and GNOME show a replaced and a withdrawn notification.

## For review

Choices made without the maintainer, each with its alternative.

1. **An in-place wake with no read-back is still "couldn't say"**, so a CEC TV switched off at the mains while its adapter stays connected is neither unreachable nor unresponsive after a wake, as today. Alternative: have the CEC backend report a wake during which no frame was acknowledged as no answer, and mark the TV from that. It needs a real TV to show that one off at the mains fails to acknowledge (rather than timing out) and that one busy coming on does acknowledge; a wrong guess notifies on every slow wake.
2. **`tray.toml` reads a missing switch as its default.** Alternative: keep it strict, and every existing file is reset to the defaults at the upgrade (silently at startup, and moved aside at the next toggle). This settles the open question in the notification follow-up doc for missing switches; its other half (a file that doesn't parse at all is replaced by defaults without a word at startup) stays open.
3. **Anyone's unanswered wake marks the TV unreachable**, not only a profile's. Alternative: gate it on the profile's intent as `Unresponsive` is, which would leave a CEC TV that a person failed to wake reading Automated until a profile tries.
4. **Cause `Device` counts as no answer** (a wake through an adapter that can't be opened). Alternative: leave such a TV Automated, since the TV itself was never asked.
5. **A TV waiting for the PC's network or adapter doesn't notify.** Without this, each wake from sleep would notify while the network comes up. Alternative: notify for a missing adapter (`waiting_for = device`) and not for the network; the connection toast already says the TV disconnected.
6. **Only a state reached from `automated` notifies**, so trouble that starts under a stream is never told, even after the stream ends. Alternative: tell it when the stream ends.
7. **The notification is withdrawn on recovery, with no "back" toast.** Alternative: replace it with one saying the TV is automated again.
8. **Default urgency and expiry.** The notification is an ordinary one: it pops up and stays in the desktop's history. Alternative: critical urgency for unresponsive, which most desktops keep on screen until dismissed.
9. **It overlaps two other categories.** An outage also toasts "disconnected" (TV connection) at the drop, and an unanswered wake also toasts "Waking … failed" (Wake outcome). Each has its switch. Alternative: suppress one when the other is on.
10. **No new time constant** is introduced. The first-redial rule reads the link's `reconnecting` flag.
11. **CEC's `Nack` is sorted as no answer** from the specification's meaning, not from a capture.

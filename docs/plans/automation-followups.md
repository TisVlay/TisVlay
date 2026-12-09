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
2. **`tray.toml` reads a missing switch as its default.** Alternative: keep it strict, and every existing file is reset to the defaults at the upgrade (silently at startup, and moved aside at the next toggle). **Decided by the maintainer: "Strict: refuse and reset".** The partial read is taken out again (see Deviations): the file holds every switch, a four-switch file from before this change doesn't parse, and the tray starts from the defaults, now with a warning that carries the parse error.
3. **Anyone's unanswered wake marks the TV unreachable**, not only a profile's. Alternative: gate it on the profile's intent as `Unresponsive` is, which would leave a CEC TV that a person failed to wake reading Automated until a profile tries.
4. **Cause `Device` counts as no answer** (a wake through an adapter that can't be opened). Alternative: leave such a TV Automated, since the TV itself was never asked.
5. **A TV waiting for the PC's network or adapter doesn't notify.** Without this, each wake from sleep would notify while the network comes up. Alternative: notify for a missing adapter (`waiting_for = device`) and not for the network; the connection toast already says the TV disconnected.
6. **Only a state reached from `automated` notifies**, so trouble that starts under a stream is never told, even after the stream ends. Alternative: tell it when the stream ends.
7. **The notification is withdrawn on recovery, with no "back" toast.** Alternative: replace it with one saying the TV is automated again.
8. **Default urgency and expiry.** The notification is an ordinary one: it pops up and stays in the desktop's history. Alternative: critical urgency for unresponsive, which most desktops keep on screen until dismissed.
9. **It overlaps two other categories.** An outage also toasts "disconnected" (TV connection) at the drop, and an unanswered wake also toasts "Waking … failed" (Wake outcome). Each has its switch. Alternative: suppress one when the other is on.
10. **No new time constant** is introduced. The first-redial rule reads the link's `reconnecting` flag.
11. **CEC's `Nack` is sorted as no answer** from the specification's meaning, not from a capture.

## After the review

Three reviews of the baseline (design soundness, whether the claims about the code hold, maintainability). What they changed, which replaces the text above where the two differ:

### Corrections to "What the code does today"

- LG's `wake_and_connect` also fails up front when the wake itself can't be sent (a config or MAC that doesn't parse is `Refused`), and at its deadline returns the last dial's error, so a rejected key is `Refused` after the whole window. The conclusion stands: silence is `NoAnswer`.
- A screen-on riding a network TV's unanswered wake doesn't reach `verify_dispatch`'s no-link branch and publishes no `dispatch-failed`: entering the outage and the persistent branch both drop the intent. Only a TV whose dial gives up reaches that branch, and the same branch serves a dial the TV turned down and a screen-off latched behind a plain dial that gave up.
- `outage_change` ends an outage on any cause but `NoAnswer`, `Device` included, so it can't be the test for "the TV answered".
- A carrier loss parks a live network TV and marks it `Outage` with no dial pending, and `Link.waiting_for` stays empty while the route still resolves.

### The world

- **`Unanswered` is the end of any dial budget with nothing answering, not only a wake's,** for a TV that isn't in an `Outage`, which already says it. It is the local-device TV's counterpart of the outage: a CEC TV that isn't on the bus at the daemon's start, after a `reconnect`, or when its adapter returns reads Unreachable as an unanswered network TV does, instead of Automated until a wake is tried. A wake's part is then only this: an unanswered wake no longer calls `action_failed`.
- **An unanswered wake removes `Unresponsive`.** The last thing known of the TV is then that it didn't answer, and "answered and didn't comply" is stale. Unresponsive still outranks an outage it was there before.
- **It is cleared by a dial that connects, and by a failed dial whose cause is `Refused`,** tested on the cause itself, on any attempt.
- **One helper carries a wake's three ends** (`wake_ended` with `WakeEnd::{Landed, StayedOff, Unanswered}`, beside `action_failed` in `systems/mod.rs`), so the call sites can't disagree. The local `unanswered` in `facts.rs` is renamed `no_answer`, which is what it tests.
- **`verify_dispatch`'s no-link branch skips `action_failed` when the TV carries `Unanswered`** and still publishes `dispatch-failed`. `apply_backend_events` runs before it in the chain, so the marker is there.
- **A parked TV reads as waiting.** `derive_link_state` reports `waiting_for` for a `Parked` TV too: the network for a network TV, the device for a local-device one. A carrier loss is then the PC's side on the wire as a lost route is, which is what `architecture.md` already says of a parked TV. Same field, same values, one more case: part of the `feat`.
- **The clients' words for Unreachable with nothing missing** (the window's `state.rs`, the tray's menu, the guide's table) say today that the TV dropped its connection and is tried again, which isn't so for a TV whose dial gave up. They become "isn't answering", with no promise of a retry.

### The tray

- **The rule is a remembered stay.** `AutomationNews` (its own module, `news.rs`, owned by `follow_services`) records how a stay in a state was entered and looks at the link again on every later view of the same stay, so the notification can wait behind `reconnecting` and the two keys may arrive in either order. It returns decisions (`Tell`, `Withdraw`) and holds no notifier.
- **A TV not yet seen connected doesn't notify.** After a daemon restart a network TV in standby spends its start dial's budget unanswered and enters an outage: the daemon finding out, not news. The tray tells of a TV only once it has seen it connected in the daemon's current lifetime.
- **`!connected` goes from the link condition's reasons but stays in it:** it keeps a stale link sample (still `connected`) from reading as idle.
- **A withdraw passes the switch,** so a notification shown before the switch was turned off still goes when the TV recovers. Turning the switch off doesn't close one already shown.
- **After the daemon was away,** a notification that was withdrawn with it isn't shown again if the TV is still in the state: that is a first look.
- **The notifier's queue carries `Emit::{Show(Toast), Withdraw(Uuid)}`,** a `Toast` has an optional `slot` (the TV) that a later toast in the same slot replaces, and the worker owns the desktop's handles, closing them with `close_async`. Tests read the same queue.
- **The tray's `Category` goes:** it uses the SDK's `NotificationCategory` and folds its gate bits from `ALL`, so a new switch can't be left out of the gate. The window's update test iterates `ALL`, and a test reads `docs/configs/tray.toml` against the defaults.
- **The partial file is a read form of its own** in `notify.rs` (`version` and the flattened patch, resolved over the defaults); the write form stays the full settings. A hand edit's unknown or misspelled key is then ignored where it was refused as a missing field.
- **Words.** The row: **TV automation**, "Notify when a TV becomes unreachable or unresponsive." The notifications: "{0} is unreachable" with "It isn't answering, so its profiles can't act on it.", and "{0} is unresponsive" with "The last action a profile took on it didn't take effect." They use the placeholder form so the tray's move to gettext, under way elsewhere, takes them as they are.

### Steps, as they now stand

1. `fix(cec)`: no acknowledgement on the bus is no answer. First, because before the world change it moves no state (a local-device TV gives up after three dials for either cause).
2. `feat(world)`: a dial nothing answered makes the TV unreachable. With the parked TV's `waiting_for`, the clients' words, `just i18n-extract`, and the rustdoc on `payload::Automation`, `PowerPhase`, `rpc`'s `from_profile`, `Outage` and `automation()`. Tests in `automation.rs` (fixtures hoisted into `tests/it/support` where another suite owns them); the riding screen-on case on a local-device mock.
3. `fix(tray)`: a switch left out of `tray.toml` is on. Tests in `tests/settings.rs`: a partial file loads, a reload of one applies over the defaults, a toggle after one sets nothing aside.
4. `feat`: the tray notifies when a TV becomes unreachable or unresponsive, with its switch. Protocol, SDK, tray, window (its navigation tests count the switches), `docs/configs/tray.toml`, the tray screenshots' config, `.pot`. The orchestration test shares a rig with the existing one and uses `reconnect` for the return, so it waits on no backoff; what must not notify is asserted in `news.rs`'s unit tests, not by a quiet window in real time.
5. `docs`: as above, and `docs/ideas/link-recovery-followups.md` § A warning for a long outage, `docs/testing.md`'s inventory, `configuration.md` (a switch left out is on; no list of keys), the Slint comments that list the keys by hand. The plan is retired when the maintainer says the PR is ready to merge, as the contributing guide has it.

### Not taken

- **Redial a local-device TV without a budget after no answer,** so Unreachable always means "being tried". It would open and claim the adapter once a minute for as long as a TV is unplugged, against the CEC claim quirks, and needs hardware. The words stop promising a retry instead.
- **Stop counting an in-place wake with no read-back as taken.** It is today's behavior and outside the two changes.
- **Notify on a state reached from `paused`.** The maintainer's words were "leaves `automated`"; For review 6 has the alternative.
- **Notify only at the dial budget's end,** to ride out a longer blip. The tray can't see the budget without a new published level.

### Added to For review

12. **`Unanswered` covers any dial budget, not only a wake's** (above). Alternative: wake only, as the idea was worded, leaving a local-device TV that never answered at start reading Automated until a wake is tried.
13. **A local-device TV that gave up stays Unreachable with nothing dialing** until a wake, a `reconnect` or its device returning, as it stayed Unresponsive before. See Not taken.
14. **A parked TV's `waiting_for`** changes what the link key says during a carrier loss.
15. **The wait for the first redial is as long as that dial takes:** for an LG, its connect timeout at most (5 s), less when the network refuses at once. A drop longer than that shows a notification that the next redial withdraws. No constant of this change's own is involved.
16. **Known false alarms, inherited from the outage:** a TV that put itself in standby while the PC slept with the link up drops unannounced on wake and reads Unreachable, and now notifies.
17. **A TV not yet seen connected doesn't notify,** so a TV unplugged before the daemon started is never told of.

## Deviations

- The SDK's `NotificationCategory::key` became public, for the window's update test to iterate the categories.
- **`tray.toml` stays strict**, by the maintainer's decision on For review 2 ("Strict: refuse and reset"), which replaces § The tray's partial-file paragraph, the "partial file is a read form of its own" point and step 3 above. `fix(tray): a switch left out of tray.toml is on` is undone by a later commit: the read form of its own is gone, and `tests/settings.rs` asserts that a file missing `tv_automation` is refused, the tray runs on the defaults, a reload names the missing switch, and the next change keeps the file aside as `tray.toml.edited`. Startup now logs the refusal, which it didn't before. An existing file is therefore reset once at the upgrade. A key that isn't a switch, beside all five, is still ignored, as it was before this work ([ideas/notification-subsystem-followups.md](../ideas/notification-subsystem-followups.md)).
- `just docs-screenshots` redrew the Settings page for the new switch. It also redrew three pictures this change doesn't touch (the two Profiles pages and the wizard's discovery step), which were left as committed.

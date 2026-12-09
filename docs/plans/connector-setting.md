# Sticky connector matches and a per-TV display connector setting

## Goal

The daemon mirrors a display connector's DPMS off and on onto "the TV on that connector" (the system profile's On DPMS off and On DPMS on). It finds that TV by comparing each connector's EDID with each TV's reported identity (`crates/tisvlay-daemon/src/probe.rs`): the manufacturer must be equal, an equal model scores 1, an equal serial 2, and each TV claims its best-scoring unclaimed connector.

With two TVs of one make whose EDID matches neither their model nor their serial, every score is 0, and the match is wrong in two ways:

- `rematch` builds its TV list from a `HashMap`, so which TV claims first differs from one process to the next.
- `rematch` runs the matcher from scratch on every identity sample and every 60 seconds, over only the displays that read `connected`. A TV that is powered off reads `disconnected`, so on the next pass it can claim the other TV's connector. A DPMS-on for that connector then also wakes the TV the user turned off.

Nothing lets the user correct a match: `--dpms-connector` adds an unscoped watcher for every TV, which is no help with two.

This plan makes a match sticky and remembered across restarts, and adds a per-TV display connector setting, stored in a spelling that survives a renumbered card, that wins over the EDID when set.

## Decisions

### What a match is, and what ends it

The probe keeps one match per TV: the connector, and whether it was made by the setting or by the probe's own EDID comparison. A match of the probe's own is remembered with the TV's record (§ Remember the match), so it stands across a daemon restart as it stands across a pass. A pass leaves a standing match alone and assigns only unmatched TVs to unclaimed connectors.

Each pass reads every connector directory, not only the connected ones: its name, whether it reads `connected`, and its EDID identity when it has a parseable one. A sysfs root that can't be listed is unknown, and the pass ends nothing.

A match of the probe's own ends, and is forgotten, when:

1. **The TV is removed.**
2. **The setting takes it:** the TV gets a display connector setting (the setting replaces its match), or another TV's setting names the connector this TV holds.
3. **The connector's display contradicts it:** the connector reads `connected` with an EDID whose manufacturer differs from the one the TV reports. A TV that hasn't reported a manufacturer since the daemon started can't be contradicted, so its match stands until it does.
4. **A better display turns up:** a connected display the setting hasn't reserved scores strictly higher for the TV than the display on its own connector does, and no other TV holds that display at as high a score (a holder the TV outscores there is released with it). While the TV's own connector shows no display, so there is no score to beat, only a display carrying the TV's serial moves it: a serial says which unit a display is, where a model is shared by every twin. Displays the EDID can't tell apart never score strictly higher, so this never moves a tie.
5. **Another TV remembers the same connector,** which only a hand edit of the store can bring about, since the probe never gives a held connector to a second TV. The TV that scores strictly higher on the connector's display keeps it; otherwise the lower id does, since the store records no order between them. The other is forgotten and guessed again.

Nothing else ends it. A display that reads `disconnected`, an EDID that doesn't parse, a connector whose directory is absent (a dock unplugged, a card not yet probed) and a TV that hasn't connected since the daemon started all leave the match standing, and so does a model or serial the TV reports differently from one connect to the next. A same-make display of another unit on the connector is no contradiction: where the TV's own display went, ending 4 follows it by its serial, and otherwise nothing says the match is wrong.

A match made by the setting ends when the setting is cleared or changed, the TV is removed, or the connector's directory is gone (it returns when the directory does). Clearing the setting ends the match and offers the TV to EDID matching afresh, since keeping it would make a wrong setting permanent.

A TV whose match ended is unmatched, and the same pass offers it the unclaimed connectors again.

### Remember the match

The maintainer, on the consistent guess's own fault (a lower id taking the only display from the TV that is on): "Remember the match." A match, once made, is stored with the TV's record and reused on later starts. The first assignment between two TVs the EDID can't tell apart is a guess made once; after that it never moves by itself, and the setting still overrides it. This replaces § A consistent guess, whose dealing and re-dealing are removed.

**Why the consistent guess had to go.** It recomputed the tie from the TVs and displays at each start, so its answer followed what was powered on then. With two same-make TVs, the lower id in standby but still reporting its make, and only the other's display up, the lower id took that display at every start, and a DPMS-on for it woke the TV the user had turned off: the fault this plan exists to stop, moved from every pass to every start. A guess that is kept needs no order to be reproducible, so the id-order deal, the stand-ins for TVs that haven't reported and the re-deal on a changed roster have nothing left to do.

**Where it is stored.** On the TV's own record in the daemon's store, as `matched_connector`, beside `display_connector` and distinct from it: `display_connector` is what the user set, `matched_connector` is what the daemon learned. The store already holds learned values next to typed ones (a pairing fills a TV's `mac` from what the device reports, and the client key it mints lives there too), and the daemon has no second durable file for per-TV state, so a new one for this value alone would split one TV's record in two. It is stored in the stable spelling, like every connector the daemon writes. A TV has one or neither: a record with both (a hand edit) loads with the setting, and the next write drops the other.

**The first guess.** With nothing remembered and no setting, a TV that has reported a manufacturer takes an unclaimed, unreserved, connected display of that make. Pairs are taken best score first, then lowest TV id, then connector name, among the TVs known at that pass: the single pass the branch had before the deal. So evidence decides wherever there is any (a strictly higher score, or the only same-make display), and id and name order decide only a true tie. No TV holds a place it hasn't claimed, and nothing is dealt again. Since the result is remembered, the order TVs report in matters once, at the first match.

**What ends or replaces it** is § What a match is, and what ends it. In short: removal, the setting, a display of another make on the connector, a strictly better display elsewhere, and a collision from a hand edit. A `disconnected` status and an absent directory don't.

**The setting and the remembered match.** Setting a TV's display connector forgets its remembered match, and clearing the setting guesses afresh rather than returning to it. The user reaches for the setting because the remembered match was wrong, so bringing it back on clearing would restore the guess they corrected; and while the setting stood, the other TV may have been matched to that connector.

**Correcting a wrong guess.** The setting is the correction: set one TV's connector, and the TV that held it is forgotten and guessed again onto what is left. "Automatic" in the window means the match the daemon has, remembered or about to be made; choosing it while it is already chosen does nothing. Setting a connector and then choosing Automatic again is the way to have a TV guessed afresh from the window; by hand, removing `matched_connector` from the record and reloading does the same.

**Visibility.** A remembered match is the match in effect from the daemon's start: the world sets it on `meta/identity` when it creates the TV from its record, before the probe's first pass, so the window's Connector row reads "Automatic (HDMI-A-1)" while the TV and its display are off, as it did before the restart. It says no more than that: the row shows the connector the daemon has for the TV, not that a display is there now.

**How it flows.** The probe owns the matches and the world owns the record.

- *Probe to world:* `InEvent::ConnectorMatched` gains `remembered: bool`, true for a match of the probe's own. The world keeps it on the TV (a `RememberedConnector` component beside `MirrorsConnector`), and the store snapshot reads it into `matched_connector`. The probe sends the event only when a TV's connector or the kind of its match changes, so a pass that changes nothing reaches neither the world nor the store, and the snapshot goes through the store writer's debounced durable write like every other field.
- *World to probe:* a reactor outlet, as the route and device monitors have, carries a stored match to the probe when the world takes one from the store: for each TV created from a record that has one (at start, and a TV a reload adds), and when a reload changes or removes one. At start the world is seeded before the probe is spawned, so the probe drains the outlet before its first pass and never guesses for a TV whose match is still on its way; afterwards it takes the outlet before the wire when both are ready. The probe treats a stored match as a standing match of its own with no display seen yet. Nothing echoes: the world sends on the outlet only what came from the store, never what the probe told it.
- *Reload:* a hand edit of `matched_connector` applies under the reload's rule that the file wins. It is validated with the setting's shape check, applied to the TV in the world unless the TV has a setting, and sent to the probe, which adopts the new connector or, for a removed line, forgets the match and guesses again in its next pass. A stack that runs no probe keeps what it loaded.
- A stored value that can't spell a connector (a hand edit while the daemon was stopped) is ignored with a warning when the TV is created, and the next write drops it.

**Wire.** Nothing changes: `meta/identity`'s `connector` already carries the match in effect, `matched_connector` is not on `meta/config`, `get-config` or `update-config`, and the event and the outlet are inside the daemon.

**What this still guesses.** The first match between twins is right for half of all cablings, and with one TV in standby but reporting while only the other's display is up, the lower id still takes that display, once, and keeps it. The setting is the answer for both. The probe logs at info when it matches on a tie, naming the setting.

### A consistent guess (superseded)

Superseded by § Remember the match, and removed from the code; kept here as the record of what was tried. Its fault is that section's second paragraph.

The maintainer, on the baseline's boot-order tie: "Make the guess consistent." With no setting, which of two TVs the EDID can't tell apart gets which connector must come out the same on every boot, not follow whichever TV's identity arrived first.

**What is known before a TV connects.** The store holds each TV's id, name, backend and settings, and not what the TV reports about itself: make, model and serial exist only on `meta/identity`, filled on each connect. The world publishes both keys for a TV when it is created, before its backend dials, at start and at the first step of a pairing alike, so the probe learns of a TV before or with its make. A setting-less TV that hasn't connected since the daemon started is an **unreported** TV, which could be the twin of any TV that has; the identity key says which TVs those are, since its capability list is empty until the first connect. A TV that has connected and named no manufacturer (a backend that can't) is not unreported: no EDID can be compared with it, so it takes no part. No wait is added to find anything out.

**Two kinds of EDID match.** A match is made **by evidence** when the TV had exactly one best-scoring display to take and no other TV could claim that display as well: no other reported setting-less TV of the make scores as high on it, and either no TV is unreported or the score includes an equal serial, which no other unit can share. Every other EDID match is **tie-broken**. Evidence matches are not dealt: they stand until one of the endings above. Evidence is what holds now, not what held once: when the roster changes, an evidence match that a TV now in play could claim as well (an unreported TV, for a score without a serial; a reported one that scores as high on its display and holds no evidence match of its own) becomes tie-broken, and is dealt with the rest. So a TV that is the only one of its make keeps its match through anything but a possible twin, and the outcome never depends on a match having been judged before every TV was known.

**The deal.** It runs last in a pass, after the settings are applied and the endings above have ended what they end. For each manufacturer, the TVs of that make that have reported, have no setting and hold no evidence match are dealt the make's displays as one hand: the connectors their tie-broken matches hold (also while those read `disconnected`, scored by the EDID they were matched on) and the connected displays nothing else claims. Pairs are taken best score first, then lowest TV id, then connector name, as the baseline's single pass did, and each seat is judged evidence or tie-broken as it is taken. Unreported TVs take part as stand-ins: each scores on a display what the hand's best TV scores there, so a lower-id unreported TV holds the earlier connector and the reported TV takes the next. A stand-in never costs a reported TV anything: if any reported TV would get no display, or a lower-scoring one, because of the stand-ins, the highest-id stand-in is dropped and the hand dealt again. The deal is a function of the TVs, their makes and the hand's displays alone, never of arrival or map order.

**When the deal is applied.** A tie-broken match is otherwise as sticky as any other: a display going `disconnected` or coming back moves nothing, and neither does one turning up while no reported TV is without a match. The dealt result replaces the make's tie-broken matches when:

- **the roster changed**: a setting-less TV appeared, went, connected for the first time or reported another make, or a TV's setting was set or cleared; or
- **the deal would seat more of the make's TVs** than have a match now. This is the one case where a display turning up moves a standing match: the whole hand is dealt, so twins that shared one display end in id order once the second is up. A TV that lost its match while every display is held gains nothing from a deal that only hands it another TV's connector, so that deal isn't applied.

So with two same-make TVs and two displays, the lower id is on the first connector by name whichever reports first: the higher id reporting first takes the second connector, because the other holds its place unreported. When a later arrival changes the result (an unreported TV turns out to be another make, a third same-make TV is paired, a TV is removed), the tie-broken matches of that make move to what the deal now gives, which is what a restart would compute from the same TVs and displays; a TV can lose its match that way, when the hand has fewer displays than TVs and a lower id joined. Evidence matches stay.

**At start** the probe's two subscriptions replay in no order, and every sample is a pass, so the first passes can deal with a TV's identity before its setting, or one TV before another is known. Each later sample is a roster change that deals again, so the matches can move while the replay lasts and end where the full roster puts them.

**What this still guesses.** The id order is right for half of all cablings, and the setting is the answer for the rest. A paired TV that never connects keeps holding a place while there is a display to spare, so a single reported TV with two same-make displays takes the second while a lower-id TV stays unreported. With fewer displays up than TVs reported, the lowest ids have them, whichever TVs are on. The probe logs at info when it makes or moves a tie-broken match, naming the setting.

### The setting

- **A fact, on the TV's own record.** Which connector a TV is cabled to is a fact about the device, not a choice, so it sits beside `primary_input` on the TV's record (`TvRecord`, the `[[tv]]` entry of the daemon's store), not in a profile. It is vendor-agnostic: a property of the PC's output the TV hangs off, which no backend's config schema knows, so it is not a vendor field in `[tv.config]`.
- **Name: `display_connector`.** "Connector" alone already names the vendor backends (`TvConnector`) and the match in effect (`meta/identity`'s `connector`, `TvInfo::desktop.connector`); "display" is the vocabulary's word for the PC's display (`docs/architecture.md` § Vocabulary). The value is the connector's stable spelling (below), which the published match uses too. `meta/config` (`payload::Meta`) gains `display_connector` beside `primary_input`; the identity's `connector` stays the match in effect, and its docs say so.
- **When set,** the TV is matched to that connector whatever any EDID says, with or without a reported identity (a TV that is off after a daemon restart has none), and the connector isn't offered to other TVs' EDID matching. Each pass applies settings before EDID assignment. Two TVs may name the same connector (a splitter): both mirror it.
- **A connector that doesn't exist** is not a set-time error, since a dock's connectors come and go. The TV gets no match, the probe logs a warning when it first sees the setting unmet, and the published match is absent while the setting is set, which the window shows as "not found".
- **A value that can't be a connector's spelling is refused** (below). One predicate in `tisvlay-world` serves the rpc, `update-config` and reload's validation; the probe also ignores, with a warning, a setting that fails it, which covers a hand-edited store at boot.
- **Set through** a new rpc, `tv/<id>/rpc/set-display-connector` (`rpc::SetDisplayConnector { connector: Option<String> }`), the shape of `set-primary-input`, and through `update-config`'s known top-level keys, as `primary_input` is. A hand edit of the store applies through reload, as `primary_input` does.
- **The probe learns it from the wire,** as it learns identities: it subscribes to `meta/config` beside `meta/identity`. A TV is known to the probe from either key, and a delete on either removes it. Publishers guarantee no cross-key ordering, so an identity can land before its config: the TV may be EDID-matched for a moment before the setting replaces the match. Every sample triggers a pass over the latest of both, so the result converges in either order. `meta/config` also republishes for derived fields; the probe compares only `display_connector`.
- **The world learns a match ended.** `InEvent::ConnectorMatched` carries `connector: Option<String>`; `None` removes `MirrorsConnector` and clears the identity's `connector`. A TV with no match ignores connector-scoped DPMS events, which is what `dispatch_system_events` already does. No payload changes shape for this.

### The stored spelling

The maintainer, on the baseline storing the sysfs directory name: "Store a stable spelling." `card1-HDMI-A-1` leads with the card's number, which follows driver probe order and can differ between boots with two GPUs or a dock.

**The spelling is `<device>/<connector>`:** the device the card hangs off, as `<bus>-<address>`, then the connector's own name. On the development machine `card1-HDMI-A-1` is `pci-0000:01:00.0/HDMI-A-1`.

- **The device part** comes from sysfs alone. `/sys/class/drm/cardN/device` links to the card's parent device; its directory name is the address (`0000:01:00.0`) and its `subsystem` link names the bus (`pci`). A SoC's display controller gives `platform-<address>` and a USB adapter `usb-<bus>-<port path>`. A virtio device is named by probe order (`virtio0`), so for one the spelling takes the device beneath it (`pci-0000:00:01.0`), as udev does. For a PCI card this is the name udev gives the card under `/dev/dri/by-path` (`pci-0000:01:00.0-card`), so it can be checked by eye. It is not udev's `ID_PATH`, which walks every ancestor (`pci-0000:01:00.0-platform-simple-framebuffer.0`): the nearest parent with its bus is enough to tell cards apart, since a device's name is unique on its bus, and it needs no udev database, which a container or a test tree doesn't have.
- **A card with no parent device** (a virtual one under `/sys/devices/virtual`) has nothing more stable than its own name, so its device part is the card's name: `card0/Virtual-1`. That spelling is as stable as the directory name was.
- **The connector part** is the directory name after its `cardN-` prefix (`HDMI-A-1`), which the kernel numbers per card and connector type.
- **The slash** separates the parts because neither a device address nor a connector name can hold one, while both hold hyphens. The value is never joined onto a path: the probe finds a connector by computing each listed directory's spelling and comparing, so the shape check exists to refuse typos and the old spelling, not to guard a path. The directory-name check the baseline shared between the setting and the scan stays with the scan alone, as its own filter for `cardN-<connector>` entries. The predicate: exactly one `/`, both parts non-empty and of visible ASCII.
- **Resolved each pass.** The scan lists every `cardN-<connector>` directory with its spelling and its directory name; settings, matches and the display list all go by the spelling, and only the scan and the DPMS watcher touch the directory. A watcher is given the spelling and looks the directory up itself on every poll, so a card renumbered under a running daemon is followed without the probe restarting anything.
- **Everything published is the spelling:** the setting on the record, `meta/config`, the rpc and `get-config`; the match in effect on `meta/identity`; the connector that scopes a DPMS event inside the daemon. The branch is unreleased, so the directory-name form is simply gone: a hand-edited `card1-HDMI-A-1` fails the shape check like any other malformed value.
- **`--dpms-connector`** takes the same spelling, checked when the flag is parsed and resolved by its watcher like the rest: one spelling for a connector everywhere the daemon takes one.
- **Two directories with one spelling** (one device registering two cards that each have a connector of the same name) can't be told apart by it: the first by directory name has the spelling and the other isn't listed.
- **What it doesn't survive:** a card moved to another slot; a bus the firmware renumbers (a hot-plugged enclosure can); and a device name that itself carries a probe-order number, which a USB adapter's does (its bus number follows the order the host controllers were found in) and a platform or software device's instance suffix can (`simple-framebuffer.0`). The setting then reads "not found", as a missing connector does.

### Listing displays

A new read rpc, `manager/rpc/displays`, replies the connectors the daemon sees. Each entry carries `connector` (the stable spelling, which is the value to set), `label` (a short name for people: the connector's own name, `HDMI-A-1`, or the kernel's directory name, `card2-HDMI-A-1`, when two cards each have a connector of that name), whether the display reads connected, and the display's EDID name when it has one. The label is this boot's and identifies nothing. The bridge answers it from the probe's stateless scan of the sysfs root it was given; a stack served without one (the tests' `serve`) replies an empty list. Which TV mirrors which connector is already on each TV's `meta/identity`, so the reply carries no match table and the bridge needs no channel to the probe.

### The test seam

`serve_with_displays(socket, site, vendors, store, displays)` serves a stack that also runs the probe over a given sysfs root and periods, and gives the bridge that root. `run` uses the same path with `/sys/class/drm`, so the probe's spawn moves from `run` into `serve_stack`. A free function like `watch_dpms` wouldn't do, because the bridge needs the root when it is spawned.

### Clients

- **SDK:** `DaemonClient::set_tv_display_connector`, `DaemonClient::displays`, and `TvInfo::display_connector` (the setting; `TvInfo::desktop.connector` stays the match). `desktop.rs`'s module docs follow.
- **CLI:** a getter/setter verb like `primary-input`: `tisvlay display-connector <TV> [<CONNECTOR>] [--clear]`, taking and printing the stable spelling, and `tisvlay displays` to list what the daemon sees, each line led by the value to pass.
- **Window:** a DISPLAY group on the TV page with one Connector select, and the read-only Connector row leaves INFO. The select offers Automatic, then each connector the daemon lists, labeled with the entry's `label` and its display's name or "disconnected"; the stable spellings are the options' keys, and picks map to them by index. Its button shows the connector's own name (the spelling after its slash, cut in Rust where the row is built): of the match in effect when automatic, and with "not found" for a setting the daemon has no connector for. The list is fetched by rpc on its own task when the row is created and after a change; the row renders from the mirrored setting meanwhile.

### Stored configs

`TvRecord::display_connector` is `Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, exactly as `system_profile` and `primary_input` are: absence means unset. `TvRecord::matched_connector` is the same shape, written by the daemon. An existing `daemon.toml` loads unchanged, and gains `matched_connector` for a TV when the probe first matches it. The store's `version` stays 1.

### Wire

Wire-visible, so a `feat`, for clients and services of this release only: `meta/config` gains an optional `display_connector`; `tv/<id>/rpc/set-display-connector` and `manager/rpc/displays` are new; `get-config`'s reply gains `display_connector`; `update-config` knows the key. `payload::Meta` and `rpc::TvConfigView` gain a public field, a source change for the published protocol crate that the `feat`'s minor bump covers. `manager/rpc/displays` is bridge-answered: an endpoint row and no `Command`. Every connector on the wire is in the stable spelling, and `rpc::Display` carries `connector`, `label`, `connected` and `name`. The remembered match adds nothing to the wire (§ Remember the match).

## Steps

1. **`fix(daemon)`: sticky matches and a fixed tie order.** The probe's state becomes a `Matcher` (TVs, matches) whose pass over a scan returns the changes; `probe_task` sends them to the world and reconciles watchers. The scan lists every connector directory. `ConnectorMatched` carries an `Option`. `serve_with_displays`. *Verify:* unit tests on `Matcher` over a fake sysfs tree with synthesized EDIDs: two same-make TVs where one display goes `disconnected` (no re-claim, no change reported); a first-time tie in id order; a contradicting display, a removed directory and a changed manufacturer each end a match; a model flicker doesn't; a better display takes over; an unreadable root ends nothing. A world test that a `None` match clears the identity's connector.
2. **`feat`: the display connector setting, end to end.** The world's name check; `TvRecord`, `Meta`, `TvConfigView`, `rpc::SetDisplayConnector`, the endpoint row, `Command::SetDisplayConnector` and its handler, `update-config`, reload and its validation, the snapshot; the probe's second subscription and the setting's precedence; the SDK setter and `TvInfo` field; the CLI verb; the `--dpms-connector` help; `just docs-gen`. *Verify:* world tests (set, clear, refused shape, store round trip, reload); `Matcher` tests (the setting wins over an EDID match, needs no identity, reserves the connector, a missing directory gives no match and returns with it, either sample order converges); a daemon wire test with the mock backend: two mock TVs set to two fake connectors, where one connector's DPMS reaches only its TV; a CLI workflow test.
3. **`feat`: list displays.** `manager/rpc/displays`, the SDK method, `tisvlay displays`, `just docs-gen`. *Verify:* a daemon wire test over a fake sysfs tree; the CLI and SDK rigs serve without displays, so they cover the empty list.
4. **`feat(gui)`: the Connector select.** *Verify:* the gui-app suite drives the callback and reads the row (its rig serves without displays, so the list itself is covered by unit tests of the label mapping); `just i18n-extract`.
5. **`docs`: the guide and the references.** The Automation page's DPMS paragraph says when the setting is needed (two TVs of the same make, or more same-make displays than TVs); the configuration reference shows the key; the CLI and window pages, the requirements page, `docs/architecture.md` (the key and rpc lists, the DPMS line, which becomes the home of what ends a match), `docs/testing.md`'s inventory and the idea docs that list `update-config`'s keys and completion follow-ups follow. *Verify:* `just docs-build`, `just docs-links`.
6. **Retire the plan** when the maintainer says the PR is ready: decisions to `docs/architecture.md`, deferred work to `docs/ideas/`, and the index entry removed.

Before done: the full gate, `nix build .#checks.x86_64-linux.vm` and the default package.

On hardware, which the tests can't reach: with two same-make TVs, power one off, wait a probe period, wake the other's display, and confirm the first stays off; then the same with the setting set on both. This is the maintainer's to run.

## For review

Each is a choice made without the maintainer, with its alternative.

1. **A moved cable isn't followed,** unless the display carries the TV's serial. A match persists across `disconnected` and across restarts, so a TV re-cabled to another connector keeps its old match until the setting is used; before this plan the next pass re-matched it. Following it would mean letting a TV whose display reads `disconnected` take another unclaimed display, which is the reported bug again whenever a third display of the same make is attached. *Alternative:* allow that move.
2. **More same-make displays than TVs is a guess.** A score-0 match with an unpaired same-make monitor attached can land on the monitor; only the setting corrects it.
3. **Two TVs may name one connector.** Both then mirror it (a splitter). *Alternative:* refuse the second at set time.
4. **A missing connector is a warning and no match,** shown in the window as not found, rather than a refusal or a match that waits silently.
5. **The display list is an rpc, fetched when the row appears,** not a published key the window mirrors, so a display plugged in while the TV page is open shows after the page is reopened. *Alternative:* a cached key and an SDK mirror.
6. **`tisvlay displays`** is a new top-level verb, and the connector argument has no completer yet. *Alternative:* no CLI listing (`ls /sys/class/drm`).
7. **The seed file gains no `display_connector` key,** as it has no `primary_input`: a seeded TV's connector is set once at runtime and persists in the store.
8. **`--dpms-connector` stays,** for a single TV with no usable EDID. Its events are unscoped, so they still reach every eligible TV, set or matched: with two TVs it undoes the setting, and its help says to use the setting instead. *Alternative:* remove it, or have unscoped events skip matched TVs.
9. **The spelling names the card's nearest parent device,** not udev's full `ID_PATH`, so for a USB adapter it keeps the bus number that `ID_PATH` avoids. *Alternative:* read `ID_PATH` from udev's database, which adds a dependency on udev's runtime files, or rebuild udev's walk for the buses that need it.
10. **A parentless card keeps its `cardN` name** as the device part, which is no more stable than before. Nothing better exists in sysfs for it.
11. **The window's Connector button shows the connector's own name alone** (`HDMI-A-1`), so with two cards that each have one of that name the button doesn't say which; the open list does, by its mark and its labels. *Alternative:* keep the display list where the rows are built and show its label.
12. **`tisvlay displays` prints the value and what is connected,** and the label only with `--json`: the value already ends in the connector's own name.
13. **The first guess can be wrong and is then kept.** With one of two same-make TVs in standby but reporting and only the other's display up at the first match, the lower id takes that display and remembers it; only the setting corrects it. *Alternative:* hold a tie open while fewer same-make displays are up than TVs tied for them, which leaves the TV that is on without DPMS mirroring until both have been on at once; or have the probe follow each TV's power state and give a lone display to the TV that is on.
14. **The remembered match is on the TV's record in `daemon.toml`,** as `matched_connector`, beside what the user set. *Alternative:* a separate state file for what the daemon learns, which the project doesn't have for per-TV values.
15. **Setting a connector forgets the remembered match, and clearing the setting guesses afresh.** *Alternative:* return to the remembered match on clearing, which restores the guess the user overrode.
16. **The window has no action to forget a match.** Automatic chosen twice does nothing; set a connector and choose Automatic again, or remove `matched_connector` by hand and reload. *Alternative:* choosing Automatic always forgets and guesses again, which makes re-picking the current choice do something; or a separate button.
17. **A remembered match shows while its connector is absent.** The window reads "Automatic (HDMI-A-1)" for a dock that is unplugged, where a setting for a missing connector reads "not found". *Alternative:* publish no match while the directory is absent and keep only the record, which needs the remembered connector told apart from the match in effect on the wire.
18. **Only the connector is stored,** not the display's EDID or the score it matched with. After a restart, until the TV has reported and its display has been seen, the match can't be contradicted, and only a serial elsewhere beats it. *Alternative:* store the matched display's identity too.
19. **A collision between two remembered matches goes to the lower id** when the EDID doesn't decide, because the store has no record of which came first. Only a hand edit produces one.
20. **A same-make display of another unit on the connector doesn't end a match,** where the earlier rule ended one that scored lower than when it was made. The score a match was made with isn't stored, and a display that merely differs says nothing about where the TV's own went.

## After the review

Three read-only reviews (design soundness, implementation correctness, maintainability) of the baseline. What changed:

- **The tie swap rule is gone.** The baseline swapped two indistinguishable TVs into id order after assignment. The design review showed it overriding a correct match made by elimination (a TV alone on the only connected display, then its twin appearing), and the maintainability review called it the over-built piece. Strict stickiness replaces it; the sound form of the rule was the baseline's first For review item, since decided (§ A consistent guess).
- **Endings added and softened:** a strictly better display takes over (5); an identity change re-scores in place and ends a match only on a changed manufacturer (2); an unreadable sysfs root ends nothing.
- **The setting is `display_connector`,** not `connector`, with `set-display-connector`, `tisvlay display-connector`, `manager/rpc/displays` and `tisvlay displays`: both reviews found "connector" carrying three meanings already.
- **Stated requirements the baseline implied:** a set TV needs no identity; the scan lists every directory; the two subscriptions converge in either order and compare only their own fields; the name check also runs on reload and in the probe.
- **The listing is stateless and bridge-answered,** without a channel to the probe or a match table in the reply. The baseline cited the route and device monitors, which are a different pattern.
- **The name check lives in `tisvlay-world`,** not the published core crate.
- **Steps regrouped:** the test seam lands in step 1; step 2 is the setting through the SDK and CLI, with the `--dpms-connector` help and `docs-gen`; the wire test uses two TVs; the client rigs' reach is stated; the window keeps one Connector row; a retire step and the hardware check are listed.
- **For review gained** the same-make third display, the stability of `cardN` names (since decided, § The stored spelling) and what `--dpms-connector` does beside the setting.

Not taken: a provenance enum with room for a backend-reported connector (nothing reports one yet); a completer for the connector argument (recorded as a follow-up); regenerating the guide's screenshots, which needs the window rendered on this machine.

## Deviations

- **Step 1 has no wire test.** `serve_with_displays` lands there, since the probe's spawn moves into `serve_stack`, but its first caller is step 2's wire test: an EDID match over the wire needs synthesized EDID bytes, which the probe's unit tests already build.
- **The window's row is read in the projection test,** not the callback round trip: that rig runs no state watcher, so its rows never refresh. The round trip drives the callback against the daemon and reads the display list the refresh writes.
- **No screenshots were remade.** The TV page's two pictures end above the new DISPLAY group, so they are unchanged; the group has not been looked at rendered.
- **`docs/ideas/cec-followups.md` is untouched.** Its "DPMS-mirror may not engage for a USB-CEC TV" entry is what the setting answers (a set TV needs no identity and no EDID), but the file has edits in flight elsewhere; shrink the entry when the plan retires.

## After the build

- **The open Connector list marks its choice by key.** An off-screen render of the built row showed the open list with no mark and the cursor on "Automatic" whatever was set: `ThemedSelect` found the current row by comparing its shown text with the option labels, and this select's text ("Automatic (card1-HDMI-A-1)", a bare connector name, "… (not found)") is never a label, so Return twice cleared a set connector. `ThemedSelect` now takes optional `keys` (parallel to its `model`) and a `current-key`, and the list marks and starts its cursor on the option with that key; the Connector select passes the connector names and the setting. A set connector that isn't listed gets no mark and no cursor, so Return closes the list without a pick and the first arrow takes the first row; an extra row for the missing name was the alternative, and would have needed a list per TV instead of the one the display fetch fills. Selects without keys behave as before.

## After the maintainer's read

The maintainer read For review and decided three things; each is built on this branch after the steps above.

- **"Make the guess consistent."** Decisions § A consistent guess, since superseded, replaced the baseline's first-come tie, which was a For review item. *Verify:* `Matcher` tests over the fake sysfs tree: two same-make TVs with their identities arriving in either order, with both displays up and with one up first, each ending in the same assignment; a third same-make TV added later, at an id below, between and above the two; one TV with a setting and one without; an unreported TV that turns out to be another make, or to name none; a serial match left alone by a later twin, and a lone TV's match left alone until one is paired; a display turning up moving nothing while every TV has a match; a second deal of an unchanged roster changing nothing.
- **"Store a stable spelling."** Decisions § The stored spelling replaces the directory name, whose instability was a For review item, through the record, both keys, the rpcs, the display list, the CLI, the window and `--dpms-connector`. *Verify:* probe tests over a fake tree with card and device directories: the card number changing between two passes with the setting and the match unmoved; two cards each with an `HDMI-A-1`; a platform device; a virtio device; a card with no parent. The wire tests go by the spelling; `just docs-gen`, `just i18n-extract`, and the Connector select rendered off screen again at the default window width.
- **The input selects get the Connector select's fix.** The TV page's Current and Primary input selects show "—" while no input is set, which is no option's label, so the open list started its cursor on the first input and Return picked it. Both pass the input ids as the select's keys and the input in effect as its current key: unset opens with nothing marked and Return changes nothing, and a set input opens on its row. *Verify:* tests beside the Connector ones in the gui-app suite.

One read-only review of these decisions, for correctness against the code, sysfs and the stored records. What it changed:

- **Evidence is re-judged when the roster changes.** The first draft never dealt an evidence match again, so a TV matched alone before the probe had heard of its twin (the start's replay has no order, and a fast backend's make can be the first sample) stayed where arrival order put it.
- **A TV that connected and named no manufacturer is not unreported.** The draft kept it as a stand-in for good, in every make's hand.
- **Stated:** what a stand-in scores; where the deal sits in a pass; the one case where a display turning up moves a match; that a roster change can leave a TV without a match; the start's replay; two directories with one spelling; the device names that carry a probe-order number.
- **For review gained** the lower id taking the only display, which the draft's own item wrongly described as the TV that is on keeping it.

Built as decided, with these notes:

- **The Connector select was rendered off screen again** at the default window width, closed and open, automatic, set and not found, with a two-card label (`card0-HDMI-A-1 · LG ULTRAFINE`) as the longest row. Nothing elides: the button reads "Automatic (HDMI-A-1)", "HDMI-A-2" or "HDMI-A-3 (not found)", and the rows carry the daemon's label and the display's name.
- **The deal is applied on a display turning up only when it seats more TVs** than have a match, which the first wording ("a TV with no match would get one") didn't say: a TV whose match ended while its twin held the only other display would otherwise have taken the twin's connector.
- **The probe is not seeded from the store.** It learns the paired TVs from the two keys, as before; judging evidence again on a roster change is what makes the start's replay order harmless.
- **The input selects gained accessible ids** (`current-input`, `primary-input`), which their tests focus them by.

## After the second read

The maintainer read the consistent guess's For review items and decided one thing: **"Remember the match."** Decisions § Remember the match replaces § A consistent guess, and § What a match is, and what ends it is rewritten for it. The For review items that belonged to the deal (the unreported TV as a possible twin, the re-deal on a changed roster, the lower id taking the only display, elimination lasting while the TV is alone) and "Matches aren't stored" are gone with what they described.

Built by new commits on top of the deal's, so the tree ends with one matcher:

1. **`feat(daemon)`: remember a TV's connector match.** `TvRecord::matched_connector`, the `RememberedConnector` component, the snapshot, the spawn from a record, `ConnectorMatched`'s `remembered`, the reactor's outlet and the reload's handling; the probe seeded from the outlet, its endings as rewritten, the single-pass first guess, and the deal, the stand-ins, the roster and the evidence re-judging removed. *Verify:* `Matcher` tests over the fake sysfs tree: the fault (the lower id off but reporting, the other on) across a restart with remembered matches, in both report orders; a first start with both on; a first start with one on and the second up later, the first not moved; a remembered connector absent at start and back later; a different-make display on the connector; a serial elsewhere while the connector is dark; the setting overriding, then cleared; a collision; a pass that changes nothing returning nothing. World tests: a record's match is in effect at spawn and in the next snapshot, the event sets and clears it, a reload's edit applies and reaches the outlet, a record with both keeps the setting. A daemon test with the mock backend over `serve_with_displays`: two TVs matched, the stack restarted on the same store with the displays the other way round for a fresh guess, the same assignment published, and the store file untouched over several probe periods.
2. **`docs`:** the architecture's DPMS paragraph, the guide's paragraph on the setting (it corrects a wrong first guess between two TVs of the same make; the match is the same on every start after the first), the configuration reference's key, `docs/testing.md`'s inventory, `just docs-gen`.

# Sticky connector matches and a per-TV display connector setting

## Goal

The daemon mirrors a display connector's DPMS off and on onto "the TV on that connector" (the system profile's On DPMS off and On DPMS on). It finds that TV by comparing each connector's EDID with each TV's reported identity (`crates/tisvlay-daemon/src/probe.rs`): the manufacturer must be equal, an equal model scores 1, an equal serial 2, and each TV claims its best-scoring unclaimed connector.

With two TVs of one make whose EDID matches neither their model nor their serial, every score is 0, and the match is wrong in two ways:

- `rematch` builds its TV list from a `HashMap`, so which TV claims first differs from one process to the next.
- `rematch` runs the matcher from scratch on every identity sample and every 60 seconds, over only the displays that read `connected`. A TV that is powered off reads `disconnected`, so on the next pass it can claim the other TV's connector. A DPMS-on for that connector then also wakes the TV the user turned off.

Nothing lets the user correct a match: `--dpms-connector` adds an unscoped watcher for every TV, which is no help with two.

This plan makes a match sticky and its ties stable, and adds a per-TV display connector setting that wins over the EDID when set.

## Decisions

### What a match is, and what ends it

The probe keeps one match per TV: the connector, how it was made (the setting, or the EDID), and for an EDID match the display's EDID identity and the score it was made with. A pass leaves a standing match alone and assigns only unmatched TVs to unclaimed connectors. A match persists while its display reads `disconnected`, as before: a powered-off TV drops its EDID link.

Each pass reads every connector directory, not only the connected ones: its name, whether it reads `connected`, and its EDID identity when it has a parseable one. A sysfs root that can't be listed is unknown, and the pass ends nothing.

An EDID match ends when:

1. **The TV is removed.**
2. **The TV's reported manufacturer no longer equals the display's** it was matched on. A changed model or serial re-scores the match in place and ends nothing by itself: backends report identity best-effort on each connect, and a flicker must not evict a TV whose display reads `disconnected`. Only make, model and serial are compared, so a rename or the probe's own match echoing back on `meta/identity` is a no-op.
3. **The connector's display now contradicts it:** the connector reads `connected` with an EDID whose manufacturer differs from the TV's, or that scores lower for the TV than the match was made with. A display that reads `disconnected`, or whose EDID doesn't parse, contradicts nothing.
4. **The connector is gone:** a readable sysfs root no longer lists its directory (a dock unplugged). This is not the `disconnected` status, which keeps the directory.
5. **A better display turns up:** a connected display the setting hasn't reserved scores strictly higher for the TV than its standing match, and no other TV holds that display at as high a score. Without this a TV matched on a tie before its own display came up would stay on the wrong one until a restart, where today's from-scratch pass corrects it. Displays the EDID can't tell apart never score strictly higher, so this can't re-create the reported bug.
6. **The setting takes it:** the TV gets a display connector setting (the setting replaces its EDID match), or another TV's setting names the connector this TV holds.

A match made by the setting ends when the setting is cleared or changed, the TV is removed, or the connector's directory is gone (it returns when the directory does). Clearing the setting ends the match and offers the TV to EDID matching afresh, since keeping it would make a wrong setting permanent.

A TV whose match ended is unmatched, and the same pass offers it the unclaimed connectors again.

### Stable ties

A pass takes candidate pairs (unmatched TV, unclaimed connected display) best score first, then lowest TV id, then connector name, so the same TVs and displays give the same matches in every process, never in map order.

Identities arrive one at a time, as each TV connects, so at boot the first of two same-make TVs to report is alone when it is matched and takes the first connector. That order is the network's, and stickiness then keeps it. The plan accepts this: with EDIDs that can't tell two TVs apart any automatic order is a guess that is wrong for half of all cablings, and the setting is the answer for those setups. The probe logs at info when it makes a match on a tie, naming the setting.

### The setting

- **A fact, on the TV's own record.** Which connector a TV is cabled to is a fact about the device, not a choice, so it sits beside `primary_input` on the TV's record (`TvRecord`, the `[[tv]]` entry of the daemon's store), not in a profile. It is vendor-agnostic: a property of the PC's output the TV hangs off, which no backend's config schema knows, so it is not a vendor field in `[tv.config]`.
- **Name: `display_connector`.** "Connector" alone already names the vendor backends (`TvConnector`) and the match in effect (`meta/identity`'s `connector`, `TvInfo::desktop.connector`); "display" is the vocabulary's word for the PC's display (`docs/architecture.md` § Vocabulary). The value is the connector's sysfs directory name (`card1-HDMI-A-1`), the spelling the published match uses. `meta/config` (`payload::Meta`) gains `display_connector` beside `primary_input`; the identity's `connector` stays the match in effect, and its docs say so.
- **When set,** the TV is matched to that connector whatever any EDID says, with or without a reported identity (a TV that is off after a daemon restart has none), and the connector isn't offered to other TVs' EDID matching. Each pass applies settings before EDID assignment. Two TVs may name the same connector (a splitter): both mirror it.
- **A connector that doesn't exist** is not a set-time error, since a dock's connectors come and go. The TV gets no match, the probe logs a warning when it first sees the setting unmet, and the published match is absent while the setting is set, which the window shows as "not found".
- **A value that can't be a connector directory name is refused** (the shape the probe's scan accepts: starts with `card`, contains `-`, no path separator), because the name is joined onto the sysfs root. One predicate in `tisvlay-world` serves the rpc, `update-config`, reload's validation and the probe's scan; the probe also ignores, with a warning, a setting that fails it, which covers a hand-edited store at boot.
- **Set through** a new rpc, `tv/<id>/rpc/set-display-connector` (`rpc::SetDisplayConnector { connector: Option<String> }`), the shape of `set-primary-input`, and through `update-config`'s known top-level keys, as `primary_input` is. A hand edit of the store applies through reload, as `primary_input` does.
- **The probe learns it from the wire,** as it learns identities: it subscribes to `meta/config` beside `meta/identity`. A TV is known to the probe from either key, and a delete on either removes it. Publishers guarantee no cross-key ordering, so an identity can land before its config: the TV may be EDID-matched for a moment before the setting replaces the match. Every sample triggers a pass over the latest of both, so the result converges in either order. `meta/config` also republishes for derived fields; the probe compares only `display_connector`.
- **The world learns a match ended.** `InEvent::ConnectorMatched` carries `connector: Option<String>`; `None` removes `MirrorsConnector` and clears the identity's `connector`. A TV with no match ignores connector-scoped DPMS events, which is what `dispatch_system_events` already does. No payload changes shape for this.

### Listing displays

A new read rpc, `manager/rpc/displays`, replies the connectors the daemon sees: name, whether the display reads connected, and the display's EDID name when it has one. The bridge answers it from the probe's stateless scan of the sysfs root it was given; a stack served without one (the tests' `serve`) replies an empty list. Which TV mirrors which connector is already on each TV's `meta/identity`, so the reply carries no match table and the bridge needs no channel to the probe.

### The test seam

`serve_with_displays(socket, site, vendors, store, displays)` serves a stack that also runs the probe over a given sysfs root and periods, and gives the bridge that root. `run` uses the same path with `/sys/class/drm`, so the probe's spawn moves from `run` into `serve_stack`. A free function like `watch_dpms` wouldn't do, because the bridge needs the root when it is spawned.

### Clients

- **SDK:** `DaemonClient::set_tv_display_connector`, `DaemonClient::displays`, and `TvInfo::display_connector` (the setting; `TvInfo::desktop.connector` stays the match). `desktop.rs`'s module docs follow.
- **CLI:** a getter/setter verb like `primary-input`: `tisvlay display-connector <TV> [<CONNECTOR>] [--clear]`, and `tisvlay displays` to list what the daemon sees.
- **Window:** a DISPLAY group on the TV page with one Connector select, and the read-only Connector row leaves INFO. The select offers Automatic, then each connector the daemon lists, labeled with its display's name or "disconnected"; picks map to names by index. Its value shows the match in effect when automatic, and "not found" for a setting the daemon has no connector for. The list is fetched by rpc on its own task when the row is created and after a change; the row renders from the mirrored setting meanwhile.

### Stored configs

`TvRecord::display_connector` is `Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, exactly as `system_profile` and `primary_input` are: absence means unset. An existing `daemon.toml` loads unchanged and gains nothing until a TV's connector is set. The store's `version` stays 1.

### Wire

Wire-visible, so a `feat`, for clients and services of this release only: `meta/config` gains an optional `display_connector`; `tv/<id>/rpc/set-display-connector` and `manager/rpc/displays` are new; `get-config`'s reply gains `display_connector`; `update-config` knows the key. `payload::Meta` and `rpc::TvConfigView` gain a public field, a source change for the published protocol crate that the `feat`'s minor bump covers. `manager/rpc/displays` is bridge-answered: an endpoint row and no `Command`.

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

1. **Boot order decides a first-time tie.** Ties resolve in a fixed order within a pass, but the first TV to report at boot is matched alone, so two same-make TVs without the setting are still matched by connect order. *Alternative:* a rule that re-ranks tie-made matches in TV-id order when a twin turns up. It must leave alone a match made with a single candidate (a TV that was alone on the only connected display), needs each match to remember whether it was a tie, and still guesses wrong for half of all cablings.
2. **A moved cable isn't followed.** A match persists across `disconnected`, so a TV re-cabled to another connector keeps its old match until the daemon restarts or the setting is used; today the next pass re-matches it. Following it would mean letting a TV whose display reads `disconnected` take another unclaimed display, which is the reported bug again whenever a third display of the same make is attached. *Alternative:* allow that move.
3. **More same-make displays than TVs is a guess.** A score-0 match with an unpaired same-make monitor attached can land on the monitor; only the setting corrects it.
4. **Matches aren't stored.** After a daemon restart with one of two same-make TVs off, the TV that is on takes the only connected display. *Alternative:* persist matches in the store, which makes a guess durable.
5. **The stored name isn't stable across every reboot.** `cardN-…` follows driver probe order, and a dock's connectors can be renumbered on replug, so on a multi-GPU machine a setting can go "not found", or name another card's output. *Alternative:* store a card-stable spelling (the card's device path plus the connector name) and resolve it each pass.
6. **Two TVs may name one connector.** Both then mirror it (a splitter). *Alternative:* refuse the second at set time.
7. **A missing connector is a warning and no match,** shown in the window as not found, rather than a refusal or a match that waits silently.
8. **The display list is an rpc, fetched when the row appears,** not a published key the window mirrors, so a display plugged in while the TV page is open shows after the page is reopened. *Alternative:* a cached key and an SDK mirror.
9. **`tisvlay displays`** is a new top-level verb, and the connector argument has no completer yet. *Alternative:* no CLI listing (`ls /sys/class/drm`).
10. **The seed file gains no `display_connector` key,** as it has no `primary_input`: a seeded TV's connector is set once at runtime and persists in the store.
11. **`--dpms-connector` stays,** for a single TV with no usable EDID. Its events are unscoped, so they still reach every eligible TV, set or matched: with two TVs it undoes the setting, and its help says to use the setting instead. *Alternative:* remove it, or have unscoped events skip matched TVs.

## After the review

Three read-only reviews (design soundness, implementation correctness, maintainability) of the baseline. What changed:

- **The tie swap rule is gone.** The baseline swapped two indistinguishable TVs into id order after assignment. The design review showed it overriding a correct match made by elimination (a TV alone on the only connected display, then its twin appearing), and the maintainability review called it the over-built piece. Strict stickiness replaces it; the sound form of the rule is For review 1's alternative.
- **Endings added and softened:** a strictly better display takes over (5); an identity change re-scores in place and ends a match only on a changed manufacturer (2); an unreadable sysfs root ends nothing.
- **The setting is `display_connector`,** not `connector`, with `set-display-connector`, `tisvlay display-connector`, `manager/rpc/displays` and `tisvlay displays`: both reviews found "connector" carrying three meanings already.
- **Stated requirements the baseline implied:** a set TV needs no identity; the scan lists every directory; the two subscriptions converge in either order and compare only their own fields; the name check also runs on reload and in the probe.
- **The listing is stateless and bridge-answered,** without a channel to the probe or a match table in the reply. The baseline cited the route and device monitors, which are a different pattern.
- **The name check lives in `tisvlay-world`,** not the published core crate.
- **Steps regrouped:** the test seam lands in step 1; step 2 is the setting through the SDK and CLI, with the `--dpms-connector` help and `docs-gen`; the wire test uses two TVs; the client rigs' reach is stated; the window keeps one Connector row; a retire step and the hardware check are listed.
- **For review gained** the same-make third display (3), the stability of `cardN` names (5) and what `--dpms-connector` does beside the setting (11).

Not taken: a provenance enum with room for a backend-reported connector (nothing reports one yet); a completer for the connector argument (recorded as a follow-up); regenerating the guide's screenshots, which needs the window rendered on this machine.

## Deviations

- **Step 1 has no wire test.** `serve_with_displays` lands there, since the probe's spawn moves into `serve_stack`, but its first caller is step 2's wire test: an EDID match over the wire needs synthesized EDID bytes, which the probe's unit tests already build.
- **The window's row is read in the projection test,** not the callback round trip: that rig runs no state watcher, so its rows never refresh. The round trip drives the callback against the daemon and reads the display list the refresh writes.
- **No screenshots were remade.** The TV page's two pictures end above the new DISPLAY group, so they are unchanged; the group has not been looked at rendered.
- **`docs/ideas/cec-followups.md` is untouched.** Its "DPMS-mirror may not engage for a USB-CEC TV" entry is what the setting answers (a set TV needs no identity and no EDID), but the file has edits in flight elsewhere; shrink the entry when the plan retires.

## After the build

- **The open Connector list marks its choice by key.** An off-screen render of the built row showed the open list with no mark and the cursor on "Automatic" whatever was set: `ThemedSelect` found the current row by comparing its shown text with the option labels, and this select's text ("Automatic (card1-HDMI-A-1)", a bare connector name, "… (not found)") is never a label, so Return twice cleared a set connector. `ThemedSelect` now takes optional `keys` (parallel to its `model`) and a `current-key`, and the list marks and starts its cursor on the option with that key; the Connector select passes the connector names and the setting. A set connector that isn't listed gets no mark and no cursor, so Return closes the list without a pick and the first arrow takes the first row; an extra row for the missing name was the alternative, and would have needed a list per TV instead of the one the display fetch fills. Selects without keys behave as before.

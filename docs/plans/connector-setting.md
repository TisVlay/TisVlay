# Sticky connector matches and a per-TV connector setting

## Goal

The daemon mirrors a display connector's DPMS off and on onto "the TV on that connector" (the system profile's On DPMS off and On DPMS on). It finds that TV by comparing each connector's EDID with each TV's reported identity (`crates/tisvlay-daemon/src/probe.rs`): the manufacturer must be equal, an equal model scores 1, an equal serial 2, and each TV claims its best-scoring unclaimed connector.

With two TVs of one make whose EDID matches neither their model nor their serial, every score is 0, and the match is wrong in two ways:

- `rematch` builds its TV list from a `HashMap`, so which TV claims first differs from one process to the next.
- `rematch` runs the matcher from scratch on every identity sample and every 60 seconds, over only the displays that read `connected`. A TV that is powered off reads `disconnected`, so on the next pass it can claim the other TV's connector. A DPMS-on for that connector then also wakes the TV the user turned off.

Nothing lets the user correct a match: `--dpms-connector` adds an unscoped watcher for every TV, which is no help with two.

This plan makes a match sticky and its ties stable, and adds a per-TV connector setting that wins over the EDID when set.

## Decisions

### What a match is, and what ends it

The probe keeps one match per TV: the connector, how it was made (the setting, or the EDID), and for an EDID match the score it was made with. A re-probe leaves a standing match alone and assigns only unmatched TVs to unclaimed connectors. A match persists while its display reads `disconnected`, as before: a powered-off TV drops its EDID link.

An EDID match ends when:

1. **The TV is removed.**
2. **The TV's reported identity changes** (make, model or serial), since the match was made against the old one.
3. **The connector's display now contradicts it:** the connector reads `connected` with an EDID whose manufacturer differs from the TV's, or that scores lower for the TV than the match was made with (a serial match whose serial is now another's). A display that reads `disconnected`, or whose EDID doesn't parse, contradicts nothing.
4. **The connector is gone:** its sysfs directory no longer exists (a dock unplugged). This is not the `disconnected` status, which keeps the directory.
5. **The setting takes it:** the TV gets a connector setting (the setting replaces its EDID match), or another TV's setting names the connector this TV holds.

A match made by the setting ends when the setting is cleared or changed, the TV is removed, or the connector's directory is gone (it returns when the directory does).

A TV whose match ended is unmatched, and the same pass offers it the unclaimed connectors again.

### Stable ties

First-time assignment takes candidate pairs best score first, then lowest TV id, then connector name, so the same TVs and displays give the same matches in every process.

That alone doesn't make a boot stable, because identities arrive one at a time, as each TV connects: the first TV to report would be alone when it is matched, and take the first connector whatever its id. So one more rule: **TVs the EDIDs can't tell apart hold their connectors in TV-id order.** After assigning, two EDID-matched TVs that each score the same on both of their connectors swap when the lower id holds the later connector name. Once in order a pair never swaps again, so this moves a match only when a TV was matched before its lower-id twin was known. It never fires because a display disappeared.

### The setting

- **A fact, on the TV's own record.** Which connector a TV is cabled to is a fact about the device, not a choice, so it sits beside `primary_input` on the TV's record (`TvRecord`, the `[[tv]]` entry of the daemon's store), not in a profile. It is vendor-agnostic: a property of the PC's output the TV hangs off, which no backend's config schema knows, so it is not a vendor field in `[tv.config]`.
- **Name: `connector`.** The value is the connector's sysfs directory name (`card1-HDMI-A-1`), the same spelling the published match uses. `meta/identity`'s `connector` stays the match in effect; `meta/config` (`payload::Meta`) gains `connector`, the setting, beside `primary_input`.
- **When set,** the TV is matched to that connector whatever any EDID says, and the connector isn't offered to other TVs' EDID matching. Two TVs may name the same connector (a splitter): both mirror it.
- **A connector that doesn't exist** is not a set-time error, since a dock's connectors come and go. The TV gets no match, the probe logs a warning when it first sees the setting unmet, and the published match is absent while the setting is set, which the window shows as "not found". The setting is refused at set time only for a value that can't be a connector directory name (the shape `enumerate_at` accepts: starts with `card`, contains `-`, and no path separator), because the name is joined onto the sysfs root.
- **Set through** a new rpc, `tv/<id>/rpc/set-connector` (`rpc::SetConnector { connector: Option<String> }`), the shape of `set-primary-input`, and through `update-config`'s known top-level keys, as `primary_input` is. A hand edit of the store applies through reload, as `primary_input` does.
- **The probe learns it from the wire,** as it learns identities: it subscribes to `meta/config` beside `meta/identity`.
- **The world learns a match ended.** `InEvent::ConnectorMatched` carries `connector: Option<String>`; `None` removes `MirrorsConnector` and clears the identity's `connector`. A TV with no match ignores connector-scoped DPMS events, which is what `dispatch_system_events` already does.

### Listing connectors

A new read rpc, `manager/rpc/connectors`, replies the connectors the daemon sees: name, whether the display reads connected, the display's EDID name when it has one, and the TV matched to it. The probe answers it, from a fresh sysfs read and its match table, over a channel from the bridge (the pattern of the route and device monitors). A stack served without the probe (the wire tests' `serve`) replies an empty list.

### Clients

- **SDK:** `DaemonClient::set_tv_connector`, `DaemonClient::connectors`, and `TvInfo::connector` (the setting; `TvInfo::desktop.connector` stays the match).
- **CLI:** a getter/setter verb like `primary-input`: `tisvlay connector <TV> [<CONNECTOR>] [--clear]`, and `tisvlay connectors` to list what the daemon sees.
- **Window:** a DISPLAY group on the TV page with one Connector select: Automatic, then each connector the daemon lists, labeled with its display's name or "disconnected". A setting naming a connector the daemon doesn't see shows as not found. The list is fetched by rpc when the row is created and after a change.

### Stored configs

`TvRecord::connector` is `Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, exactly as `system_profile` and `primary_input` are: absence means unset. An existing `daemon.toml` loads unchanged and gains nothing until a TV's connector is set. The store's `version` stays 1.

### Wire

Additive, declared as a `feat`: `meta/config` gains an optional `connector`; `tv/<id>/rpc/set-connector` and `manager/rpc/connectors` are new; `get-config`'s reply gains `connector`; `update-config` knows the key. Until now `update-config` would have merged a `connector` key into the vendor table; no backend has such a field.

## Steps

1. **`fix(daemon)`: sticky matches and stable ties.** The probe's state becomes a `Matcher` (TVs, matches) whose `reprobe(sysfs)` returns the changes; `probe_task` sends them to the world and reconciles watchers. `ConnectorMatched` carries an `Option`. *Verify:* unit tests on `Matcher` over a fake sysfs tree with synthesized EDIDs: two same-make TVs where one display goes `disconnected` (no re-claim, and no change reported); ties in id order whichever TV reports first; a contradicting display ends a match; a removed directory ends a match. A world test that a `None` match clears the identity's connector.
2. **`feat`: the connector setting.** Core's name check; `TvRecord`, `Meta`, `TvConfigView`, `rpc::SetConnector`, the endpoint row, `Command::SetConnector` and its handler, `update-config`, reload, the snapshot; the probe's second subscription and the setting's precedence. *Verify:* world tests (set, clear, refused shape, store round trip, reload); `Matcher` tests (the setting wins over a better EDID match, reserves the connector, a missing directory gives no match and returns with it); a daemon wire test with the mock backend: a mock TV set to a fake connector reacts to that connector's DPMS and not to another's.
3. **`feat`: list connectors, the SDK and the CLI.** `manager/rpc/connectors`, the probe's answer, `serve_with_displays` for tests; the SDK methods and `TvInfo::connector`; the CLI verbs; `just docs-gen`. *Verify:* a daemon wire test of the listing; CLI workflow tests; SDK conformance.
4. **`feat(gui)`: the Connector row.** *Verify:* the gui-app suite drives the callback and reads the row; `just i18n-extract`.
5. **`docs`: the guide and the references.** The Automation page's DPMS paragraph says when the setting is needed (two TVs of the same make), the configuration reference shows the key, `docs/architecture.md`'s DPMS line and the `--dpms-connector` help follow. *Verify:* `just docs-build`, `just docs-links`.

Before done: the full gate, `nix build .#checks.x86_64-linux.vm` and the default package.

## For review

Each is a choice made without the maintainer, with its alternative.

1. **Tie order (the swap rule).** Strictly sticky matching makes the first TV to report at boot take the first connector, so two same-make TVs would still be matched by connect order, differently from boot to boot. The swap rule fixes that at the cost of one case where a standing match moves. *Alternative:* strict stickiness, accepting connect-order matches until the setting is used.
2. **A moved cable isn't followed.** A match persists across `disconnected`, so a TV re-cabled to another connector keeps its old match until the daemon restarts or the setting is used; today the next pass re-matches it. Following it would mean letting a TV whose display reads `disconnected` take another unclaimed display, which is the reported bug again whenever a third display of the same make is attached. *Alternative:* allow that move.
3. **Matches aren't stored.** After a daemon restart with one of two same-make TVs off, the TV that is on takes the only connected display, which is right, and the tie order applies when the second appears; if that order is wrong for the cabling it is wrong on every boot, and the setting corrects it for good. *Alternative:* persist matches in the store, which makes a guess durable.
4. **The setting's name.** `connector`, on `meta/config`, the store and `get-config`, while `meta/identity`'s `connector` remains the match in effect. *Alternative:* a distinct name (`display_connector`) for the setting.
5. **Two TVs may name one connector.** Both then mirror it (a splitter). *Alternative:* refuse the second at set time.
6. **A missing connector is a warning and no match,** shown in the window as not found, rather than a refusal or a match that waits silently.
7. **Shape check on the name.** A value that isn't shaped like a DRM connector directory is refused. *Alternative:* accept any string and let it go unmatched.
8. **The connector list is an rpc, fetched when the row appears,** not a published key the window mirrors, so a display plugged in while the TV page is open shows after the page is reopened. *Alternative:* a cached `manager/connectors` key and an SDK mirror.
9. **`tisvlay connectors`** is a new top-level verb. *Alternative:* no CLI listing (`ls /sys/class/drm`).
10. **The seed file gains no `connector` key,** as it has no `primary_input`: a seeded TV's connector is set once at runtime and persists in the store.
11. **`--dpms-connector` stays.** It still serves a setup with no EDID at all and a single TV. *Alternative:* remove it now that the setting exists.

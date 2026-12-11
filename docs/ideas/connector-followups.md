# Display connector follow-ups

Items left after a TV's display connector became a match made once, remembered, and correctable by a setting. How matching works now is in [architecture.md](../architecture.md#watchers), the DPMS bullet; the user's side is the guide's [Automation](../book/src/guide/automation.md) and [Configuration](../book/src/guide/configuration.md) pages. Trigger: a user reporting one of them, or work nearby. The completer for the connector argument is in [the completion follow-ups](completion-followups.md).

## Not checked on hardware

Everything here was tested against the mock backend and a fake sysfs tree. Nothing has run on two real TVs of one make, which is the case the work exists for. The check, on a PC with two LG TVs on two connectors:

1. **First run with both TVs on.** A first match made while one TV is in standby can be the wrong one, and it is then remembered (see the next section), so start the daemon for the first time with both TVs on and both displays up. Read each TV's match (`tisvlay displays`, and the Connector row on each TV's page): each should name its own connector. Two TVs whose EDIDs carry neither their model nor their serial are a tie even then, so the first match may be crossed; if it is, set `display_connector` on one and confirm the other is matched again to what is left.
2. **The fault itself.** With the matches right, power one TV off, wait a probe period (a minute), then blank and wake the other TV's display. The TV that is off stays off, and its match is unchanged in the store.
3. **Across a restart.** With one TV still off, restart the daemon. Both matches read as before from the start, before either TV reports, and the store file isn't rewritten.
4. **With the setting.** Set `display_connector` on both TVs and repeat 2 and 3.
5. **The window.** The DISPLAY group's Connector select, closed and open, automatic, set, and set to a connector the PC doesn't have. It has only been rendered off screen, and the guide's TV-page pictures end above the group, so none shows it.
6. **Forgetting a match.** With both matched, move one TV's cable to a free connector: its match stays on the old one. Press the reset glyph on its Connector row (or `tisvlay display-connector <tv> --clear`): the row reads plain Automatic for a moment, then names the new connector, the store holds the new match, and the other TV's match is untouched. Repeat with the moved TV off: the row stays on plain Automatic, with no glyph, until the TV is on. The glyph, its tip and its place in the row have only been rendered off screen.

Also unseen on hardware: a card renumbered between boots (two GPUs, or a dock) followed by its spelling, and a dock's connector going away and coming back under a setting.

## The first guess can be wrong, and is then kept

With one of two same-make TVs in standby but reporting, and only the other's display up at the first match, the lower id takes that display and remembers it. With more same-make displays than TVs (a TV beside a monitor of its make) a match with no model or serial behind it can land on the monitor. The setting corrects both, and the probe logs at info when it matches on a tie. Two ways to guess less: hold a tie open while fewer same-make displays are up than TVs tied for them, which leaves the TV that is on without DPMS mirroring until both have been on at once; or have the probe follow each TV's power state and give a lone display to the TV that is on.

## A moved cable isn't followed

A match persists across `disconnected` and across restarts, so a TV re-cabled to another connector keeps its old match unless its display carries the TV's serial, until the user clears the connector (the Connector row's reset, or `display-connector --clear`), which forgets the match. Letting a TV whose display reads `disconnected` take another unclaimed display would follow the cable, and would bring the original fault back whenever a third display of the same make is attached.

## The display list isn't live

`manager/rpc/displays` is an rpc the window calls when the Connector row appears and after a change, so a display plugged in while the TV page is open shows after the page is reopened. A cached key and an SDK mirror would keep it current.

## A remembered match shows while its connector is absent

The window reads "Automatic (HDMI-A-1)" for a dock that is unplugged, where a setting for a missing connector reads "not found". Publishing no match while the directory is absent would need the remembered connector told apart from the match in effect on the wire.

## Only the connector is remembered

The store holds the matched connector, not the display's EDID or the score it matched with. After a restart, until the TV has reported and its display has been seen, the match can't be contradicted, and only a display carrying the TV's serial elsewhere beats it. Storing the matched display's identity would let a restart judge it at once.

## A device that shows its own EDID while the TV is off

A receiver or switch of another make between the PC and the TV contradicts the match when the TV goes off, and the TV is matched again when it comes back: two store writes a power cycle. The setting avoids it. Requiring the other make's display to stay before it counts would too, at the cost of a wait.

## A TV whose backend reports no EDID manufacturer

A backend that reports its make in another form than an EDID's manufacturer id (a CEC TV's vendor name) gets no match from the comparison, and a `matched_connector` written by hand for it is contradicted once its display shows. The setting is its route, with or without a reported identity, and it is what the USB-CEC entry in [the CEC follow-ups](cec-followups.md) points to.

## Removal races between the wire and the outlet

The probe learns a TV is gone from the wire and its stored match from the reactor's outlet, which arrive in no order. A TV removed in the instant between the daemon's start and the probe's subscriptions leaves its connector claimed until a restart, and a TV removed and added again by a reload with the same id can lose its match to the old delete. Sending removals on the outlet too would order them.

## `--dpms-connector` beside the setting

The flag's watcher is unscoped: its events reach every eligible TV, set or matched, so with two TVs it undoes the setting, and its help says to use the setting. It stays for a single TV with no usable EDID. It could be removed, or its events could skip matched TVs.

## The spelling of a USB adapter and of a parentless card

The spelling names the card's nearest parent device, so for a USB adapter it keeps the bus number that udev's `ID_PATH` avoids, and a card with no parent device keeps its `cardN` name. Reading `ID_PATH` from udev's database, or rebuilding udev's walk for the buses that need it, would steady the first; sysfs has nothing better for the second.

## Smaller choices

- Picking Automatic while it is the choice sends the same clear the row's reset does, so it forgets the match too. The select could skip a pick equal to the current one.
- `update-config` with a null `display_connector` only removes a setting, where the rpc and the CLI's `--clear` also forget a remembered match. The patch could forget too, at the cost of a null meaning more than "unset" there.
- Forgetting one of two crossed twins gives it the same connector back, the other being held: the setting is what uncrosses them. Forgetting could take a list of TVs, or the window could offer to match every TV of a make again.
- Two TVs may name one connector, and both mirror it. The second could be refused at set time.
- The window's Connector button shows the connector's own name alone (`HDMI-A-1`), so with two cards that each have one of that name the button doesn't say which; the open list does.
- `tisvlay displays` prints the value and what is connected, and the label only with `--json`.
- The seed file has no `display_connector` key, as it has no `primary_input`.
- Two remembered matches for one connector go to the lower id when the EDID doesn't decide, since the store records no order. Only a hand edit produces one.

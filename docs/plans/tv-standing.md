# A TV's standing, published and shown

## State

- **Status:** drafted from a discussion; nothing built.
- **Next action:** the maintainer's review of this plan, and a decision on the open items.

## Goal

Say at a glance whether the automation set up for the TVs can do its job right now, the same way in the tray's icon, the window and the CLI.

Today the tray's icon has two looks: the colored display when any TV is connected, the plain one otherwise. A daemon that is gone, a TV that can't be reached, a stream holding a TV and a TV on another input all look alike until the menu is opened, and each client works out what it shows from the facts it mirrors.

CtrlAssist, whose code was started from this repository, did the like for its running setups (its pull request 65) and found what a desktop draws of a tray icon's mark. The idea and those findings are carried back; what a standing means here is this plan's own.

## Decided

- **The indicator is about the automation, not the TV.** A TV's link or power is a fact; it is news only for what a profile expects of the TV. Whether a TV is on or in standby stays out of the icon, and is shown in the menu and the rows as now.
- **A TV has one standing,** the worst that applies, in this order:

  | Standing | Meaning |
  |---|---|
  | Broken | The last action on the TV didn't take effect |
  | Blocked | The next action can't land: the TV waits for its network or its device |
  | Held | The automation is suspended on purpose: a stream arms the TV, or the TV is on another input than its primary |
  | Following | Automated and reachable; nothing to say |
  | Not in play | Unmanaged |

- **Unmanaging a TV isn't holding it.** It takes the TV out of play: such a TV never raises the indicator.
- **Broken lasts until the next action on that TV succeeds.** A failure is an event, and something has to own clearing it; the next success does, so no timer is added.
- **The daemon publishes the standing,** one per TV, and every client reads that answer. The session reports its part to the daemon, as it already reports the TVs a stream arms, and the daemon combines. A CLI with nobody logged in gets the same answer.
- **With several TVs the worst standing wins** for the tray's icon, and the tooltip, the menu and the rows say each TV's own.
- **No daemon is said apart from any standing:** nothing is known then, and the clients already know it from the daemon's liveliness and release.
- **The window's part is decided after the tray's,** once the icon has been looked at on a desktop.
- **A wire change, so a `feat`.**

## Open

- **Whether Blocked depends on the profile.** Either any automated TV that can't be reached is blocked, or only one whose resolved system or user profile has an action that would have to reach it. The second is truer and leaves a dead TV with an empty profile silent. With the daemon publishing, the clients don't pay for it either way.
- **What the session has to report beyond `armed`.** A session's actions reach a TV through the daemon's rpcs, so the daemon may already see every failure whoever asked. Not checked: whether anything session-scoped, such as a user profile's action that was never sent because its TV was unreachable, is invisible to the daemon.
- **Whether a TV on another input is Held or Not in play.** Decided as Held; today it is `automated: false` and silent, and a TV left on a console's input for a week would hold the indicator for a week. To be looked at once it is running.
- **The marks.** Which glyph and color each standing gets, drawn into the icon as CtrlAssist's are. A first sheet was made for a different set of states and is to be redone for this one.
- **Names.** `standing`, its key and its five tokens are working names.

## Found

- **`meta/config` already carries two derived, read-only projections** of this kind: `automated`, which the world's derive pass writes from `managed` and the resolved `automate_when`, and `stream_armed`, mirrored from the session. A standing is a third, built on those two.
- **The tray already mirrors what Blocked and Held are read from:** `Link.waiting_for` (network or device), `automated` and `stream_armed`. Broken has no level today: a failed power-on is a `PowerProgress` with phase `failed`, an event.
- **What Plasma draws of a tray icon's overlay,** from CtrlAssist's plan: nothing of one sent by name, and a blurred icon under one sent as pixels (KDE bug 520235). CtrlAssist composes one SVG as its tray starts, from the theme's own icon and a glyph of the theme's in the state's color, and names that as the icon. Not tried on another desktop.

## Steps

1. **What each service knows.** Read how actions are dispatched and acknowledged for both scopes, and settle the second open item. No code. Verified by the plan's Found section saying, for each standing, which service holds the facts.
2. **The standing, derived and published.** The payload and its key in `tisvlay-protocol`; the world derives it beside `automated`, with Broken set by a failed action and cleared by the next success; whatever step 1 found the session must report. Verified by the world's tests over each standing and their order, and a daemon wire test that a client sees each.
3. **The SDK and the CLI.** The standing on the SDK's TV view; a read-only `standing <tv>` verb and a column in `list`. Verified by the SDK's conformance test and the CLI's workflow test.
4. **The tray.** The icon from the worst standing, composed as CtrlAssist's is; the tooltip and the menu say each TV's. **Stops for the maintainer's look on Plasma,** with a recipe that stages one TV in each standing on the mock backend. Verified by the tray's unit tests over each standing.
5. **The window,** in the shape chosen at step 4's look. Verified by the window's tests and a screenshot.
6. **The guide.** The tray and window pages say what each mark means; the screenshots are made again; this plan is retired into `docs/architecture.md`.

## Deviations

None yet.

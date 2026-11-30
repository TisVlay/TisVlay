# A TV's standing, published and shown

## State

- **Status:** steps 1 to 6 built: the daemon publishes the automation, the CLI reads it, the tray shows it in its icon, its tooltip, its menu's rows and its notifications' icons, and the window in its TVs pane, its sidebar and its Profiles pane.
- **Next action:** the maintainer's look at the dev window; then the guide (step 7).

## Goal

Say at a glance whether the automation set up for the TVs can do its job right now, the same way in the tray's icon, the window and the CLI.

Today the tray's icon has two looks: the colored display when any TV is connected, the plain one otherwise. A daemon that is gone, a TV that can't be reached, a stream holding a TV and a TV on another input all look alike until the menu is opened, and each client works out what it shows from the facts it mirrors.

CtrlAssist, whose code was started from this repository, did the like for its running setups (its pull request 65) and found what a desktop draws of a tray icon's mark. The idea and those findings are carried back; what a standing means here is this plan's own.

## Decided

- **The indicator is about the automation, not the TV.** A TV's link or power is a fact; it is news only for what a profile expects of the TV. Whether a TV is on or in standby stays out of the icon, and is shown in the menu and the rows as now.
- **A TV has one standing,** the worst that applies, in this order:

  | Standing | Meaning |
  |---|---|
  | Unresponsive | The last action on the TV didn't take effect |
  | Unreachable | The next action can't land: an automated TV waits for its network or its device |
  | Paused | The automation is suspended on purpose: a stream arms the TV, or the TV is on another input than its primary |
  | Automated | Automated and reachable; nothing to say |
  | Unmanaged | The profiles don't act on the TV |

- **The standings' names are what a person is told,** one word each: Automated, Paused, Unreachable, Unresponsive, Unmanaged. They were following, held, blocked, broken and unmanaged while the daemon and the tray were built, and were renamed everywhere at once, the wire's tokens and the CLI's output with the window's labels: nothing had been released under the first names, and one thing has one name here.
- **The noun is the automation,** in the code, on the wire and to a person: `meta/config` has an `automation` field, the SDK a `TvInfo::automation`, the CLI an `automation <tv>` verb. It was `standing` while the daemon and the tray were built, which this plan's file and its sentences still say: a TV's standing is how its automation stands.
- **The older `automated` flag is `eligible`.** `meta/config` has carried it since before this plan: managed, and the profile's `automate_when` holds, which is what the session and the world gate a profile's actions on. It is as true of a TV that is Paused by a stream, Unreachable or Unresponsive as of one that is Automated, so it couldn't keep the word. The window's labels still read from it until step 6.
- **The tray's words lead with the name,** then the reason where there is one: "Paused: a stream is live", "Paused: on another input", "Unresponsive: the last action didn't take effect", and "Unreachable" and "Unmanaged" alone.
- **Unmanaging a TV isn't holding it.** Its standing is Unmanaged, the lowest, and it never raises the indicator.
- **Any automated TV that can't be reached is Unreachable,** whatever its profiles hold: a dead TV is never silent, and the rule needs no reading of a profile. To be reassessed in QA, against the other rule considered, that only a TV whose resolved profile has an action that must reach it counts.
- **Both kinds of Paused show in the tray's icon,** a TV on another input as a stream's hold does: the icon says the automation is standing down, whatever the reason. A TV left on a console's input holds the icon for as long, which QA is to weigh as well.
- **Unresponsive lasts until the next action on that TV succeeds.** A failure is an event, and something has to own clearing it; the next success does, so no timer is added.
- **The daemon publishes the standing,** one per TV, and every client reads that answer. The session reports its part to the daemon, as it already reports the TVs a stream arms, and the daemon combines. A CLI with nobody logged in gets the same answer.
- **With several TVs the worst standing wins** for the tray's icon, and the tooltip, the menu and the rows say each TV's own.
- **No daemon is said apart from any standing:** nothing is known then, and the clients already know it from the daemon's liveliness and release.
- **The marks,** as the maintainer chose from a sheet of them, each a glyph of the theme's in a color, drawn into the icon at its lower right:

  | | Mark | The theme's glyph |
  |---|---|---|
  | No daemon | Red square with a cross | `dialog-error` |
  | Unresponsive | Red warning triangle | `dialog-warning` |
  | Unreachable | Amber disconnected plug, drawn larger than the others | `network-disconnect` |
  | Paused | Blue pause, for a stream and for another input alike | `media-playback-pause` |
  | Automated | Green play | `media-playback-start` |
  | Unmanaged | None: the display alone | |

  No daemon and Unresponsive are both red and apart by shape. The first sheet's remap had Unresponsive amber and the two sharing the triangle; the maintainer then took `dialog-error` for no daemon, from a lineup of the theme's glyphs, and red for Unresponsive.

  The display is the theme's colored one in every case. The flat outline the tray shows today for nothing connected goes: with no TV paired, or before the tray's first view of the daemon, the icon is the display alone, as for Unmanaged. Automated always carries its mark, so a bare display means nothing is managed.
- **The marks go to two more places in the tray,** before the window is touched:
  - *A TV's row in the menu* takes its standing's glyph alone, full size and in the standing's color, in place of the display that says connected, automated or off. The menu is the tray's own, so the display under the glyph has nothing to add there.
  - *Every notification the tray sends* takes a composed icon, the display with an overlay for what happened, where each has a theme icon of its own today (a display, a warning, an error, a shield, a gear). A notification is then recognizably this application's, and says what it is about. That needs overlays the standings don't have: a pairing that succeeded or failed, a wake under way, and the like.
- **Every overlay is a quarter of the icon,** its lower right, the tray icon's marks with the notifications': one size for all, where the marks were a little under that and the plug half as large again.
- **A row's glyph is dimmed for a TV that is off** or not connected, so that on and off still show at a glance, and an unmanaged TV's row is the display's outline in gray.
- **A notification's overlay says its subject by its glyph and how it went by its color:**

  | Notification | Overlay | The theme's glyph |
  |---|---|---|
  | A TV connected | Green joined plug | `network-connect` |
  | A TV disconnected | Amber parted plug, the tray icon's mark for Unreachable | `network-disconnect` |
  | Paired, pairing failed | Green link, red link | `link` |
  | Waking, awake, waking failed | Blue, green and red power sign | `system-shutdown` |
  | The daemon went offline | Red error sign, the tray icon's mark for no daemon | `dialog-error` |
  | The daemon is back | Green information sign | `dialog-information` |
  | Updated: log in again | Amber restart arrow | `system-reboot` |

  Green went well, red didn't, blue is under way, amber wants something of the user.
- **In the window,** as the maintainer chose from a sheet of it:
  - *A row of the TVs' list* leads with the automation's glyph in its color, in place of the dot for connected, and says the one word.
  - *A TV's header* keeps its chip for the link as it reads today and has the automation's word as its second, in place of Managed, Automated or Unmanaged.
  - *The STATUS card* has an Automation line above the Managed switch: the glyph, the word, and under them a sentence of why, which the one word no longer says: a stream, another input, what the TV waits for.
  - *The sidebar* lists every managed TV between About and Reload, each with its glyph, a row opening TVs on that TV. An unmanaged TV has no row.
  - *The Profiles pane,* where a profile lists the TVs using it, gives each its glyph and word too.
  - *The caption over the TVs' list* counts the automated: `AUTOMATED · 2/3`.
- **Three of CtrlAssist's changes to its window come with it,** from the pull request the tray's marks came from: a list's captions say what before how many, and its rows are closer together; a long name slides once to show its end, under the pointer or with focus; and a list's two sections scroll apart, so that the second stays in sight. Its trash can in a header, for the DANGER ZONE's one button, was looked at and left.
- **The window's part is decided after the tray's,** once the icon has been looked at on a desktop.
- **Unresponsive is for a profile's action,** not a person's. Someone who asked from the tray, the window or the CLI is answered or shown the progress; nobody watches for a profile.
- **The standing is a field of `meta/config`,** beside `automated` and `stream_armed`, the two projections it is derived from: no key more for a client to combine, and no order between keys to wait on.
- **A wire change, so a `feat`.**

## Open


- **Fallback names** for a theme without one of the glyphs above.


- **Whether a standing raises a notification of its own.** Nothing notifies today when a profile's action fails or a TV becomes unreachable. Undecided, and apart from the icons.
- **Unreachable against Paused for a TV both apply to.** A TV on another input is not automated, so by the rule above it can't be Unreachable; whether an unreachable TV that a stream arms is Unreachable or Paused follows the order, Unreachable.

## Found

- **Step 1, which service holds what.** The daemon concludes every outcome a standing is read from, and the session none of them:
  - *A screen action* is answered when it is sent, then verified against the TV's reported power state, retried within the backend's budget, and for a screen-on escalated to a wake. It ends as verified, or as an `event/dispatch-failed`. That tier is the world's, whoever asked.
  - *A power-on* that needs a wake ends in a `progress/power` phase, `connected` or `failed`, judged by the world from what the TV reports after the wake.
  - *The session's profile actions* go through the same two rpcs as a person's (`set-screen`, `power-on`) and are answered as sent. The session learns nothing more than a person's client would, and the daemon couldn't tell the two apart: nothing on the request said a profile had asked. So the session has no part to report beyond `armed`; what was missing was the origin on the request.
  - *Unreachable and Paused* are read from `Link.waiting_for`, `automated` and `stream_armed`, all the world's already.
- **`meta/config` already carries two derived, read-only projections** of this kind: `automated`, which the world's derive pass writes from `managed` and the resolved `automate_when`, and `stream_armed`, mirrored from the session. A standing is a third, built on those two.
- **The tray already mirrors what Unreachable and Paused are read from:** `Link.waiting_for` (network or device), `automated` and `stream_armed`. Unresponsive has no level today: a failed power-on is a `PowerProgress` with phase `failed`, an event.
- **The maintainer's look at the staged tray on Plasma 6:** the icon's marks read at a quarter, the plug among them; the menu's rows show their colored glyphs, so Plasma's menu does find a row's icon by the tray's icon theme path, as it finds the tray's own; and the notifications' icons read as they are, the thin glyphs included.
- **What Plasma draws of a tray icon's overlay,** from CtrlAssist's plan: nothing of one sent by name, and a blurred icon under one sent as pixels (KDE bug 520235). CtrlAssist composes one SVG as its tray starts, from the theme's own icon and a glyph of the theme's in the state's color, and names that as the icon. Not tried on another desktop.

## Steps

1. **What each service knows.** Read how actions are dispatched and acknowledged for both scopes, and settle the second open item. No code. Verified by the plan's Found section saying, for each standing, which service holds the facts.
2. **The standing, derived and published.** The payload and its key in `tisvlay-protocol`; the world derives it beside `automated`, with Unresponsive set by a failed action and cleared by the next success; whatever step 1 found the session must report. Verified by the world's tests over each standing and their order, and a daemon wire test that a client sees each.
3. **The SDK and the CLI.** The standing on the SDK's TV view; a read-only `automation <tv>` verb and a column in `list`. Verified by the SDK's conformance test and the CLI's workflow test.
4. **The tray.** The icon from the worst standing, composed as CtrlAssist's is; the tooltip and the menu say each TV's. **Stops for the maintainer's look on Plasma,** with a recipe that stages one TV in each standing on the mock backend. Verified by the tray's unit tests over each standing.
5. **The menu's rows and the notifications.** The composer makes a glyph alone as well as over the display, and the overlays the notifications need; the rows and the nine notifications name them. Verified by the tray's unit tests over each row and each notification's icon, and by the staged tray.
6. **The window,** a commit for each: the automation in the TVs pane, the sidebar and the Profiles pane; the captions and the rows' height; the sliding names; the sections that scroll apart. Verified by the window's tests and screenshots from the dev window.
7. **The guide.** The tray and window pages say what each mark means; the screenshots are made again; this plan is retired into `docs/architecture.md`.

## Deviations

- **Any command the TV acknowledges ends Unresponsive,** a volume or an input change as much as a screen action or a power-on, and so does unmanaging the TV, which starts clean when managed again: both at the maintainer's word after the review. It was ended by a verified screen action or a landed wake alone, and came back with a TV managed again.
- **Left for QA:** a TV switched off at the mains is Unresponsive each time a profile tries to wake it, where Unreachable might read truer for a wake that got no answer at all.
- **A TV in an outage is Unreachable too,** found in a review of the branch: a TV whose link dropped unannounced, with its route still there, is redialed without end and refuses an off meanwhile, and it read as Automated, since only a route or a device known gone counted. A TV that announced its standby and dropped its link, as a network TV does, is still neither: a wake reaches it.
- **The sidebar's TV rows are one Tab stop among them,** at the maintainer's word after trying them: the row with focus, or the first managed TV's while none has. They were on the arrows' rail alone.
- **The window's glyphs are the tray's marks, from one table.** They were first the theme's symbolic glyphs, tinted by the window, which draws an image in one color: Breeze has no symbolic warning sign, and its next warning glyph, a cloud with a mark, was nothing like the tray's triangle. The recoloring that keeps a sign's white symbol, and the glyph and color for each state, moved from the tray into `tisvlay-icons` (`compose`, `mark`), and the window loads each mark already in its color. The word beside it keeps the window's own theme color.
- **The Automation line's one stop is its help,** so Up and Down in a TV's detail pass through it between Power and Managed.
- **The sidebar's TV rows aren't Tab stops.** They are on the rail, for Up and Down between About and Reload, and Tab still crosses the sidebar by its one stop. CtrlAssist made its rows one Tab stop among them.
- **More managed TVs than the sidebar has room for** aren't scrolled: the rows push Reload and the services' dots down. Not looked at with more than a few.
- **The profiles' list already scrolled its two sections apart,** each with half the column whatever it held. What came from CtrlAssist is the sharing: the shorter is shown whole, up to half the room, and the longer has the rest. Its captions are `SYSTEM · 3` and `USER · 1`, the pane's own name left out, since with a count the longer form didn't fit beside the add button.
- **The wait before a name slides is the help bubble's,** 700 ms, which was a default of that widget's and is now one token for both.
- **The list's count of connected TVs** is still worked out and set on the window, and nothing reads it now that the caption counts the automated.
- **The window's screenshots,** from the dev window against the staged daemon, were looked at for each of these: a paused and an unreachable TV's row, header and STATUS card, the sidebar's rows with an unmanaged TV left out, the Profiles pane's Used-by line and its two sections with eight profiles in the first.
- **A notification names its icon by its file,** not by a name and a theme path as the tray's icon does: it is drawn by the desktop's notification service, which the tray's icon theme path doesn't reach. Where an icon wasn't made, the notification keeps the theme icon it had.
- **With no display to draw into, nothing is made,** the rows' glyphs included, though they need none: the tray's icons are then all its own or all the theme's, and not a mix.
- **The test notification** from the window's settings keeps the theme's display.
- **The two signs are the theme's colored ones, and keep their symbol white.** `dialog-error` and `dialog-warning` are asked for in their colored form: Breeze has no symbolic form of either name, and the next name's symbolic glyph is another drawing (a circle with a bar, a bare exclamation mark). A colored sign is a filled shape with a white symbol in it, so the composer recolors the shape and leaves the white, where a symbolic glyph is recolored whole.
- **The marks, rendered from Breeze Dark as the tray composes them,** were looked at as pictures at 22, 44 and 176 pixels on a dark and a light ground: each reads as chosen, the two red signs apart by shape at 44 and by little at 22. Not yet looked at on a panel.
- **The tray is active whenever it has a mark,** which with Automated's is whenever a TV is managed; it was active only while a TV was connected. Before its first view of the daemon it says nothing of the daemon, so a tray starting beside a daemon that is there doesn't flash the error sign.
- **A TV's standing leads its menu** as a line that can't be clicked, with the mark's glyph, and follows its name in the tooltip, in words: where it isn't simply automated.
- **`just tray-stage <state>`** stages each standing, and `no-daemon`, with a daemon, a session service and a tray of their own under `target/tray-stage`. The mock backend gained an `ignore_blank` setting for it: the knob a test sets through the mock's handle, which a daemon run by hand can't reach. Unresponsive is staged through the session service, a user profile's action on a stream starting, so it runs the whole path from `apply_action` to the icon.
- **The session reports nothing new; the two requests say who asked.** The plan had the session report its part to the daemon. Step 1 found it holds none: `set-screen` and `power-on` gained a `from_profile` flag, which the SDK's `apply_action` sets and a manual call doesn't, and the world keeps it as a marker on the TV until the action is concluded.
- **Unresponsive covers screen actions and power-ons.** A profile's power-off is sent without a verify, and a refused PC sleep (`on_tv_power_off`, `on_remote_power`) is the PC's failure and not the TV's: neither sets it. Both already have an event or an rpc error of their own.
- **An action that is refused at once doesn't break.** A blank sent to a TV that is off, or a wake to one that can't be woken, is turned away as it is dispatched, which the world logs and expects; only an action that was sent and then didn't take effect is Unresponsive.
- **A wake held for a missing network or device, and expired, is Unresponsive** and stays so after the TV is reachable again, until an action takes: what the profile asked for never happened.
- **A TV whose settings a client hasn't received reads as Unmanaged,** the lowest, in the SDK's view of it.
- **`list` says a standing other than automated** in the place it said `[unmanaged]`.

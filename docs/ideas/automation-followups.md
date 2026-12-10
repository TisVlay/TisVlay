# Follow-ups to a TV's automation and its marks

What the work that gave each TV an `automation` state, and the marks for it in the tray and the window, left undone. Its decisions are in [architecture.md](../architecture.md) (§ The world, § Clients) and the guide's Automation page.

- **A wake over a live link that nothing answers.** A wake that never gets a link makes the TV Unreachable, but a TV on a link that outlasts its standby (HDMI-CEC) is woken in place, and when its read-back fails the wake is no verdict: a TV unplugged from the wall and one busy coming on fail that power query alike. The bus can tell them apart (nobody acknowledges a frame to a TV that isn't there), which the backend would have to report as a third end of an in-place wake. It needs a real TV to show both cases before it is trusted with a notification.
- **A local-device TV that gave up dialing** stays Unreachable with nothing trying it until a wake, a `reconnect` or its adapter returning. Redialing it without a budget, as a network TV in an outage is, would open and claim the adapter once a minute for as long as a TV is unplugged.
- **The notification for a state and a longer blip.** The tray waits for a dropped link's first redial to fail before it says the TV is unreachable, which is as long as that dial takes. A drop that outlasts it shows a notification that the next redial takes back. Waiting for the dial budget's end instead needs the daemon to publish it.
- **Trouble that began under a stream** isn't notified, even after the stream ends: only a state reached from Automated is.
- **A TV that put itself in standby while the PC slept** with its link up drops unannounced when the PC wakes, so it reads Unreachable as any outage does, and is now notified of once its first redial fails. Telling that drop from a TV that left takes the TV's own word for its standby, which it gave while nobody listened.
- **Two notifications for one event.** An outage also shows "disconnected" (TV connection) at the drop, and a wake nothing answered also shows its failure (Wake outcome), beside the notification for the state. Each has its switch, and none holds another back. The state's notification is an ordinary one, with the desktop's default urgency and expiry, and a recovery closes it without one saying the TV is back.
- **A profile's power-off and a refused PC sleep** don't make a TV unresponsive: the first is sent without a verify, the second is the PC's failure. Each has an event or an error of its own today.
- **What a TV is unresponsive to.** The state says the last action didn't take effect, and not which action or when: the daemon doesn't publish it. Saying so is a further wire change.
- **More managed TVs than the sidebar has room for.** The window's rows for them don't scroll, and push Reload and the services' dots down.
- **The icon in each state, in the guide.** The tray's virtual machine captures the icon paused, unreachable and without its daemon as well as the two pictures the guide uses (`packaging/nix/shots-tray.nix`); the guide's table of states says them in words.
- **Fallback names** for a theme without one of the marks' glyphs were chosen from Breeze and the naming specification, and tried on Breeze alone.
- **The count of connected TVs** is still worked out and set on the window, and nothing shows it now that the list's caption counts the automated.

**Path forward.** Each is independent; the first waits on hardware, the rest on use or on their area being touched.

## Not checked on hardware

The unreachable end of a wake and the notification for a TV's state were tested against the mock backend and a captured notifier. None of it has run against a real TV or a real desktop's notification server. What is owed:

- **A network TV switched off at the wall.** A profile's wake to an LG without power should end with nothing answering: the TV reads Unreachable and never Unresponsive, the tray shows "unreachable" once, and the notification closes when the TV is plugged in again and a redial lands.
- **A CEC TV switched off at the wall, or on another input, at the daemon's start.** Its dials should end as no answer and leave it Unreachable. That a frame to a TV that isn't on the bus fails for want of an acknowledgement, and not as a reply that timed out, is taken from the specification and not from a capture; both sort as no answer, so the check is which one the adapter reports.
- **The same CEC TV while its adapter stays connected,** woken in place: the case this page's first item leaves open. What the power query returns for a TV without power, and for one busy coming on.
- **How the desktop shows it.** On Plasma and on GNOME: the notification replaced in place when a TV goes from unreachable to unresponsive, closed when the TV recovers, and whether one already dismissed into the history is closed there too.
- **The PC's sleep and wake.** With the network coming up after a wake, a TV waiting for it shouldn't be notified of, and one whose dial fails with the network back should. Unseen under NetworkManager.
- **A pulled network cable.** The TV should read as waiting for the network, and nothing be notified.

# Follow-ups to a TV's automation and its marks

What the work that gave each TV an `automation` state, and the marks for it in the tray and the window, left undone. Its decisions are in [architecture.md](../architecture.md) (§ The world, § Clients) and the guide's Automation page.

- **A wake over a live link that nothing answers.** A wake that never gets a link makes the TV Unreachable, but a TV on a link that outlasts its standby (HDMI-CEC) is woken in place, and when its read-back fails the wake is no verdict: a TV unplugged from the wall and one busy coming on fail that power query alike. The bus can tell them apart (nobody acknowledges a frame to a TV that isn't there), which the backend would have to report as a third end of an in-place wake. It needs a real TV to show both cases before it is trusted with a notification.
- **A local-device TV that gave up dialing** stays Unreachable with nothing trying it until a wake, a `reconnect` or its adapter returning. Redialing it without a budget, as a network TV in an outage is, would open and claim the adapter once a minute for as long as a TV is unplugged.
- **The notification for a state and a longer blip.** The tray waits for a dropped link's first redial to fail before it says the TV is unreachable, which is as long as that dial takes. A drop that outlasts it shows a notification that the next redial takes back. Waiting for the dial budget's end instead needs the daemon to publish it.
- **Trouble that began under a stream** isn't notified, even after the stream ends: only a state reached from Automated is.
- **A profile's power-off and a refused PC sleep** don't make a TV unresponsive: the first is sent without a verify, the second is the PC's failure. Each has an event or an error of its own today.
- **What a TV is unresponsive to.** The state says the last action didn't take effect, and not which action or when: the daemon doesn't publish it. Saying so is a further wire change.
- **More managed TVs than the sidebar has room for.** The window's rows for them don't scroll, and push Reload and the services' dots down.
- **The icon in each state, in the guide.** The tray's virtual machine captures the icon paused, unreachable and without its daemon as well as the two pictures the guide uses (`packaging/nix/shots-tray.nix`); the guide's table of states says them in words.
- **Fallback names** for a theme without one of the marks' glyphs were chosen from Breeze and the naming specification, and tried on Breeze alone.
- **The count of connected TVs** is still worked out and set on the window, and nothing shows it now that the list's caption counts the automated.

**Path forward.** Each is independent; the first waits on hardware, the rest on use or on their area being touched.

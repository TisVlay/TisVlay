# Follow-ups to a TV's automation and its marks

What the work that gave each TV an `automation` state, and the marks for it in the tray and the window, left undone. Its decisions are in [architecture.md](../architecture.md) (§ The world, § Clients) and the guide's Automation page.

- **A wake that got no answer as Unreachable.** A TV switched off at the mains is Unresponsive each time a profile tries to wake it, until a wake works. Unreachable might read truer for a wake that got no answer at all, keeping Unresponsive for a TV that answered and didn't comply. Left to see how it feels in daily use.
- **A notification of its own for a state.** Nothing notifies when a TV becomes unresponsive or unreachable; the tray's icon and the window say so, to someone looking. It would be a new switch in the tray's settings.
- **A profile's power-off and a refused PC sleep** don't make a TV unresponsive: the first is sent without a verify, the second is the PC's failure. Each has an event or an error of its own today.
- **What a TV is unresponsive to.** The state says the last action didn't take effect, and not which action or when: the daemon doesn't publish it. Saying so is a further wire change.
- **More managed TVs than the sidebar has room for.** The window's rows for them don't scroll, and push Reload and the services' dots down.
- **The icon in each state, in the guide.** The tray's virtual machine captures the icon paused, unreachable and without its daemon as well as the two pictures the guide uses (`packaging/nix/shots-tray.nix`); the guide's table of states says them in words.
- **Fallback names** for a theme without one of the marks' glyphs were chosen from Breeze and the naming specification, and tried on Breeze alone.
- **The count of connected TVs** is still worked out and set on the window, and nothing shows it now that the list's caption counts the automated.

**Path forward.** Each is independent; the first two wait on use, the rest on their area being touched.

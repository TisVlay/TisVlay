## What a click on the tray's icon does was read, not clicked

**Priority**: low

### Context

A left click on the tray's icon opens the settings window, or brings it to the front, and a right click opens the menu; a middle click moves the wheel to the next TV, and the wheel adjusts that TV. The tray leaves ksni's `MENU_ON_ACTIVATE` off, so ksni serves the host the `Activate` method of `org.kde.StatusNotifierItem`, and a host that calls it reaches `TvTray::activate` (`crates/tisvlay-tray/src/tray.rs`), which asks for the window as the menu's **Settings** does. Which click calls it is each host's to say; what the hosts do is in [docs/kde/gui-application-activation.md](../kde/gui-application-activation.md#the-trays-icon-and-its-settings-entry).

Nothing of it has been observed. The tray's tests call `activate` themselves, and hold, as they compile, that the switch is off. The rest was read from the hosts' sources and ksni's:

- **KDE Plasma** calls `Activate` on a left click and opens the menu only if the call fails, and asks for the menu on a right click, by its system tray's `StatusNotifierItem.qml`.
- **GNOME's AppIndicator extension** looks for an `Activate` method on the item by introspection. Where there is one, a left click waits out the desktop's double-click time and then opens the menu, a second click within that time calls `Activate`, and a right click opens the menu at once. So there the window takes a double click, and the menu's left click is slower by that wait. ksni's own comment on its menu-only item says the same of the wait.

The recipe that makes the guide's tray pictures on a Plasma panel in a virtual machine (`packaging/nix/shots-tray.nix`) opens the menu with a right click and never left-clicks the icon, so it tells nothing of the window's click.

### Risk

Low. On Plasma the two clicks do what the guide says or they don't, and the menu's **Settings** opens the window either way. On GNOME the cost is the wait and the double click, which the guide's GUI & Tray page says of it, as untried.

### Mitigation options

- **Leave it** (chosen). Plasma, the desktop TisVlay is built on, gets the window on a left click.
- **Give the left click back to the menu** (`MENU_ON_ACTIVATE` on). That takes the wait away on GNOME, and the window's left click away from every host with it.

### Re-evaluation triggers

- The icon is clicked on a current Plasma, and on GNOME with the extension: the guide's sentence then says what was seen, and this closes.
- A report of a left click that opens nothing, or the menu, on Plasma.

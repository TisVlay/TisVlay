# Smaller things CtrlAssist does differently

Each was a change made in CtrlAssist's copy of this code that would carry back.

- **The window opens without a session bus.** CtrlAssist's window starts where no session bus is reachable (a bare compositor in a VM check, a container), going without what the bus gives it; this one's start-up wasn't checked for the same.
- **A left click on the tray icon opens the window,** in CtrlAssist; what it does here wasn't compared.
- **The diagnostic reads `/etc/os-release` itself.** `os_info` mangles NixOS's version (`runtime_info.rs`); CtrlAssist's diagnostic parses the file and reports `NAME`, `VERSION_ID` and `BUILD_ID` as written.
- **Several focused VM checks, run by name.** CtrlAssist has one NixOS VM check per area (`just vm platform`, `device`, `hider`, `daemon`, `gui`), each a few minutes; how this repository's VM checks are split wasn't compared.
- **The tray doesn't notify about what was clicked in it,** and says a restart once. A start or stop asked for from the tray's own menu isn't announced back to the person who clicked it; a change that restarts something is one notification, not a stop and a start. CtrlAssist found twenty-four of forty notifications in a few minutes of use were one such artifact.

**Path forward.** Each is independent and small; take any when its area is next touched.

Filed from CtrlAssist's workspace review (2026-11), which read this repository against the rewrite copied from it; CtrlAssist is at github.com/CtrlAssist/CtrlAssist.

# Screenshots made by a command

The guide's and the README's screenshots under `docs/screenshots/` were each taken by hand, on the maintainer's desktop, with real TVs paired. They go stale as the window changes, and making them again means setting the same state up again by hand. CtrlAssist, whose window is this one's, makes its own with a command: `just docs-screenshots` there runs a second binary of the window's crate that builds the real window on a platform of its own, fills it from made-up state as the window's tests fill theirs, draws it off screen with Slint's software renderer, and writes PNG files. No display, no daemon, nobody at the mouse.

## What CtrlAssist's needed

Its tool is `crates/ctrlassist-gui-app/src/bin/screenshots.rs`, and what it found is recorded in its `docs/book/README.md` and in the plan it was built under (`docs/plans/user-guide.md` in its history).

- **A feature of the window's crate,** `screenshots`, that turns on `slint/renderer-software` and `slint/software-renderer-systemfonts` and is required by the tool's binary, so the shipped window is built without a software renderer. The license bundle, made with every feature on, then names `i-slint-renderer-software`, which needs its block in `about.toml`.
- **A platform of the tool's own** around `MinimalSoftwareWindow`, and `Window::take_snapshot` for the pixels. With no event loop, the tool steps Slint's timers and animations a few times before each capture.
- **The color scheme through Slint's internals:** a platform made outside Slint has no public way to say dark or light, so the tool depends on `i-slint-core` at the workspace's exact pin and sets it on the context.
- **The accent** through the `Theme` global, as the portal watcher sets it. Plasma reports a darkened color for a swatch under a dark scheme; the colors in this repository's screenshots are those.
- **The window's icon loader made reachable,** by one public function behind the feature.
- **Kept out of the coverage figure,** being run and looked at, not tested.

At twice the density the pictures are 1440 by 960, the window's 720 by 480, where the ones here are 1440 by 1016 with the compositor's title bar, which a window drawn off screen doesn't have.

## What it would take here

- The made-up state is this project's own: TVs of each backend and state, system and user profiles, and the pairing wizard at each of its steps, which CtrlAssist has no like of. Each is filled as `tisvlay-gui-app`'s tests fill it.
- The tray's two screenshots stay hand-taken: the desktop draws a tray's menu, not the tray. CtrlAssist's are taken by hand too.

## Trigger

The next time the window changes enough that the screenshots have to be taken again, or the first time one is found to show something the window no longer does.

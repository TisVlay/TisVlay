# Writing the user guide

The user guide is this mdBook, published on [Read the Docs](https://tisvlay.readthedocs.io/). Everything else under `docs/` is for developers. `just docs-serve` previews it live, and `just docs-links` checks its links and anchors.

## Who it is for, and why it is shaped this way

The rules below were each learned by getting it wrong first. The reasons are here so a rule isn't dropped by someone who doesn't know what it prevents.

- **It is for someone who has never seen the project,** and may be new to Linux. Everything else under `docs/` is for people changing the code. Keeping the guide apart, under `docs/book/`, and published where a search finds it, lets each be written for its reader, and keeps the README short.
- **It leads with the app.** A reader who wants something done looks for a window to do it in. So the guide walks through the window and the tray first, by the labels they show, and puts the command line and the files under Advanced. A terminal on the main path loses the reader the guide most needs to keep.
- **What can be generated is.** A flag, a default or a release number copied by hand into prose is wrong within a few merges and nobody notices. Each is written from the code behind a gate that fails CI when it is stale.
- **One home per fact,** because the guide grows by accretion: each fact is added where it is first needed and then restated wherever a reader might look. In time one change in behavior needs edits on several pages, some are missed, and the pages disagree.
- **What drifts is left out,** for the same reason: a count beside the list it counts, another project's menu path, a list of models tried. Each is true the day it is written and unowned after.
- **Links and anchors are checked** in CI, since moving a fact to its one home is done by linking to it, and a guide of links is only as good as its links.

## Rules

- **One canonical home per fact.** Elsewhere, keep only the consequence the reader needs at that point, in a clause, plus a link.
- **The CLI reference, profile defaults and release version are generated,** into `src/generated/` behind a drift gate. Don't hand-copy a default or a flag into the prose.
- **Describe tasks with the labels the GUI shows,** taken from `crates/tisvlay-gui/ui/`, and keep implementation vocabulary (UUIDs, sockets, field names) off the main path. When a label changes, grep the book and `.github/` for the old one.
- **Command-line equivalents live in one of two places:** the "Which command does what the app does" table on the Command Line page, or a collapsed "From a terminal" `<details>` aside where a terminal really is the fix.
- **Stay agnostic to vendor and transport.** Vendor specifics go in a per-backend table or an explicit "for LG" clause. A new backend folds into the existing pages rather than getting its own chapter.
- **Leave out what drifts:** counts beside the list they count, third-party menu paths (name the config key instead), tested-model lists, build baselines, and references to retired features.

## Canonical homes

| Fact | Page |
|---|---|
| Profile semantics, inheritance, the automation gate, event meanings, how a TV's automation stands and its marks | Automation |
| The file schema and reload rules | Configuration Files |
| Stream behavior | Streaming |
| Tray and window behavior | GUI & Tray |
| The Wake-on-LAN checklist | Troubleshooting |
| The MAC explanation | Adding a TV |
| Socket access, NixOS options, CEC adapters | Installation |
| Reliability behavior | Networking & Reliability |
| Backend limitations | Requirements & Compatibility |
| The discovery port | Firewall & Discovery |
| Checking a release (checksums, signatures, SBOMs, scanning an installed system) | Security & Supply Chain |

## Tooling

- **Why mdBook:** it's a single Rust binary in nixpkgs, with no Python toolchain to add. Reconsider it if the guide ever needs versioned or translated docs.
- **A new preprocessor** has to be installed in three places: `flake.nix`, the `docs` job in `.github/workflows/ci.yml`, and `.config/.readthedocs.yaml`. Keep their versions in step.
- **The release version partial** comes from the workspace `Cargo.toml`: `just release-bump` regenerates it with the bump, and `just docs-gen-check` fails if it's stale. It assumes `main`'s version equals the latest release, which is untrue from a release PR's merge until that release is published.

## Screenshots

The window's pictures under `docs/screenshots/` are made by a command, not taken by hand: `just docs-screenshots` writes all eight. Make them again whenever the window changes, and commit them with the change.

- **How:** `tisvlay-screenshots` is a second binary of the window's crate (`crates/tisvlay-gui-app/src/screenshots.rs`). It builds the real window on a platform of its own, fills it from made-up state as the window's tests fill theirs, draws it off screen with Slint's software renderer at twice the density, and writes PNG files. No display, no daemon, nobody at the mouse.
- **A new picture** is a `Shot` in that file's table: its file name, a dark or light scheme, an accent color and a view. A view the tool can't show yet needs its made-up state added there.
- **The made-up state** has one TV for each way a TV's automation can stand, and a profile of each kind beside the default ones. No picture shows a real address or serial number.
- **Built only with the `screenshots` feature,** so the shipped window has no software renderer. The feature also brings in `i-slint-core`, pinned to the release `slint` is: a platform made outside Slint has no public way to say dark or light. The license bundle is made with every feature on, so it names the software renderer too (`packaging/licensing/about.toml`).
- **The same each run:** the window's clock is the tool's, moved by fixed steps while a picture settles and still while it is drawn, so whatever the window animates (the scan's sweep, the pulsing dot) stands at the same place each time. On one machine an unchanged tree makes the same bytes, and a picture shows as changed only when what it shows has. Where an animation stands follows from the shots before it in the table, so a shot added ahead of the wizard's moves it. A test in the window's suite runs the tool twice and compares the two (`tests/it/screenshots.rs`).
- **Not compared with the committed pictures in CI:** the fonts and the icon theme are the machine's, so two machines don't make the same bytes. The tool is kept out of the coverage figure, being run and looked at.
- **The pictures are 1440 by 960,** the window's 720 by 480 at twice the density, with no title bar: a window drawn off screen has none.
- **The tray's two** (`system_tray_menu.png`, `system_tray_hover.png`) are the desktop's drawing, not the tray's, so that tool can't make them. `just docs-tray-shots` does, from a real panel: a NixOS virtual machine with a Plasma session logged in, TisVlay as its module installs it, and TVs on the mock backend (`packaging/nix/shots-tray.nix`). The machine's pointer is placed and clicked from outside, the icon found on the screen by its mark's green, and each picture cut to the panel's corner with the flat wallpaper taken out. It wants KVM, and its first build fetches a desktop. Its result also holds the icon when paused, unreachable and with no daemon, which the guide doesn't use yet.
- **To look at a state on your own panel,** `just tray-stage <state>` sets it up beside your own tray.

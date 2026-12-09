# Tray translations

## Goal

The tray's user-facing strings go through gettext, as the settings window's do, so that a translator's `.po` file is all a language needs: it shows in a dev run, in the Nix package and in the distro packages. No language is translated here. This is the plumbing, a committed template and the checks that keep both honest.

The idea is [docs/ideas/switchover-followups.md](../ideas/switchover-followups.md) § Tray gettext re-wiring; the window's side is [docs/i18n.md](../i18n.md).

## What is there today

- `crates/tisvlay-tray/src/tray.rs` builds the title, the tooltip and the menu from English literals and `format!`. `lib.rs` builds the notification copy the same way (connection, daemon, release mismatch, pairing, wake), and `notify.rs` the test notification.
- The tray has no binary of its own: it runs as `tisvlay service tray`, from `tisvlay-cli`, entered through `tisvlay_tray::service::main`.
- The window owns the `tisvlay-gui` domain. `just i18n-extract` writes its template with an xgettext pass over `tisvlay-gui-app` and a `slint-tr-extractor` pass over the `.slint` files. Nothing compiles a `.po` and nothing installs one.
- The dev shell's xgettext (gettext 1.0) reads Rust and stamps `POT-Creation-Date` from the sources' history, so the template's header moves with every commit, and its references carry line numbers, so it moves with every edit above a string.
- CI's lint job runs prek on an Ubuntu runner whose gettext (0.21) has no Rust extractor, and it installs no `slint-tr-extractor`.
- glibc returns the source string for the `C` and `C.UTF-8` locales without looking at a catalog (measured in the dev shell: `LC_ALL=C.UTF-8 LANGUAGE=xx` stays English, `LC_ALL=en_US.UTF-8 LANGUAGE=xx` translates). The Nix sandbox and CI's runner have no other locale.

## Decisions

1. **The domain is `tisvlay-tray`, looked up by name.** A module `i18n` in the tray crate holds `DOMAIN`, `init()` and a crate-local `gettext(&'static str) -> String` that calls `gettextrs::dgettext(DOMAIN, …)`. Call sites read as the documented idiom (`gettext("Foo: {0}").replace("{0}", …)`) and xgettext's `gettext` keyword finds them. `dgettext` rather than `textdomain`: the tray is a library inside the `tisvlay` binary, and the process's default domain isn't the library's to take. The `&'static str` parameter keeps a computed string from being passed, which xgettext couldn't extract.
2. **`init()` sets `LC_MESSAGES` alone from the environment** (`setlocale(LC_MESSAGES, "")`), binds the domain's directory and its codeset to UTF-8. It is called from `service::main` before the runtime starts, since `setlocale` isn't safe beside other threads. `LC_ALL` would also move number parsing and formatting in any C code in the process.
3. **Where the catalogs are read from is decided at run time, as the window finds its license file** (`about.rs`): `<prefix>/share/locale` for a binary at `<prefix>/bin/tisvlay` when that directory exists, and otherwise the build tree's catalogs. That covers `/usr`, a Nix store path and a dev run with nothing for a packager to set.
4. **A `build.rs` compiles the catalogs for dev runs.** Each `lang/<locale>/LC_MESSAGES/tisvlay-tray.po` becomes `$OUT_DIR/locale/<locale>/LC_MESSAGES/tisvlay-tray.mo` with `msgfmt --check`, and the directory reaches the code as a `rustc-env`. It clears the directory first, so a removed language doesn't linger. A missing `msgfmt` or a failed compile is a `cargo:warning=` and the build goes on: gettext then returns the source strings. With no `.po` it runs nothing.
5. **Packages compile the catalogs themselves, and fail on a bad one.** `just i18n-compile` writes `target/locale/` for nfpm, which ships it as a tree at `/usr/share/locale`; the Nix package does the same loop in `postInstall` into `$out/share/locale`, with gettext as a native build input. The soft-failing `build.rs` is for the dev loop only: a package that silently lost its translations would be worse than one that didn't build.
6. **Sentences are whole.** Where a string is built from halves today, each case is its own message: `Volume: {0}` and `Volume: {0} (muted)`, `User: {0}` and `System: {0}`, the tooltip's `volume {0}` and `volume {0} (muted)`. Placeholders are `{0}`, `{1}` with `.replace`. Layout stays outside the messages: the tooltip's line breaks, indent and the `►` marker.
7. **What isn't translated:** the brand alone (`TisVlay` as the bare title, the tooltip's title, the notifications' application name), names that are data (TVs, inputs, profiles, the `default` profile name), the daemon's pairing message in a pairing notification's body (the daemon's English, as on the wire), log lines, and the `service tray` command line's help.
8. **Nothing reads a translated word back.** No code compares, parses or keys on a label; the tests that find a menu item by its label run in the `C` locale, where gettext returns the source string.
9. **Templates are reproducible, and checked.** `just i18n-extract` regains a tray pass and finishes both templates the same way: references by file without line numbers, entries sorted by file, no `POT-Creation-Date`. `just i18n-check` extracts and fails if a template differs from the index, and runs as a prek hook on changes to the three crates and the justfile. The window's template is regenerated once in the new form.
10. **CI doesn't run `i18n-check`:** its runner's xgettext can't read Rust. The ci job skips the hook, as it skips the workflow linters; the hook gates locally.
11. **The made-up language is a test, not a look.** In the crate's unit tests a thread-local switch makes `gettext()` return its message accented instead of asking glibc. One test renders the title, tooltip, menu and every notification across the states and fails on any text that came back unaccented, other than the data and the brand. It needs no `msgfmt` and no locale, so it runs everywhere the suite does.
12. **The real lookup is tested where it can be.** A second test compiles a small catalog with `msgfmt` into a temp directory, re-runs itself as a child under a UTF-8 locale `locale -a` lists (the wayland tests' pattern, so no environment is set in-process), binds the directory and expects the translation. Without `msgfmt` or such a locale it says so and passes.

## Steps

Each code step passes `prek run -a` before its commit.

1. **Reproducible templates and the check.** `i18n-extract` normalizes with `msgcat --add-location=file --sort-by-file` and drops the date line; `i18n-check`; the prek hook; the ci job's skip; the window's template regenerated. *Verified by:* running `just i18n-extract` twice leaves the tree clean; touching a source file's mtime and committing nothing leaves it clean; `just i18n-check` fails after a marked string is edited and passes once the template is staged.
2. **The tray through gettext.** `gettext-rs` dependency; `i18n.rs`; `build.rs`; `service::main` calls `init()`; every string in `tray.rs`, `lib.rs` and `notify.rs` per decisions 6 and 7; the tray pass in `i18n-extract` and the committed `tisvlay-tray.pot`; the two tests of decisions 11 and 12. *Verified by:* the existing tray tests unchanged in what they assert; the accented test; the lookup test run for real in the dev shell; the template holds every message (the accented test fails on an unmarked one, `i18n-check` on an unextracted one).
3. **Installed catalogs.** `i18n-compile`, the nfpm tree entry, the Nix package's gettext input and `postInstall` loop, gettext in the CI jobs that build packages. *Verified by:* `nix build .#tisvlay` and `nix build .#checks.x86_64-linux.vm` from the worktree; `just package-deb` and the package's file list; and once each with a throwaway accented `.po` (untracked, in a scratch copy for Nix) to see `share/locale/<locale>/LC_MESSAGES/tisvlay-tray.mo` land in both.
4. **Docs.** `docs/i18n.md` covers both domains, the check and the tests; the idea's section and its index entries go; `CLAUDE.md` § Internationalization and What's Next; the justfile's and `tray.rs`'s comments that say the tray isn't translated.

## For review

Choices made without the maintainer, each with its alternative.

1. **`dgettext` behind a crate-local `gettext()`**, where the idea says `textdomain`. Alternative: `gettextrs::gettext` with `textdomain("tisvlay-tray")` in `init()`, as the window does; simpler, but it claims the default domain of the `tisvlay` process.
2. **`LC_MESSAGES` only.** Alternative: `LC_ALL`, the common recipe, which also gives `LC_CTYPE` for free but changes C-side number handling.
3. **Run-time catalog directory by the binary's prefix.** Alternative: a build-time `LOCALEDIR` the packagers set (the autotools way): no probing, but every packager must know to set it, and the Nix package would bake its own output path.
4. **Three places compile catalogs** (`build.rs` soft, `just i18n-compile` and the Nix `postInstall` hard). Alternative: `build.rs` alone, told by an environment variable where to write for packaging; one implementation, but packaging would inherit its soft failure or need a second switch to harden it.
5. **Catalogs are installed now**, though no language exists, so the first `.po` needs no packaging work. Alternative: leave packaging until a language lands, as the window's is.
6. **The window's template is made reproducible too**, a one-time diff of its references. Alternative: leave it and give the tray its own extract and check recipes; the window's template would keep churning on every extraction.
7. **`i18n-check` is local only.** Alternative: a CI step on a newer gettext (Nix, or a built one), which costs a job's setup for a check the hook already runs before each commit.
8. **The accented language is a test through a test-only switch in `gettext()`**, not a recipe that puts an accented tray on a panel. Alternative: `just i18n-pseudo` writing an accented catalog for `just tray-stage`; it needs a live session to look at, and a stray accented `.po` in `lang/` would be picked up by a package build.
9. **The lookup test skips without `msgfmt` or a non-C locale**, which is the case in CI and the Nix sandbox today. Alternative: install gettext and generate `en_US.UTF-8` in the ci job, and give `checks.tests` a locale archive, so it always runs.
10. **The window keeps binding its source tree's `lang/`.** Its installed lookup and compile step are the same work again for Slint's side and are left for when a language lands.
11. **The `default` profile name and the daemon's pairing message stay English** in the tray, as data. Alternative: translate `default` where the tray shows it; the window would have to agree.

# Translation follow-ups

What was left when the tray's text went through gettext beside the window's. How both are wired, and why, is in [i18n.md](../i18n.md); how the tray's catalogs reach the packages is in [packaging/README.md](../../packaging/README.md#translations). No language is translated yet, and most of these wait for the first one.

- **The window's installed catalogs.** The window still binds its source tree's `lang/`, as resolved at compile time, and nothing compiles its `.po` files. A first language therefore reaches the installed tray and not the installed window. It needs the tray's work again for Slint's side: a `msgfmt` step (or Slint's bundled translations for `@tr()`), and a directory the installed binary binds, which the tray's rule (`share/locale` under the binary's prefix) would serve.
- **A check of the installed catalogs.** `package-test` and the VM test have no file to look for while the tree holds no language. With the first `.po`, each gains a look for its `.mo` under `share/locale`.
- **`i18n-check` in CI.** The hook runs locally only: the runner's xgettext can't read Rust, and it has no `slint-tr-extractor`. A CI step under Nix would have both, at the cost of a dev shell in a job, for a check the hook runs before each commit. CI does catch a tray message missing from its template, through the tray's own test.
- **Contexts for the short words.** The tray's words that could be read two ways carry a `// Translators:` comment. `pgettext` contexts would split identical words into separate messages, which no language has asked for.
- **A made-up language on a panel.** The tray's test of every shown string stands in for it, unattended. A recipe that compiles a pseudo-catalog for `just tray-stage` would show truncation and layout, which the test can't.

**Trigger:** the first translation contributed, for the first two; a stale template or a clipped label reaching `main`, for the rest.

## Not checked on a desktop or in CI

- **The tray started by its systemd user unit takes the session's language.** The unit sets no environment, so that rests on the desktop importing its own into the user manager. The tray logs the locale it took at startup, or that the one named isn't installed. It needs a look in a real session once a language exists.
- **The CI changes run only on GitHub:** the lint job's skipped hook, gettext in the jobs that test and build packages, and the locale the `ci` job generates for the tray's lookup test.
- **The runner's `msgfmt --check` is an older gettext** that may not know Rust's format strings, so a translation that drops a `{0}` is refused by the dev shell's `i18n-compile` and by the Nix build, and likely not by the runner's.

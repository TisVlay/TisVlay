//! The tray's translations: its gettext domain, where its catalogs are
//! read from, and the one lookup every user-facing string goes through.
//! docs/i18n.md has the layout and the workflow.

#![expect(
    unsafe_code,
    reason = "`setlocale`, which must run before any other thread exists"
)]

use std::io;
use std::path::{Path, PathBuf};

use gettextrs::LocaleCategory;

/// The tray's gettext domain: the name of its template and its catalogs.
const DOMAIN: &str = "tisvlay-tray";

/// The tray's text for `msgid`, in the language [`init`] took from the
/// environment, or `msgid` itself where no catalog has it. The domain is
/// named on every lookup, so the process's default domain is left alone.
///
/// Only a string literal is a message: `just i18n-extract` reads the call
/// sites, and can't follow a constant or a computed string.
pub(crate) fn gettext(msgid: &'static str) -> String {
    #[cfg(test)]
    if let Some(bracketed) = tests::bracketed(msgid) {
        return bracketed;
    }
    gettextrs::dgettext(DOMAIN, msgid)
}

/// Take the message language from the environment and bind the tray's
/// catalogs. Returns the locale taken, or `None` where the environment
/// names one that isn't installed: the tray's text is then the source
/// strings, as it is in the `C` locale, where gettext reads no catalog.
///
/// Only `LC_MESSAGES` is set, so nothing else in the process changes its
/// number or date handling. Tests never call this, which is why they see
/// the source strings whatever the developer's environment says.
///
/// # Safety
///
/// No other thread may exist yet: `setlocale` changes the process's
/// locale and reads its environment without synchronization.
pub(crate) unsafe fn init() -> io::Result<Option<String>> {
    let catalogs = std::env::current_exe()
        .ok()
        .and_then(|exe| catalog_dir(&exe));
    // SAFETY: the caller's guarantee, which is this function's own.
    unsafe { start(catalogs.as_deref()) }
}

/// Where the catalogs of the binary at `exe` are: `<prefix>/share/locale`
/// for `<prefix>/bin/tisvlay`. The rule is the binary's place alone, with
/// no fixed path beside it, so it is `/usr/share/locale` for a package,
/// the store path's own for Nix, and `target/share/locale` for a build
/// tree's binary, where `just i18n-compile` writes.
fn catalog_dir(exe: &Path) -> Option<PathBuf> {
    Some(exe.parent()?.parent()?.join("share/locale"))
}

/// [`init`] with the catalogs' directory given.
///
/// # Safety
///
/// As [`init`].
unsafe fn start(catalogs: Option<&Path>) -> io::Result<Option<String>> {
    // SAFETY: the caller's guarantee that no other thread exists.
    let locale = unsafe { gettextrs::setlocale(LocaleCategory::LcMessages, "") };
    if let Some(catalogs) = catalogs {
        gettextrs::bindtextdomain(DOMAIN, catalogs)?;
    }
    // The catalogs' text arrives as UTF-8 whatever the locale's own
    // encoding, which is what a Rust string holds.
    gettextrs::bind_textdomain_codeset(DOMAIN, "UTF-8")?;
    Ok(locale.map(|locale| String::from_utf8_lossy(&locale).into_owned()))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use ksni::Tray as _;
    use ksni::menu::MenuItem;
    use tisvlay_protocol::payload::{Automation, LinkWait, PairingPhase, PowerPhase};
    use uuid::Uuid;

    use super::*;
    use crate::state::TvView;
    use crate::tray::TvTray;
    use crate::{copy, tray};

    thread_local! {
        /// The messages asked for on this thread since a test began
        /// collecting them, or `None` where none has.
        static ASKED: RefCell<Option<BTreeSet<&'static str>>> = const { RefCell::new(None) };
    }

    /// `msgid` between brackets, and remembered, while this thread's test
    /// collects the messages asked for.
    pub(crate) fn bracketed(msgid: &'static str) -> Option<String> {
        ASKED.with_borrow_mut(|asked| {
            asked.as_mut()?.insert(msgid);
            Some(format!("⟦{msgid}⟧"))
        })
    }

    /// The names the fixtures give their TVs, inputs and profiles, and the
    /// brand: the only letters a shown text may hold outside a message.
    const DATA: [&str; 5] = ["TisVlay", "Den", "Hall", "Console", "Work"];

    /// What of `text` is outside every message's brackets and isn't data.
    fn outside_messages(text: &str) -> String {
        let mut depth = 0_usize;
        let mut outside = String::new();
        for c in text.chars() {
            match c {
                '⟦' => depth += 1,
                '⟧' => depth -= 1,
                c if depth == 0 => outside.push(c),
                _ => {}
            }
        }
        DATA.iter()
            .fold(outside, |rest, data| rest.replace(data, ""))
    }

    fn labels(items: &[MenuItem<TvTray>], shown: &mut Vec<String>) {
        for item in items {
            match item {
                MenuItem::Standard(item) => shown.push(item.label.clone()),
                MenuItem::Checkmark(item) => shown.push(item.label.clone()),
                MenuItem::SubMenu(menu) => {
                    shown.push(menu.label.clone());
                    labels(&menu.submenu, shown);
                }
                MenuItem::RadioGroup(group) => {
                    shown.extend(group.options.iter().map(|option| option.label.clone()));
                }
                MenuItem::Separator => {}
            }
        }
    }

    /// Everything a tray with these TVs shows once it has taken a view:
    /// title, tooltip and menu.
    fn shown_by(tvs: Vec<TvView>, alive: bool, mismatch: Option<&str>, shown: &mut Vec<String>) {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tray = TvTray::new(tx, Arc::new(AtomicBool::new(false)));
        tray.heard = true;
        tray.view.daemon_alive = alive;
        tray.view.daemon_mismatch = mismatch.map(str::to_owned);
        let custom = Uuid::from_u128(7);
        for (default, profiles) in [
            (
                tisvlay_core::DEFAULT_USER_PROFILE_UUID,
                &mut tray.view.user_profiles,
            ),
            (
                tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID,
                &mut tray.view.system_profiles,
            ),
        ] {
            profiles.insert(default, "default".into());
            profiles.insert(custom, "Work".into());
        }
        for (n, mut tv) in tvs.into_iter().enumerate() {
            // Every other TV is on the custom profile, the rest unassigned.
            tv.user_profile = (n % 2 == 0).then_some(custom);
            tray.view.tvs.insert(Uuid::from_u128(n as u128 + 1), tv);
        }
        shown.push(tray.title());
        let tip = tray.tool_tip();
        shown.extend([tip.title, tip.description]);
        labels(&tray.menu(), shown);
    }

    /// The made-up language: with every message bracketed, nothing the
    /// tray shows has a letter outside the brackets but names and the
    /// brand, so no string bypasses `gettext`; and the messages asked for
    /// are the template's, so none is a string the extraction can't read
    /// and the template holds none that is never shown.
    #[test]
    fn every_string_shown_is_a_message_in_the_template() {
        ASKED.set(Some(BTreeSet::new()));
        let mut shown = Vec::new();

        shown_by(Vec::new(), false, None, &mut shown);
        shown_by(Vec::new(), true, Some("99.0.0"), &mut shown);
        shown_by(Vec::new(), true, None, &mut shown);

        let live = TvView {
            name: "Den".into(),
            connected: true,
            is_on: true,
            is_screen_on: true,
            volume: Some(40),
            muted: Some(true),
            backlight: Some(60),
            current_input: Some("HDMI_1".into()),
            inputs: vec![("HDMI_1".into(), "Console".into())],
            has_screen: true,
            has_volume: true,
            has_mute: true,
            has_backlight: true,
            managed: true,
            eligible: true,
            stream_armed: true,
            automation: Automation::Paused,
            ..Default::default()
        };
        let quiet = TvView {
            name: "Hall".into(),
            is_screen_on: false,
            muted: Some(false),
            managed: false,
            stream_armed: false,
            automation: Automation::Automated,
            ..live.clone()
        };
        shown_by(vec![live, quiet], true, None, &mut shown);

        let mut down = Vec::new();
        for automation in [
            Automation::Unmanaged,
            Automation::Automated,
            Automation::Paused,
            Automation::Unreachable,
            Automation::Unresponsive,
        ] {
            for waiting_for in [None, Some(LinkWait::Device), Some(LinkWait::Network)] {
                down.push(TvView {
                    name: "Den".into(),
                    waiting_for,
                    automation,
                    ..Default::default()
                });
            }
        }
        shown_by(down, true, None, &mut shown);

        for connected in [true, false] {
            shown.push(copy::connection("Den", connected));
            shown.push(copy::daemon(connected));
        }
        for state in [
            Automation::Unmanaged,
            Automation::Automated,
            Automation::Paused,
            Automation::Unreachable,
            Automation::Unresponsive,
        ] {
            if let Some((summary, body, ..)) = copy::automation(state, "Den") {
                shown.extend([summary, body]);
            }
        }
        shown.push(copy::updated());
        shown.push(tray::mismatch_text("99.0.0"));
        let (summary, body) = copy::test();
        shown.extend([summary, body]);
        let stand_in = copy::unnamed_tv();
        for name in ["Den", stand_in.as_str()] {
            for phase in [
                PairingPhase::AwaitingTv,
                PairingPhase::AwaitingInput,
                PairingPhase::Complete,
                PairingPhase::Failed,
            ] {
                shown.extend(copy::pairing(phase, name).map(|(summary, ..)| summary));
            }
            for phase in [
                PowerPhase::WolSent,
                PowerPhase::Connecting,
                PowerPhase::AwaitingNetwork,
                PowerPhase::AwaitingDevice,
                PowerPhase::Connected,
                PowerPhase::Failed,
            ] {
                shown.extend(copy::wake(phase, name).map(|(summary, ..)| summary));
            }
        }

        let asked = ASKED.take().expect("collecting since the test began");
        for text in &shown {
            let outside = outside_messages(text);
            assert!(
                !outside.chars().any(char::is_alphabetic),
                "{text:?} shows {outside:?} without asking gettext for it"
            );
        }

        let template = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/lang/tisvlay-tray.pot"
        ))
        .unwrap();
        let extracted: BTreeSet<String> = template
            .lines()
            .filter_map(|line| line.strip_prefix("msgid \"")?.strip_suffix('"'))
            .filter(|msgid| !msgid.is_empty())
            .map(|msgid| msgid.replace("\\\"", "\"").replace("\\\\", "\\"))
            .collect();
        let asked: BTreeSet<String> = asked.into_iter().map(str::to_owned).collect();
        let unextracted: Vec<_> = asked.difference(&extracted).collect();
        assert!(
            unextracted.is_empty(),
            "asked for, and not in the template (run `just i18n-extract`; a message is a \
             string literal): {unextracted:?}"
        );
        // The dev-only Quit is a message a release build never shows.
        let unshown: Vec<_> = extracted
            .difference(&asked)
            .filter(|msgid| cfg!(debug_assertions) || msgid.as_str() != "Quit")
            .collect();
        assert!(
            unshown.is_empty(),
            "in the template, and shown by nothing this test renders: {unshown:?}"
        );
    }

    #[test]
    fn the_catalogs_are_under_the_binarys_prefix() {
        for (exe, catalogs) in [
            ("/usr/bin/tisvlay", "/usr/share/locale"),
            (
                "/nix/store/abc-tisvlay/bin/tisvlay",
                "/nix/store/abc-tisvlay/share/locale",
            ),
            ("/work/target/debug/tisvlay", "/work/target/share/locale"),
        ] {
            assert_eq!(catalog_dir(Path::new(exe)), Some(PathBuf::from(catalogs)));
        }
        assert_eq!(catalog_dir(Path::new("/tisvlay")), None);
    }

    /// The locale the lookup test runs its child under. glibc reads no
    /// catalog in `C` or `C.UTF-8`, so it has to be a real one.
    const LOCALE: &str = "en_US.UTF-8";
    const CHILD: &str = "TISVLAY_TRAY_I18N_CATALOGS";

    /// The real lookup: a catalog compiled by `msgfmt`, bound as `init`
    /// binds it, translates a message. It runs in a child process, as a
    /// second run of this test, so that this process's locale and
    /// environment stay as every other test expects them.
    #[test]
    fn a_bound_catalog_translates() {
        if let Some(catalogs) = std::env::var_os(CHILD) {
            // SAFETY: this process runs this one test, and libtest's main
            // thread only waits for it.
            let locale = unsafe { start(Some(Path::new(&catalogs))) }.unwrap();
            assert!(
                locale.is_some(),
                "the {LOCALE} locale isn't installed, and this test needs it (docs/testing.md)"
            );
            assert_eq!(gettext("Settings"), "Sëttïngs");
            assert_eq!(gettext("Power Off"), "Power Off");
            return;
        }

        let catalogs = tempfile::tempdir().unwrap();
        let messages = catalogs.path().join("xx/LC_MESSAGES");
        std::fs::create_dir_all(&messages).unwrap();
        let po = catalogs.path().join("xx.po");
        std::fs::write(
            &po,
            "msgid \"\"\nmsgstr \"Content-Type: text/plain; charset=UTF-8\\n\"\n\n\
             msgid \"Settings\"\nmsgstr \"Sëttïngs\"\n",
        )
        .unwrap();
        let compiled = Command::new("msgfmt")
            .arg("--check")
            .arg("-o")
            .arg(messages.join(format!("{DOMAIN}.mo")))
            .arg(&po)
            .status()
            .expect("gettext's msgfmt on PATH, which this test needs (docs/testing.md)");
        assert!(compiled.success());

        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "i18n::tests::a_bound_catalog_translates"])
            .env(CHILD, catalogs.path())
            .env("LC_ALL", LOCALE)
            .env("LANGUAGE", "xx")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && said.contains("1 passed"),
            "the child's run of this test: {said}{}",
            String::from_utf8_lossy(&child.stderr)
        );
    }
}

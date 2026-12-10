//! Shared logging initialization for tisvlay binaries.
//!
//! Provides a single function that sets up tracing with:
//! - Native journald logging when running as a systemd service (not a TTY)
//! - Formatted stderr with timestamps for interactive/development use
//! - Formatted stderr without timestamps as a non-TTY fallback
//! - Bridge-level filtering of noisy `log::warn!()` calls from
//!   transitive deps (via `LogTracer::builder().ignore_crate(...)`)

use tracing_log::LogTracer;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt};

/// Initialize tracing with journald support, EnvFilter directives, and
/// per-crate bridge-level suppression for noisy `log::warn!()` callers.
///
/// `identifier` — the journal's `SYSLOG_IDENTIFIER` for this service
/// (`tisvlay-daemon`, …). Services share the `tisvlay` binary, so the
/// process name can't tell their entries apart; `journalctl -t` filters
/// by this.
///
/// `directives` — tracing filter strings like `"tisvlay_daemon=debug"` /
/// `"zbus=warn"`: the service's own choices over what every service
/// logs, errors from any crate and `info` from the workspace's. Applied
/// via `EnvFilter`, the standard target+level matcher. RUST_LOG overrides
/// all of it when set.
///
/// `ignored_log_crates` — crate names (e.g. `"netlink_packet_route"`)
/// whose `log::warn!()` calls should be dropped at the log→tracing
/// bridge level, *before* they become tracing events. Use this instead
/// of an EnvFilter directive when the noisy emitter goes through
/// `tracing-log`'s bridge: the bridged tracing event's target becomes
/// the literal string `"log"`, so EnvFilter directives on the original
/// module path can't match. `ignore_crate` matches the original
/// `log::Metadata::target()`, so it works as expected.
///
/// Detects whether stderr is a terminal to choose the logging backend:
/// - **Not a TTY + journald available**: native journald via Unix socket
///   (structured fields, no timestamp duplication)
/// - **Not a TTY + no journald**: formatted stderr without timestamps
/// - **TTY (interactive)**: formatted stderr with timestamps + journald
///   if available
///
/// # Install order (load-bearing)
///
/// `LogTracer` is installed *before* `set_global_default` because
/// `tracing-subscriber`'s `SubscriberInitExt::init()` / `set_default()`
/// auto-install a `LogTracer` without our `ignore_crate` filter when
/// the `tracing-log` feature is enabled — and only one `LogTracer` can
/// win globally. We use `tracing::subscriber::set_global_default`
/// instead, which doesn't touch `LogTracer`, leaving ours intact.
///
/// Filtering at the bridge, rather than turning `tracing-subscriber`'s
/// `tracing-log` feature off, holds whichever dependency turns the
/// feature on: cargo unifies features across the workspace.
pub fn init(
    identifier: &str,
    directives: &[&str],
    ignored_log_crates: &[&str],
) -> anyhow::Result<()> {
    let mut tracer = LogTracer::builder();
    for c in ignored_log_crates {
        tracer = tracer.ignore_crate((*c).to_string());
    }
    tracer.init()?;

    // RUST_LOG takes full precedence when set (for development/debugging).
    // Hardcoded directives are only used as defaults when RUST_LOG is absent.
    let env_filter = if std::env::var_os("RUST_LOG").is_some() {
        EnvFilter::from_default_env()
    } else {
        default_filter(directives)?
    };

    let interactive = std::io::IsTerminal::is_terminal(&std::io::stderr());
    let journald_layer = tracing_journald::layer()
        .ok()
        .map(|layer| layer.with_syslog_identifier(identifier.to_owned()));

    let subscriber = tracing_subscriber::registry().with(env_filter);
    match (interactive, journald_layer) {
        // TTY: stderr with timestamps + journald if available
        (true, journald) => {
            tracing::subscriber::set_global_default(subscriber.with(fmt::layer()).with(journald))?;
        }
        // Non-TTY with journald: journald only (systemd service)
        (false, Some(journald)) => {
            tracing::subscriber::set_global_default(subscriber.with(journald))?;
        }
        // Non-TTY without journald: stderr without timestamps
        (false, None) => {
            tracing::subscriber::set_global_default(subscriber.with(fmt::layer().without_time()))?;
        }
    }

    Ok(())
}

/// What every service logs with `RUST_LOG` unset, before its own
/// directives: errors from any crate, and `info` from the workspace's.
/// A directive's target matches by prefix, so `tisvlay` covers every
/// `tisvlay_*` crate and the SDK: a warning from a backend or from this
/// crate reaches the journal whichever service it runs in.
const SHARED_DEFAULTS: [&str; 2] = ["error", "tisvlay=info"];

/// The filter for a service started with `RUST_LOG` unset:
/// [`SHARED_DEFAULTS`], then the service's `directives`. The more
/// specific target wins wherever two directives cover an event, so a
/// service's directive for one crate overrides the shared level for it.
fn default_filter(directives: &[&str]) -> anyhow::Result<EnvFilter> {
    let directives = SHARED_DEFAULTS
        .iter()
        .chain(directives)
        .copied()
        .collect::<Vec<_>>()
        .join(",");
    Ok(EnvFilter::builder().parse(directives)?)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    use super::default_filter;

    /// Records the target and level of each event the filter lets by.
    struct Passed(Arc<Mutex<Vec<(String, Level)>>>);

    impl<S: Subscriber> Layer<S> for Passed {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            let metadata = event.metadata();
            self.0
                .lock()
                .unwrap()
                .push((metadata.target().to_owned(), *metadata.level()));
        }
    }

    /// A service that names only its own crate still logs the other
    /// workspace crates' warnings and infos: the backends, the SDK and
    /// this crate run inside every service. Other crates stay at errors
    /// unless the service says otherwise.
    #[test]
    fn the_default_filter_takes_info_from_every_workspace_crate() {
        let passed = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry()
            .with(default_filter(&["tisvlay_greeter=debug", "zbus=warn"]).unwrap())
            .with(Passed(passed.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "tisvlay_runtime::fs", "a workspace crate's warning");
            tracing::info!(target: "tisvlay_lg::connection", "a backend's info");
            tracing::info!(target: "tisvlay", "the SDK's info");
            tracing::debug!(target: "tisvlay_lg::connection", "a backend's debug");
            tracing::debug!(target: "tisvlay_greeter", "the service's own debug");
            tracing::error!(target: "zenoh::net", "another crate's error");
            tracing::warn!(target: "zenoh::net", "another crate's warning");
            tracing::warn!(target: "zbus::connection", "a warning the service asked for");
            tracing::info!(target: "zbus::connection", "an info it didn't");
        });
        let passed = passed.lock().unwrap();
        let passed: Vec<_> = passed
            .iter()
            .map(|(target, level)| (target.as_str(), *level))
            .collect();
        assert_eq!(
            passed,
            [
                ("tisvlay_runtime::fs", Level::WARN),
                ("tisvlay_lg::connection", Level::INFO),
                ("tisvlay", Level::INFO),
                ("tisvlay_greeter", Level::DEBUG),
                ("zenoh::net", Level::ERROR),
                ("zbus::connection", Level::WARN),
            ]
        );
    }
}

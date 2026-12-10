//! Discovery, pairing and re-pairing: the verbs that find TVs and enroll them.

use std::collections::HashSet;
use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use tisvlay_protocol::caller::{Caller, RpcError};
use tisvlay_protocol::endpoint::{manager, tv, vendors};
use tisvlay_protocol::error::ErrorCode;
use tisvlay_protocol::{keys, payload, rpc};
use tokio::signal::unix::{Signal, SignalKind, signal};
use uuid::Uuid;
use zenoh::Session;
use zenoh_ext::{AdvancedSubscriberBuilderExt, HistoryConfig};

use crate::call;
use crate::render::print_reply;

/// Listen for ctrl-c (SIGINT) from here on. Creating the stream installs
/// the handler at once, where `tokio::signal::ctrl_c()` installs it only
/// when first polled: a ctrl-c between a printed "ctrl-c stops" and that
/// first poll would kill the process with SIGINT's default action.
pub(crate) fn interrupt() -> Result<Signal> {
    signal(SignalKind::interrupt()).context("listen for ctrl-c")
}

/// Start an open-ended discovery session, stream findings, stop on
/// ctrl-c, SIGTERM or SIGHUP (a closed terminal), or when stdout's reader
/// leaves. `--json` emits one JSON object per finding (JSONL); the
/// session's start and stop notes go to stderr. The session is stopped
/// however the watch ends: the daemon scans until told to stop.
pub(crate) async fn discover_session(
    session: &Session,
    caller: &Caller,
    site: &str,
    vendor: Option<String>,
    json_out: bool,
) -> Result<()> {
    let mut interrupt = interrupt()?;
    let mut terminate = signal(SignalKind::terminate()).context("listen for SIGTERM")?;
    let mut hangup = signal(SignalKind::hangup()).context("listen for SIGHUP")?;
    // Subscribed before the session starts: findings are plain puts, so
    // one published before the subscriber exists is lost.
    let sub = session
        .declare_subscriber(keys::discovery_found_wild(site))
        .await
        .map_err(|e| anyhow!("subscribe findings: {e}"))?;
    let id = call::<manager::DiscoverStart>(caller, &(), &rpc::DiscoverStart { vendor })
        .await?
        .session;
    let _ = writeln!(io::stderr(), "discovery session {id} — ctrl-c stops");
    let ours = format!("tisvlay/{site}/discovery/{id}/found/");
    let mut seen = HashSet::new();
    // Each finding prints once and the daemon republishes them all every
    // pass, so after the first pass no write is left to fail on a closed
    // pipe: the reader leaving is watched for itself.
    let reader_gone = crate::stdout::reader_gone();
    tokio::pin!(reader_gone);
    let outcome = loop {
        tokio::select! {
            sample = sub.recv_async() => {
                let Ok(sample) = sample else { break Ok(()) };
                if !sample.key_expr().as_str().starts_with(&ours) {
                    continue;
                }
                let tv: Value = serde_json::from_slice(&sample.payload().to_bytes())
                    .unwrap_or(Value::Null);
                let finding = tv["id"].as_str().unwrap_or_default().to_string();
                if seen.insert(finding)
                    && let Err(e) = write_finding(&tv, json_out)
                {
                    break Err(e);
                }
            }
            _ = interrupt.recv() => break Ok(()),
            _ = terminate.recv() => break Ok(()),
            _ = hangup.recv() => break Ok(()),
            () = &mut reader_gone => break Ok(()),
        }
    };
    call::<manager::DiscoverStop>(caller, &(), &rpc::DiscoverStop { session: id }).await?;
    let _ = writeln!(io::stderr(), "stopped");
    Ok(outcome?)
}

/// One finding on stdout: its JSON, or a line of its fields.
fn write_finding(tv: &Value, json_out: bool) -> io::Result<()> {
    if json_out {
        return writeln!(io::stdout(), "{tv}");
    }
    let mac = tv["vendor_data"]["mac"]
        .as_str()
        .map(|mac| format!("  mac={mac}"))
        .unwrap_or_default();
    writeln!(
        io::stdout(),
        "{}  {}  {}  id={}{}",
        tv["vendor"].as_str().unwrap_or("?"),
        tv["name"].as_str().unwrap_or("?"),
        tv["address"].as_str().unwrap_or("?"),
        tv["id"].as_str().unwrap_or("?"),
        mac,
    )
}

/// A bounded scan. With no `timeout`, the daemon applies its own window.
/// A scan the daemon finished with no finding prints `nothing found`; a
/// daemon that sent nothing for the whole window fails the call.
pub(crate) async fn discover(
    caller: &Caller,
    vendor: Option<String>,
    timeout: Option<Duration>,
    json_out: bool,
) -> Result<()> {
    let timeout_ms = timeout.map(|window| {
        u64::try_from(window.as_millis())
            .expect("the scan window parser caps it at seconds, far under u64::MAX ms")
    });
    let request = rpc::Discover { vendor, timeout_ms };
    let found = caller.call_many::<manager::Discover>(&(), &request).await?;
    if json_out {
        writeln!(
            io::stdout(),
            "{}",
            serde_json::to_string_pretty(&serde_json::to_value(&found)?)?
        )?;
        return Ok(());
    }
    if found.is_empty() {
        writeln!(io::stdout(), "nothing found")?;
        return Ok(());
    }
    for tv in found {
        let mac = tv
            .vendor_data
            .get("mac")
            .map(|mac| format!("  mac={mac}"))
            .unwrap_or_default();
        writeln!(
            io::stdout(),
            "{}  {}  {}  id={}{}",
            tv.vendor,
            tv.name,
            tv.address,
            tv.id,
            mac,
        )?;
    }
    Ok(())
}

/// `vendor`: the backend catalog, or one backend's catalog row and its
/// pairing fields (`--json`: the row with a `schema` array).
pub(crate) async fn vendor(caller: &Caller, id: Option<String>, json_out: bool) -> Result<()> {
    let catalog = call::<vendors::Catalog>(caller, &(), &()).await?;
    let Some(id) = id else {
        if json_out {
            return print_reply(&catalog, true);
        }
        for vendor in catalog {
            writeln!(
                io::stdout(),
                "{}  {}  [{}]",
                vendor.id,
                vendor.name,
                vendor.capabilities.join(", "),
            )?;
        }
        return Ok(());
    };
    // The schema rpc refuses an unknown vendor with a typed error.
    let schema = call::<vendors::Schema>(caller, id.as_str(), &()).await?;
    let Some(vendor) = catalog.into_iter().find(|vendor| vendor.id == id) else {
        bail!("vendor '{id}' has a schema but no catalog entry");
    };
    if json_out {
        let mut row = serde_json::to_value(&vendor)?;
        row["schema"] = serde_json::to_value(&schema)?;
        return print_reply(&row, true);
    }
    writeln!(
        io::stdout(),
        "{}  {}  [{}]",
        vendor.id,
        vendor.name,
        vendor.capabilities.join(", "),
    )?;
    for field in schema {
        let required = if field.required { " (required)" } else { "" };
        writeln!(
            io::stdout(),
            "  {}{}  {}",
            field.name,
            required,
            field.helper
        )?;
    }
    Ok(())
}

fn pairing_config(params: &str) -> Result<serde_json::Map<String, Value>> {
    serde_json::from_str(params).context("--params must be a JSON object")
}

/// Pair a new TV: progress on stderr, its UUID on stdout once paired.
pub(crate) async fn pair(
    session: &Session,
    caller: &Caller,
    site: &str,
    name: String,
    vendor: String,
    params: &str,
    managed: bool,
) -> Result<()> {
    // Minted here, so a pairing whose reply never came can be named.
    let id = Uuid::new_v4();
    let request = rpc::AddTv {
        id: Some(id),
        name,
        vendor,
        managed,
        config: pairing_config(params)?,
    };
    let started = match caller.call::<manager::Pair>(&(), &request).await {
        Ok(started) => started,
        Err(error) => {
            if unanswered(&error) && !end_unanswered_pairing(caller, id).await {
                // No session holds the id: the pairing never started, or
                // it went as far as its TV, which nobody was told of.
                match caller.call::<tv::Remove>(&id, &()).await {
                    Ok(rpc::Ack {}) => {
                        let _ = writeln!(io::stderr(), "removed the TV the pairing enrolled");
                    }
                    Err(RpcError::Service(refusal)) if refusal.code == ErrorCode::TvNotFound => {}
                    Err(removal) => {
                        let _ = writeln!(
                            io::stderr(),
                            "couldn't remove what the pairing may have enrolled: {removal}"
                        );
                    }
                }
            }
            return Err(error.into());
        }
    };
    let _ = writeln!(io::stderr(), "pairing session {} started", started.id);
    watch_pairing(session, caller, site, started.id, started.attempt).await
}

/// Re-pair a TV: progress on stderr, its UUID on stdout once paired.
pub(crate) async fn re_pair(
    session: &Session,
    caller: &Caller,
    site: &str,
    id: Uuid,
) -> Result<()> {
    let started = match caller.call::<tv::RePair>(&id, &()).await {
        Ok(started) => started,
        Err(error) => {
            if unanswered(&error) {
                end_unanswered_pairing(caller, id).await;
            }
            return Err(error.into());
        }
    };
    let _ = writeln!(io::stderr(), "re-pairing session {id} started");
    watch_pairing(session, caller, site, id, started.attempt).await
}

/// Whether a call that started a pairing got no answer, which leaves
/// unknown whether the daemon started it.
fn unanswered(error: &RpcError) -> bool {
    matches!(error, RpcError::Timeout { .. } | RpcError::NoReply { .. })
}

/// Cancel the pairing session a call with no answer may have started for
/// `id`: the command is about to fail, and a session nobody follows would
/// keep the TV's prompt up and enroll the TV if someone accepted it.
/// `false` when the daemon holds no session for it.
async fn end_unanswered_pairing(caller: &Caller, id: Uuid) -> bool {
    match caller
        .call::<manager::CancelPair>(&(), &rpc::TvRef { id })
        .await
    {
        Ok(rpc::Ack {}) => {
            let _ = writeln!(io::stderr(), "cancelled the pairing the daemon started");
            true
        }
        Err(RpcError::Service(refusal)) if refusal.code == ErrorCode::PairingNotFound => false,
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "couldn't cancel the pairing the daemon may have started: {error}"
            );
            true
        }
    }
}

/// One line on what the pairing did with the device-reported link MAC.
fn link_mac_line(id: Uuid, report: &payload::LinkMacReport) -> String {
    use tisvlay_protocol::payload::LinkMacOutcome;
    let reported = &report.reported;
    match &report.outcome {
        LinkMacOutcome::Filled => format!("mac: detected {reported} (saved)"),
        LinkMacOutcome::Matches => format!("mac: {reported} (matches the TV)"),
        LinkMacOutcome::Differs { configured } => format!(
            "mac: TV reports {reported}, configured {configured}; to use it: \
             tisvlay config {id} '{{\"mac\":\"{reported}\"}}'"
        ),
    }
}

fn is_current_pairing_attempt(progress: &payload::PairingProgress, attempt: Uuid) -> bool {
    progress.attempt == attempt
}

/// Stream a pairing attempt's progress phases to stderr until a terminal
/// one, then print the TV's UUID to stdout. Samples from other attempts
/// (earlier sessions replayed from the cache) are skipped.
///
/// Ctrl-c sends cancel-pair and goes on waiting for the terminal sample
/// the cancel causes. A cancel the daemon can't be asked ends the wait as
/// an error, and so does a second ctrl-c: a daemon that restarted holds no
/// session and will publish nothing for this attempt.
pub(crate) async fn watch_pairing(
    session: &Session,
    caller: &Caller,
    site: &str,
    id: Uuid,
    attempt: Uuid,
) -> Result<()> {
    let subscriber = session
        .declare_subscriber(keys::pairing_progress(site, &id))
        .history(HistoryConfig::default().detect_late_publishers())
        .await
        .map_err(|e| anyhow!("subscribe progress: {e}"))?;
    let mut interrupt = interrupt()?;
    let mut cancelling = false;
    loop {
        tokio::select! {
            sample = subscriber.recv_async() => {
                let Ok(sample) = sample else { bail!("progress stream closed") };
                let Ok(progress) =
                    serde_json::from_slice::<payload::PairingProgress>(&sample.payload().to_bytes())
                else {
                    continue;
                };
                if !is_current_pairing_attempt(&progress, attempt) {
                    continue;
                }
                let _ = writeln!(io::stderr(), "[{}] {}", progress.phase, progress.message);
                match progress.phase {
                    payload::PairingPhase::Complete => {
                        if let Some(report) = &progress.link_mac {
                            let _ = writeln!(io::stderr(), "{}", link_mac_line(id, report));
                        }
                        writeln!(io::stdout(), "{id}")?;
                        return Ok(());
                    }
                    payload::PairingPhase::Failed => bail!(
                        "pairing failed: {}",
                        progress.code.map_or("unknown", payload::FailureCode::as_str)
                    ),
                    payload::PairingPhase::AwaitingTv | payload::PairingPhase::AwaitingInput => {}
                }
            }
            _ = interrupt.recv() => {
                if cancelling {
                    bail!("interrupted before the daemon reported how the pairing ended");
                }
                cancelling = true;
                let _ = writeln!(io::stderr(), "cancelling…");
                match caller.call::<manager::CancelPair>(&(), &rpc::TvRef { id }).await {
                    Ok(rpc::Ack {}) => {}
                    // No session to cancel: the attempt ended a moment ago
                    // and its terminal sample is still to be read here, or
                    // the daemon restarted and none is coming.
                    Err(RpcError::Service(refusal))
                        if refusal.code == ErrorCode::PairingNotFound => {}
                    Err(error) => return Err(error).context("cancel the pairing"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn link_mac_line_names_each_outcome() {
        use tisvlay_protocol::payload::{LinkMacOutcome, LinkMacReport};
        let id = uuid::Uuid::nil();
        let report = |outcome| LinkMacReport {
            reported: "84:90:0A:63:A9:94".into(),
            outcome,
        };
        assert_eq!(
            super::link_mac_line(id, &report(LinkMacOutcome::Filled)),
            "mac: detected 84:90:0A:63:A9:94 (saved)"
        );
        assert_eq!(
            super::link_mac_line(id, &report(LinkMacOutcome::Matches)),
            "mac: 84:90:0A:63:A9:94 (matches the TV)"
        );
        assert_eq!(
            super::link_mac_line(
                id,
                &report(LinkMacOutcome::Differs {
                    configured: "64:E4:A5:6C:AB:B4".into()
                })
            ),
            format!(
                "mac: TV reports 84:90:0A:63:A9:94, configured 64:E4:A5:6C:AB:B4; \
                 to use it: tisvlay config {id} '{{\"mac\":\"84:90:0A:63:A9:94\"}}'"
            )
        );
    }

    #[test]
    fn stale_pairing_progress_is_rejected_by_attempt_id() {
        use tisvlay_protocol::payload::{PairingPhase, PairingProgress};

        let current = uuid::Uuid::new_v4();
        let stale = PairingProgress {
            attempt: uuid::Uuid::new_v4(),
            phase: PairingPhase::Complete,
            message: "paired".into(),
            code: None,
            path: None,
            link_mac: None,
        };
        let live = PairingProgress {
            attempt: current,
            ..stale.clone()
        };

        assert!(!super::is_current_pairing_attempt(&stale, current));
        assert!(super::is_current_pairing_attempt(&live, current));
    }

    #[test]
    fn pairing_config_takes_a_json_object_only() {
        let params =
            super::pairing_config(r#"{"ip":"192.0.2.4"}"#).expect("JSON params are accepted");
        assert_eq!(
            params.get("ip").and_then(serde_json::Value::as_str),
            Some("192.0.2.4")
        );
        assert!(
            format!(
                "{:#}",
                super::pairing_config("[]").expect_err("params must decode as an object")
            )
            .contains("--params must be a JSON object")
        );
    }
}

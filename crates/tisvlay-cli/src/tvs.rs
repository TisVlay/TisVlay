//! Whole-fleet views: `list` and `watch`.

use std::collections::BTreeMap;
use std::io::{self, Write};

use anyhow::{Result, anyhow};
use serde_json::Value;
use tisvlay_cli::hydrate;
use tisvlay_protocol::caller::Caller;
use tisvlay_protocol::endpoint::{tv, vendors};
use tisvlay_protocol::keys;
use uuid::Uuid;
use zenoh::Session;
use zenoh_ext::{AdvancedSubscriberBuilderExt, HistoryConfig, RecoveryConfig};

use crate::call;

/// Hydrate every TV's keys from the publisher caches and render one line
/// per TV.
pub(crate) async fn list(
    session: &Session,
    caller: &Caller,
    site: &str,
    json_out: bool,
) -> Result<()> {
    let values = hydrate(
        session,
        &keys::tv_all(site),
        crate::attributes::STATE_QUIET,
        |_| false,
    )
    .await
    .map_err(|e| anyhow!("subscribe: {e}"))?;
    let mut tvs: BTreeMap<Uuid, BTreeMap<String, Value>> = BTreeMap::new();
    for (key, value) in values {
        if let Some((id, path)) = keys::parse_tv_path(site, &key) {
            tvs.entry(id).or_default().insert(path.to_string(), value);
        }
    }
    if json_out {
        let out: serde_json::Map<String, Value> = tvs
            .into_iter()
            .map(|(id, fields)| (id.to_string(), Value::Object(fields.into_iter().collect())))
            .collect();
        writeln!(
            io::stdout(),
            "{}",
            serde_json::to_string_pretty(&Value::Object(out))?
        )?;
        return Ok(());
    }
    if tvs.is_empty() {
        writeln!(
            io::stdout(),
            "No TVs configured. Use 'tisvlay pair' to add one."
        )?;
        return Ok(());
    }
    writeln!(io::stdout(), "Configured TVs:")?;
    let mut descriptor_fields: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (id, fields) in &tvs {
        let identity = fields.get("meta/identity").cloned().unwrap_or(Value::Null);
        let name = identity["name"].as_str().unwrap_or("?");
        let vendor = identity["vendor"].as_str().unwrap_or("?");
        let status = link_status(fields.get("state/link"));
        // Automated is the plain case, and says nothing.
        let automation = match fields
            .get("meta/config")
            .and_then(|v| v["automation"].as_str())
        {
            None | Some("automated") => String::new(),
            Some(automation) => format!(" [{automation}]"),
        };
        // Backend's primary descriptor (LG: IP): the vendor schema's
        // first field names it, the redacted config carries the value.
        let descriptor = match descriptor_field(caller, vendor, &mut descriptor_fields).await {
            Some(field) => call::<tv::GetConfig>(caller, id, &())
                .await
                .ok()
                .and_then(|view| view.config.get(&field)?.as_str().map(str::to_string)),
            None => None,
        }
        .unwrap_or_else(|| "?".into());
        writeln!(
            io::stdout(),
            "  {id} - {name} ({descriptor}) [{status}] <{vendor}>{automation}"
        )?;
    }
    Ok(())
}

/// A TV's connection status for `list`: connected, connecting while a
/// dial is in flight (a first dial as much as a reconnect), or what a
/// disconnected TV is known to be waiting for, from its `state/link`
/// payload.
fn link_status(link: Option<&Value>) -> &'static str {
    let Some(link) = link else {
        return "disconnected";
    };
    if link["connected"] == true {
        return "connected";
    }
    if link["reconnecting"] == true {
        return "connecting";
    }
    match link["waiting_for"].as_str() {
        Some("device") => "waiting for its adapter",
        Some("network") => "waiting for the network",
        _ => "disconnected",
    }
}

/// The vendor schema's first field name — the backend's primary
/// descriptor, per the schema-ordering convention. Cached per vendor.
async fn descriptor_field(
    caller: &Caller,
    vendor: &str,
    cache: &mut BTreeMap<String, Option<String>>,
) -> Option<String> {
    if let Some(field) = cache.get(vendor) {
        return field.clone();
    }
    let field = call::<vendors::Schema>(caller, vendor, &())
        .await
        .ok()
        .and_then(|schema| schema.into_iter().next().map(|field| field.name));
    cache.insert(vendor.to_string(), field.clone());
    field
}

pub(crate) async fn watch(session: &Session, site: &str) -> Result<()> {
    let subscriber = session
        .declare_subscriber(keys::all(site))
        .history(HistoryConfig::default().detect_late_publishers())
        .recovery(RecoveryConfig::default().heartbeat())
        .await
        .map_err(|e| anyhow!("subscribe: {e}"))?;
    let mut interrupt = crate::pairing::interrupt()?;
    // On stderr, so stdout carries only samples.
    let _ = writeln!(
        io::stderr(),
        "watching {} (ctrl-c to stop)",
        keys::all(site)
    );
    loop {
        tokio::select! {
            sample = subscriber.recv_async() => match sample {
                Ok(sample) => {
                    let payload = sample
                        .payload()
                        .try_to_string()
                        .unwrap_or_else(|e| e.to_string().into());
                    writeln!(
                        io::stdout(),
                        "{:6} {} {}",
                        sample.kind().to_string(),
                        sample.key_expr(),
                        payload
                    )?;
                }
                Err(_) => return Ok(()),
            },
            _ = interrupt.recv() => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::link_status;

    #[test]
    fn a_disconnected_tv_says_what_it_waits_for() {
        let link = |connected, waiting_for| json!({ "connected": connected, "reconnecting": false, "supports_wake": true, "waiting_for": waiting_for });
        assert_eq!(link_status(Some(&link(true, json!(null)))), "connected");
        assert_eq!(
            link_status(Some(&link(false, json!("device")))),
            "waiting for its adapter"
        );
        assert_eq!(
            link_status(Some(&link(false, json!("network")))),
            "waiting for the network"
        );
        assert_eq!(link_status(Some(&link(false, json!(null)))), "disconnected");
        assert_eq!(link_status(None), "disconnected");
        let dialing = json!({ "connected": false, "reconnecting": true, "supports_wake": true, "waiting_for": null });
        assert_eq!(link_status(Some(&dialing)), "connecting");
    }
}

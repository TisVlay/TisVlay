//! The world's systems. Client commands run as one-shot systems before
//! the schedule ([`commands`]); the schedule then ingests backend facts,
//! pairing updates, and system events; reconciles pending connects;
//! derives link state and the automation gate; publishes changes; and
//! snapshots the store.

pub(crate) mod commands;
mod dispatch;
mod facts;
mod profiles;
mod publish;
pub(crate) mod reload;

use dispatch::*;
use facts::*;
use profiles::*;
use publish::*;

use bevy_ecs::message::MessageReader;
use bevy_ecs::prelude::*;
use bevy_ecs::system::{EntityCommands, SystemParam};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tisvlay_core::{PairingCommand, PairingState, TvState, VendorConfig};
use tisvlay_protocol::rpc::{Ack, Created, PairStarted, RePairStarted};
use tisvlay_protocol::{keys, payload};
use uuid::Uuid;

use crate::components::{
    AwaitingDependency, Clock, ConnectionHandle, DesiredInput, DeviceAvailable, DeviceNode,
    DeviceWatch, DialSeq, DispatchRetry, DispatchVerify, Effect, GoingOff, GoingOffEvent, HeldWake,
    KnownVendors, LastPersisted, LatestDial, Managed, MirrorsConnector, MonitoredInterface, Outage,
    Outbox, PairVerifying, PairingEnroll, PairingFor, PairingIndex, PairingRef, Parked,
    PendingConnect, PowerEdges, ProfileAction, ProfileBody, ProfileId, ProfileIndex, ProfileIntent,
    Reconnecting, RememberedConnector, RemoteKeysSent, RetryAt, RetryPromptly, Site, SleepPending,
    State, StreamArmed, TransportTraits, TvId, TvIndex, Unanswered, Unresponsive, VendorRef,
    WakingInPlace, dependency_absent,
};
use crate::events::{
    AckReply, AnyReply, BackendCmd, BackendEvent, DialFailureCause, InEvent, PairingUpdate,
    ProfileRecord, SleepMode, SleepRequest, StoreSnapshot, StoredMatch, SystemEvent, TvRecord,
    WakeList, WireEffect, WireError,
};

/// Dial attempts per connect request before giving up.
pub const CONNECT_MAX_ATTEMPTS: u8 = 3;

/// Backoff between failed dial attempts.
pub const CONNECT_BACKOFF: Duration = Duration::from_secs(3);

/// The widest gap a persistent retry grows to.
pub(crate) const CONNECT_BACKOFF_CAP: Duration = Duration::from_secs(60);

/// How long a wake may wait on a missing route or device before it
/// expires into a plain reconnect: long enough for a network or an
/// adapter coming up at boot or resume, short enough that a return hours
/// later doesn't power the TV on out of nowhere.
pub(crate) const WAKE_HOLD_LIMIT: Duration = Duration::from_secs(60);

/// How long a sleep the world asked for holds later ones back, should
/// logind accept it without the PC ever sleeping.
pub(crate) const SLEEP_PENDING_LIMIT: Duration = Duration::from_secs(60);

/// The wait before the next dial after `attempts` failed ones. The first
/// [`CONNECT_MAX_ATTEMPTS`] stay [`CONNECT_BACKOFF`] apart, which also
/// absorbs udev applying a new node's permissions just after it appears;
/// a persistent retry (a local-device TV whose device can't be opened)
/// then doubles the gap up to [`CONNECT_BACKOFF_CAP`].
pub(crate) fn retry_delay(attempts: u8) -> Duration {
    let doublings = attempts.saturating_sub(CONNECT_MAX_ATTEMPTS).min(5);
    CONNECT_BACKOFF
        .saturating_mul(1 << doublings)
        .min(CONNECT_BACKOFF_CAP)
}

pub(crate) fn build_schedule() -> Schedule {
    // Two chains (the all-tuples chain caps at 20 systems): ingest +
    // dispatch first, then the derive/publish tail — ordered by the
    // `.before()` bridge so publish order stays deterministic.
    let mut schedule = Schedule::default();
    schedule.add_systems(
        (
            apply_backend_events,
            apply_connector_matches,
            forget_match_under_setting,
            apply_transport_facts,
            apply_pairing_updates,
            apply_route_resolutions,
            apply_device_availability,
            handle_carrier_events,
            verify_dispatch,
            reconcile_input,
            apply_stream,
            // After every input fact and profile edit of the step, so
            // dispatch reads this step's automation verdict.
            derive_eligible,
            dispatch_system_events,
            dispatch_going_off,
            reconcile_remote_keys,
            reconcile_connections,
        )
            .chain()
            .before(derive_link_state),
    );
    schedule.add_systems(
        (
            derive_link_state,
            derive_stream_armed,
            // After the link and both flags it reads.
            derive_automation,
            publish_greeter_timeout,
            publish_wake_list,
            publish_changed::<payload::Power>,
            publish_changed::<payload::Volume>,
            publish_changed::<payload::Link>,
            publish_changed::<payload::Input>,
            publish_changed::<payload::Backlight>,
            publish_changed::<payload::Identity>,
            publish_changed::<payload::Meta>,
            publish_changed::<payload::VendorRows>,
            snapshot_store,
        )
            .chain(),
    );
    schedule
}

/// Acknowledge an rpc that answers with [`Ack`](tisvlay_protocol::rpc::Ack).
fn reply_ok(outbox: &mut Outbox, reply: Option<impl Into<AckReply>>) {
    if let Some(reply) = reply {
        outbox.0.push(Effect::Wire(reply.into().ok()));
    }
}

/// Refuse an rpc.
fn reply_err(outbox: &mut Outbox, reply: Option<impl Into<AnyReply>>, error: WireError) {
    if let Some(reply) = reply {
        outbox.0.push(Effect::Wire(reply.into().err(error)));
    }
}

/// Queue a dial with a fresh attempt budget. `PendingConnect` is the
/// single dial gate — every recovery path (enrollment, reconnect,
/// wake, carrier/route restore, config change) funnels through here.
/// A fresh request also restarts a held wake's clock.
fn redial(e: &mut EntityCommands, wake: bool) {
    e.insert(PendingConnect { attempts: 0, wake })
        .remove::<HeldWake>();
}

/// Record whose action is now in flight on the TV: a profile's failure
/// is for the TV's automation to say, a person's isn't.
fn note_origin(e: &mut EntityCommands, from_profile: bool) {
    if from_profile {
        e.insert(ProfileIntent);
    } else {
        e.remove::<ProfileIntent>();
    }
}

/// The action in flight didn't take effect: the TV's automation says so if
/// a profile sent it.
fn action_failed(e: &mut EntityCommands) {
    e.queue(|mut e: EntityWorldMut| {
        if e.contains::<ProfileIntent>() {
            e.insert(Unresponsive);
        }
    });
}

/// An action took effect on the TV, whoever sent it: the TV does as it's
/// told again.
fn action_took(e: &mut EntityCommands) {
    e.remove::<Unresponsive>();
}

/// How a wake ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeEnd {
    /// The TV came on, or at least didn't report an off state.
    Landed,
    /// The TV answered and didn't do it: it still reports off, or it
    /// turned the wake's dial down.
    StayedOff,
    /// Nothing answered: the dial never got a link, or the wake waited
    /// on its network or device until it expired.
    Unanswered,
}

/// Conclude a wake. One that landed took effect, and one the TV answered
/// without waking is a failed action, for its automation to say if a
/// profile sent it. One nothing answered is neither: the TV can't be
/// reached, which the outage, the missing dependency or [`Unanswered`]
/// says, and what was last known of it, that it answered and didn't
/// comply, no longer holds.
fn wake_ended(e: &mut EntityCommands, end: WakeEnd) {
    match end {
        WakeEnd::Landed => action_took(e),
        WakeEnd::StayedOff => action_failed(e),
        WakeEnd::Unanswered => {
            e.remove::<Unresponsive>();
        }
    }
}

/// Redial a driven TV whose vendor config just changed. Clearing
/// `Reconnecting` supersedes a dial still in flight on the old config:
/// the new dial spawns now and becomes the TV's `LatestDial`, so the old
/// one's outcome is dropped on arrival instead of connecting the TV on
/// the config it no longer has.
fn redial_on_new_config(e: &mut EntityCommands) {
    e.remove::<(ConnectionHandle, RetryAt, Reconnecting)>();
    redial(e, false);
}

/// Drop a screen-on intent riding a wake that won't happen: re-asserted
/// over the reconnect, it would turn on the TV the wake no longer will
/// (outright, where the screen is emulated as power). A screen-off latch
/// stays: it agrees with what's left.
fn drop_screen_on_intent(e: &mut EntityCommands) {
    e.queue(|mut e: EntityWorldMut| {
        if e.get::<DispatchVerify>().is_some_and(|v| v.target_on) {
            e.remove::<DispatchVerify>();
        }
    });
}

/// A newer off intent cancels a wake nothing has been sent for: a held
/// wake (a pending wake dial that isn't in flight), and a power-on owed
/// behind a plain dial in flight. The TV still connects, as a plain
/// connect, which never powers it on. The wake's input restore goes with
/// it: the reconnect may land hours later, on a TV someone is watching. A
/// held wake reports failed, so a client following what it announced
/// stops waiting. An owed power-on announced nothing and ends silently,
/// and the dial in flight becomes the first attempt of the plain budget.
/// A wake already dialing is left to finish: its outcome is already on
/// its way.
fn cancel_held_wake(commands: &mut Commands, entity: Entity) {
    commands.entity(entity).queue(|mut e: EntityWorldMut| {
        let dialing = e.contains::<Reconnecting>();
        if dialing && e.get::<LatestDial>().is_none_or(|dial| dial.wake) {
            return;
        }
        let Some(mut pending) = e.get_mut::<PendingConnect>() else {
            return;
        };
        if !pending.wake {
            return;
        }
        pending.wake = false;
        if dialing {
            pending.attempts = pending.attempts.max(1);
        }
        e.remove::<(HeldWake, DesiredInput)>();
        if e.get::<DispatchVerify>().is_some_and(|v| v.target_on) {
            e.remove::<DispatchVerify>();
        }
        let Some(tv) = e.get::<TvId>().map(|id| id.0) else {
            return;
        };
        if dialing {
            tracing::info!(%tv, "an off intent cancelled the power-on asked for during the dial");
            return;
        }
        tracing::info!(%tv, "an off intent cancelled a held wake");
        e.world_scope(|world| {
            let site = Site(world.resource::<Site>().0.clone());
            publish_power_phase(
                &mut world.resource_mut::<Outbox>(),
                &site,
                &tv,
                payload::PowerPhase::Failed,
            );
        });
    });
}

/// Spawn a TV entity from its store row. Every TV dials — managed
/// gates automation (profile actions), not connectivity, so state
/// stays live and manual control keeps working on unmanaged TVs.
///
/// Emits `Effect::Facts` so the reactor evaluates the connector-derived
/// statics (wake support, primary descriptor, display rows) at
/// enrollment — a deferred-dial (routeless) TV still publishes them
/// without waiting for its first dial spawn. A record's connector match
/// goes to the desktop probe as `Effect::StoredMatch`. Returns the new entity: the
/// index only learns it when `Commands` flush.
fn spawn_tv(commands: &mut Commands, outbox: &mut Outbox, record: &TvRecord) -> Entity {
    outbox.0.push(Effect::Facts {
        tv: record.id,
        vendor: record.vendor.clone(),
        config: record.config.clone(),
    });
    // The match the probe made for this TV on an earlier run is in effect
    // from here, before the probe's first pass. The setting wins over a
    // record that holds both.
    let matched = record
        .matched_connector
        .as_ref()
        .filter(|_| record.display_connector.is_none())
        .filter(|name| {
            let usable = crate::is_display_connector(name);
            if !usable {
                tracing::warn!(tv = %record.id, matched_connector = %name, "ignoring a stored connector match that can't name a connector");
            }
            usable
        });
    if let Some(connector) = matched {
        outbox.0.push(Effect::StoredMatch(StoredMatch {
            tv: record.id,
            connector: Some(connector.clone()),
        }));
    }
    let mut identity = payload::Identity::new(record.name.clone(), record.vendor.clone());
    identity.connector = matched.cloned();
    let mut entity = commands.spawn((
        TvId(record.id),
        VendorRef {
            vendor: record.vendor.clone(),
            config: record.config.clone(),
        },
        State(identity),
        State(payload::Meta {
            managed: record.managed,
            system_profile: record.system_profile,
            primary_input: record.primary_input.clone(),
            display_connector: record.display_connector.clone(),
            // Read-only projection of the resolved profile policy;
            // derive_eligible overwrites it every frame.
            automate_when: tisvlay_core::AutomateWhen::Always,
            // derive_eligible refines this once input state exists.
            eligible: record.managed,
            // derive_stream_armed sets this once a mirror update lands.
            stream_armed: false,
            // derive_automation overwrites it every step.
            automation: if record.managed {
                payload::Automation::Automated
            } else {
                payload::Automation::Unmanaged
            },
        }),
        State(payload::Link {
            connected: false,
            reconnecting: false,
            supports_wake: false,
            waiting_for: None,
        }),
        // Filled by the reactor's enrollment-time facts (Effect::Facts
        // above); present from spawn so publish_changed has a component
        // to watch.
        State(payload::VendorRows::default()),
    ));
    redial(&mut entity, false);
    if record.managed {
        entity.insert(Managed);
    }
    if let Some(connector) = matched {
        entity.insert((
            MirrorsConnector(connector.clone()),
            RememberedConnector(connector.clone()),
        ));
    }
    entity.id()
}

/// Put a connector match into effect for a TV, or end it (`None`): its
/// identity's connector and the scope of its DPMS events. `remembered`
/// keeps the match for the TV's record.
fn set_connector_match(
    entity: &mut EntityCommands,
    identity: &mut Mut<State<payload::Identity>>,
    connector: Option<&str>,
    remembered: bool,
) {
    if identity.connector.as_deref() != connector {
        identity.connector = connector.map(str::to_string);
    }
    match connector {
        Some(connector) => {
            entity.insert(MirrorsConnector(connector.to_string()));
            if remembered {
                entity.insert(RememberedConnector(connector.to_string()));
            } else {
                entity.remove::<RememberedConnector>();
            }
        }
        None => {
            entity.remove::<(MirrorsConnector, RememberedConnector)>();
        }
    }
}

/// Pairing-session state shared by the command and update handlers.
#[derive(SystemParam)]
pub(crate) struct PairingParams<'w, 's> {
    index: Res<'w, PairingIndex>,
    refs: Query<'w, 's, &'static mut PairingRef>,
}

type TvQuery<'a> = (
    Option<&'a ConnectionHandle>,
    Has<PendingConnect>,
    Option<&'a State<payload::Link>>,
    Option<&'a VendorRef>,
    Option<&'a State<payload::Meta>>,
);

/// The settings handler's slice of `TvQuery` — it must not read
/// `VendorRef` here (it writes it through `SettingsWrites`, and bevy
/// rejects the aliasing).
type LinkQuery<'a> = (
    Option<&'a ConnectionHandle>,
    Has<PendingConnect>,
    Option<&'a TransportTraits>,
    Option<&'a State<payload::Link>>,
    Option<&'a DispatchRetry>,
    Option<&'a State<payload::Power>>,
);

/// Per-TV settings writes, bundled to keep system signatures within reason.
#[derive(SystemParam)]
pub(crate) struct SettingsWrites<'w, 's> {
    identity: Query<'w, 's, &'static mut State<payload::Identity>>,
    meta: Query<'w, 's, &'static mut State<payload::Meta>>,
    vendor: Query<'w, 's, &'static mut VendorRef>,
}

/// Re-derive a TV's config-derived facts (wake support, transport traits,
/// display rows) after its vendor config changed, without waiting for a
/// dial: a MAC that just arrived is exactly what lights the wake path up.
fn push_config_facts(outbox: &mut Outbox, tv: Uuid, vendor: &VendorRef) {
    outbox.0.push(Effect::Facts {
        tv,
        vendor: vendor.vendor.clone(),
        config: vendor.config.clone(),
    });
}

/// Reconcile the device-reported link MAC with the vendor config: fill
/// `mac` when it's unset (absent, or blank after trimming), and otherwise
/// compare — never overwrite a configured value. `wake_id`, the generic
/// alias the CLI may have written for the same field, is the configured
/// value when present, and a fill never adds `mac` beside it (a second
/// spelling would collide on parse). `None` when there's nothing to say:
/// a blank alias left alone.
fn reconcile_link_mac(
    config: &mut VendorConfig,
    reported: tisvlay_core::MacAddress,
) -> Option<payload::LinkMacOutcome> {
    let alias = config.get("wake_id").is_some();
    let configured = match config
        .get(tisvlay_core::MAC_CONFIG_KEY)
        .or_else(|| config.get("wake_id"))
    {
        None => None,
        Some(toml::Value::String(value)) => {
            Some(value.trim().to_string()).filter(|v| !v.is_empty())
        }
        Some(other) => Some(other.to_string()),
    };
    match configured {
        None if alias => None,
        None => {
            config.insert(tisvlay_core::MAC_CONFIG_KEY, reported.to_string());
            Some(payload::LinkMacOutcome::Filled)
        }
        Some(configured) if tisvlay_core::MacAddress::parse(&configured).ok() == Some(reported) => {
            Some(payload::LinkMacOutcome::Matches)
        }
        Some(configured) => Some(payload::LinkMacOutcome::Differs { configured }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tisvlay_core::{EventAction, SessionAction};

    fn config(entries: &[(&str, toml::Value)]) -> VendorConfig {
        let mut config = VendorConfig::new();
        for (key, value) in entries {
            config.insert(*key, value.clone());
        }
        config
    }

    fn mac_of(config: &VendorConfig) -> Option<&str> {
        config
            .get(tisvlay_core::MAC_CONFIG_KEY)
            .and_then(toml::Value::as_str)
    }

    #[test]
    fn reconcile_link_mac_fills_absent_and_blank_in_canonical_form() {
        let reported = tisvlay_core::MacAddress::parse("84-90-0a-63-a9-94").unwrap();
        for unset in [
            config(&[]),
            config(&[("mac", toml::Value::String(String::new()))]),
            config(&[("mac", toml::Value::String("  ".into()))]),
        ] {
            let mut cfg = unset;
            assert_eq!(
                reconcile_link_mac(&mut cfg, reported),
                Some(payload::LinkMacOutcome::Filled)
            );
            assert_eq!(mac_of(&cfg), Some("84:90:0A:63:A9:94"));
        }
    }

    #[test]
    fn reconcile_link_mac_compares_and_never_overwrites() {
        use payload::LinkMacOutcome::{Differs, Matches};
        let reported = tisvlay_core::MacAddress::parse("84:90:0A:63:A9:94").unwrap();
        let mut typed = config(&[("mac", toml::Value::String("64:E4:A5:6C:AB:B4".into()))]);
        assert_eq!(
            reconcile_link_mac(&mut typed, reported),
            Some(Differs {
                configured: "64:E4:A5:6C:AB:B4".into()
            })
        );
        assert_eq!(mac_of(&typed), Some("64:E4:A5:6C:AB:B4"));
        // Same MAC, different spelling: a match, not a mismatch.
        let mut same = config(&[("mac", toml::Value::String("84-90-0a-63-a9-94".into()))]);
        assert_eq!(reconcile_link_mac(&mut same, reported), Some(Matches));
        // The CLI's generic alias is the configured value; a fill never adds
        // `mac` beside it (the vendor's parse would see a duplicate).
        let mut alias = config(&[("wake_id", toml::Value::String("84:90:0a:63:a9:94".into()))]);
        assert_eq!(reconcile_link_mac(&mut alias, reported), Some(Matches));
        assert_eq!(mac_of(&alias), None);
        let mut blank_alias = config(&[("wake_id", toml::Value::String(String::new()))]);
        assert_eq!(reconcile_link_mac(&mut blank_alias, reported), None);
        assert_eq!(mac_of(&blank_alias), None);
    }

    /// `session_action` threads the resolved action's `while_streaming`
    /// gate (and `restore_input`) alongside the mapped `ProfileAction`.
    /// The bare form is suppressed while armed; a table with
    /// `while_streaming = true` fires.
    #[test]
    fn session_action_carries_the_while_streaming_gate() {
        // A bare action: gated (gate implicitly false, suppress-by-
        // default), no restore.
        assert_eq!(
            session_action(EventAction::from(SessionAction::ScreenOn)),
            Some((ProfileAction::ScreenOn, false, false))
        );
        // A table with `while_streaming = true` carries the fire-while-armed
        // gate through, alongside the restore modifier.
        assert_eq!(
            session_action(EventAction::With {
                action: SessionAction::PowerOn,
                restore_input: true,
                while_streaming: true,
            }),
            Some((ProfileAction::PowerOn, true, true))
        );
        // `none` has no dispatchable action regardless of the gate.
        assert_eq!(session_action(EventAction::from(SessionAction::None)), None);
    }

    #[test]
    fn retry_delay_holds_the_budget_then_doubles_to_the_cap() {
        let secs: Vec<u64> = (1..=10).map(|n| retry_delay(n).as_secs()).collect();
        assert_eq!(secs, [3, 3, 3, 6, 12, 24, 48, 60, 60, 60]);
        assert_eq!(retry_delay(u8::MAX), CONNECT_BACKOFF_CAP);
        assert_eq!(retry_delay(0), CONNECT_BACKOFF);
    }
}

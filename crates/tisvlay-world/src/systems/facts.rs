//! Fact ingest: backend events, pairing progress, transport facts, carrier and route changes, connector matches, the stream mirror, and connection reconciliation.

use super::*;
use tisvlay_protocol::payload::StatePayload as _;

/// Write a payload component through change detection, inserting on
/// first sight — `set_if_neq` gates the publish either way.
pub(super) fn upsert_payload<T: payload::StatePayload>(
    commands: &mut Commands,
    query: &mut Query<&mut State<T>>,
    entity: Entity,
    value: T,
) {
    match query.get_mut(entity) {
        Ok(mut current) => {
            current.set_if_neq(State(value));
        }
        Err(_) => {
            commands.entity(entity).insert(State(value));
        }
    }
}

/// Random-access writes into per-TV state components, bundled to keep
/// system signatures within reason.
#[derive(SystemParam)]
pub(super) struct StateWrites<'w, 's> {
    power: Query<'w, 's, &'static mut State<payload::Power>>,
    volume: Query<'w, 's, &'static mut State<payload::Volume>>,
    input: Query<'w, 's, &'static mut State<payload::Input>>,
    backlight: Query<'w, 's, &'static mut State<payload::Backlight>>,
    identity: Query<'w, 's, &'static mut State<payload::Identity>>,
    pending: Query<'w, 's, &'static PendingConnect>,
    verify: Query<'w, 's, &'static mut DispatchVerify>,
    monitored: Query<'w, 's, &'static MonitoredInterface>,
    device: Query<'w, 's, &'static DeviceAvailable>,
    traits: Query<'w, 's, &'static TransportTraits>,
    link: Query<'w, 's, &'static State<payload::Link>>,
    promptly: Query<'w, 's, (), With<RetryPromptly>>,
    in_outage: Query<'w, 's, (), With<Outage>>,
    parked: Query<'w, 's, (), With<Parked>>,
    live: Query<'w, 's, (), With<ConnectionHandle>>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "a bevy system: its parameters are its declared data access; the groups other systems share are already SystemParam structs"
)]
pub(super) fn apply_backend_events(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    index: Res<TvIndex>,
    clock: Res<Clock>,
    site: Res<Site>,
    mut outbox: ResMut<Outbox>,
    verifying: Query<&PairVerifying>,
    latest: Query<&LatestDial>,
    mut vendors: Query<&mut VendorRef>,
    mut writes: StateWrites,
    mut edges: ResMut<PowerEdges>,
    mut going_off: ResMut<GoingOff>,
) {
    // TVs this run rolled back: the index keeps them until `Commands`
    // flush, but later events of the batch must not touch them.
    let mut rolled_back = HashSet::new();
    // What earlier events of this run did to a TV's dial, for a
    // `Disconnected` later in it: the components still read as they were
    // before the batch. `rearmed` holds the TVs whose lost power-on became
    // a wake dial, `connected_now` those whose dial just connected.
    let mut rearmed = HashSet::new();
    let mut connected_now = HashSet::new();
    for msg in reader.read() {
        // The PC woke: restart every power-off expectation's window, since
        // the world's clock stood still while it slept and a report the TV
        // sent before the sleep may only be read now.
        if let InEvent::System {
            event: SystemEvent::Resume,
            ..
        } = msg
        {
            edges.0.values_mut().for_each(|edge| edge.rearm(clock.0));
            continue;
        }
        let InEvent::Backend { tv, dial, event } = msg else {
            continue;
        };
        // Rpc replies route by reply id, not by TV or dial: answered even
        // for a TV removed or a dial superseded meanwhile, since dropping
        // one would hang its caller.
        if let BackendEvent::CommandDone { reply, result } = event {
            match result {
                Ok(()) => {
                    // The TV did as it was told: whatever a profile's
                    // last action left, it answers again.
                    if let Some(entity) = index.get(tv) {
                        action_took(&mut commands.entity(entity));
                    }
                    reply_ok(&mut outbox, Some(*reply));
                }
                Err(message) => reply_err(
                    &mut outbox,
                    Some(*reply),
                    WireError::command_failed(message.clone()),
                ),
            }
            continue;
        }
        let Some(entity) = index.get(tv).filter(|_| !rolled_back.contains(tv)) else {
            // The boring resolution of remove-during-in-flight: a late
            // event for a despawned TV simply has nowhere to land.
            tracing::debug!(%tv, ?event, "backend event for unknown TV dropped");
            continue;
        };
        // A superseded dial (one a re-pair overtook) has no say: its
        // outcome can't settle a verification, and its task's trailing
        // pushes can't touch the live link.
        let Some(spawned) = latest.get(entity).ok().filter(|l| l.id == *dial) else {
            tracing::debug!(%tv, dial, ?event, "event from a superseded dial dropped");
            continue;
        };
        // A power-on that found this TV's plain dial in flight asked for a
        // wake that dial didn't carry: it is still owed when the dial ends.
        let owed_wake = !spawned.wake && writes.pending.get(entity).is_ok_and(|p| p.wake);
        match event {
            BackendEvent::Connected {
                cmd_tx,
                state,
                brand,
                hardware,
                capabilities,
                retry,
                link_mac,
            } => {
                tracing::debug!(%tv, "connected event applying");
                connected_now.insert(*tv);
                let wake_dial = spawned.wake;
                let attempts = writes.pending.get(entity).map_or(0, |p| p.attempts);
                if writes.in_outage.get(entity).is_ok() {
                    tracing::info!(%tv, attempts, "link back after an outage");
                } else if attempts > 1 {
                    tracing::info!(%tv, attempts, "connected after failed attempts");
                }
                commands
                    .entity(entity)
                    .insert((
                        ConnectionHandle {
                            cmd_tx: cmd_tx.clone(),
                        },
                        DispatchRetry(*retry),
                        RemoteKeysSent(false),
                    ))
                    .remove::<(
                        Reconnecting,
                        PendingConnect,
                        RetryAt,
                        RetryPromptly,
                        Outage,
                        Parked,
                        Unanswered,
                    )>();
                apply_state(&mut commands, entity, state, &mut writes);
                edges.0.entry(*tv).or_default().connected(state.power_state);
                if let Ok(mut identity) = writes.identity.get_mut(entity) {
                    let mut enriched = identity.0.clone();
                    enriched.brand = brand.clone().or(enriched.brand);
                    if let Some(hw) = hardware {
                        enriched.make = hw.manufacturer.clone().filter(|s| !s.is_empty());
                        enriched.model = hw.model.clone().filter(|s| !s.is_empty());
                        enriched.serial = hw.serial.clone();
                    }
                    if !capabilities.is_empty() {
                        enriched.capabilities = capabilities.clone();
                    }
                    // A blank friendly name defaults from
                    // the device's own model (CEC reads it as the TV's
                    // OSD name) — the manual-entry path's fallback.
                    if enriched.name.is_empty()
                        && let Some(model) = &enriched.model
                    {
                        enriched.name = model.clone();
                    }
                    identity.set_if_neq(State(enriched));
                }
                // A freshly paired TV completes its pairing here — the
                // terminal is gated on the first real connection, so
                // `complete` never precedes a usable TV, and only a
                // verified TV reaches the store.
                if let Ok(pair) = verifying.get(entity) {
                    commands.entity(entity).remove::<PairVerifying>();
                    // The device-reported link MAC fills a missing one (the
                    // facts refresh makes the TV wakeable right away) or is
                    // compared against the configured one; the terminal
                    // carries the outcome for clients to render.
                    let report = (*link_mac).and_then(|mac| {
                        let mut vendor = vendors.get_mut(entity).ok()?;
                        let outcome = reconcile_link_mac(&mut vendor.config, mac)?;
                        if outcome == payload::LinkMacOutcome::Filled {
                            tracing::info!(%tv, %mac, "MAC filled from the device");
                            push_config_facts(&mut outbox, *tv, &vendor);
                        }
                        Some(payload::LinkMacReport {
                            reported: mac.to_string(),
                            outcome,
                        })
                    });
                    publish_pairing_progress(
                        &mut outbox,
                        &site,
                        tv,
                        &payload::PairingProgress {
                            attempt: pair.attempt,
                            phase: payload::PairingPhase::Complete,
                            message: "Paired and connected".into(),
                            code: None,
                            path: None,
                            link_mac: report,
                        },
                    );
                }
                if wake_dial {
                    // The backend's wake tried within its window and handed
                    // over the link either way: the connect snapshot says
                    // whether the TV acted on it. A refused wake keeps the
                    // link (the TV is reachable, just off) and drops the
                    // input restore, which would only nag an off TV.
                    if wake_failed(state.power_state) {
                        tracing::info!(%tv, power = ?state.power_state, "the TV didn't act on the wake");
                        let mut e = commands.entity(entity);
                        e.remove::<DesiredInput>();
                        wake_ended(&mut e, WakeEnd::StayedOff);
                        publish_power_phase(&mut outbox, &site, tv, payload::PowerPhase::Failed);
                    } else {
                        wake_ended(&mut commands.entity(entity), WakeEnd::Landed);
                        publish_power_phase(&mut outbox, &site, tv, payload::PowerPhase::Connected);
                    }
                }
                // The owed wake runs over the fresh link, as a power-on
                // finding it live would: in place on a standby-reachable
                // bus, so its device isn't opened a second time, and as a
                // wake dial for a network TV that isn't awake.
                if owed_wake {
                    let handle = ConnectionHandle {
                        cmd_tx: cmd_tx.clone(),
                    };
                    let power = State(payload::Power::from(&**state));
                    let route = power_on_over_link(
                        &mut commands,
                        entity,
                        *tv,
                        &handle,
                        writes.traits.get(entity).ok(),
                        writes.link.get(entity).is_ok_and(|l| l.supports_wake),
                        Some(&power),
                    );
                    match route {
                        Ok(OverLink::InPlace) => {
                            tracing::info!(%tv, "the power-on asked for during the dial runs in place");
                        }
                        Ok(OverLink::WakeDial) => {
                            // The link is given up for the dial, which
                            // carries the screen intent from here: nothing
                            // re-asserts over this one, and its task's
                            // parting `Disconnected` finds a dial pending.
                            tracing::info!(%tv, power = ?state.power_state, "the power-on asked for during the dial redials as a wake");
                            rearmed.insert(*tv);
                            continue;
                        }
                        // Already on, as asked.
                        Ok(OverLink::AlreadyOn) => action_took(&mut commands.entity(entity)),
                        Err(error) => {
                            // The link closed already, or the TV can no
                            // longer be woken: the wake ends here, reported.
                            tracing::info!(%tv, error = %error.message, "the power-on asked for during the dial can't run");
                            let mut e = commands.entity(entity);
                            e.remove::<DesiredInput>();
                            drop_screen_on_intent(&mut e);
                            action_failed(&mut e);
                            publish_power_phase(
                                &mut outbox,
                                &site,
                                tv,
                                payload::PowerPhase::Failed,
                            );
                        }
                    }
                }
                // A screen intent that survived the dial (elevation or
                // wake escalation) re-asserts over the fresh link:
                // satisfied by the connect snapshot → done; otherwise
                // re-send and restart the verify clock. `escalated`
                // carries over, so a TV that keeps ACKing dark gets
                // exactly one wake escalation per dispatch.
                if let Ok(mut verify) = writes.verify.get_mut(entity) {
                    if state.is_screen_on == verify.target_on {
                        commands.entity(entity).remove::<DispatchVerify>();
                    } else {
                        let _ = cmd_tx.send(if verify.target_on {
                            BackendCmd::ScreenOn
                        } else {
                            BackendCmd::ScreenOff
                        });
                        verify.attempts = 1;
                        verify.verify_at = clock.0 + retry.verify_delay;
                    }
                }
            }
            BackendEvent::State(state) => {
                apply_state(&mut commands, entity, state, &mut writes);
                let edge = edges.0.entry(*tv).or_default();
                if edge.report(state.power_state, clock.0, WAKE_HOLD_LIMIT) {
                    tracing::info!(%tv, "TV powered off by itself");
                    going_off.0.push((*tv, GoingOffEvent::TvPowerOff));
                    outbox.0.push(Effect::Wire(WireEffect::Publish {
                        key: keys::tv_power_off(&site.0),
                        payload: json!(payload::TvPowerOff { tv: *tv }),
                    }));
                }
            }
            BackendEvent::SendingOff { blank } => {
                edges.0.entry(*tv).or_default().sending_off(clock.0, *blank);
            }
            BackendEvent::RemotePower => {
                tracing::info!(%tv, "the TV's remote powered the PC off");
                going_off.0.push((*tv, GoingOffEvent::RemotePower));
                outbox.0.push(Effect::Wire(WireEffect::Publish {
                    key: keys::remote_power(&site.0),
                    payload: json!(payload::RemotePower { tv: *tv }),
                }));
            }
            BackendEvent::Disconnected { after_power_off } => {
                // A dial that connected earlier in this run is spent, and
                // its link is the one that dropped.
                let fresh = connected_now.remove(tv);
                let pending =
                    rearmed.contains(tv) || (!fresh && writes.pending.get(entity).is_ok());
                let local = writes.traits.get(entity).is_ok_and(|t| t.0.local_device);
                // A parked connection was taken down here, not lost, and one
                // with no handle left was already replaced.
                let lost = fresh
                    || (writes.live.get(entity).is_ok() && writes.parked.get(entity).is_err());
                let last = writes.power.get(entity).ok().map(|p| p.0.state);
                let mut e = commands.entity(entity);
                e.remove::<ConnectionHandle>();
                // The wake escalation tears the handle down itself; the
                // task's parting Disconnected must not kill the intent
                // riding the pending dial.
                if !pending {
                    e.remove::<DispatchVerify>();
                }
                // The daemon turned this TV off: whatever marked it as
                // behind an outage (a park that raced the power-off) no
                // longer holds.
                if *after_power_off {
                    e.remove::<Outage>();
                }
                // A local-device connection doesn't go down because the TV
                // slept (the bus survives standby), so a drop means the
                // device went or blinked: redial after one backoff, and
                // let the dial gate wait if the watcher reports it gone.
                // This also covers a remove-and-add too quick for the
                // watcher to see as a change.
                if !pending && local {
                    tracing::info!(%tv, "local-device connection dropped, redialing");
                    redial(&mut e, false);
                    e.insert(RetryAt(clock.0 + CONNECT_BACKOFF));
                } else if !pending && !local && lost {
                    // A network TV closes its link when it goes to standby,
                    // and says so first; the daemon's own power-off closes
                    // it from this side. Any other drop is the network's,
                    // with the TV as on as it was: redial at once, and
                    // until it answers.
                    if *after_power_off || last.is_some_and(announces_standby) {
                        tracing::info!(%tv, ?last, after_power_off, "network connection closed with the TV going off; staying down");
                    } else {
                        tracing::info!(%tv, ?last, "network connection dropped with no standby announced, redialing until it is back");
                        // Nothing rides the outage: an input restore still
                        // pending would switch the TV whenever it ends.
                        e.insert(Outage).remove::<DesiredInput>();
                        redial(&mut e, false);
                    }
                }
            }
            BackendEvent::PowerOnLost => {
                // Re-arm it as the power-on a disconnected TV gets: a wake
                // dial, held while the device or route is missing,
                // cancelled by a later off, and reported on
                // `progress/power`. The task's `Disconnected` follows and
                // finds the dial pending, so it leaves the intent alone:
                // through `rearmed` when it lands in this same run.
                let mut e = commands.entity(entity);
                e.remove::<WakingInPlace>();
                if writes.link.get(entity).is_ok_and(|l| l.supports_wake) {
                    tracing::info!(%tv, "power-on lost to a closing link, re-armed as a wake");
                    e.remove::<(ConnectionHandle, RetryAt)>();
                    redial(&mut e, true);
                    rearmed.insert(*tv);
                }
            }
            BackendEvent::PowerOnDone { abandoned, power } => {
                // The in-place wake's verdict, from the state the task's
                // refresh read (none when it couldn't: then the TV
                // couldn't say, and only a positive off report fails a
                // wake). A success publishes nothing, so a CEC screen-on
                // (power emulated) doesn't announce itself, and neither
                // does an abandoned wake: the off that interrupted it is
                // what was asked for last. A failed or abandoned wake
                // drops the intents that would otherwise act on an off
                // TV: a riding screen-on would escalate into another
                // in-place wake.
                let mut e = commands.entity(entity);
                e.remove::<WakingInPlace>();
                let failed = power.is_some_and(wake_failed);
                if failed {
                    tracing::info!(%tv, "the in-place wake didn't land");
                    wake_ended(&mut e, WakeEnd::StayedOff);
                    publish_power_phase(&mut outbox, &site, tv, payload::PowerPhase::Failed);
                } else if *abandoned {
                    tracing::info!(%tv, "an off interrupted the in-place wake");
                } else {
                    wake_ended(&mut e, WakeEnd::Landed);
                }
                if failed || *abandoned {
                    drop_screen_on_intent(&mut e);
                    e.remove::<DesiredInput>();
                }
            }
            BackendEvent::ConnectFailed { reason } => {
                // A freshly paired TV fails its pairing on the first
                // dial failure — no retries: the terminal
                // carries the typed dial reason (permission code +
                // node path), and a fresh enrollment rolls back so
                // nothing unusable persists. Re-pairs keep the TV.
                if let Ok(pair) = verifying.get(entity) {
                    publish_pairing_progress(
                        &mut outbox,
                        &site,
                        tv,
                        &payload::PairingProgress {
                            attempt: pair.attempt,
                            phase: payload::PairingPhase::Failed,
                            message: reason.message.clone(),
                            code: Some(
                                reason
                                    .code
                                    .unwrap_or(payload::FailureCode::PairingConnectionFailed),
                            ),
                            path: reason.path.clone(),
                            link_mac: None,
                        },
                    );
                    if pair.rollback {
                        // Despawning deletes its keys and releases its
                        // route (`TvId`'s hooks).
                        commands.entity(entity).despawn();
                        rolled_back.insert(*tv);
                        continue;
                    }
                    commands.entity(entity).remove::<PairVerifying>();
                }
                // Attempts count only dials whose dependency was there: a
                // failure whose route or device node is gone was never an
                // attempt — return it (the deferral in reconcile resets
                // the budget), but keep the backoff so a flapping
                // dependency settles to one dial per period instead of a
                // spawn loop. No connect-failed event either: the network
                // or the host, not the TV, refused this one.
                if writes.pending.get(entity).is_ok()
                    && dependency_absent(
                        writes.monitored.get(entity).ok(),
                        writes.device.get(entity).ok(),
                    )
                {
                    tracing::debug!(%tv, "dial failed with its dependency absent; attempt returned");
                    commands
                        .entity(entity)
                        .remove::<Reconnecting>()
                        .insert(RetryAt(clock.0 + CONNECT_BACKOFF));
                    continue;
                }
                // The owed wake has a budget of its own, and this plain
                // dial was none of it: the wake dials now, with no backoff
                // and no failure reported for a dial it replaced.
                if owed_wake {
                    tracing::debug!(%tv, error = %reason.message, "a plain dial failed with a power-on waiting on it; dialing the wake");
                    commands
                        .entity(entity)
                        .remove::<(Reconnecting, RetryPromptly)>();
                    continue;
                }
                let (attempts, wake_dial) = writes
                    .pending
                    .get(entity)
                    .map(|p| (p.attempts, p.wake))
                    .unwrap_or((0, false));
                // A local-device TV whose device can't be opened keeps
                // retrying past its budget: a busy adapter frees up, and
                // udev's permissions land. A TV that doesn't answer through
                // a working device keeps the budget, as a network TV does.
                // So does a network TV nothing answers for: one whose link
                // dropped with no standby announced, and one that has now
                // spent a whole budget unanswered, which may be just as on
                // behind the same outage. A dial the TV answered and turned
                // down isn't an outage: it ends one under way, since asking
                // again changes nothing (and an LG asked with a key it has
                // forgotten prompts for pairing each time).
                let local = writes.traits.get(entity).is_ok_and(|t| t.0.local_device);
                let was_in_outage = writes.in_outage.get(entity).is_ok();
                let no_answer = reason.cause == DialFailureCause::NoAnswer;
                let (enters_outage, ends_outage) =
                    outage_change(no_answer, attempts, local, was_in_outage);
                // A dial the TV turned down is an answer, on any attempt.
                let refused = reason.cause == DialFailureCause::Refused;
                if refused {
                    commands.entity(entity).remove::<Unanswered>();
                }
                if enters_outage {
                    tracing::info!(%tv, attempts, "no answer within the dial budget; redialing until the TV is back");
                    // Nothing is held through an outage: a screen request
                    // latched behind the budgeted dials goes with them.
                    commands
                        .entity(entity)
                        .insert(Outage)
                        .remove::<(DispatchVerify, DesiredInput)>();
                } else if ends_outage {
                    tracing::warn!(%tv, error = %reason.message, "the TV answered the redial and turned it down; no longer redialing");
                    commands.entity(entity).remove::<Outage>();
                }
                let persistent = match reason.cause {
                    DialFailureCause::Device => local,
                    DialFailureCause::NoAnswer => enters_outage || was_in_outage,
                    DialFailureCause::Refused => false,
                };
                if attempts == 1 {
                    tracing::warn!(%tv, error = %reason.message, "dial failed");
                } else {
                    tracing::debug!(%tv, attempts, error = %reason.message, "dial failed again");
                }
                let mut e = commands.entity(entity);
                e.remove::<Reconnecting>();
                if writes.promptly.get(entity).is_ok() {
                    // The device came back while this dial was in flight:
                    // start over now rather than wait out the backoff.
                    e.remove::<RetryPromptly>();
                    redial(&mut e, wake_dial);
                } else if attempts < CONNECT_MAX_ATTEMPTS {
                    e.insert(RetryAt(clock.0 + retry_delay(attempts)));
                } else if persistent {
                    // A wake keeps its budget: it ends here, reported, and
                    // the TV goes on as a plain reconnect, which never powers
                    // it on.
                    if wake_dial {
                        wake_ended(&mut e, WakeEnd::Unanswered);
                        publish_power_phase(&mut outbox, &site, tv, payload::PowerPhase::Failed);
                        e.insert(PendingConnect {
                            attempts,
                            wake: false,
                        });
                        drop_screen_on_intent(&mut e);
                        if !local {
                            // The wake's input restore would otherwise
                            // switch the TV whenever the outage ends.
                            e.remove::<DesiredInput>();
                        }
                    }
                    // The outage says a network TV can't be reached; a
                    // device that can't be opened has only this to say it.
                    if !(enters_outage || was_in_outage) {
                        e.insert(Unanswered);
                    }
                    e.insert(RetryAt(clock.0 + retry_delay(attempts)));
                } else {
                    e.remove::<(PendingConnect, AwaitingDependency)>();
                    // The budget is spent. Unless the TV turned the dial
                    // down, nothing answered it.
                    if !refused {
                        e.insert(Unanswered);
                    }
                    if wake_dial {
                        let end = if refused {
                            WakeEnd::StayedOff
                        } else {
                            WakeEnd::Unanswered
                        };
                        wake_ended(&mut e, end);
                        publish_power_phase(&mut outbox, &site, tv, payload::PowerPhase::Failed);
                    }
                    tracing::warn!(%tv, attempts, "dialing gave up; `tisvlay reconnect` retries");
                }
                // The event reports a redial's budgeted attempts; the slow
                // retries beyond it only log at debug.
                if attempts <= CONNECT_MAX_ATTEMPTS {
                    outbox.0.push(Effect::Wire(WireEffect::Publish {
                        key: keys::event(&site.0, "connect-failed"),
                        payload: json!({
                            "tv": tv,
                            "attempt": attempts,
                            "error": reason.message,
                            "code": reason.code,
                            "path": reason.path,
                        }),
                    }));
                }
            }
            BackendEvent::PowerPhase(phase) => {
                publish_power_phase(&mut outbox, &site, tv, *phase);
            }
            // Answered before the TV was resolved.
            BackendEvent::CommandDone { .. } => {}
        }
    }
}

/// Whether a wake failed, judged from the power state it left: only a
/// positive off report fails it. A warming-up TV has acted on the wake,
/// and one that can't report its power state gets no false failure.
fn wake_failed(power: tisvlay_core::PowerState) -> bool {
    power.class() == tisvlay_core::PowerClass::Off
}

pub(super) fn publish_power_phase(
    outbox: &mut Outbox,
    site: &Site,
    tv: &Uuid,
    phase: payload::PowerPhase,
) {
    outbox.0.push(Effect::Wire(WireEffect::Publish {
        key: keys::tv_path(&site.0, tv, payload::PowerProgress::PATH),
        payload: json!(payload::PowerProgress { phase }),
    }));
}

pub(super) fn apply_state(
    commands: &mut Commands,
    entity: Entity,
    state: &TvState,
    writes: &mut StateWrites,
) {
    upsert_payload(
        commands,
        &mut writes.power,
        entity,
        payload::Power::from(state),
    );
    if let Some(level) = state.volume {
        let volume = payload::Volume {
            level,
            muted: state.muted.unwrap_or(false),
        };
        upsert_payload(commands, &mut writes.volume, entity, volume);
    }
    if state.current_input.is_some() || !state.inputs.is_empty() {
        let input = payload::Input {
            current: state.current_input.clone(),
            available: state
                .inputs
                .iter()
                .map(|i| payload::InputEntry {
                    id: i.id.clone(),
                    label: i.label.clone(),
                    connected: i.connected,
                })
                .collect(),
        };
        upsert_payload(commands, &mut writes.input, entity, input);
    }
    if let Some(level) = state.backlight {
        upsert_payload(
            commands,
            &mut writes.backlight,
            entity,
            payload::Backlight { level },
        );
    }
}

pub(super) fn publish_pairing_progress(
    outbox: &mut Outbox,
    site: &Site,
    id: &Uuid,
    progress: &payload::PairingProgress,
) {
    match serde_json::to_value(progress) {
        Ok(payload) => outbox.0.push(Effect::Wire(WireEffect::Publish {
            key: keys::pairing_progress(&site.0, id),
            payload,
        })),
        Err(error) => tracing::error!(%error, "pairing progress serialization failed"),
    }
}

/// Drive pairing sessions: progress publishes, terminal handling, and the
/// spawn (or credential refresh) of the paired TV.
pub(super) fn apply_pairing_updates(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    mut pairing: PairingParams,
    tv_index: Res<TvIndex>,
    mut outbox: ResMut<Outbox>,
    site: Res<Site>,
    mut writes: SettingsWrites,
) {
    // Sessions this run ended: the index keeps them until `Commands`
    // flush, but later updates of the batch must not reach them.
    let mut ended = HashSet::new();
    for msg in reader.read() {
        let InEvent::PairingUpdate { id, update } = msg else {
            continue;
        };
        let Some(entity) = pairing.index.get(id).filter(|_| !ended.contains(id)) else {
            // A vendor session reporting in for a pairing that is gone
            // (its TV was removed first) is told to stop, or it would
            // keep the TV's prompt up with nobody following it.
            if let PairingUpdate::Handle(tx) = update {
                let _ = tx.try_send(PairingCommand::Cancel);
            }
            tracing::debug!(%id, ?update, "pairing update for unknown session dropped");
            continue;
        };
        match update {
            PairingUpdate::Handle(tx) => {
                if let Ok(mut session) = pairing.refs.get_mut(entity) {
                    if session.cancel_requested {
                        let _ = tx.try_send(PairingCommand::Cancel);
                    }
                    session.cancel_tx = Some(tx.clone());
                }
            }
            PairingUpdate::State(state) => {
                // The handshake's `complete` is NOT the pairing
                // terminal: `complete` publishes only once the TV's
                // first dial succeeds (the terminal never precedes a
                // usable TV). Intermediate phases and
                // handshake failures publish as they happen.
                if !matches!(&**state, PairingState::Complete { .. })
                    && let Ok(session) = pairing.refs.get(entity)
                {
                    publish_pairing_progress(
                        &mut outbox,
                        &site,
                        id,
                        &payload::PairingProgress::from_state(session.attempt, state),
                    );
                }
                match &**state {
                    PairingState::Complete { credentials } => {
                        if let Ok(session) = pairing.refs.get(entity) {
                            outbox.0.push(Effect::CompletePairing {
                                tv: *id,
                                vendor: session.vendor.clone(),
                                params: session.params.clone(),
                                credentials: Box::new(credentials.clone()),
                            });
                        }
                    }
                    PairingState::Failed { .. } => {
                        commands.entity(entity).despawn();
                        ended.insert(*id);
                    }
                    _ => {}
                }
            }
            PairingUpdate::ConfigReady(config) => {
                if let Ok(session) = pairing.refs.get(entity) {
                    match (session.cancel_requested, &session.enroll, tv_index.get(id)) {
                        // A cancel was acked while the vendor session was
                        // past stopping, and still holds: nothing is
                        // enrolled or refreshed from what it handed over.
                        (true, _, _) => publish_pairing_progress(
                            &mut outbox,
                            &site,
                            id,
                            &payload::PairingProgress::from_state(
                                session.attempt,
                                &PairingState::failed(tisvlay_core::PairingError::cancelled()),
                            ),
                        ),
                        // Fresh pairing: spawn the TV, terminal gated on
                        // its first dial. Not persisted (and no store
                        // write) until that dial verifies — a rollback
                        // must leave no trace.
                        (false, Some(enroll), None) => {
                            let record = TvRecord {
                                id: *id,
                                name: enroll.name.clone(),
                                vendor: session.vendor.clone(),
                                managed: enroll.managed,
                                system_profile: None,
                                primary_input: None,
                                display_connector: None,
                                matched_connector: None,
                                config: config.clone(),
                            };
                            let tv_entity = spawn_tv(&mut commands, &mut outbox, &record);
                            commands.entity(tv_entity).insert(PairVerifying {
                                rollback: true,
                                attempt: session.attempt,
                            });
                        }
                        // Re-pair: refresh credentials and reconnect, the
                        // verification dial superseding one still in
                        // flight on the old credentials. The terminal is
                        // likewise gated on the reconnect, but a failure
                        // keeps the (pre-existing) TV.
                        (false, None, Some(tv_entity)) => {
                            if let Ok(mut vendor) = writes.vendor.get_mut(tv_entity) {
                                vendor.config = config.clone();
                            }
                            let mut e = commands.entity(tv_entity);
                            e.insert(PairVerifying {
                                rollback: false,
                                attempt: session.attempt,
                            });
                            redial_on_new_config(&mut e);
                        }
                        (false, ..) => tracing::warn!(%id, "pairing outcome had no home, dropped"),
                    }
                }
                commands.entity(entity).despawn();
                ended.insert(*id);
            }
            PairingUpdate::ConfigFailed(error) => {
                if let Ok(session) = pairing.refs.get(entity) {
                    publish_pairing_progress(
                        &mut outbox,
                        &site,
                        id,
                        &payload::PairingProgress {
                            attempt: session.attempt,
                            phase: payload::PairingPhase::Failed,
                            message: error.clone(),
                            code: Some(payload::FailureCode::PairingUnknown),
                            path: None,
                            link_mac: None,
                        },
                    );
                }
                commands.entity(entity).despawn();
                ended.insert(*id);
            }
        }
    }
}

/// Park/unpark network-dependent connections on NIC carrier transitions,
/// expressed as components (no racing WoL loops: `PendingConnect` is the
/// single dial gate). Events are scoped: only TVs whose route-resolved
/// `MonitoredInterface` matches the transitioning NIC react — a wifi
/// drop must not park a TV riding ethernet.
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn handle_carrier_events(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    q: Query<(
        Entity,
        &TvId,
        Option<&TransportTraits>,
        Option<&MonitoredInterface>,
        Option<&ConnectionHandle>,
        Has<Parked>,
        Has<PendingConnect>,
        Option<&State<payload::Power>>,
        Has<Outage>,
    )>,
) {
    // A NIC can flap within one batch (down + up); only the latest
    // transition per interface may act — Commands are deferred, so a
    // second event for the same NIC would read pre-park component
    // state and miss the unpark.
    let mut latest: HashMap<&str, bool> = HashMap::new();
    for msg in reader.read() {
        if let InEvent::Carrier { interface, up } = msg {
            latest.insert(interface.as_str(), *up);
        }
    }
    for (interface, up) in latest {
        for (entity, id, traits, monitored, handle, parked, pending, power, in_outage) in &q {
            if monitored.is_none_or(|m| m.0.as_deref() != Some(interface)) {
                continue;
            }
            if up {
                if parked {
                    tracing::info!(tv = %id.0, interface, "carrier restored, redialing");
                    let mut e = commands.entity(entity);
                    e.remove::<(Parked, RetryAt)>();
                    if !pending {
                        redial(&mut e, false);
                    }
                } else if in_outage && pending {
                    // The path may be back with it: don't wait out the backoff.
                    commands.entity(entity).remove::<RetryAt>();
                }
            } else if handle.is_some() && traits.is_some_and(|t| t.0.network_dependent) {
                tracing::info!(tv = %id.0, interface, "carrier lost, parking connection");
                let mut e = commands.entity(entity);
                e.remove::<(ConnectionHandle, DispatchVerify)>()
                    .insert(Parked);
                mark_parked_awake(&mut e, power);
            }
        }
    }
}

/// Apply route resolutions from the daemon's netlink monitor: record the
/// NIC that routes to each TV and act on transitions. Route gone → the
/// TV is unreachable, park the live connection (an NM software
/// disconnect never drops carrier, so the vanishing route is the only
/// signal for it). Route back → unpark and redial. Route shifted to a
/// different NIC → redial unless the protocol survives a source-IP
/// change (WebSocket over TCP doesn't).
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn apply_route_resolutions(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    index: Res<TvIndex>,
    q: Query<(
        &TvId,
        Option<&TransportTraits>,
        Option<&MonitoredInterface>,
        Has<ConnectionHandle>,
        Has<Parked>,
        Has<PendingConnect>,
        Option<&State<payload::Power>>,
        Has<Outage>,
    )>,
) {
    // Later resolutions in the same batch supersede earlier ones — the
    // monitor's latest word per TV is the truth, and one entity must not
    // be transitioned twice against the same pre-flush component state.
    let mut latest: HashMap<Uuid, &Option<String>> = HashMap::new();
    for msg in reader.read() {
        if let InEvent::RouteResolved { tv, interface } = msg {
            latest.insert(*tv, interface);
        }
    }
    for (tv, interface) in latest {
        let Some(entity) = index.get(&tv) else {
            continue;
        };
        let Ok((id, traits, monitored, connected, parked, pending, power, in_outage)) =
            q.get(entity)
        else {
            continue;
        };
        if monitored.is_some_and(|m| m.0 == *interface) {
            continue;
        }
        let previous = monitored.and_then(|m| m.0.clone());
        tracing::info!(tv = %id.0, from = ?previous, to = ?interface, "monitored interface changed");
        let mut e = commands.entity(entity);
        e.insert(MonitoredInterface(interface.clone()));
        match (previous, interface) {
            (Some(_), None) if connected => {
                tracing::info!(tv = %id.0, "route lost, parking connection");
                e.remove::<(ConnectionHandle, DispatchVerify)>()
                    .insert(Parked);
                mark_parked_awake(&mut e, power);
            }
            (Some(_), Some(_)) if connected && !traits.is_some_and(|t| t.0.survives_ip_change) => {
                tracing::info!(tv = %id.0, "route moved to a different interface, redialing");
                e.remove::<(ConnectionHandle, DispatchVerify)>();
                if !pending {
                    redial(&mut e, false);
                }
            }
            (_, Some(_)) if parked => {
                tracing::info!(tv = %id.0, "route restored, redialing");
                e.remove::<(Parked, RetryAt)>();
                if !pending {
                    redial(&mut e, false);
                }
            }
            (_, Some(_)) if in_outage && pending => {
                // The path may be back with it: don't wait out the backoff.
                e.remove::<RetryAt>();
            }
            _ => {}
        }
    }
}

/// A TV parked while it was on is as unreachable as one whose own link
/// dropped: the PC's side of the same outage. One that had announced its
/// standby is just off.
fn mark_parked_awake(e: &mut EntityCommands, power: Option<&State<payload::Power>>) {
    if !power.is_some_and(|p| announces_standby(p.0.state)) {
        e.insert(Outage).remove::<DesiredInput>();
    }
}

/// Apply device-availability reports from the daemon's device watcher,
/// the local-device counterpart of route resolutions. Gone → park the
/// live connection (closing its descriptors also lets the kernel reuse
/// the node's number). Back → unpark and redial at once: a TV waiting on
/// a backed-off retry starts over with a fresh budget, and a TV that gave
/// up (or was never asked to reconnect) dials too, since the device's
/// return is exactly the event it was missing.
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn apply_device_availability(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    index: Res<TvIndex>,
    q: Query<(
        &TvId,
        Option<&DeviceAvailable>,
        Option<&PendingConnect>,
        Has<ConnectionHandle>,
        Has<Reconnecting>,
    )>,
) {
    // The watcher's latest word per TV is the truth; one entity must not
    // be transitioned twice against the same pre-flush state.
    let mut latest: HashMap<Uuid, bool> = HashMap::new();
    for msg in reader.read() {
        if let InEvent::DeviceAvailability { tv, available } = msg {
            latest.insert(*tv, *available);
        }
    }
    for (tv, available) in latest {
        let Some(entity) = index.get(&tv) else {
            continue;
        };
        let Ok((id, current, pending, connected, reconnecting)) = q.get(entity) else {
            continue;
        };
        if current.is_some_and(|c| c.0 == available) {
            continue;
        }
        let first_report = current.is_none();
        let mut e = commands.entity(entity);
        e.insert(DeviceAvailable(available));
        if !available {
            tracing::info!(tv = %id.0, "device unavailable, waiting for it");
            if connected {
                e.remove::<(ConnectionHandle, DispatchVerify)>()
                    .insert(Parked);
            }
            continue;
        }
        if first_report {
            // The gate was only waiting to hear; a pending dial proceeds
            // on its own.
            continue;
        }
        tracing::info!(tv = %id.0, "device available again, redialing");
        e.remove::<Parked>();
        if reconnecting {
            e.insert(RetryPromptly);
        } else if !connected {
            redial(&mut e, pending.is_some_and(|p| p.wake));
            e.remove::<RetryAt>();
        }
    }
}

/// Apply desktop-probe matches: the TV's identity gains its DRM connector
/// and DPMS events scope to it, or loses both when the match ended. A
/// match the probe made itself is also remembered for the store, unless
/// the TV has gained a setting the probe hadn't heard of when it sent
/// the match.
pub(super) fn apply_connector_matches(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    index: Res<TvIndex>,
    mut identities: Query<(&mut State<payload::Identity>, &State<payload::Meta>)>,
) {
    for msg in reader.read() {
        let InEvent::ConnectorMatched {
            tv,
            connector,
            remembered,
        } = msg
        else {
            continue;
        };
        let Some(entity) = index.get(tv) else {
            continue;
        };
        if let Ok((mut identity, meta)) = identities.get_mut(entity) {
            if identity.connector != *connector {
                tracing::info!(%tv, ?connector, "TV's DRM connector match changed");
            }
            set_connector_match(
                &mut commands.entity(entity),
                &mut identity,
                connector.as_deref(),
                *remembered && meta.display_connector.is_none(),
            );
        }
    }
}

/// A TV has a display connector setting or a remembered match, never
/// both: the setting replaces the match the probe made, whichever of a
/// client, a config patch or a reload set it, and without waiting for the
/// probe to say so.
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn forget_match_under_setting(
    mut commands: Commands,
    set: Query<
        (Entity, &State<payload::Meta>),
        (With<RememberedConnector>, Changed<State<payload::Meta>>),
    >,
) {
    for (entity, meta) in &set {
        if meta.display_connector.is_some() {
            commands.entity(entity).remove::<RememberedConnector>();
        }
    }
}

/// Apply the reactor's config-derived connector statics: wake support
/// onto the link (it reaches the wire) and the transport traits
/// component (dispatch decisions). Present before any dial outcome, so
/// a never-connected TV still knows whether it can be woken.
pub(super) fn apply_transport_facts(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    index: Res<TvIndex>,
    mut links: Query<&mut State<payload::Link>>,
    mut identities: Query<&mut State<payload::Identity>>,
    mut vendor_rows: Query<&mut State<payload::VendorRows>>,
) {
    for msg in reader.read() {
        let InEvent::TransportFacts {
            tv,
            supports_wake,
            traits,
            primary,
            config_rows,
            diagnostic_rows,
            device,
        } = msg
        else {
            continue;
        };
        let Some(entity) = index.get(tv) else {
            continue;
        };
        if let Ok(mut link) = links.get_mut(entity)
            && link.supports_wake != *supports_wake
        {
            link.supports_wake = *supports_wake;
        }
        // Change-guarded writes: publish_changed republishes on mutation,
        // so identical facts (e.g. the enrollment emit followed by the
        // first dial's) must not re-put unchanged payloads.
        if let Ok(mut identity) = identities.get_mut(entity)
            && identity.primary != *primary
        {
            identity.primary = primary.clone();
        }
        if let Ok(mut rows) = vendor_rows.get_mut(entity)
            && (rows.config != *config_rows || rows.diagnostics != *diagnostic_rows)
        {
            rows.config = config_rows.clone();
            rows.diagnostics = diagnostic_rows.clone();
        }
        let mut e = commands.entity(entity);
        e.insert(TransportTraits(*traits));
        match device {
            Some(path) => e.insert(DeviceNode(path.clone())),
            None => e.remove::<DeviceNode>(),
        };
    }
}

/// Fold mirrored stream updates into the `StreamArmed` resource.
/// Runs ahead of `dispatch_system_events` in the ingest chain so an arm
/// arriving in the same batch as a DPMS-on gates that dispatch. The
/// latest update wins outright — the mirror always carries the full
/// armed set, so a shrinking set (a source disarming) is applied by
/// replacement, and an empty set disarms every TV.
pub(super) fn apply_stream(mut reader: MessageReader<InEvent>, mut armed: ResMut<StreamArmed>) {
    for msg in reader.read() {
        let InEvent::Stream { armed: set } = msg else {
            continue;
        };
        let next: HashSet<Uuid> = set.iter().copied().collect();
        armed.set_if_neq(StreamArmed(next));
    }
}

/// What a failed dial changes about a TV's outage, as `(enters, ends)`: a
/// network TV that has spent a whole budget with nothing answering enters
/// one, and an answer that turns the dial down ends one, since that isn't
/// the network's doing.
fn outage_change(no_answer: bool, attempts: u8, local: bool, in_outage: bool) -> (bool, bool) {
    let enters = no_answer && attempts >= CONNECT_MAX_ATTEMPTS && !local && !in_outage;
    let ends = in_outage && !no_answer;
    (enters, ends)
}

/// Whether a power report says the TV is off or on its way there, so the
/// link closing after it is the standby, not an outage.
fn announces_standby(state: tisvlay_core::PowerState) -> bool {
    state.class() == tisvlay_core::PowerClass::Off || state == tisvlay_core::PowerState::CoolingDown
}

/// Dial TVs with an outstanding connect request, respecting backoff.
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn reconcile_connections(
    mut commands: Commands,
    clock: Res<Clock>,
    site: Res<Site>,
    mut outbox: ResMut<Outbox>,
    mut seq: ResMut<DialSeq>,
    watch: Res<DeviceWatch>,
    mut q: Query<
        (
            Entity,
            &TvId,
            &VendorRef,
            &mut PendingConnect,
            Option<&RetryAt>,
            (
                Option<&MonitoredInterface>,
                Option<&DeviceAvailable>,
                Option<&TransportTraits>,
                Option<&HeldWake>,
            ),
            Has<AwaitingDependency>,
            Has<PairVerifying>,
        ),
        (Without<ConnectionHandle>, Without<Reconnecting>),
    >,
) {
    for (
        entity,
        id,
        vendor,
        mut pending,
        retry,
        (monitored, device, traits, held),
        awaiting,
        pairing,
    ) in &mut q
    {
        // The dial gate, in one place: no live handle, no in-flight
        // dial (the query filters), backoff elapsed, and the dependency
        // present: the route for a network TV, the device node for a
        // local-device one. Route monitoring is requested by the dial
        // spawn itself, so a network TV's first dial precedes any
        // resolution. A known absence — `Some(None)` / `Some(false)`
        // exactly, never component absence — defers the dial with the
        // budget reset: attempts count only dials whose dependency was
        // there, and its return re-runs this system in the same batch
        // that delivers it. A pairing verification dials regardless, so
        // a re-pair with its dependency gone fails with a reason instead
        // of waiting forever.
        if let Some(RetryAt(at)) = retry
            && *at > clock.0
        {
            continue;
        }
        // With a device watcher attached, a first dial waits for the TV's
        // transport facts (one step) and, for a local-device TV, the
        // watcher's first report (a `stat`), instead of racing them into a
        // spurious failure when the adapter isn't there yet.
        if watch.0 && !pairing && traits.is_none_or(|t| t.0.local_device && device.is_none()) {
            continue;
        }
        if !pairing && dependency_absent(monitored, device) {
            pending.attempts = 0;
            // A held wake runs on a clock: the dependency coming back at
            // boot or resume still wakes the TV, one coming back much
            // later only reconnects it.
            if pending.wake {
                match held {
                    // The wake starts waiting: say what for, once per
                    // wake, including one that upgrades a plain reconnect
                    // already deferred.
                    None => {
                        commands.entity(entity).insert(HeldWake(clock.0));
                        let phase = if matches!(device, Some(DeviceAvailable(false))) {
                            payload::PowerPhase::AwaitingDevice
                        } else {
                            payload::PowerPhase::AwaitingNetwork
                        };
                        publish_power_phase(&mut outbox, &site, &id.0, phase);
                    }
                    Some(HeldWake(since))
                        if clock.0.saturating_duration_since(*since) >= WAKE_HOLD_LIMIT =>
                    {
                        tracing::info!(tv = %id.0, "a held wake expired; reconnecting without it");
                        pending.wake = false;
                        let mut e = commands.entity(entity);
                        // Its input restore too: the reconnect may land
                        // hours later, on a TV someone is watching.
                        e.remove::<(HeldWake, DesiredInput)>();
                        drop_screen_on_intent(&mut e);
                        wake_ended(&mut e, WakeEnd::Unanswered);
                        publish_power_phase(&mut outbox, &site, &id.0, payload::PowerPhase::Failed);
                    }
                    Some(_) => {}
                }
            }
            if !awaiting {
                tracing::debug!(tv = %id.0, wake = pending.wake, "dial deferred: dependency absent");
                commands.entity(entity).insert(AwaitingDependency);
            }
            continue;
        }
        pending.attempts = pending.attempts.saturating_add(1);
        seq.0 += 1;
        let dial = seq.0;
        tracing::debug!(tv = %id.0, attempt = pending.attempts, wake = pending.wake, dial, "dialing");
        commands
            .entity(entity)
            .insert((
                Reconnecting,
                LatestDial {
                    id: dial,
                    wake: pending.wake,
                },
            ))
            .remove::<(RetryAt, AwaitingDependency, HeldWake)>();
        outbox.0.push(Effect::SpawnConnect {
            tv: id.0,
            dial,
            pairing,
            vendor: vendor.vendor.clone(),
            config: vendor.config.clone(),
            wake: pending.wake,
        });
    }
}

//! The reliable action tier: screen and power dispatch, verify/retry/escalate, primary-input restore, and system-event dispatch through the profiles.

use super::*;

/// Record the input to land on once live — restore-flagged dispatches
/// with a configured primary input; `reconcile_input` drains it.
pub(super) fn arm_desired_input(
    commands: &mut Commands,
    entity: Entity,
    clock: &Clock,
    input: Option<String>,
) {
    if let Some(input) = input {
        commands.entity(entity).insert(DesiredInput {
            input,
            attempts: 0,
            next_at: clock.0,
        });
    }
}

/// What a power-on routes on: the live handle, the transport, wake
/// support and the cached power state.
pub(super) type PowerRow<'a> = (
    Option<&'a ConnectionHandle>,
    Option<&'a TransportTraits>,
    Option<&'a State<payload::Link>>,
    Option<&'a State<payload::Power>>,
);

/// Route a power-on request by transport: in place on a standby-reachable
/// bus's live handle, otherwise the wake dial for a TV that needs waking.
/// A network TV that's connected and awake is already on. `Ok` once the
/// action is sent, the wake dial is armed, or there's nothing to do.
pub(super) fn power_on_tv(
    commands: &mut Commands,
    clock: &Clock,
    entity: Entity,
    id: Uuid,
    (handle, traits, link, power): PowerRow,
    restore_to: Option<String>,
) -> Result<(), WireError> {
    let wakeable = link.is_some_and(|l| l.supports_wake);
    match handle {
        Some(handle) => {
            power_on_over_link(commands, entity, id, handle, traits, wakeable, power)?;
        }
        None if wakeable => {
            // Reinsert even when a dial is already pending: an explicit
            // power-on upgrades a plain retry to a wake with a fresh
            // budget, dialed at once when the retry is backing off (the
            // daemon start's dispatch lands while the boot dial does). A
            // plain dial in flight is left to finish: the wake runs over
            // its link if it connects, and dials if it fails.
            let mut e = commands.entity(entity);
            redial(&mut e, true);
            e.remove::<RetryAt>();
        }
        None => return Err(WireError::wake_not_supported(id)),
    }
    arm_desired_input(commands, entity, clock, restore_to);
    Ok(())
}

/// What a power-on did with a live link.
pub(super) enum OverLink {
    /// Sent in place; the connection task reports how it ended.
    InPlace,
    /// The link was given up for a wake dial.
    WakeDial,
    /// The TV is on: nothing to do.
    AlreadyOn,
}

/// A power-on over a live link, by transport.
pub(super) fn power_on_over_link(
    commands: &mut Commands,
    entity: Entity,
    id: Uuid,
    handle: &ConnectionHandle,
    traits: Option<&TransportTraits>,
    wakeable: bool,
    power: Option<&State<payload::Power>>,
) -> Result<OverLink, WireError> {
    // A standby-reachable bus (CEC) wakes in place over its live link.
    if traits.is_some_and(|t| t.0.reachable_in_standby) {
        if !wake_in_place(commands, entity, handle) {
            return Err(WireError::not_connected(id));
        }
        return Ok(OverLink::InPlace);
    }
    // A network transport has no in-band power-on (LG wakes by WoL only).
    // A live link to a TV that needs waking, such as LG's `ActiveStandby`
    // after a remote-off, spends a wake dial.
    if power.is_some_and(|p| p.state.needs_wake_preflight()) {
        if !wakeable {
            return Err(WireError::wake_not_supported(id));
        }
        let mut e = commands.entity(entity);
        e.remove::<(ConnectionHandle, RetryAt)>();
        redial(&mut e, true);
        return Ok(OverLink::WakeDial);
    }
    // One to an awake TV is already on. Its panel is the screen action's
    // to decide, so a daemon start's power-on doesn't undo a deliberate
    // screen-off.
    Ok(OverLink::AlreadyOn)
}

/// Send an in-place power-on and mark it running; `false` when the
/// connection task is gone.
pub(super) fn wake_in_place(
    commands: &mut Commands,
    entity: Entity,
    handle: &ConnectionHandle,
) -> bool {
    let sent = handle.cmd_tx.send(BackendCmd::PowerOn).is_ok();
    if sent {
        commands.entity(entity).insert(WakingInPlace);
    }
    sent
}

/// Arm the screen verify: the action was sent (or routed onto the wake
/// path) and the cached power state must agree once the backend's
/// verify delay has elapsed. `escalated` marks a dispatch whose one
/// wake dial is already spent (pre-flight, elevation).
pub(super) fn arm_screen_verify(
    commands: &mut Commands,
    entity: Entity,
    clock: &Clock,
    retry: Option<&DispatchRetry>,
    target_on: bool,
    escalated: bool,
) {
    commands
        .entity(entity)
        .insert(screen_verify(clock, retry, target_on, escalated));
}

/// A screen dispatch's first verify, one verify delay from now.
fn screen_verify(
    clock: &Clock,
    retry: Option<&DispatchRetry>,
    target_on: bool,
    escalated: bool,
) -> DispatchVerify {
    let delay = retry
        .map(|r| r.0.verify_delay)
        .unwrap_or_else(|| tisvlay_core::RetryConfig::default().verify_delay);
    DispatchVerify {
        target_on,
        attempts: 1,
        verify_at: clock.0 + delay,
        escalated,
    }
}

/// Refuse a screen-off to a TV being redialed through an outage, ahead of
/// [`dispatch_screen`]. Nothing is held for such a TV: when it is back,
/// whoever wanted it dark decides again from what is true then. This
/// reads the marker, not the pending dial, so a screen-off behind a boot
/// dial or a wake still latches.
///
/// The refused off is still the last word: a wake an earlier screen-on
/// left armed is cancelled, with its screen intent and input restore, so
/// the network returning in time doesn't light a TV last asked to go dark.
pub(super) fn refuse_off_during_outage(
    commands: &mut Commands,
    entity: Entity,
    id: Uuid,
    on: bool,
    in_outage: bool,
) -> Result<(), WireError> {
    if !on && in_outage {
        drop_on_intent(commands, entity);
        return Err(WireError::not_connected(id));
    }
    Ok(())
}

/// An off that can't reach the TV still supersedes a pending on: cancel a
/// held wake, and drop a screen-on intent and input restore riding one
/// already dialing.
pub(super) fn drop_on_intent(commands: &mut Commands, entity: Entity) {
    cancel_held_wake(commands, entity);
    commands.entity(entity).queue(|mut e: EntityWorldMut| {
        if e.get::<DispatchVerify>().is_some_and(|v| v.target_on) {
            e.remove::<DispatchVerify>();
        }
        e.remove::<DesiredInput>();
    });
}

/// A borrowed `LinkQuery` row — what `dispatch_screen` needs to route.
pub(super) type ScreenRow<'a> = (
    Option<&'a ConnectionHandle>,
    bool,
    Option<&'a TransportTraits>,
    Option<&'a State<payload::Link>>,
    Option<&'a DispatchRetry>,
    Option<&'a State<payload::Power>>,
);

/// Screen dispatch, reliable tier: send, then verify against the cached
/// power state after the backend's verify delay (see `verify_dispatch`).
/// Backends that emulate screen via power route straight to power actions.
/// A wake-needy or disconnected `screen_on` rides the power path instead
/// of erroring; a disconnected `screen_off` is a satisfied no-op. `Ok`
/// once the action is sent, routed, or latched.
pub(super) fn dispatch_screen(
    commands: &mut Commands,
    clock: &Clock,
    entity: Entity,
    id: Uuid,
    on: bool,
    row: ScreenRow,
    restore_to: Option<String>,
) -> Result<(), WireError> {
    // The row's pending dial is the state before this batch; the
    // screen-off below checks for one when its commands apply.
    let (handle, _, traits, link, retry, power) = row;
    if traits.is_some_and(|t| t.0.emulate_screen_via_power) {
        if on {
            return power_on_tv(
                commands,
                clock,
                entity,
                id,
                (handle, traits, link, power),
                restore_to,
            );
        }
        if let Some(handle) = handle {
            let _ = handle.cmd_tx.send(BackendCmd::PowerOff(None));
        } else {
            // Screen off is power off here: it cancels a wake not yet sent. The
            // cancel checks for one when it applies, so an on earlier in
            // this batch (whose dial the query can't see yet) counts.
            cancel_held_wake(commands, entity);
        }
        // Otherwise a satisfied no-op: a dark, unreachable TV already is
        // screen-off. Standby-reachable backends keep their handle in
        // standby, so that's the truly-unplugged case.
        return Ok(());
    }
    // Pre-flight wake: `screen_on` against a half-asleep TV no-ops or
    // false-ACKs (LG's ActiveStandby), so a wake-needy cached power
    // state routes straight to the power path and the verify below
    // re-asserts the panel. `Unknown` counts as wake-needy only for
    // network transports: a standby-reachable TV reads `Unknown` while
    // genuinely on (power queries are best-effort on the bus), and a
    // wake there grabs the active source away from whatever is showing.
    let wake_needy = on
        && power.is_some_and(|p| {
            p.state.needs_wake_preflight()
                && !(p.state == tisvlay_core::PowerState::Unknown
                    && traits.is_some_and(|t| t.0.reachable_in_standby))
        });
    match handle {
        Some(handle) if wake_needy && traits.is_some_and(|t| t.0.reachable_in_standby) => {
            // Wake in place on the live standby connection.
            let sent = power_on_tv(
                commands,
                clock,
                entity,
                id,
                (Some(handle), traits, link, power),
                restore_to,
            );
            arm_screen_verify(commands, entity, clock, retry, on, false);
            sent
        }
        Some(_) if wake_needy && link.is_some_and(|l| l.supports_wake) => {
            // Network transports have no in-band power_on (LG wakes via
            // WoL only) — spend the dispatch's one wake dial now instead
            // of detouring through the verify budget. A TV that can't be
            // woken has no such dial to spend: it gets the screen command
            // below, over the link it keeps.
            let mut e = commands.entity(entity);
            e.remove::<(ConnectionHandle, RetryAt)>();
            redial(&mut e, true);
            arm_screen_verify(commands, entity, clock, retry, on, true);
            arm_desired_input(commands, entity, clock, restore_to);
            Ok(())
        }
        Some(handle)
            if handle
                .cmd_tx
                .send(if on {
                    BackendCmd::ScreenOn
                } else {
                    BackendCmd::ScreenOff
                })
                .is_ok() =>
        {
            arm_screen_verify(commands, entity, clock, retry, on, false);
            arm_desired_input(commands, entity, clock, restore_to);
            Ok(())
        }
        None if on && link.is_some_and(|l| l.supports_wake) => {
            // Elevation: a disconnected `screen_on` rides the wake path
            // instead of erroring (the rpc acks when the dial is armed,
            // same as `power-on`); the verify survives the dial, spends
            // the dispatch's one wake, and re-asserts on reconnect.
            let armed = power_on_tv(
                commands,
                clock,
                entity,
                id,
                (None, traits, link, power),
                restore_to,
            );
            arm_screen_verify(commands, entity, clock, retry, true, true);
            armed
        }
        None if !on => {
            // A dial in flight latches the intent, so the reconnect
            // re-asserts `screen_off` over the fresh link: the locked-idle
            // timer racing a boot wake must not be swallowed. The dial is
            // checked when the commands apply, so one an on earlier in this
            // batch started counts. With none, it's a satisfied no-op: a
            // dark, disconnected TV already is screen-off.
            let verify = screen_verify(clock, retry, false, false);
            commands.entity(entity).queue(move |mut e: EntityWorldMut| {
                if e.contains::<PendingConnect>() {
                    e.insert(verify);
                }
            });
            Ok(())
        }
        _ => Err(WireError::not_connected(id)),
    }
}

/// Verify pending screen dispatches against the cached power state; retry
/// within the backend's budget; escalate an unmet `screen_on` to the wake
/// path (in place for standby-reachable transports, wake dial otherwise).
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn verify_dispatch(
    mut commands: Commands,
    clock: Res<Clock>,
    site: Res<Site>,
    mut outbox: ResMut<Outbox>,
    mut q: Query<(
        Entity,
        &TvId,
        &mut DispatchVerify,
        Option<&ConnectionHandle>,
        Has<PendingConnect>,
        Has<WakingInPlace>,
        Option<&State<payload::Power>>,
        Option<&State<payload::Link>>,
        Option<&TransportTraits>,
        Option<&DispatchRetry>,
        Has<Unanswered>,
    )>,
) {
    for (entity, id, mut verify, handle, pending, waking, power, link, traits, retry, unanswered) in
        &mut q
    {
        if pending {
            // A dial is in flight (elevation or wake escalation): defer —
            // the Connected arm re-asserts and restarts the verify clock.
            continue;
        }
        if waking {
            // The wake's refresh lands before it ends, so the check that
            // follows reads what the wake left.
            continue;
        }
        if verify.verify_at > clock.0 {
            continue;
        }
        if power.is_some_and(|p| p.is_screen_on == verify.target_on) {
            tracing::debug!(tv = %id.0, target_on = verify.target_on, "screen dispatch verified");
            let mut e = commands.entity(entity);
            e.remove::<DispatchVerify>();
            action_took(&mut e);
            continue;
        }
        let Some(handle) = handle else {
            // No link and no dial left: the wake this verify rode is
            // gone for good — the intent dies observably instead of
            // re-escalating forever. A dial nothing answered isn't the
            // TV failing to comply.
            let mut e = commands.entity(entity);
            e.remove::<DispatchVerify>();
            if !unanswered {
                action_failed(&mut e);
            }
            publish_dispatch_failed(&mut outbox, &site, &id.0, verify.target_on);
            continue;
        };
        let config = retry.map(|r| r.0).unwrap_or_default();
        if (verify.attempts as usize) < config.effective_max_attempts() {
            let cmd = if verify.target_on {
                BackendCmd::ScreenOn
            } else {
                BackendCmd::ScreenOff
            };
            tracing::debug!(tv = %id.0, attempts = verify.attempts, "screen dispatch retry");
            let _ = handle.cmd_tx.send(cmd);
            verify.attempts += 1;
            verify.verify_at = clock.0 + config.verify_delay;
            continue;
        }
        tracing::debug!(tv = %id.0, target_on = verify.target_on, "screen dispatch budget spent");
        if verify.target_on {
            if traits.is_some_and(|t| t.0.reachable_in_standby) {
                // Wake in place on the live standby connection (CEC).
                wake_in_place(&mut commands, entity, handle);
                commands.entity(entity).remove::<DispatchVerify>();
                continue;
            }
            if link.is_some_and(|l| l.supports_wake) && !verify.escalated {
                // The verify survives the teardown: the reconnect
                // re-asserts the panel, and `escalated` caps this at
                // one wake dial per dispatch.
                verify.escalated = true;
                let mut e = commands.entity(entity);
                e.remove::<(ConnectionHandle, RetryAt)>();
                redial(&mut e, true);
                continue;
            }
        }
        let mut e = commands.entity(entity);
        e.remove::<DispatchVerify>();
        action_failed(&mut e);
        publish_dispatch_failed(&mut outbox, &site, &id.0, verify.target_on);
    }
}

/// Land TVs on their desired input once a connection is live: compare
/// against the mirrored input state, re-send within the backend's
/// verify budget, clear on first compliance, fail observably. A TV
/// with no link waits through its dial; one with no dial left sheds
/// the intent (the wake it rode already reported its own failure).
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn reconcile_input(
    mut commands: Commands,
    clock: Res<Clock>,
    site: Res<Site>,
    mut outbox: ResMut<Outbox>,
    mut q: Query<(
        Entity,
        &TvId,
        &mut DesiredInput,
        Option<&ConnectionHandle>,
        Has<PendingConnect>,
        Has<WakingInPlace>,
        Option<&State<payload::Input>>,
        Option<&State<payload::Identity>>,
        Option<&DispatchRetry>,
    )>,
) {
    for (entity, id, mut desired, handle, pending, waking, input, identity, retry) in &mut q {
        let Some(handle) = handle else {
            if !pending {
                commands.entity(entity).remove::<DesiredInput>();
            }
            continue;
        };
        // An input switch sent mid-wake can land before the TV is on, and
        // a failed wake drops the restore.
        if waking || desired.next_at > clock.0 {
            continue;
        }
        // Capabilities are enriched by the time a handle exists; a
        // backend that can't switch inputs (CEC keeps INPUT
        // unadvertised) sheds the intent structurally.
        if !identity.is_some_and(|i| i.capabilities.iter().any(|c| c == "input")) {
            tracing::debug!(tv = %id.0, "input restore dropped: no input capability");
            commands.entity(entity).remove::<DesiredInput>();
            continue;
        }
        // Input state not mirrored yet — check again next tick.
        let Some(current) = input.map(|i| i.current.as_deref()) else {
            continue;
        };
        if current == Some(desired.input.as_str()) {
            tracing::debug!(tv = %id.0, input = %desired.input, "input restore verified");
            commands.entity(entity).remove::<DesiredInput>();
            continue;
        }
        let config = retry.map(|r| r.0).unwrap_or_default();
        if (desired.attempts as usize) >= config.effective_max_attempts() {
            tracing::debug!(tv = %id.0, input = %desired.input, "input restore budget spent");
            commands.entity(entity).remove::<DesiredInput>();
            outbox.0.push(Effect::Wire(WireEffect::Publish {
                key: keys::event(&site.0, "dispatch-failed"),
                payload: json!({
                    "tv": id.0,
                    "action": "switch-input",
                    "input": desired.input,
                }),
            }));
            continue;
        }
        let _ = handle
            .cmd_tx
            .send(BackendCmd::SwitchInput(desired.input.clone(), None));
        desired.attempts += 1;
        desired.next_at = clock.0 + config.verify_delay;
    }
}

pub(super) fn publish_dispatch_failed(
    outbox: &mut Outbox,
    site: &Site,
    tv: &Uuid,
    target_on: bool,
) {
    outbox.0.push(Effect::Wire(WireEffect::Publish {
        key: keys::event(&site.0, "dispatch-failed"),
        payload: json!({
            "tv": tv,
            "action": if target_on { "screen_on" } else { "screen_off" },
        }),
    }));
}

/// Map system events (DPMS, sleep, greeter idle) through the profile onto
/// every eligible TV — screen actions ride the reliable tier, and
/// wake-capable power/screen-on reach even disconnected TVs via the wake
/// dial. Connector-scoped events apply only to TVs matched to exactly
/// that connector; global events (no connector) reach every eligible
/// TV.
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn dispatch_system_events(
    mut reader: MessageReader<InEvent>,
    mut commands: Commands,
    clock: Res<Clock>,
    q: Query<
        (
            Entity,
            &TvId,
            Option<&ConnectionHandle>,
            Has<PendingConnect>,
            Option<&TransportTraits>,
            Option<&State<payload::Link>>,
            Option<&DispatchRetry>,
            Option<&State<payload::Power>>,
            Option<&MirrorsConnector>,
            Option<&State<payload::Meta>>,
            Has<Outage>,
        ),
        With<Managed>,
    >,
    profile_index: Res<ProfileIndex>,
    bodies: Query<&ProfileBody>,
    stream_armed: Res<StreamArmed>,
) {
    for msg in reader.read() {
        let InEvent::System { event, connector } = msg else {
            continue;
        };
        for (entity, id, handle, pending, traits, link, retry, power, mirrors, meta, in_outage) in
            &q
        {
            if let Some(scope) = connector
                && mirrors.is_none_or(|MirrorsConnector(mapped)| mapped != scope)
            {
                continue;
            }
            if meta.is_some_and(|m| !m.eligible) {
                tracing::debug!(tv = %id.0, ?event, "automation gated off");
                continue;
            }
            let Some((action, restore, while_streaming)) =
                resolve_action(event, meta.map(|meta| &meta.0), &profile_index, &bodies)
            else {
                tracing::debug!(tv = %id.0, ?event, "no action for system event");
                continue;
            };
            // While a stream arms this TV, an action whose
            // `while_streaming` gate is `false` is suppressed — a pure gate,
            // uniform across every event (the docs recommend leaving
            // sleep/shutdown ungated, but the schema honors an explicit
            // gate wherever it's set). Unarmed TVs and gate-`true` actions
            // pass straight through.
            if stream_armed.0.contains(&id.0) && !while_streaming {
                tracing::debug!(tv = %id.0, ?event, "while-streaming gate suppressed dispatch");
                continue;
            }
            tracing::debug!(tv = %id.0, ?event, ?action, restore, "profile action dispatched");
            let restore_to = if restore {
                meta.and_then(|m| m.primary_input.clone())
            } else {
                None
            };
            let row = (handle, pending, traits, link, retry, power);
            let dispatched = match action {
                ProfileAction::ScreenOff => {
                    match refuse_off_during_outage(&mut commands, entity, id.0, false, in_outage) {
                        Ok(()) => {
                            dispatch_screen(&mut commands, &clock, entity, id.0, false, row, None)
                        }
                        refused => refused,
                    }
                }
                ProfileAction::ScreenOn => {
                    dispatch_screen(&mut commands, &clock, entity, id.0, true, row, restore_to)
                }
                ProfileAction::PowerOff => {
                    if let Some(handle) = handle {
                        let _ = handle.cmd_tx.send(BackendCmd::PowerOff(None));
                        Ok(())
                    } else {
                        // The cancel checks for a held wake when it applies,
                        // so an on earlier in this batch counts too.
                        cancel_held_wake(&mut commands, entity);
                        // An off TV is off; one behind an outage isn't,
                        // and this couldn't reach it.
                        if in_outage {
                            drop_on_intent(&mut commands, entity);
                            Err(WireError::not_connected(id.0))
                        } else {
                            Ok(())
                        }
                    }
                }
                ProfileAction::PowerOn => power_on_tv(
                    &mut commands,
                    &clock,
                    entity,
                    id.0,
                    (handle, traits, link, power),
                    restore_to,
                ),
            };
            match dispatched {
                Err(error)
                    if in_outage
                        && error.code == tisvlay_protocol::error::ErrorCode::NotConnected =>
                {
                    tracing::info!(tv = %id.0, ?event, ?action, code = ?error.code, "profile action refused: the TV can't be reached");
                }
                Err(error) => {
                    tracing::debug!(tv = %id.0, ?event, ?action, code = ?error.code, "profile action not dispatched");
                }
                Ok(()) => note_origin(&mut commands.entity(entity), true),
            }
        }
    }
}

/// This step's going-off events: run each one's system-profile sleep for a
/// managed TV, never while a stream arms the TV. The TV powering off by
/// itself is also gated on the TV's input (`eligible`), since it says
/// nothing about the PC unless the TV was showing it; the remote's power
/// key is addressed to the PC, so it isn't. Also reports a sleep the daemon
/// couldn't take as `event/dispatch-failed`.
#[expect(
    clippy::too_many_arguments,
    reason = "a bevy system: its parameters are its declared data access"
)]
pub(super) fn dispatch_going_off(
    mut reader: MessageReader<InEvent>,
    mut going_off: ResMut<GoingOff>,
    index: Res<TvIndex>,
    tvs: Query<(Option<&State<payload::Meta>>, Has<Managed>)>,
    profile_index: Res<ProfileIndex>,
    bodies: Query<&ProfileBody>,
    stream_armed: Res<StreamArmed>,
    site: Res<Site>,
    clock: Res<Clock>,
    mut pending: ResMut<SleepPending>,
    mut outbox: ResMut<Outbox>,
) {
    for msg in reader.read() {
        match msg {
            InEvent::SleepRefused { tv, mode, message } => {
                pending.0 = None;
                outbox.0.push(Effect::Wire(WireEffect::Publish {
                    key: keys::event(&site.0, "dispatch-failed"),
                    payload: json!({ "tv": tv, "action": mode.as_str(), "message": message }),
                }));
            }
            InEvent::System {
                event: SystemEvent::Resume,
                ..
            } => pending.0 = None,
            _ => {}
        }
    }
    // A request logind accepted without sleeping (a delay that outlived
    // it) mustn't hold every later sleep back.
    if pending
        .0
        .is_some_and(|at| clock.0.saturating_duration_since(at) >= SLEEP_PENDING_LIMIT)
    {
        pending.0 = None;
    }
    for (tv, event) in going_off.0.drain(..) {
        let Some((meta, managed)) = index.get(&tv).and_then(|entity| tvs.get(entity).ok()) else {
            continue;
        };
        if !managed {
            tracing::debug!(%tv, ?event, "not managed");
            continue;
        }
        if event == GoingOffEvent::TvPowerOff && meta.is_some_and(|m| !m.eligible) {
            tracing::debug!(%tv, ?event, "automation gated off");
            continue;
        }
        let field: fn(&tisvlay_core::SystemProfileConfig) -> _ = match event {
            GoingOffEvent::TvPowerOff => |body| body.on_tv_power_off,
            GoingOffEvent::RemotePower => |body| body.on_remote_power,
        };
        let mode = match resolve_system_field(meta.map(|m| &m.0), &profile_index, &bodies, field) {
            tisvlay_core::SystemSleepAction::None => continue,
            tisvlay_core::SystemSleepAction::Suspend => SleepMode::Suspend,
            tisvlay_core::SystemSleepAction::Sleep => SleepMode::Sleep,
        };
        if stream_armed.0.contains(&tv) {
            tracing::debug!(%tv, ?event, "a stream arms the TV");
            continue;
        }
        if pending.0.is_some() {
            tracing::debug!(%tv, ?event, "a sleep is already under way");
            continue;
        }
        tracing::info!(%tv, ?event, ?mode, "putting the PC to sleep");
        pending.0 = Some(clock.0);
        outbox.0.push(Effect::Sleep(SleepRequest { tv, mode }));
    }
}

/// Tell each live connection whose backend can pass the TV remote's keys
/// whether to, from its system profile's `remote_keys` (never for an
/// unmanaged TV): on connect (a new claim starts without) and whenever the
/// resolved value changes.
#[expect(
    clippy::type_complexity,
    reason = "bevy system: its Query types spell out the components it reads"
)]
pub(super) fn reconcile_remote_keys(
    mut commands: Commands,
    tvs: Query<(
        Entity,
        &TvId,
        &ConnectionHandle,
        &RemoteKeysSent,
        Option<&State<payload::Identity>>,
        Option<&State<payload::Meta>>,
        Has<Managed>,
    )>,
    connections: Query<
        (),
        Or<(
            Added<ConnectionHandle>,
            Changed<RemoteKeysSent>,
            Changed<State<payload::Identity>>,
        )>,
    >,
    mut inputs: SystemFieldInputs,
    profile_index: Res<ProfileIndex>,
    bodies: Query<&ProfileBody>,
) {
    if !inputs.changed() && connections.is_empty() {
        return;
    }
    for (entity, id, handle, sent, identity, meta, managed) in &tvs {
        if !identity.is_some_and(|i| i.capabilities.iter().any(|c| c == "remote_keys")) {
            continue;
        }
        let want = managed
            && resolve_system_field(meta.map(|m| &m.0), &profile_index, &bodies, |body| {
                body.remote_keys
            });
        if want != sent.0 && handle.cmd_tx.send(BackendCmd::SetRemoteKeys(want)).is_ok() {
            tracing::info!(tv = %id.0, remote_keys = want, "the remote's keys");
            commands.entity(entity).insert(RemoteKeysSent(want));
        }
    }
}

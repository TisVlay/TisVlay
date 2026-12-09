//! `MockConnection` — in-memory state machine with push-state subscription.
//!
//! Emulates the behavior of a real TV backend (like LG WebOS) closely enough
//! that the world's backend task, its published state and its reconnect
//! logic all exercise real code paths against it.

use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::Arc;
use tisvlay_core::{
    Capabilities, Error, HardwareId, InputInfo, MacAddress, PowerState, Result, TvConnection,
    TvEvent, TvState,
};
use tokio::sync::mpsc;

use crate::config::MockVendorConfig;
use crate::state::MockState;

/// Connection to a mock TV.
///
/// All state lives in an `Arc<Mutex<TvState>>` so a background task can
/// push updates through the subscription channel without borrowing
/// conflicts against the caller's `&mut self` during method calls.
#[derive(Debug)]
pub struct MockConnection {
    state: Arc<Mutex<TvState>>,
    /// Shared MockState pointer. Each new connection registers its
    /// `state` Arc and (on subscribe) its subscription `tx` here so
    /// `MockHandle::inject_*` methods can drive state changes outside
    /// the normal command path. Keyed by `address` below.
    shared: Arc<Mutex<MockState>>,
    /// Vendor address (e.g. `mock://living_room`) — the key into
    /// `shared.live_states` / `shared.subscription_txs`.
    address: String,
    connected: bool,
    /// Sender for pushing state updates to subscribers. Cloned into
    /// each state-mutating method so subscribers see cumulative state
    /// after every operation — matching LG's push model. Weak: the
    /// strong sender lives in `shared.subscription_txs`, so
    /// `MockHandle::cut_link` can end the stream from outside.
    subscription_tx: Option<mpsc::WeakUnboundedSender<TvState>>,
    /// This connection's event sender, weak for the same reason: the
    /// strong one lives in `shared.event_txs`.
    event_tx: Option<mpsc::WeakUnboundedSender<TvEvent>>,
    /// Pre-seeded hardware identity applied at connect time. Returned
    /// from [`TvConnection::hardware_id`]; `None` when no test has
    /// seeded one via `MockHandle::set_hardware_id`.
    hardware_id: Option<HardwareId>,
    /// Intermediate values pushed by `set_backlight` before the final
    /// target. Empty by default (snap behavior); populated from
    /// `MockVendorConfig::backlight_ramp_intermediates` to model TVs
    /// that ramp.
    backlight_ramp_intermediates: Vec<u8>,
    /// Delay between ramp steps. 0 → `yield_now` (instant); >0 →
    /// `tokio::time::sleep` so tests can interleave commands mid-ramp.
    backlight_ramp_step_delay: std::time::Duration,
    /// How long `power_off` takes at the TV. Sourced from
    /// [`MockVendorConfig::power_off_delay_ms`].
    power_off_delay: std::time::Duration,
    /// How long an in-place `power_on` takes. Sourced from
    /// [`MockVendorConfig::power_on_delay_ms`].
    power_on_delay: std::time::Duration,
    /// When `true`, [`TvConnection::subscribe_state`] returns
    /// `NotSupported`, modeling a poll-only backend. Sourced from
    /// [`MockVendorConfig::disable_subscription`].
    disable_subscription: bool,
    /// When `true`, `power_off` keeps `connected = true` — modeling a
    /// CEC-style bus that stays reachable in standby (Power ≠ Connected).
    /// Sourced from [`MockVendorConfig::reachable_in_standby`].
    reachable_in_standby: bool,
    /// What [`TvConnection::get_link_mac`] reports. Sourced from
    /// [`MockVendorConfig::link_mac`].
    link_mac: Option<String>,
}

impl MockConnection {
    /// Create a new mock connection from a vendor config.
    ///
    /// Initializes state from the config's `initial_*` fields and marks
    /// the connection as live. `hardware_id` is optionally seeded by
    /// the connector from state set via `MockHandle::set_hardware_id`.
    /// Registers the live state pointer in `shared` so
    /// `MockHandle::inject_*` can mutate it; reconnects overwrite the
    /// prior entry.
    pub(crate) fn new(
        config: &MockVendorConfig,
        hardware_id: Option<HardwareId>,
        shared: Arc<Mutex<MockState>>,
    ) -> Self {
        // Per-address override (set via
        // `MockHandle::set_initial_power_state_override`) takes
        // precedence over the vendor-config default. Survives
        // across reconnects so tests can model firmware that keeps
        // refusing a clean wake.
        let power = shared
            .lock()
            .initial_power_state_overrides
            .get(&config.address)
            .copied()
            .unwrap_or_else(|| PowerState::parse(&config.initial_power_state));
        let inputs: Vec<InputInfo> = config
            .inputs
            .iter()
            .map(|(id, label)| InputInfo {
                id: id.clone(),
                label: label.clone(),
                connected: true,
            })
            .collect();

        let mut state = TvState::new();
        state.update_power(power);
        state.volume = Some(config.initial_volume);
        state.muted = Some(false);
        state.current_input = Some(config.initial_input.clone());
        state.backlight = Some(config.initial_backlight);
        state.inputs = inputs;
        let state_arc = Arc::new(Mutex::new(state));

        shared
            .lock()
            .live_states
            .insert(config.address.clone(), state_arc.clone());

        Self {
            state: state_arc,
            shared,
            address: config.address.clone(),
            connected: true,
            subscription_tx: None,
            event_tx: None,
            hardware_id,
            backlight_ramp_intermediates: config.backlight_ramp_intermediates.clone(),
            backlight_ramp_step_delay: std::time::Duration::from_millis(
                config.backlight_ramp_step_delay_ms,
            ),
            power_off_delay: std::time::Duration::from_millis(config.power_off_delay_ms),
            power_on_delay: std::time::Duration::from_millis(config.power_on_delay_ms),
            disable_subscription: config.disable_subscription,
            reachable_in_standby: config.reachable_in_standby,
            link_mac: config.link_mac.clone(),
        }
    }

    /// Helper: mutate state under the lock and push the new snapshot
    /// to any active subscriber. Matches LG's behavior where every
    /// backend-initiated change results in a push event.
    fn mutate_and_push(&self, f: impl FnOnce(&mut TvState)) {
        push_state(&self.state, &self.subscription_tx, f);
    }

    /// Remove this connection's shared-state registrations, so its
    /// state and event streams end: on `close`, and on drop for a
    /// connection that was never closed.
    ///
    /// Without this, the sender registered in
    /// `shared.subscription_txs` during `subscribe_state` would
    /// outlive the connection and keep the channel alive forever —
    /// the subscription receiver would never return `None`, so the
    /// daemon's connection task would never emit its end-of-stream
    /// `Disconnected` event. Tests that assert the `state/link`
    /// payload reads `connected == false` after `power_off` would
    /// hang or see the wrong value.
    ///
    /// Only its own: a redial may already have registered the next
    /// connection to the same address, whose stream must stay open.
    /// A second call finds nothing left of its own to remove.
    fn deregister(&self) {
        let mut shared = self.shared.lock();
        if shared
            .live_states
            .get(&self.address)
            .is_some_and(|live| Arc::ptr_eq(live, &self.state))
        {
            shared.live_states.remove(&self.address);
        }
        let own = self
            .subscription_tx
            .as_ref()
            .and_then(mpsc::WeakUnboundedSender::upgrade);
        if let Some(own) = own
            && let Some(txs) = shared.subscription_txs.get_mut(&self.address)
        {
            txs.retain(|tx| !tx.same_channel(&own));
        }
        let own = self
            .event_tx
            .as_ref()
            .and_then(mpsc::WeakUnboundedSender::upgrade);
        if let Some(own) = own
            && let Some(txs) = shared.event_txs.get_mut(&self.address)
        {
            txs.retain(|tx| !tx.same_channel(&own));
        }
    }
}

impl Drop for MockConnection {
    fn drop(&mut self) {
        self.deregister();
    }
}

/// Free-function variant of [`MockConnection::mutate_and_push`] that
/// can be called from a spawned task (which can't capture
/// `&MockConnection` directly).
fn push_state(
    state: &Arc<Mutex<TvState>>,
    subscription_tx: &Option<mpsc::WeakUnboundedSender<TvState>>,
    f: impl FnOnce(&mut TvState),
) {
    let snapshot = {
        let mut state = state.lock();
        f(&mut state);
        state.clone()
    };
    if let Some(tx) = subscription_tx
        .as_ref()
        .and_then(mpsc::WeakUnboundedSender::upgrade)
    {
        let _ = tx.send(snapshot);
    }
}

#[async_trait]
impl TvConnection for MockConnection {
    fn vendor_id(&self) -> &'static str {
        crate::VENDOR_ID
    }

    fn is_connected(&self) -> bool {
        self.connected
    }

    async fn get_state(&mut self) -> Result<TvState> {
        if self.shared.lock().state_query_fails.contains(&self.address) {
            return Err(Error::RequestTimeout);
        }
        Ok(self.state.lock().clone())
    }

    async fn close(&mut self) -> Result<()> {
        self.connected = false;
        // Before the weak sender goes: it is how the connection finds
        // its own strong one in the shared state.
        self.deregister();
        self.subscription_tx = None;
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::STOCK
            | Capabilities::REMOTE_POWER
            | Capabilities::REMOTE_KEYS
            | Capabilities::WAKES_PC
    }

    fn hardware_id(&self) -> Option<HardwareId> {
        self.hardware_id.clone()
    }

    async fn get_link_mac(&mut self) -> Option<MacAddress> {
        self.shared
            .lock()
            .link_mac_calls
            .entry(self.address.clone())
            .or_default()
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.link_mac
            .as_deref()
            .and_then(|mac| MacAddress::parse(mac).ok())
    }

    // ------------------------------------------------------------------
    // Power
    // ------------------------------------------------------------------

    async fn power_off(&mut self) -> Result<()> {
        if !self.power_off_delay.is_zero() {
            tokio::time::sleep(self.power_off_delay).await;
        }
        // The link turns out dead under the command: nothing reached the
        // TV, so it reports nothing and stays as it was.
        if self.shared.lock().power_off_closes.contains(&self.address) {
            self.connected = false;
            return Err(Error::ConnectionClosed);
        }
        // A TV that goes off without saying so leaves the last report
        // as it was; the link still closes below.
        if !self
            .shared
            .lock()
            .power_off_unreported
            .contains(&self.address)
        {
            self.mutate_and_push(|s| {
                s.update_power(PowerState::Standby);
            });
        }
        // Network backends close the transport after power_off; a
        // reachable-in-standby (CEC-style) bus stays live — mirror the
        // backend the config asks us to model, matching CecConnection.
        if !self.reachable_in_standby {
            self.connected = false;
        }
        Ok(())
    }

    async fn power_on(&mut self) -> Result<()> {
        // Wake in place: a reachable-in-standby bus stays live in standby,
        // so the daemon wakes on this existing connection (no teardown).
        // Push Active as the wake result, matching CecConnection. A
        // network transport has no in-band power-on (LG wakes by WoL
        // only), so the trait default's refusal is what it answers.
        if !self.reachable_in_standby {
            return Err(Error::not_supported("power_on", Capabilities::POWER));
        }
        if self.shared.lock().power_on_closes.contains(&self.address) {
            self.connected = false;
            return Err(Error::ConnectionClosed);
        }
        if !self.power_on_delay.is_zero() {
            tokio::time::sleep(self.power_on_delay).await;
        }
        // A TV that ignores the wake: the send went out, the TV stays off.
        if self.shared.lock().power_on_ignored.contains(&self.address) {
            return Ok(());
        }
        self.mutate_and_push(|s| {
            s.update_power(PowerState::Active);
        });
        Ok(())
    }

    async fn get_power_state(&mut self) -> Result<PowerState> {
        // Return the raw enum directly. Re-deriving from
        // `(is_on, is_screen_on)` would collapse `ActiveStandby`
        // and `ScreenOff` to the same value — exactly the
        // information the daemon's pre-flight wake gate relies
        // on distinguishing.
        Ok(self.state.lock().power_state)
    }

    // ------------------------------------------------------------------
    // Screen
    // ------------------------------------------------------------------

    async fn screen_on(&mut self) -> Result<()> {
        // Bump the per-address call counter before any short-circuit
        // so tests can assert the daemon's verify-retry loop actually
        // iterated. Counter shared across reconnects via shared state.
        let (noop, counter) = {
            let mut state = self.shared.lock();
            let counter = state
                .screen_on_calls
                .entry(self.address.clone())
                .or_default()
                .clone();
            (state.screen_on_noop.contains(&self.address), counter)
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Tests can opt into "screen_on no-ops, returns Ok" by setting
        // the address in `screen_on_noop` via the handle. Models LG
        // firmware refusing to wake the panel from `ActiveStandby` /
        // `Standby` substates while still returning a non-Err
        // response — the exact condition the daemon's verify-retry-
        // escalate path is built to detect.
        if noop {
            return Ok(());
        }
        // Route through `update_power(Active)` so the raw PowerState
        // field stays consistent with the derived booleans — matches
        // how a real backend reports the substate transition.
        self.mutate_and_push(|s| s.update_power(PowerState::Active));
        Ok(())
    }

    async fn screen_off(&mut self) -> Result<()> {
        let (noop, counter) = {
            let mut state = self.shared.lock();
            let counter = state
                .screen_off_calls
                .entry(self.address.clone())
                .or_default()
                .clone();
            (state.screen_off_noop.contains(&self.address), counter)
        };
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The link turns out dead under the command, as a network TV's
        // does when an outage is first noticed by a send.
        if self.shared.lock().screen_off_closes.contains(&self.address) {
            self.connected = false;
            return Err(Error::ConnectionClosed);
        }
        // Parallel knob for `screen_off`: tests opt in via
        // `set_screen_off_noop` to model firmware that returns Ok
        // but doesn't blank the panel. Mirrors `screen_on_noop`.
        if noop {
            return Ok(());
        }
        self.mutate_and_push(|s| s.update_power(PowerState::ScreenOff));
        Ok(())
    }

    async fn is_screen_on(&mut self) -> Result<bool> {
        Ok(self.state.lock().is_screen_on)
    }

    // ------------------------------------------------------------------
    // Volume
    // ------------------------------------------------------------------

    async fn set_volume(&mut self, level: u8) -> Result<()> {
        let level = level.min(100);
        self.mutate_and_push(|s| s.volume = Some(level));
        Ok(())
    }

    async fn get_volume(&mut self) -> Result<u8> {
        Ok(self.state.lock().volume.unwrap_or(0))
    }

    async fn set_mute(&mut self, mute: bool) -> Result<()> {
        self.mutate_and_push(|s| s.muted = Some(mute));
        Ok(())
    }

    async fn is_muted(&mut self) -> Result<bool> {
        Ok(self.state.lock().muted.unwrap_or(false))
    }

    // ------------------------------------------------------------------
    // Input
    // ------------------------------------------------------------------

    async fn switch_input(&mut self, input_id: &str) -> Result<()> {
        // Validate against the known input list, matching LG's behavior.
        let exists = {
            let state = self.state.lock();
            state.inputs.iter().any(|i| i.id == input_id)
        };
        if !exists {
            return Err(Error::backend(
                crate::VENDOR_ID,
                format!("unknown input: {input_id}"),
            ));
        }
        // A TV that takes the switch and doesn't act on it, so the
        // daemon's restore stays pending across its retries.
        if self.shared.lock().switch_input_noop.contains(&self.address) {
            return Ok(());
        }
        let id = input_id.to_string();
        self.mutate_and_push(|s| s.current_input = Some(id));
        Ok(())
    }

    async fn get_current_input(&mut self) -> Result<Option<String>> {
        Ok(self.state.lock().current_input.clone())
    }

    async fn list_inputs(&mut self) -> Result<Vec<InputInfo>> {
        Ok(self.state.lock().inputs.clone())
    }

    // ------------------------------------------------------------------
    // Backlight
    // ------------------------------------------------------------------

    async fn set_backlight(&mut self, level: u8) -> Result<()> {
        let level = level.min(100);
        let intermediates = self.backlight_ramp_intermediates.clone();
        let delay = self.backlight_ramp_step_delay;

        if delay.is_zero() {
            // Synchronous ramp: push all values inline before
            // returning. Used by emit-ordering tests where the goal
            // is to exercise the daemon's state-key publish
            // sequencing under back-to-back pushes; timing doesn't
            // matter, just order.
            for v in intermediates {
                self.mutate_and_push(|s| s.backlight = Some(v.min(100)));
                tokio::task::yield_now().await;
            }
            self.mutate_and_push(|s| s.backlight = Some(level));
        } else {
            // Async ramp: return immediately, push intermediates over
            // time on a spawned task. Models real LG behavior — the
            // Luna `setSystemSettings` roundtrip completes well
            // before the TV finishes its physical backlight ramp, so
            // subscription pushes (`picture/backlight`) arrive AFTER
            // `set_backlight` returns. Tests that need to interleave
            // a new command mid-ramp depend on this asynchrony.
            let state = self.state.clone();
            let subscription_tx = self.subscription_tx.clone();
            tokio::spawn(async move {
                for v in intermediates {
                    push_state(&state, &subscription_tx, |s| s.backlight = Some(v.min(100)));
                    tokio::time::sleep(delay).await;
                }
                push_state(&state, &subscription_tx, |s| s.backlight = Some(level));
            });
        }
        Ok(())
    }

    async fn get_backlight(&mut self) -> Result<u8> {
        Ok(self.state.lock().backlight.unwrap_or(0))
    }

    // ------------------------------------------------------------------
    // Subscriptions
    // ------------------------------------------------------------------

    async fn subscribe_state(&mut self) -> Result<mpsc::UnboundedReceiver<TvState>> {
        // Poll-only mode: refuse the subscription, so state refreshes
        // only on reconnect and through the world's verify reads.
        if self.disable_subscription {
            return Err(Error::not_supported(
                "subscribe_state",
                Capabilities::empty(),
            ));
        }
        if self
            .shared
            .lock()
            .subscribe_state_fails
            .contains(&self.address)
        {
            return Err(Error::ConnectionClosed);
        }
        let (tx, rx) = mpsc::unbounded_channel();
        // Send an initial snapshot so subscribers see the current state
        // immediately — LG does the same after SSAP subscribe.
        let snapshot = self.state.lock().clone();
        let _ = tx.send(snapshot);
        // Register the sender in shared state so `MockHandle::inject_*`
        // can push state changes to this connection's subscriber. It is
        // the only strong one: dropping it there ends the stream.
        self.subscription_tx = Some(tx.downgrade());
        self.shared
            .lock()
            .subscription_txs
            .entry(self.address.clone())
            .or_default()
            .push(tx);
        Ok(rx)
    }

    async fn set_remote_keys(&mut self, on: bool) -> Result<()> {
        self.shared
            .lock()
            .remote_keys
            .insert(self.address.clone(), on);
        Ok(())
    }

    async fn subscribe_events(&mut self) -> Result<mpsc::UnboundedReceiver<TvEvent>> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.event_tx = Some(tx.downgrade());
        self.shared
            .lock()
            .event_txs
            .entry(self.address.clone())
            .or_default()
            .push(tx);
        Ok(rx)
    }
}

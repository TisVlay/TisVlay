//! `CecConnection` — a live CEC control handle for one TV.
//!
//! Surface: power (report state, turn off, and wake in place over the
//! live link, since the bus reaches the TV even in standby; the loop is
//! [`confirm`](crate::confirm)) and active-source input switching
//! (`Set Stream Path`). Everything else
//! stays at the trait's `NotSupported` default.

// External-input profile: this module handles CEC events from the TV, so
// indexing, arithmetic, string slicing and narrowing casts must be checked
// here (docs/build.md, Lint policy).
#![warn(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    clippy::cast_possible_truncation
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use linux_cec::message::Message;
use linux_cec::operand::{PowerStatus, UiCommand};
use linux_cec::{LogicalAddress, PhysicalAddress};
use tisvlay_core::{
    Capabilities, Error, InputInfo, PowerState, Result, TvConnection, TvEvent, TvState,
};
use tokio::sync::mpsc;

use crate::link::{CecLink, CecLinkOpener};

/// A transient monitor rx error backs off this long before retrying; the
/// loop gives up only after this many *consecutive* errors — separating a
/// momentary bus glitch (recover) from a wedged adapter (stop).
const MONITOR_MAX_ERRORS: u32 = 5;
const MONITOR_ERROR_BACKOFF: Duration = Duration::from_millis(500);

/// A held key repeats `<User Control Pressed>`; a power-key press this soon
/// after the last one, with no `<User Control Released>` between, is the
/// same press. CEC's repeat interval is well under it.
const POWER_KEY_REPEAT: Duration = Duration::from_secs(1);

/// Where the monitor task sends [`TvEvent`]s: the latest
/// `subscribe_events` channel, or nowhere before the first.
type EventSlot = Arc<Mutex<Option<mpsc::UnboundedSender<TvEvent>>>>;

/// A live CEC control handle for one TV.
#[derive(Debug)]
pub(crate) struct CecConnection {
    link: Box<dyn CecLink>,
    /// Shared with the `subscribe_state` monitor task so it can flip us to
    /// disconnected when its receive loop hits a real adapter disconnect —
    /// otherwise `is_connected()` (a static field the monitor can't reach)
    /// would stay `true` through an unplug, and the world's backend task,
    /// which checks it after each command, would take the link for live.
    /// `power_off` does NOT clear it: the CEC bus stays reachable in
    /// standby.
    connected: Arc<AtomicBool>,
    /// Retained so `subscribe_state` can open a second, follower-mode
    /// handle on the same device for the push-state receive loop.
    opener: Arc<dyn CecLinkOpener>,
    device: String,
    /// TV identity queried once at connect time (OSD name → model, vendor →
    /// manufacturer), returned synchronously via `hardware_id`. `None` when
    /// the TV answered nothing.
    hardware_id: Option<tisvlay_core::HardwareId>,
    /// Canonical vendor id for the tile (`lg`/…), resolved from the OUI at
    /// connect time; returned via `brand`. `None` when unresolved.
    brand: Option<String>,
    /// The `subscribe_state` monitor task. Aborted on drop so the state
    /// channel closes when the connection goes away — a closed state
    /// channel is what makes the world's backend task report the TV
    /// disconnected (e.g. on power-off). Without this the detached task
    /// would keep the channel open and the TV would read connected forever.
    monitor_task: Option<tokio::task::JoinHandle<()>>,
    /// Shared with the monitor task, which sees the remote's keys as well
    /// as the TV's power: `subscribe_events` fills it, in either order
    /// with `subscribe_state`.
    events: EventSlot,
    /// The adapter is a USB device that can let the TV wake the PC
    /// (`WAKES_PC`), as the connector read it from sysfs.
    wakes_pc: bool,
    /// The PC's physical address, which the monitor compares routes with
    /// to follow whether the TV is showing the PC.
    physical_address: PhysicalAddress,
    /// Whether the TV is showing the PC ([`Shown`]), shared with the monitor
    /// task: it follows the bus, and `power_on` marks the PC shown after a
    /// wake the TV answered.
    shown: Arc<AtomicBool>,
}

impl CecConnection {
    pub(crate) fn new(
        link: Box<dyn CecLink>,
        opener: Arc<dyn CecLinkOpener>,
        device: String,
        identity: crate::identity::CecIdentity,
    ) -> Self {
        Self {
            link,
            connected: Arc::new(AtomicBool::new(true)),
            opener,
            device,
            hardware_id: identity.hardware_id,
            brand: identity.brand,
            monitor_task: None,
            events: EventSlot::default(),
            wakes_pc: false,
            physical_address: crate::config::CecVendorConfig::default()
                .physical_address
                .to_linux(),
            shown: Arc::default(),
        }
    }

    /// Set the PC's physical address, as configured (HDMI 1 until set).
    #[must_use]
    pub(crate) fn with_physical_address(mut self, address: PhysicalAddress) -> Self {
        self.physical_address = address;
        self
    }

    /// Mark the adapter as one that can let the TV wake the PC.
    #[must_use]
    pub(crate) fn with_wakes_pc(mut self, wakes_pc: bool) -> Self {
        self.wakes_pc = wakes_pc;
        self
    }
}

impl Drop for CecConnection {
    fn drop(&mut self) {
        if let Some(task) = self.monitor_task.take() {
            task.abort();
        }
    }
}

/// Extract a [`PowerState`] from an unsolicited inbound CEC message, if it
/// carries one. `<Report Power Status>` is authoritative; `<Standby>` and
/// the source-active / One-Touch-Play messages are what a TV broadcasts
/// when its power changes on its own (e.g. via its own remote).
fn power_from_message(message: &Message) -> Option<PowerState> {
    match message {
        Message::ReportPowerStatus { status } => Some(map_power(*status)),
        Message::Standby => Some(PowerState::Standby),
        Message::ActiveSource { .. } | Message::ImageViewOn | Message::TextViewOn => {
            Some(PowerState::Active)
        }
        _ => None,
    }
}

/// Whether a key is the remote's power key, in the forms a TV sends for
/// "power off this device": LG's SIMPLINK sends `Power`, which like Power
/// Toggle is a toggle, and Power Off is unambiguous.
fn is_power_key(command: UiCommand) -> bool {
    matches!(
        command,
        UiCommand::Power | UiCommand::PowerToggleFunction | UiCommand::PowerOffFunction
    )
}

/// Whether a fresh power-key press means "power off this PC". A toggle
/// (Power, Power Toggle) does only while the TV is showing the PC: a TV
/// switching to the PC's input may send one to wake it, and that copy must
/// not put the PC to sleep (libcec's rule, `efe7d98c`). Power Off can't
/// mean a wake.
fn powers_off(command: UiCommand, shown: &Shown) -> bool {
    command == UiCommand::PowerOffFunction || shown.is_shown()
}

/// The remote's power key, debounced: one press however long the key is
/// held, since a held key repeats `<User Control Pressed>`.
#[derive(Debug, Default)]
struct PowerKey {
    /// When the power key was last seen pressed, while it may still be held.
    held_at: Option<Instant>,
}

impl PowerKey {
    /// The power key the TV's `message` freshly presses, if any. Another
    /// key or `<User Control Released>` ends the hold; so does a repeat
    /// later than [`POWER_KEY_REPEAT`].
    fn press(&mut self, message: &Message, now: Instant) -> Option<UiCommand> {
        match message {
            Message::UserControlPressed { ui_command } if is_power_key(*ui_command) => {
                let repeat = self
                    .held_at
                    .is_some_and(|at| now.saturating_duration_since(at) < POWER_KEY_REPEAT);
                self.held_at = Some(now);
                (!repeat).then_some(*ui_command)
            }
            Message::UserControlPressed { .. } | Message::UserControlReleased => {
                self.held_at = None;
                None
            }
            _ => None,
        }
    }
}

/// Whether the TV is showing this PC. The monitor follows it from the bus:
/// a route, a stream path or an active source names the address being
/// shown, and the PC is shown while that's its own; the TV going to standby
/// shows nothing. The monitor isn't counted on to hear the PC's own Active
/// Source, a frame the adapter sent and didn't receive, so the connection
/// sets the flag for a wake it sent (`CecConnection::power_on`).
#[derive(Debug)]
struct Shown {
    /// The PC's physical address.
    ours: PhysicalAddress,
    /// Shared with the connection.
    shown: Arc<AtomicBool>,
}

impl Shown {
    fn is_shown(&self) -> bool {
        self.shown.load(Ordering::SeqCst)
    }

    /// Follow `message` from `initiator`, any device on the bus: a route or
    /// a stream path from the TV, or another source's Active Source, which
    /// moves the TV off the PC.
    fn observe(&self, initiator: LogicalAddress, message: &Message) {
        let shown = match message {
            Message::RoutingChange {
                new_address: address,
                ..
            }
            | Message::RoutingInformation { address }
            | Message::SetStreamPath { address }
            | Message::ActiveSource { address } => *address == self.ours,
            Message::Standby
            | Message::ReportPowerStatus {
                status: PowerStatus::Standby,
            } if initiator == LogicalAddress::Tv => false,
            _ => return,
        };
        self.shown.store(shown, Ordering::SeqCst);
    }
}

/// Map a CEC `Report Power Status` operand onto tisvlay's [`PowerState`].
///
/// `ToOn` / `ToStandby` are CEC's in-transition states; mapping them onto
/// `WarmingUp` / `CoolingDown` is a deliberate approximation — CEC has no
/// projector-style light-source warmup, but these are the nearest
/// transient states the daemon's power machine already models.
pub(crate) fn map_power(status: PowerStatus) -> PowerState {
    match status {
        PowerStatus::On => PowerState::Active,
        PowerStatus::Standby => PowerState::Standby,
        PowerStatus::ToOn => PowerState::WarmingUp,
        PowerStatus::ToStandby => PowerState::CoolingDown,
        // `PowerStatus` is `#[non_exhaustive]`; treat anything new as unknown.
        _ => PowerState::Unknown,
    }
}

/// The HDMI ports a CEC backend offers as switch targets. CEC has no
/// portable input-enumeration query, so this is a fixed best-effort set
/// (most TVs expose `HDMI 1`–`HDMI 4`); the IDs map to physical addresses
/// in [`parse_hdmi_input`].
fn default_inputs() -> Vec<InputInfo> {
    (1..=4)
        .map(|n| InputInfo {
            id: format!("HDMI_{n}"),
            label: format!("HDMI {n}"),
            connected: true,
        })
        .collect()
}

/// Map an `HDMI_N` input id to the TV-relative physical address of that
/// port. A TV — the bus root, `0.0.0.0` — addresses its HDMI port N as
/// `N.0.0.0` = `N << 12`; valid ports are 1–15.
fn parse_hdmi_input(input_id: &str) -> Option<PhysicalAddress> {
    let n: u16 = input_id.strip_prefix("HDMI_")?.parse().ok()?;
    (1..=15)
        .contains(&n)
        .then(|| PhysicalAddress::from(n << 12))
}

#[async_trait]
impl TvConnection for CecConnection {
    fn vendor_id(&self) -> &'static str {
        crate::VENDOR_ID
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    async fn get_state(&mut self) -> Result<TvState> {
        let status = self.link.query_power().await?;
        let mut state = TvState::new();
        state.update_power(map_power(status));
        state.inputs = default_inputs();
        // `current_input` stays `None`: CEC has no portable "which input
        // is showing" query, so reporting unknown beats guessing.
        Ok(state)
    }

    async fn subscribe_state(&mut self) -> Result<mpsc::UnboundedReceiver<TvState>> {
        // Idempotency: abort any prior monitor before installing a new one,
        // so a re-subscribe never orphans a follower fd + its worker thread.
        if let Some(prev) = self.monitor_task.take() {
            prev.abort();
        }
        // Seed from the live power so the *first* push reflects reality. A
        // CEC follower fd only receives future broadcasts, unlike an SSAP
        // subscription that replays the current value — so without an
        // explicit initial push the daemon has no CEC power state until the
        // TV happens to broadcast, and a freshly-connected TV reads stale
        // standby. `connect` accepts a standby TV, so this reads the live
        // power (On / Standby / ToOn). A query that blips seeds Unknown,
        // which the world treats as needing a wake, rather than a guess.
        let initial = self
            .link
            .query_power()
            .await
            .map(map_power)
            .unwrap_or(PowerState::Unknown);
        // Open a second, follower-mode handle on the same device (see
        // `CecMonitor`): its blocking receive loop lives on a distinct fd,
        // so it can't starve the single-threaded worker the tx handle
        // transmits on.
        let monitor = self.opener.open_monitor(&self.device).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        // Shared with the task so a monitor-detected disconnect flips
        // `is_connected()`, which the world's backend task checks after
        // each command.
        let connected = Arc::clone(&self.connected);
        let events = Arc::clone(&self.events);
        // A TV that's on at subscribe is taken to be showing the PC: a
        // daemon restart sees no route until the TV next switches. Each
        // monitor gets a flag of its own, so one being aborted can't write
        // to its successor's.
        self.shown = Arc::new(AtomicBool::new(initial == PowerState::Active));
        let shown = Shown {
            ours: self.physical_address,
            shown: Arc::clone(&self.shown),
        };
        let task = tokio::spawn(async move {
            let mut power_key = PowerKey::default();
            // Running snapshot re-pushed on every power-relevant change. The
            // best-effort input set rides along; the daemon merges partial
            // fields, but a full snapshot keeps the contract identical to a
            // push backend like LG.
            let mut state = TvState::new();
            state.update_power(initial);
            state.inputs = default_inputs();
            // Push the initial snapshot right away (see the seed comment) so
            // clients don't read a stale power state between connect and the
            // first bus broadcast.
            if tx.send(state.clone()).is_err() {
                return;
            }
            // Consecutive rx errors *not separated by a received message*.
            // Only a real message (Ok(Some)) proves the adapter is healthy
            // and resets the count — an idle timeout (Ok(None)) neither
            // confirms health nor is an error, so it must NOT reset, or an
            // adapter that alternates error/timeout would never trip the
            // give-up threshold.
            let mut consecutive_errors = 0u32;
            loop {
                match monitor.recv().await {
                    Ok(Some((initiator, message))) => {
                        consecutive_errors = 0;
                        shown.observe(initiator, &message);
                        // Only the TV's own frames define its power: another
                        // device's Active Source or Standby says nothing of
                        // the TV's. Its key presses reach this follower
                        // only when addressed to us, so the power key is
                        // aimed here.
                        if initiator != LogicalAddress::Tv {
                            continue;
                        }
                        if let Some(power) = power_from_message(&message) {
                            state.update_power(power);
                            if tx.send(state.clone()).is_err() {
                                break; // daemon dropped the subscription
                            }
                        } else if let Some(command) = power_key.press(&message, Instant::now())
                            && powers_off(command, &shown)
                            && let Some(events) = events
                                .lock()
                                .expect("nothing panics while the event slot's lock is held")
                                .as_ref()
                        {
                            let _ = events.send(TvEvent::RemotePower);
                        }
                    }
                    // Idle beat: stop once the consumer is gone. Does NOT
                    // reset consecutive_errors (see the counter comment).
                    Ok(None) => {
                        if tx.is_closed() {
                            break;
                        }
                    }
                    Err(e) => {
                        // A real disconnect — or a sustained error burst on a
                        // wedged adapter — ends the stream AND marks the
                        // connection disconnected, so `is_connected()` flips
                        // and the closed stream reports the TV
                        // disconnected. A lone transient error
                        // (garbled frame, momentary EBUSY) backs off and
                        // retries rather than killing the subscription.
                        if matches!(e, Error::ConnectionClosed) {
                            connected.store(false, Ordering::SeqCst);
                            break;
                        }
                        consecutive_errors = consecutive_errors.saturating_add(1);
                        if consecutive_errors >= MONITOR_MAX_ERRORS {
                            connected.store(false, Ordering::SeqCst);
                            break;
                        }
                        tokio::time::sleep(MONITOR_ERROR_BACKOFF).await;
                    }
                }
            }
        });
        self.monitor_task = Some(task);
        Ok(rx)
    }

    async fn close(&mut self) -> Result<()> {
        // Mark the handle closed; the worker thread is torn down when the
        // boxed link drops with this connection. `close` itself stays
        // non-blocking, so the connection's task isn't held on a join.
        self.connected.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        // Power, the remote's power key through `subscribe_events`, its
        // other keys where the adapter has an RC device, and the wake where
        // it's a USB device that may wake the system. INPUT is not
        // advertised — see `CecBackend::capabilities` for why (CEC can't
        // reliably route to an arbitrary input; the `switch_input` impl is
        // kept dormant).
        let mut capabilities = Capabilities::POWER | Capabilities::REMOTE_POWER;
        capabilities.set(Capabilities::REMOTE_KEYS, self.link.has_rc());
        capabilities.set(Capabilities::WAKES_PC, self.wakes_pc);
        capabilities
    }

    async fn set_remote_keys(&mut self, on: bool) -> Result<()> {
        if !self.link.has_rc() {
            return Err(Error::not_supported(
                "set_remote_keys",
                Capabilities::REMOTE_KEYS,
            ));
        }
        self.link.set_rc_passthrough(on).await
    }

    async fn subscribe_events(&mut self) -> Result<mpsc::UnboundedReceiver<TvEvent>> {
        // The `subscribe_state` monitor sees the keys too, so this only
        // points it at a new channel: no second follower handle.
        let (tx, rx) = mpsc::unbounded_channel();
        *self
            .events
            .lock()
            .expect("nothing panics while the event slot's lock is held") = Some(tx);
        Ok(rx)
    }

    async fn power_off(&mut self) -> Result<()> {
        // Send Standby but stay connected: the CEC bus remains reachable in
        // standby (we can still query power and receive broadcasts), so this
        // changes only the power axis, not the connection. The daemon keeps
        // the connection for a `reachable_in_standby` backend.
        self.link.power_off().await
    }

    async fn power_on(&mut self) -> Result<()> {
        // Wake in place: the connection is still live in standby, so wake
        // the TV over the existing link instead of tearing it down and
        // re-opening it, which would flap `Connected` (a spurious
        // disconnect on a power-*on*). The loop re-sends Image View On on
        // the held link until the TV reports on or its window ends; the
        // daemon judges the wake from the state it leaves.
        let woke = crate::confirm::wake_until_on(
            &mut self.link,
            crate::confirm::IN_PLACE_WINDOW,
            crate::confirm::OnSendError::Resend,
        )
        .await?;
        if woke {
            // The wake announced the PC as the active source and the TV is
            // on. That is marked here and not left to the monitor: a
            // follower handle isn't counted on to hear a frame its own
            // adapter sent, and a TV needn't broadcast a route of its own
            // after One Touch Play. A wake the TV didn't answer leaves the
            // flag to the bus.
            self.shown.store(true, Ordering::SeqCst);
        } else {
            tracing::info!(device = %self.device, "the TV didn't report on after the wake");
        }
        Ok(())
    }

    async fn get_power_state(&mut self) -> Result<PowerState> {
        Ok(map_power(self.link.query_power().await?))
    }

    fn hardware_id(&self) -> Option<tisvlay_core::HardwareId> {
        self.hardware_id.clone()
    }

    fn brand(&self) -> Option<String> {
        self.brand.clone()
    }

    async fn switch_input(&mut self, input_id: &str) -> Result<()> {
        let address = parse_hdmi_input(input_id).ok_or_else(|| {
            Error::backend(
                crate::VENDOR_ID,
                format!("unknown CEC input {input_id:?} (expected HDMI_1..HDMI_15)"),
            )
        })?;
        self.link.set_stream_path(address).await
    }

    async fn list_inputs(&mut self) -> Result<Vec<InputInfo>> {
        // Best-effort fixed set — CEC can't enumerate the TV's ports.
        Ok(default_inputs())
    }

    async fn get_current_input(&mut self) -> Result<Option<String>> {
        // Not portably readable over CEC; report unknown.
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::{FakeCecLink, FakeCecLinkOpener};

    fn connection(power: PowerStatus) -> CecConnection {
        CecConnection::new(
            Box::new(FakeCecLink::new(power)),
            Arc::new(FakeCecLinkOpener::new(power)),
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        )
    }

    #[test]
    fn power_status_maps_to_power_state() {
        assert_eq!(map_power(PowerStatus::On), PowerState::Active);
        assert_eq!(map_power(PowerStatus::Standby), PowerState::Standby);
        assert_eq!(map_power(PowerStatus::ToOn), PowerState::WarmingUp);
        assert_eq!(map_power(PowerStatus::ToStandby), PowerState::CoolingDown);
    }

    #[tokio::test]
    async fn get_state_reports_live_power_and_inputs() {
        let mut conn = connection(PowerStatus::On);
        let state = conn.get_state().await.expect("state");
        assert_eq!(state.power_state, PowerState::Active);
        assert!(state.is_on);
        // CEC reports no volume/backlight — those Options stay None so
        // capability-gated clients hide the controls.
        assert_eq!(state.volume, None);
        assert_eq!(state.backlight, None);
        // Inputs are the best-effort HDMI set; current input is unknown.
        assert_eq!(state.inputs.len(), 4);
        assert_eq!(state.current_input, None);
    }

    #[tokio::test]
    async fn subscribe_state_pushes_power_changes_from_the_bus() {
        // The monitor replays an unsolicited <Standby> (what a TV
        // broadcasts when powered off at the set); the subscription must
        // push a snapshot flipped to Standby, with no poll involved.
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_script(vec![
            Message::Standby,
        ]));
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On)),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        let mut rx = conn.subscribe_state().await.expect("subscribe");
        // Initial snapshot: the live power (On → active) is pushed at once.
        let initial = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("initial pushed within 1s")
            .expect("subscription channel open");
        assert_eq!(initial.power_state, PowerState::Active);
        // Then the scripted <Standby> flips it.
        let state = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("state pushed within 1s")
            .expect("subscription channel open");
        assert_eq!(state.power_state, PowerState::Standby);
        // Full snapshot — the best-effort input set rides along.
        assert_eq!(state.inputs.len(), 4);
    }

    #[tokio::test]
    async fn dropping_connection_ends_the_subscription() {
        // The monitor task is a detached spawn; on connection drop it must
        // be aborted so the state channel closes. The world reports the
        // TV disconnected on that closure — without it a powered-off CEC
        // TV would read connected forever.
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_script(vec![]));
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On)),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        let mut rx = conn.subscribe_state().await.expect("subscribe");
        // Drain the initial snapshot the subscription pushes on connect.
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("initial pushed")
            .expect("channel open");
        drop(conn);
        assert!(
            rx.recv().await.is_none(),
            "state channel closes once the connection drops",
        );
    }

    #[tokio::test]
    async fn a_failed_power_query_seeds_unknown() {
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_script(Vec::new()));
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::Standby).with_failing_power_query()),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        let mut rx = conn.subscribe_state().await.expect("subscribe");
        let initial = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("initial pushed within 1s")
            .expect("subscription channel open");
        // Not Active: a standby TV mustn't read as on, or as showing the PC.
        assert_eq!(initial.power_state, PowerState::Unknown);
    }

    #[tokio::test]
    async fn subscribe_state_ignores_non_tv_initiators() {
        // A <Standby> that did not originate from the TV (an unrelated bus
        // device's) must not flip the reported power.
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_script_from(vec![(
            LogicalAddress::Tuner1,
            Message::Standby,
        )]));
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On)),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        let mut rx = conn.subscribe_state().await.expect("subscribe");
        // Drain the initial on-connect snapshot.
        let initial = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("initial pushed")
            .expect("channel open");
        assert_eq!(initial.power_state, PowerState::Active);
        // The Tuner1 <Standby> is filtered — no *further* push.
        let got = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
        assert!(
            got.is_err(),
            "a non-TV initiator must be filtered (no further push)"
        );
    }

    fn pressed(ui_command: UiCommand) -> Message {
        Message::UserControlPressed { ui_command }
    }

    /// A held power key is one press: its repeats count only after a
    /// release, another key, or a pause past the repeat window.
    #[test]
    fn the_power_key_is_debounced() {
        let start = Instant::now();
        let mut key = PowerKey::default();
        let power = Some(UiCommand::Power);
        assert_eq!(key.press(&pressed(UiCommand::Power), start), power);
        assert_eq!(
            key.press(&pressed(UiCommand::Power), start),
            None,
            "a repeat"
        );
        assert_eq!(key.press(&Message::UserControlReleased, start), None);
        assert_eq!(
            key.press(&pressed(UiCommand::Power), start),
            power,
            "after release"
        );
        assert_eq!(key.press(&pressed(UiCommand::Up), start), None);
        assert_eq!(
            key.press(&pressed(UiCommand::Power), start),
            power,
            "after a key"
        );
        assert_eq!(
            key.press(
                &pressed(UiCommand::Power),
                start.checked_add(POWER_KEY_REPEAT).unwrap()
            ),
            power,
            "after a pause"
        );
        assert_eq!(
            key.press(&pressed(UiCommand::Up), start),
            None,
            "not the power key"
        );
        assert_eq!(
            key.press(&pressed(UiCommand::PowerOffFunction), start),
            Some(UiCommand::PowerOffFunction)
        );
        assert_eq!(key.press(&Message::UserControlReleased, start), None);
        assert_eq!(
            key.press(&pressed(UiCommand::PowerToggleFunction), start),
            Some(UiCommand::PowerToggleFunction)
        );
        assert_eq!(
            key.press(&pressed(UiCommand::PowerOnFunction), start),
            None,
            "an on never sleeps the PC"
        );
    }

    /// The PC's physical address in these tests: HDMI 1.
    fn ours() -> PhysicalAddress {
        PhysicalAddress::from(0x1000)
    }

    /// A flag for the PC at [`ours`], starting as `shown`.
    fn shown_flag(shown: bool) -> Shown {
        Shown {
            ours: ours(),
            shown: Arc::new(AtomicBool::new(shown)),
        }
    }

    /// Routes, stream paths and active sources move the TV onto or off the
    /// PC, from any device; the TV's standby shows nothing.
    #[test]
    fn shown_follows_the_bus() {
        let shown = shown_flag(false);
        let other = PhysicalAddress::from(0x4000);
        shown.observe(
            LogicalAddress::Tv,
            &Message::SetStreamPath { address: ours() },
        );
        assert!(shown.is_shown(), "a stream path to the PC");
        shown.observe(
            LogicalAddress::PlaybackDevice1,
            &Message::ActiveSource { address: other },
        );
        assert!(!shown.is_shown(), "another source's Active Source");
        shown.observe(
            LogicalAddress::Tv,
            &Message::RoutingChange {
                original_address: other,
                new_address: ours(),
            },
        );
        assert!(shown.is_shown(), "a route to the PC");
        shown.observe(LogicalAddress::Tv, &Message::Standby);
        assert!(!shown.is_shown(), "the TV's standby");
        shown.observe(
            LogicalAddress::PlaybackDevice2,
            &Message::ActiveSource { address: ours() },
        );
        assert!(shown.is_shown(), "an Active Source naming the PC's address");
        shown.observe(LogicalAddress::PlaybackDevice1, &Message::Standby);
        assert!(shown.is_shown(), "another device's standby isn't the TV's");
    }

    /// A toggle powers the PC off only while shown; Power Off always does.
    #[test]
    fn only_power_off_acts_unshown() {
        let unshown = shown_flag(false);
        let shown = shown_flag(true);
        for toggle in [UiCommand::Power, UiCommand::PowerToggleFunction] {
            assert!(!powers_off(toggle, &unshown), "{toggle:?} may be a wake");
            assert!(powers_off(toggle, &shown), "{toggle:?} while shown");
        }
        assert!(powers_off(UiCommand::PowerOffFunction, &unshown));
    }

    /// The monitor drops a toggle the TV sends while it isn't showing the
    /// PC (the wake press), and acts on one once a stream path names the PC;
    /// Power Off acts either way.
    #[tokio::test]
    async fn a_toggle_counts_only_while_the_pc_is_shown() {
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_script_from(vec![
            (LogicalAddress::Tv, Message::Standby),
            (LogicalAddress::Tv, pressed(UiCommand::Power)),
            (LogicalAddress::Tv, Message::UserControlReleased),
            (LogicalAddress::Tv, pressed(UiCommand::PowerOffFunction)),
            (LogicalAddress::Tv, Message::UserControlReleased),
            (
                LogicalAddress::Tv,
                Message::SetStreamPath {
                    address: PhysicalAddress::from(0x1000),
                },
            ),
            (LogicalAddress::Tv, pressed(UiCommand::PowerToggleFunction)),
        ]));
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On)),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        )
        .with_physical_address(PhysicalAddress::from(0x1000));
        let mut events = conn.subscribe_events().await.expect("subscribe events");
        let _state = conn.subscribe_state().await.expect("subscribe state");
        for press in ["Power Off, unshown", "the toggle, shown"] {
            let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap_or_else(|_| panic!("{press} within 1s"))
                .expect("event channel open");
            assert_eq!(event, TvEvent::RemotePower, "{press}");
        }
        let more = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
        assert!(more.is_err(), "the unshown toggle: {more:?}");
    }

    /// A TV that showed the PC, was powered off and has broadcast its
    /// standby, then is sent a wake and a toggle from its remote. The wake
    /// lands unless `ignores_wakes`. Returns whether the toggle was reported
    /// as the remote's power key.
    ///
    /// The bus carries nothing between the standby and the toggle: the fake
    /// monitor, like a follower handle, hears none of what the link sends,
    /// and this TV broadcasts no route as it comes on.
    async fn toggle_counts_after_a_wake(ignores_wakes: bool) -> bool {
        let opener = Arc::new(FakeCecLinkOpener::new(PowerStatus::On));
        let bus = opener.monitor_feed();
        let link = FakeCecLink::new(PowerStatus::On).with_ignored_wakes(if ignores_wakes {
            usize::MAX
        } else {
            0
        });
        let mut conn = CecConnection::new(
            Box::new(link),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        )
        .with_physical_address(ours());
        let mut events = conn.subscribe_events().await.expect("subscribe events");
        let mut state = conn.subscribe_state().await.expect("subscribe state");
        conn.power_off().await.expect("power off");
        bus.send((LogicalAddress::Tv, Message::Standby))
            .expect("the monitor holds the feed");
        // The monitor has followed the standby once it pushes it.
        for power in [PowerState::Active, PowerState::Standby] {
            let pushed = tokio::time::timeout(Duration::from_secs(1), state.recv())
                .await
                .expect("a state push within 1s")
                .expect("state channel open");
            assert_eq!(pushed.power_state, power);
        }
        conn.power_on().await.expect("power on");
        bus.send((LogicalAddress::Tv, pressed(UiCommand::Power)))
            .expect("the monitor holds the feed");
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(event) => {
                assert_eq!(event, Some(TvEvent::RemotePower));
                true
            }
            Err(_) => false,
        }
    }

    /// A wake the TV answers shows the PC again, with no word from the bus:
    /// the toggle that follows powers the PC off.
    #[tokio::test(start_paused = true)]
    async fn a_wake_the_tv_answers_shows_the_pc() {
        assert!(toggle_counts_after_a_wake(false).await);
    }

    /// A wake the TV never answers leaves it showing nothing, so the toggle
    /// may still be the TV waking the PC.
    #[tokio::test(start_paused = true)]
    async fn a_wake_the_tv_ignores_leaves_the_pc_unshown() {
        assert!(!toggle_counts_after_a_wake(true).await);
    }

    /// The monitor reports the TV's power-key presses as events, one per
    /// press, and ignores another device's.
    #[tokio::test]
    async fn subscribe_events_reports_the_remote_power_key() {
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_script_from(vec![
            (LogicalAddress::Tv, pressed(UiCommand::Power)),
            (LogicalAddress::Tv, pressed(UiCommand::Power)),
            (LogicalAddress::Tv, Message::UserControlReleased),
            (LogicalAddress::PlaybackDevice1, pressed(UiCommand::Power)),
            (LogicalAddress::Tv, pressed(UiCommand::Power)),
        ]));
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On)),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        assert!(conn.capabilities().contains(Capabilities::REMOTE_POWER));
        // Events first: the fake monitor runs its script at once.
        let mut events = conn.subscribe_events().await.expect("subscribe events");
        let _state = conn.subscribe_state().await.expect("subscribe state");
        for _ in 0..2 {
            let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("a press within 1s")
                .expect("event channel open");
            assert_eq!(event, TvEvent::RemotePower);
        }
        let more = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
        assert!(
            more.is_err(),
            "a repeat or another device's press: {more:?}"
        );
    }

    #[tokio::test]
    async fn monitor_disconnect_flips_is_connected() {
        // A monitor `recv` that returns `ConnectionClosed` (adapter unplugged
        // mid-subscription) must flip the shared connected flag, so the
        // daemon's subscription-end path can report the TV disconnected —
        // `is_connected()` can't stay a static `true`.
        let opener = Arc::new(FakeCecLinkOpener::with_monitor_disconnect());
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On)),
            opener,
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        assert!(conn.is_connected(), "starts connected");
        let _rx = conn.subscribe_state().await.expect("subscribe");
        // The monitor hits ConnectionClosed on its first recv and flips the
        // flag; poll (bounded) until the detached task lands the store.
        for _ in 0..50 {
            if !conn.is_connected() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !conn.is_connected(),
            "a monitor disconnect flips is_connected() to false",
        );
    }

    #[tokio::test]
    async fn power_off_sends_standby_but_stays_connected() {
        // The bus is reachable in standby, so power_off changes only the
        // power axis — the connection stays live (Power ≠ Connected).
        let mut conn = connection(PowerStatus::On);
        conn.power_off().await.expect("power off");
        assert!(conn.is_connected(), "connection survives standby");
        // The fake flips to standby; a fresh state read reflects it.
        assert_eq!(
            conn.get_power_state().await.expect("power state"),
            PowerState::Standby
        );
    }

    #[tokio::test]
    async fn hardware_id_and_brand_from_connect_identity() {
        // The connection returns the identity queried at connect time via
        // `hardware_id` (OSD name → model, vendor → manufacturer) + `brand`.
        let link = FakeCecLink::new(PowerStatus::On)
            .with_identity("OLED42C3PU", Some(linux_cec::VendorId([0x00, 0xE0, 0x91])));
        let identity = crate::identity::query(&link).await;
        let conn = CecConnection::new(
            Box::new(link),
            Arc::new(FakeCecLinkOpener::new(PowerStatus::On)),
            "/dev/cec0".to_string(),
            identity,
        );
        let hw = conn.hardware_id().expect("hardware id");
        assert_eq!(hw.model.as_deref(), Some("OLED42C3PU"));
        assert_eq!(hw.manufacturer.as_deref(), Some("LG"));
        assert_eq!(conn.brand().as_deref(), Some("lg"));
    }

    #[tokio::test]
    async fn hardware_id_absent_without_identity() {
        // A link that reports nothing → no hardware id, no brand.
        let conn = connection(PowerStatus::On);
        assert!(conn.hardware_id().is_none());
        assert!(conn.brand().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn power_on_wakes_in_place_on_the_existing_link() {
        // A standby-but-connected TV: power_on sends Image View On on the
        // existing link (no reconnect) and the TV comes up, still connected.
        // This is what lets the daemon wake a reachable-in-standby TV without
        // flapping Connected on a power-on.
        let mut conn = connection(PowerStatus::Standby);
        assert!(conn.is_connected());
        conn.power_on().await.expect("power on");
        assert!(conn.is_connected(), "connection is kept across the wake");
        assert_eq!(
            conn.get_power_state().await.expect("power state"),
            PowerState::Active,
            "Image View On woke the TV on the existing link",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn power_on_resends_in_place_until_the_tv_wakes() {
        // The TV drops the first two Image View On frames: the in-place wake
        // keeps re-sending on the held link and the third lands.
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::Standby).with_ignored_wakes(2)),
            Arc::new(FakeCecLinkOpener::new(PowerStatus::Standby)),
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        conn.power_on().await.expect("power on");
        assert_eq!(
            conn.get_power_state().await.expect("power state"),
            PowerState::Active
        );
    }

    #[tokio::test(start_paused = true)]
    async fn power_on_returns_when_its_window_ends_with_the_tv_still_off() {
        // A TV that never takes the frame: the wake gives up when its window
        // ends and reports success at the link level, leaving the verdict
        // (the TV is still in standby) to the daemon.
        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::Standby).with_ignored_wakes(usize::MAX)),
            Arc::new(FakeCecLinkOpener::new(PowerStatus::Standby)),
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        let t0 = tokio::time::Instant::now();
        conn.power_on().await.expect("power on");
        assert!(t0.elapsed() >= crate::confirm::IN_PLACE_WINDOW);
        assert!(conn.is_connected());
        assert_eq!(
            conn.get_power_state().await.expect("power state"),
            PowerState::Standby
        );
    }

    #[tokio::test]
    async fn close_is_non_blocking_and_marks_disconnected() {
        let mut conn = connection(PowerStatus::On);
        conn.close().await.expect("close");
        assert!(!conn.is_connected());
    }

    #[test]
    fn capabilities_are_power_and_the_remote() {
        // INPUT is not advertised (see `CecBackend::capabilities`).
        let conn = connection(PowerStatus::On);
        assert_eq!(
            conn.capabilities(),
            Capabilities::POWER | Capabilities::REMOTE_POWER | Capabilities::REMOTE_KEYS
        );
    }

    /// The remote's keys need the adapter's RC device: without one, the
    /// capability is off and the setter refuses.
    #[tokio::test]
    async fn remote_keys_need_the_adapters_rc_device() {
        let mut conn = connection(PowerStatus::On);
        conn.set_remote_keys(true).await.expect("an RC adapter");

        let mut conn = CecConnection::new(
            Box::new(FakeCecLink::new(PowerStatus::On).without_rc()),
            Arc::new(FakeCecLinkOpener::new(PowerStatus::On)),
            "/dev/cec0".to_string(),
            crate::identity::CecIdentity::default(),
        );
        assert!(!conn.capabilities().contains(Capabilities::REMOTE_KEYS));
        assert!(matches!(
            conn.set_remote_keys(true).await,
            Err(Error::NotSupported { .. })
        ));
    }

    #[test]
    fn parse_hdmi_input_maps_ports_to_physical_addresses() {
        assert_eq!(
            parse_hdmi_input("HDMI_1"),
            Some(PhysicalAddress::from(0x1000))
        );
        assert_eq!(
            parse_hdmi_input("HDMI_2"),
            Some(PhysicalAddress::from(0x2000))
        );
        assert_eq!(
            parse_hdmi_input("HDMI_4"),
            Some(PhysicalAddress::from(0x4000))
        );
        // Out of range / malformed → no address.
        assert_eq!(parse_hdmi_input("HDMI_0"), None);
        assert_eq!(parse_hdmi_input("HDMI_16"), None);
        assert_eq!(parse_hdmi_input("HDMI_x"), None);
        assert_eq!(parse_hdmi_input("VGA_1"), None);
    }

    #[tokio::test]
    async fn switch_input_accepts_hdmi_port() {
        let mut conn = connection(PowerStatus::On);
        assert!(conn.switch_input("HDMI_2").await.is_ok());
    }

    #[tokio::test]
    async fn switch_input_rejects_unknown_input() {
        let mut conn = connection(PowerStatus::On);
        assert!(conn.switch_input("not-a-port").await.is_err());
    }

    #[tokio::test]
    async fn list_inputs_returns_the_hdmi_ports() {
        let mut conn = connection(PowerStatus::On);
        let inputs = conn.list_inputs().await.expect("inputs");
        let ids: Vec<_> = inputs.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["HDMI_1", "HDMI_2", "HDMI_3", "HDMI_4"]);
    }

    /// Input ids arrive over the wire from any client; none may panic.
    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn parse_hdmi_input_never_panics(input_id in any::<String>()) {
                let _ = parse_hdmi_input(&input_id);
            }
        }
    }
}

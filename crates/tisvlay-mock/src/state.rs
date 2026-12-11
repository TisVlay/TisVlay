//! Shared state for the mock backend.
//!
//! **Mock test-double machinery — not the backend pattern.** A real
//! backend keeps its state inside its connection; `MockState` is
//! externalized only so the test handle can drive it. Don't replicate
//! this shape when cloning mock as a skeleton.
//!
//! `MockState` is the single source of truth for everything a test can
//! control about the mock backend: which TVs are "on the network"
//! (discoverable), and the current state of any in-flight pairing
//! sessions. It is wrapped in an `Arc<Mutex<MockState>>` and shared
//! between [`MockConnector`](crate::MockConnector) (which reads it
//! during `discover()` / `start_pairing()` / `connect()`) and
//! [`MockHandle`](crate::MockHandle) (which tests use to drive the
//! state explicitly).
//!
//! # Concurrency
//!
//! The state is guarded by a `parking_lot::Mutex`, not a
//! `tokio::sync::Mutex`. Critical sections are brief (single-method
//! scope) and must never span an `.await` point. Tests call handle
//! methods synchronously between awaits, so there is no deadlock
//! risk by construction. `parking_lot::Mutex` has no poisoning and
//! a smaller / faster implementation than `std::sync::Mutex` for
//! hot code paths, matching how real backends keep their internal
//! state.
//!
//! # Invariants
//!
//! - Keys in `pairing_outcomes` are TV IDs (same string space as
//!   `DiscoveredTv::id`). A pairing outcome set by the handle before
//!   a pairing session starts will be consumed by the next
//!   `start_pairing()` call for that TV.
//! - `discovered` is a `Vec`, not a `HashMap`, because order matters
//!   to some tests (e.g., "pick the first discovered TV").

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;
use tisvlay_core::{DiscoveredTv, HardwareId, PowerState, TvEvent, TvState};
use tokio::sync::mpsc;

use crate::pairing::PairingOutcome;

/// All test-controllable state for the mock backend.
#[derive(Debug, Default)]
pub(crate) struct MockState {
    /// TVs currently "visible on the network". Returned in order by
    /// `MockDiscovery::discover()`.
    pub(crate) discovered: Vec<DiscoveredTv>,

    /// Pre-seeded pairing outcomes keyed by TV ID. When
    /// `MockConnector::start_pairing()` runs for a TV whose ID is in
    /// this map, the outcome is consumed and drives the pairing
    /// state machine. If no outcome is set by then, the session waits
    /// to be cancelled, or completes on a submitted input, until the
    /// last handle drops: a `simulate_user_*` call made after it
    /// started seeds the next one.
    pub(crate) pairing_outcomes: HashMap<String, PairingOutcome>,

    /// Hardware identities pre-seeded by tests, keyed by the mock TV
    /// address (which doubles as the TV ID for mock TVs — see
    /// `MockConnector::start_pairing`). Returned from
    /// [`TvConnection::hardware_id`](tisvlay_core::TvConnection::hardware_id)
    /// on any connection opened to that address.
    pub(crate) hardware_ids: HashMap<String, HardwareId>,

    /// Optional delay injected before `MockConnector::connect()` returns.
    /// Simulates a slow or unreachable TV for testing shutdown behavior.
    pub(crate) connect_delay: Option<Duration>,

    /// Live `TvState` per mock TV address. Inserted when
    /// `MockConnector::connect` opens a connection so
    /// [`MockHandle::inject_power_state`](crate::handle::MockHandle::inject_power_state)
    /// can drive state changes that aren't a direct response to a
    /// daemon command (e.g., the TV auto-power-off after Screen Off).
    /// Reconnects overwrite the prior entry.
    pub(crate) live_states: HashMap<String, Arc<Mutex<TvState>>>,

    /// Live subscription senders per mock TV address. Inserted when
    /// `MockConnection::subscribe_state` is called, and the only strong
    /// sender of each stream: a connection removes its own when it
    /// drops, and [`MockHandle::cut_link`](crate::handle::MockHandle::cut_link)
    /// removes them to end the stream from outside.
    pub(crate) subscription_txs: HashMap<String, Vec<mpsc::UnboundedSender<TvState>>>,

    /// Live event senders per mock TV address, registered by
    /// `MockConnection::subscribe_events` for
    /// [`MockHandle::press_remote_power`](crate::handle::MockHandle::press_remote_power).
    pub(crate) event_txs: HashMap<String, Vec<mpsc::UnboundedSender<TvEvent>>>,

    /// The last `set_remote_keys` per mock TV address, for
    /// [`MockHandle::remote_keys`](crate::handle::MockHandle::remote_keys).
    /// Kept across reconnects.
    pub(crate) remote_keys: HashMap<String, bool>,

    /// Addresses where `MockConnection::screen_on` should return `Ok`
    /// without mutating state. Set via
    /// [`MockHandle::set_screen_on_noop`](crate::handle::MockHandle::set_screen_on_noop)
    /// so tests can model LG firmware's "screen_on no-ops when the TV
    /// has slipped past the screen-off substate" behavior — needed to
    /// genuinely exercise the daemon's verify-retry-escalate path
    /// (mock's default flips `is_screen_on=true`, which otherwise
    /// lets verify succeed on the first attempt).
    pub(crate) screen_on_noop: std::collections::HashSet<String>,

    /// Addresses where `MockConnection::screen_off` should return
    /// `Ok` without mutating state. Set via
    /// [`MockHandle::set_screen_off_noop`](crate::handle::MockHandle::set_screen_off_noop)
    /// to model firmware that returns Ok on the wire but doesn't
    /// blank the panel. Needed for the reliable `screen_off`
    /// verify-retry tests, mirroring the `screen_on_noop` knob.
    pub(crate) screen_off_noop: std::collections::HashSet<String>,

    /// Per-address flag: an in-band `power_on` finds the link closing
    /// under it, so it closes the connection and fails with
    /// `ConnectionClosed`. Set via
    /// [`MockHandle::set_power_on_closes`](crate::handle::MockHandle::set_power_on_closes).
    pub(crate) power_on_closes: std::collections::HashSet<String>,

    /// Per-address flag: the TV answers a dial and turns it down, so
    /// `MockConnector::connect` fails with `NotRegistered`. Set via
    /// [`MockHandle::set_key_rejected`](crate::handle::MockHandle::set_key_rejected).
    pub(crate) key_rejected: std::collections::HashSet<String>,

    /// Per-address flag: `switch_input` returns `Ok` without switching.
    /// Set via
    /// [`MockHandle::set_switch_input_noop`](crate::handle::MockHandle::set_switch_input_noop).
    pub(crate) switch_input_noop: std::collections::HashSet<String>,

    /// Per-address flag: `power_off` closes the link without pushing a
    /// standby report first. Set via
    /// [`MockHandle::set_power_off_unreported`](crate::handle::MockHandle::set_power_off_unreported).
    pub(crate) power_off_unreported: std::collections::HashSet<String>,

    /// Per-address flag: `power_off` finds the link dead under it, so it
    /// closes the connection and fails with `ConnectionClosed`. Set via
    /// [`MockHandle::set_power_off_closes`](crate::handle::MockHandle::set_power_off_closes).
    pub(crate) power_off_closes: std::collections::HashSet<String>,

    /// Per-address flag: `screen_off` finds the link dead under it, so
    /// it closes the connection and fails with `ConnectionClosed`. Set via
    /// [`MockHandle::set_screen_off_closes`](crate::handle::MockHandle::set_screen_off_closes).
    pub(crate) screen_off_closes: std::collections::HashSet<String>,

    /// Per-address flag: an in-band `power_on` returns `Ok` but the TV
    /// stays off, as one that ignores the wake does. Set via
    /// [`MockHandle::set_power_on_ignored`](crate::handle::MockHandle::set_power_on_ignored).
    pub(crate) power_on_ignored: std::collections::HashSet<String>,

    /// Per-address flag: `get_state` times out, as a CEC power query can
    /// while the TV is busy coming on. Set via
    /// [`MockHandle::set_state_query_fails`](crate::handle::MockHandle::set_state_query_fails).
    pub(crate) state_query_fails: std::collections::HashSet<String>,

    /// Per-address flag: `subscribe_state` fails with `ConnectionClosed`,
    /// as a link that closes between a dial's state read and its
    /// subscription does. Set via
    /// [`MockHandle::set_subscribe_state_fails`](crate::handle::MockHandle::set_subscribe_state_fails).
    pub(crate) subscribe_state_fails: std::collections::HashSet<String>,

    /// Per-address flag: the network between the PC and the TV is down,
    /// so `MockConnector::connect` fails with `NetworkUnreachable`. Set via
    /// [`MockHandle::set_unreachable`](crate::handle::MockHandle::set_unreachable).
    pub(crate) unreachable: std::collections::HashSet<String>,

    /// Per-address override for the `PowerState` a new
    /// `MockConnection` initializes with at construct-time. When
    /// present, takes precedence over `MockVendorConfig::initial_power_state`
    /// and survives across reconnects.
    ///
    /// Models firmware that refuses to fully wake a TV after a
    /// recent remote-off — the daemon's `power_on` succeeds at the
    /// WS level (a new `MockConnection` is created) but the LG
    /// firmware reports a wake-preflight substate that never
    /// transitions to `Active`: a TV that wakes into a wake-needy
    /// substate, for the verify and escalation tests.
    pub(crate) initial_power_state_overrides: HashMap<String, PowerState>,

    /// Per-address call counter for `MockConnection::screen_on`
    /// invocations. Incremented before the `screen_on_noop` short-
    /// circuit so tests can assert the daemon's verify-retry loop
    /// actually iterated rather than passing tautologically when
    /// cached state happens to match.
    pub(crate) screen_on_calls: HashMap<String, Arc<AtomicUsize>>,

    /// Parallel counter for `MockConnection::screen_off`. Same
    /// rationale.
    pub(crate) screen_off_calls: HashMap<String, Arc<AtomicUsize>>,

    /// Per-address counter of `MockConnector::connect` invocations, so
    /// tests can assert an idempotent `power_on` did NOT tear down and
    /// rebuild a live connection. Shared across reconnects via shared state.
    pub(crate) connect_calls: HashMap<String, Arc<AtomicUsize>>,

    /// Per-address counter of `get_link_mac` reads, so tests can assert
    /// the daemon asks only on pairing dials.
    pub(crate) link_mac_calls: HashMap<String, Arc<AtomicUsize>>,
}

impl MockState {
    /// Create an empty state.
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

//! `MockConnector` — factory for [`MockConnection`] instances.
//!
//! The connector shares a `MockState` with [`MockHandle`](crate::MockHandle)
//! so test code can drive discovery and pairing outcomes out-of-band.
//! Production builds get theirs from
//! [`new_production_parts()`](crate::new_production_parts), which creates a
//! fresh state with no handle; the mock is registered but has an
//! empty network and no pre-seeded pairing outcomes.

use async_trait::async_trait;
use parking_lot::Mutex;
use std::sync::Arc;
use tisvlay_core::{
    Credentials, Error, LocalDevice, PairingCommand, PairingError, PairingSession, PairingState,
    Result, Transport, TvConnection, TvConnector, VendorConfig,
};
use tokio::sync::watch;
use tracing::instrument;

use crate::config::MockVendorConfig;
use crate::connection::MockConnection;
use crate::pairing::PairingOutcome;
use crate::state::MockState;

/// Factory for mock TV connections.
///
/// Holds a shared `MockState` used for discovery and pairing
/// outcome lookup.
#[derive(Debug)]
pub struct MockConnector {
    pub(crate) state: Arc<Mutex<MockState>>,
    /// Closes when the last [`MockHandle`](crate::MockHandle) is dropped,
    /// which is the bound of a pairing prompt with no seeded outcome.
    answerer: watch::Receiver<()>,
}

/// The answerer of a connector no handle drives: already closed.
pub(crate) fn no_answerer() -> watch::Receiver<()> {
    watch::channel(()).1
}

impl MockConnector {
    /// Create a new mock connector with a fresh, empty state.
    ///
    /// No handle shares this state, so test hooks are inaccessible.
    pub fn new() -> Self {
        Self::from_state(Arc::new(Mutex::new(MockState::new())), no_answerer())
    }

    /// Wrap an existing shared state. Used by
    /// [`new_test_parts`](crate::new_test_parts) so the connector
    /// and handle share state, and by
    /// [`new_production_parts`](crate::new_production_parts).
    pub(crate) fn from_state(state: Arc<Mutex<MockState>>, answerer: watch::Receiver<()>) -> Self {
        Self { state, answerer }
    }
}

impl Default for MockConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TvConnector for MockConnector {
    fn transport(&self) -> Transport {
        // Even though the mock doesn't use actual network traffic, we
        // report Network so carrier/route events still apply to it.
        // This lets network-monitoring tests exercise the real code
        // paths (InterfaceDown → disconnect → InterfaceUp → reconnect).
        Transport::Network
    }

    fn survives_source_ip_change(&self) -> bool {
        // Match LG's behavior so NIC-failover tests follow the same
        // reconnect path the real backend would.
        false
    }

    fn reachable_in_standby(&self, vendor_config: &VendorConfig) -> bool {
        // Test-configurable: models a CEC-style bus that stays reachable in
        // standby (the connection survives power-off). Default `false` so
        // existing network-shaped mock tests are unaffected.
        vendor_config
            .parse::<MockVendorConfig>(crate::VENDOR_ID)
            .map(|c| c.reachable_in_standby)
            .unwrap_or(false)
    }

    fn emulate_screen_via_power(&self, vendor_config: &VendorConfig) -> bool {
        // Test-configurable: models a backend (CEC) with no discrete
        // screen-blank, so the daemon dispatches screen actions as power.
        // Default `false` so existing mock tests keep their real SCREEN.
        vendor_config
            .parse::<MockVendorConfig>(crate::VENDOR_ID)
            .map(|c| c.emulate_screen_via_power)
            .unwrap_or(false)
    }

    fn local_device(&self, vendor_config: &VendorConfig) -> Option<LocalDevice> {
        // Test-configurable: models a backend (CEC) whose connection needs
        // a local device node, so the world gates its dial on availability.
        // Default `None` so existing mock tests stay network-shaped.
        vendor_config
            .parse::<MockVendorConfig>(crate::VENDOR_ID)
            .ok()
            .and_then(|c| c.local_device)
            .map(LocalDevice::new)
    }

    #[instrument(skip(self, vendor_config))]
    async fn connect(&self, vendor_config: &VendorConfig) -> Result<Box<dyn TvConnection>> {
        let config = vendor_config.parse::<MockVendorConfig>(crate::VENDOR_ID)?;

        // Honor any test-injected connect delay (simulates slow/unreachable TV),
        // pick up any test-seeded hardware identity keyed by address, and bump
        // the per-address connect counter so tests can assert an idempotent
        // `power_on` skipped the teardown/reconnect.
        let (delay, hardware_id, connect_counter, unreachable, key_rejected) = {
            let mut state = self.state.lock();
            if config.ignore_blank {
                state.screen_off_noop.insert(config.address.clone());
            }
            let counter = state
                .connect_calls
                .entry(config.address.clone())
                .or_default()
                .clone();
            (
                state.connect_delay,
                state.hardware_ids.get(&config.address).cloned(),
                counter,
                state.unreachable.contains(&config.address),
                state.key_rejected.contains(&config.address),
            )
        };
        connect_counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(delay) = delay {
            tracing::debug!(address = %config.address, ?delay, "delaying mock connect");
            tokio::time::sleep(delay).await;
        }

        if unreachable {
            return Err(Error::Io(std::io::ErrorKind::NetworkUnreachable.into()));
        }
        if key_rejected {
            return Err(Error::NotRegistered);
        }
        if config.device_unavailable {
            return Err(Error::DeviceUnavailable {
                path: config
                    .local_device
                    .clone()
                    .unwrap_or(config.address.clone()),
                message: "device unavailable by test config".into(),
            });
        }
        if config.refuse_connect {
            return Err(Error::backend(
                crate::VENDOR_ID,
                "connect refused by test config",
            ));
        }
        tracing::debug!(address = %config.address, "connecting to mock TV");
        Ok(Box::new(MockConnection::new(
            &config,
            hardware_id,
            self.state.clone(),
        )))
    }

    fn supports_wake(&self, vendor_config: &VendorConfig) -> bool {
        // Config-driven so tests can flip it via update-config; wake
        // itself stays a no-op either way.
        vendor_config
            .parse::<MockVendorConfig>(crate::VENDOR_ID)
            .map(|c| c.wake)
            .unwrap_or(true)
    }

    #[instrument(skip(self, vendor_config))]
    async fn wake(&self, vendor_config: &VendorConfig) -> Result<()> {
        let config = vendor_config.parse::<MockVendorConfig>(crate::VENDOR_ID)?;
        tracing::debug!(address = %config.address, "mock wake (no-op)");
        Ok(())
    }

    async fn wake_and_connect(
        &self,
        vendor_config: &VendorConfig,
    ) -> Result<Box<dyn TvConnection>> {
        // Wake is a no-op for the mock, so this is just `connect`.
        self.connect(vendor_config).await
    }

    #[instrument(skip(self, vendor_config))]
    fn start_pairing(&self, vendor_config: &VendorConfig) -> Result<PairingSession> {
        // Parse the config to validate it and extract the pairing-mode
        // shorthand. Pairing outcomes can come from two places:
        //
        //   1. The config shorthand (`pairing = "accept"` etc.), applied
        //      here by seeding the state before dispatch.
        //   2. A prior call to `MockHandle::simulate_user_*`, which set
        //      an outcome on the state directly.
        //
        // If both are set, the handle-seeded outcome wins over the
        // shorthand.
        let config = vendor_config.parse::<MockVendorConfig>(crate::VENDOR_ID)?;
        let address = config.address.clone();

        // Tv ID is derived from the address for mock TVs. In production
        // configs this mapping is one-to-one.
        let tv_id = config.address.clone();

        // Look up any pre-seeded outcome.
        let outcome = {
            let mut state = self.state.lock();
            // If the handle already set an outcome for this TV, take it.
            // Otherwise, fall back to the config shorthand (if any).
            state
                .pairing_outcomes
                .remove(&tv_id)
                .or_else(|| config.pairing.to_outcome())
        };

        tracing::debug!(?outcome, %address, "starting mock pairing");

        let (session, mut command_rx, state_tx) = PairingSession::create();
        let mut answerer = self.answerer.clone();

        tokio::spawn(async move {
            // Announce that the prompt is up — matches LG's behavior.
            let _ = state_tx.send(PairingState::awaiting_tv_prompt(
                "(mock) Please accept the pairing prompt",
            ));

            // Drive the outcome after a tiny yield so the session state
            // channel has time to deliver the "prompt up" event first.
            // Real backends take much longer here; the mock uses zero
            // actual delay so tests run deterministically.
            tokio::task::yield_now().await;

            let final_state = match outcome {
                Some(PairingOutcome::Accept) => {
                    PairingState::complete(Credentials::with_type("mock-key", "client_key"))
                }
                Some(PairingOutcome::Reject) => PairingState::failed(PairingError::rejected()),
                Some(PairingOutcome::Timeout) => PairingState::failed(PairingError::timeout()),
                None => {
                    // No outcome pre-seeded: the prompt is the handle
                    // holder's to end, by a cancel through the daemon or
                    // by dropping the handle. Nothing is ever sent on
                    // `answerer`, so it resolves only once no handle is
                    // left, and the attempt then ends as timed out.
                    tokio::select! {
                        _ = answerer.changed() => {
                            PairingState::failed(PairingError::timeout())
                        }
                        cmd = command_rx.recv() => {
                            match cmd {
                                Some(PairingCommand::Cancel) | None => {
                                    PairingState::failed(PairingError::cancelled())
                                }
                                Some(PairingCommand::SubmitInput(_)) => {
                                    // Mock doesn't use PIN input; succeed.
                                    PairingState::complete(Credentials::with_type(
                                        "mock-key",
                                        "client_key",
                                    ))
                                }
                            }
                        }
                    }
                }
            };

            let _ = state_tx.send(final_state);
        });

        Ok(session)
    }

    fn build_config_from_pairing(
        &self,
        pairing_params: &VendorConfig,
        _credentials: &Credentials,
    ) -> Result<VendorConfig> {
        // Credentials are ignored — the mock has nothing to store.
        // Echo the pairing params back so the daemon saves a valid config.
        let config = pairing_params.parse::<MockVendorConfig>(crate::VENDOR_ID)?;
        VendorConfig::from_typed(&config)
            .map_err(|e| Error::backend(crate::VENDOR_ID, format!("serialize config: {e}")))
    }

    fn config_schema(&self) -> Vec<tisvlay_core::PairingField> {
        use tisvlay_core::{PairingField, PairingFieldType};
        // The mock's other config knobs (`initial_volume`, ramp
        // injectors, etc.) are test-fixture inputs, not user-editable
        // settings, so they don't appear here. `pairing` is the
        // exception — surfaced so the GUI can drive a pairing flow
        // without a real TV (and exercise the wizard's reject/timeout
        // paths).
        vec![
            PairingField {
                name: "address".into(),
                label: "Address".into(),
                helper: "Mock-vendor address (`mock://<id>`).".into(),
                field_type: PairingFieldType::String,
                required: true,
                placeholder: "mock://living_room".into(),
                ..Default::default()
            },
            PairingField {
                name: tisvlay_core::MAC_CONFIG_KEY.into(),
                label: "MAC".into(),
                helper: "Wake-on-LAN MAC (the mock's wake is a no-op).".into(),
                field_type: PairingFieldType::Mac,
                required: false,
                placeholder: "AA:BB:CC:DD:EE:FF".into(),
                ..Default::default()
            },
            PairingField {
                name: "pairing".into(),
                label: "Pairing behavior (mock only)".into(),
                helper: "How the mock resolves a pairing prompt. \
                         'accept' is the friendly default for manual \
                         GUI testing. 'reject' and 'timeout' exercise \
                         the wizard's error paths. 'manual' is for \
                         integration tests, which hold the mock's \
                         handle: without one it times out at once."
                    .into(),
                field_type: PairingFieldType::Select,
                required: false,
                default: "accept".into(),
                options: vec![
                    "accept".into(),
                    "reject".into(),
                    "timeout".into(),
                    "manual".into(),
                ],
                ..Default::default()
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // start_pairing accepts already-credentialed vendor_config
    //
    // Re-pair calls `start_pairing` with a TV's existing
    // vendor_config — which may include a `client_key`-like field
    // from a prior pair. Mock's `MockVendorConfig` doesn't have a
    // `client_key` field of its own, but serde lenience (no
    // `deny_unknown_fields`) means extra fields parse fine. Verify both
    // a clean re-pair-shaped config and a config with unknown extras are
    // accepted, and that calling twice in succession is idempotent.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn start_pairing_accepts_credentialed_vendor_config() {
        let connector = MockConnector::new();

        // `pairing = "accept"` so both sessions end as accepted.
        let mut vendor_config = VendorConfig::new();
        vendor_config.insert("address", "mock://repair_verify");
        vendor_config.insert("pairing", "accept");
        // Extra credentialing-shaped field that re-pair might carry through
        // from a prior pair; the mock's serde is lenient so this just gets
        // ignored on parse.
        vendor_config.insert("client_key", "preexisting-mock-key");

        let session1 = connector.start_pairing(&vendor_config);
        assert!(
            session1.is_ok(),
            "first start_pairing with credentialed config should return Ok; got {:?}",
            session1.as_ref().err(),
        );
        drop(session1);

        let session2 = connector.start_pairing(&vendor_config);
        assert!(
            session2.is_ok(),
            "second start_pairing with the same credentialed config should return Ok; got {:?}",
            session2.as_ref().err(),
        );
    }
}

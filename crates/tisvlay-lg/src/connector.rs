//! LG WebOS connection factory — the [`TvConnector`] implementation.
//!
//! [`LgConnector`] turns a vendor config into a live
//! [`LgConnection`](crate::connection::LgConnection): a single-attempt
//! `connect`, the WoL `wake_and_connect` (its loop is
//! [`wake`](crate::wake)), the pairing handshake, and the persisted-config
//! schema.

use crate::client::WebOsClient;
use crate::config::LgVendorConfig;
use crate::connection::LgConnection;
use crate::wake::{Reading, WakeSteps};
use async_trait::async_trait;
use tisvlay_core::{
    Credentials, Error, MacAddress, PairingCommand, PairingSession, PairingState, Result,
    TvConnection, TvConnector, VendorConfig,
};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

/// The real steps of the wake loop: dial and poll the raw client, before
/// it's wrapped, so `LgConnection`'s reconnect-on-stale retry never runs
/// underneath a poll.
struct LiveWake<'a> {
    config: &'a LgVendorConfig,
    mac: Option<MacAddress>,
    /// Whether a dial has registered yet, so only the first logs it.
    registered: bool,
    /// Test override for where a dial goes: the fake SSAP server's URL,
    /// which isn't on the standard SSAP ports.
    #[cfg(test)]
    url: Option<String>,
}

impl LiveWake<'_> {
    async fn dial(&self, until: tokio::time::Instant) -> Result<WebOsClient> {
        #[cfg(test)]
        if let Some(url) = &self.url {
            let key = self.config.client_key.clone();
            return WebOsClient::connect_url_until(url, key, Some(until)).await;
        }
        dial(self.config, Some(until)).await
    }
}

impl WakeSteps for LiveWake<'_> {
    type Link = WebOsClient;

    async fn connect(&mut self, until: tokio::time::Instant) -> Result<WebOsClient> {
        let client = self.dial(until).await?;
        if !std::mem::replace(&mut self.registered, true) {
            info!(ip = %self.config.ip, "LG TV online after wake");
        }
        Ok(client)
    }

    async fn poll(&mut self, client: &mut WebOsClient, until: tokio::time::Instant) -> Reading {
        if !client.is_connected() {
            return Reading::LinkLost;
        }
        // Dropping a request at `until` is safe: the transport discards a
        // late reply.
        let read = tokio::time::timeout_at(until, client.get_power_state())
            .await
            .ok();
        if let Some(Err(error)) = &read {
            debug!(ip = %self.config.ip, %error, "LG TV power read failed while waking");
        }
        crate::wake::classify(read)
    }

    fn resend(&mut self) {
        if let Some(mac) = &self.mac {
            tisvlay_core::wol::wake_best_effort(mac);
        }
    }
}

/// One fail-fast dial and registration, cut off at `until` when the
/// caller has a deadline of its own.
async fn dial(config: &LgVendorConfig, until: Option<tokio::time::Instant>) -> Result<WebOsClient> {
    debug!(
        ip = %config.ip,
        has_key = config.client_key.is_some(),
        scheme = %config.scheme,
        "Connecting to LG TV"
    );
    let key = config.client_key.clone();
    WebOsClient::connect_with_scheme(&config.ip, config.scheme, key, until).await
}

/// Wrap a registered client, after a best-effort identity fetch that lets
/// the daemon fill the identity payload's hardware fields (`meta/identity`)
/// on the first registration, before any user interaction.
async fn into_connection(mut client: WebOsClient, config: LgVendorConfig) -> Box<dyn TvConnection> {
    let hardware_id = match client.get_hardware_id().await {
        Ok(id) => {
            debug!(ip = %config.ip, ?id, "fetched LG hardware identity");
            Some(id)
        }
        Err(e) => {
            debug!(ip = %config.ip, error = %e, "getSystemInfo failed");
            None
        }
    };
    Box::new(LgConnection::new(client, config, hardware_id))
}

/// Run one pairing to its terminal state: `connect` is the dial that
/// registers with the TV at `ip`, which shows its prompt and answers once
/// someone accepts it.
async fn pair(
    ip: &str,
    connect: impl Future<Output = Result<WebOsClient>>,
    mut command_rx: mpsc::Receiver<PairingCommand>,
    state_tx: watch::Sender<PairingState>,
) {
    // Update state to awaiting TV prompt
    let _ = state_tx.send(PairingState::awaiting_tv_prompt(
        "Please accept the pairing prompt on your LG TV",
    ));

    // Race the pairing operation against cancel commands so that
    // PairingCommand::Cancel actually interrupts the WebSocket
    // connect/handshake phase.
    tokio::pin!(connect);
    let result = loop {
        tokio::select! {
            result = &mut connect => break result,
            cmd = command_rx.recv() => match cmd {
                Some(PairingCommand::Cancel) | None => {
                    info!(ip = %ip, "LG TV pairing cancelled");
                    let _ = state_tx.send(PairingState::failed(
                        tisvlay_core::PairingError::cancelled(),
                    ));
                    return;
                }
                // LG doesn't use PIN/password input; continue waiting
                Some(PairingCommand::SubmitInput(_)) => {}
            },
        }
    };
    match result {
        Ok(client) => {
            if let Some(key) = client.client_key() {
                let scheme = client.scheme().unwrap_or_default();
                info!(ip = %ip, %scheme, "LG TV pairing successful");
                // Capture which scheme connected so
                // subsequent reconnects skip the
                // wss→ws fallback (see
                // `LgVendorConfig.scheme`).
                let creds = Credentials::with_type(key.clone(), "client_key")
                    .with_extra("scheme", scheme.as_str());
                let _ = state_tx.send(PairingState::complete(creds));
            } else {
                warn!(ip = %ip, "LG TV connected but no client key received");
                let _ = state_tx.send(PairingState::failed(
                    tisvlay_core::PairingError::connection_failed(
                        "Connected but no client key received",
                    ),
                ));
            }
        }
        Err(e) => {
            warn!(ip = %ip, error = %e, "LG TV pairing failed");
            let state = match &e {
                Error::PairingRejected => {
                    PairingState::failed(tisvlay_core::PairingError::rejected())
                }
                Error::PairingTimeout => {
                    PairingState::failed(tisvlay_core::PairingError::timeout())
                }
                _ => PairingState::failed(tisvlay_core::PairingError::connection_failed(
                    e.to_string(),
                )),
            };
            let _ = state_tx.send(state);
        }
    }
}

/// Factory for creating LG WebOS connections.
#[derive(Debug)]
#[non_exhaustive]
pub struct LgConnector;

impl LgConnector {
    /// Create a new LG connector.
    pub fn new() -> Self {
        Self
    }
}

impl Default for LgConnector {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TvConnector for LgConnector {
    fn transport(&self) -> tisvlay_core::Transport {
        tisvlay_core::Transport::Network
    }

    async fn connect(&self, vendor_config: &VendorConfig) -> Result<Box<dyn TvConnection>> {
        let config = vendor_config.parse::<LgVendorConfig>(crate::VENDOR_ID)?;
        // Single attempt — fail-fast contract. A TV that isn't ready yet is
        // `wake_and_connect`'s to wait for.
        let client = dial(&config, None).await?;
        Ok(into_connection(client, config).await)
    }

    fn supports_wake(&self, vendor_config: &VendorConfig) -> bool {
        vendor_config
            .parse::<LgVendorConfig>(crate::VENDOR_ID)
            .map(|c| c.mac.is_some())
            .unwrap_or(false)
    }

    async fn wake(&self, vendor_config: &VendorConfig) -> Result<()> {
        let config = vendor_config.parse::<LgVendorConfig>(crate::VENDOR_ID)?;
        if let Some(ref mac) = config.mac {
            let mac_addr = MacAddress::parse(mac)?;
            tisvlay_core::wol::wake_with_retry(&mac_addr, 8).await?;
            debug!(ip = %config.ip, mac = %mac, "WoL packet sent");
        }
        Ok(())
    }

    async fn wake_and_connect(
        &self,
        vendor_config: &VendorConfig,
    ) -> Result<Box<dyn TvConnection>> {
        // Counted from the first WoL send, which retries while the desktop's
        // network comes back after a resume.
        let deadline = tokio::time::Instant::now() + crate::wake::WAKE_DEADLINE;
        self.wake(vendor_config).await?;
        let config = vendor_config.parse::<LgVendorConfig>(crate::VENDOR_ID)?;
        let mac = config
            .mac
            .as_deref()
            .and_then(|mac| MacAddress::parse(mac).ok());
        let woke = crate::wake::wake_and_confirm(
            &mut LiveWake {
                config: &config,
                mac,
                registered: false,
                #[cfg(test)]
                url: None,
            },
            deadline,
        )
        .await?;
        if woke.confirmed {
            info!(ip = %config.ip, "LG TV reports on after the wake");
        } else {
            info!(ip = %config.ip, "LG TV didn't report on after the wake");
        }
        Ok(into_connection(woke.link, config).await)
    }

    fn start_pairing(&self, vendor_config: &VendorConfig) -> Result<PairingSession> {
        let config = vendor_config.parse::<LgVendorConfig>(crate::VENDOR_ID)?;
        let ip = config.ip;

        let (session, command_rx, state_tx) = PairingSession::create();

        // Spawn the pairing task
        tokio::spawn(async move {
            pair(&ip, WebOsClient::connect(&ip, None), command_rx, state_tx).await;
        });

        Ok(session)
    }

    fn build_config_from_pairing(
        &self,
        pairing_params: &VendorConfig,
        credentials: &Credentials,
    ) -> Result<VendorConfig> {
        let mut config = pairing_params.parse::<LgVendorConfig>(crate::VENDOR_ID)?;
        config.client_key = Some(credentials.data.clone());
        // Persist the working WebSocket scheme captured during the
        // pairing handshake — `connect()` reads this on reconnects
        // to skip the wss→ws fallback. Pairing always populates
        // this; reject if it's missing rather than silently
        // defaulting (would mask a bug in the pairing flow).
        let scheme = credentials.extra.get("scheme").ok_or_else(|| {
            Error::backend("lg", "pairing credentials missing `scheme` — internal bug")
        })?;
        config.scheme = scheme.parse()?;
        VendorConfig::from_typed(&config)
            .map_err(|e| Error::backend("lg", format!("Failed to serialize config: {e}")))
    }

    fn config_schema(&self) -> Vec<tisvlay_core::PairingField> {
        use tisvlay_core::{FieldVisibility, PairingField, PairingFieldType};
        // Full persisted-config shape. Visibility tags drive
        // projection: wizard sees `UserInput` only; INFO pane
        // sees `UserInput + Diagnostic`; nothing ever sees
        // `Secret`. Adding a new field here automatically reaches
        // every consumer (or doesn't, depending on its tag) — no
        // separate `display_info` to keep in sync.
        vec![
            PairingField {
                name: "ip".into(),
                label: "IP".into(),
                helper: "LAN address of the TV's WebOS interface.".into(),
                field_type: PairingFieldType::Ip,
                required: true,
                placeholder: "192.168.1.100".into(),
                // SSDP discovery populates `vendor_data["ip"]`;
                // this autofill key matches.
                autofill: "discovery.ip".into(),
                ..Default::default()
            },
            PairingField {
                name: "mac".into(),
                label: "MAC".into(),
                helper: "Required for Wake-on-LAN. Leave blank to read it \
                         from the TV after pairing."
                    .into(),
                field_type: PairingFieldType::Mac,
                // Optional at the schema level; the wizard surfaces
                // a warning when empty but lets the user proceed
                // since some setups manage power externally.
                required: false,
                placeholder: "AA:BB:CC:DD:EE:FF".into(),
                // Daemon ARP-resolves this from the kernel's neighbor
                // table after SSDP yields the IP and stuffs it into
                // `vendor_data["mac"]`.
                autofill: "discovery.mac".into(),
                ..Default::default()
            },
            PairingField {
                name: "client_key".into(),
                label: "Client key".into(),
                helper: "Authentication token issued by the TV during \
                         the pairing handshake."
                    .into(),
                field_type: PairingFieldType::Password,
                // Backend-discovered (`build_config_from_pairing`
                // writes it). Never displayed; never editable —
                // re-pair to refresh.
                visibility: FieldVisibility::Secret,
                ..Default::default()
            },
            PairingField {
                name: "scheme".into(),
                label: "WebSocket".into(),
                helper: "Captured at pair time — `wss` (port 3001 + TLS) \
                         or `ws` (port 3000, plain). Re-pair to refresh."
                    .into(),
                field_type: PairingFieldType::Select,
                options: vec!["wss".into(), "ws".into()],
                // Useful for diagnosis ("which port is the daemon
                // talking to?") but not user-editable.
                visibility: FieldVisibility::Diagnostic,
                ..Default::default()
            },
        ]
    }

    async fn probe_arp_cache(&self, ip: std::net::IpAddr) -> Result<()> {
        // Single-byte UDP datagram to the SSAP wss port. The kernel
        // resolves ARP (or NDP, for v6) before sending; that's the
        // side effect we want. The TV's UDP stack discards the
        // payload silently — no TLS handshake side-effect, no
        // inbound port needed, no raw sockets / CAP_NET_RAW.
        //
        // Bind family matches the destination so the socket has a
        // routable local address; the kernel's routing table then
        // picks the correct outbound NIC + source IP. Explicit
        // source-IP binding via netlink route lookup would only
        // matter for VPN-policy-routing edge cases — out of scope
        // until a real user hits it (see
        // `docs/ideas/wol-raw-socket.md` for the broader topology-
        // flexibility story).
        let bind_addr: std::net::SocketAddr = if ip.is_ipv6() {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
        };
        let socket = tokio::net::UdpSocket::bind(bind_addr).await?;
        let _ = socket
            .send_to(&[0u8], (ip, crate::endpoints::WSS_PORT))
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // build_config_from_pairing
    // -----------------------------------------------------------------------

    #[test]
    fn build_config_from_pairing_stores_key() {
        let connector = LgConnector::new();
        let params = VendorConfig::from_typed(&LgVendorConfig::new("192.168.1.100")).unwrap();
        let creds =
            Credentials::with_type("my-client-key", "client_key").with_extra("scheme", "wss");
        let result = connector
            .build_config_from_pairing(&params, &creds)
            .unwrap();
        let config: LgVendorConfig = result.parse(crate::VENDOR_ID).unwrap();
        assert_eq!(config.ip, "192.168.1.100");
        assert_eq!(
            config.client_key.as_ref().map(tisvlay_core::Secret::expose),
            Some("my-client-key")
        );
        assert_eq!(config.scheme, crate::config::WebOsScheme::Wss);
    }

    #[test]
    fn build_config_preserves_mac() {
        let connector = LgConnector::new();
        let params = VendorConfig::from_typed(&LgVendorConfig {
            mac: Some("AA:BB:CC:DD:EE:FF".into()),
            ..LgVendorConfig::new("10.0.0.1")
        })
        .unwrap();
        let creds = Credentials::with_type("key", "client_key").with_extra("scheme", "ws");
        let result = connector
            .build_config_from_pairing(&params, &creds)
            .unwrap();
        let config: LgVendorConfig = result.parse(crate::VENDOR_ID).unwrap();
        assert_eq!(config.mac.as_deref(), Some("AA:BB:CC:DD:EE:FF"));
        assert_eq!(
            config.client_key.as_ref().map(tisvlay_core::Secret::expose),
            Some("key")
        );
        assert_eq!(config.scheme, crate::config::WebOsScheme::Ws);
    }

    /// A TV that has forgotten its key answers a wake dial with its pairing
    /// prompt. The wake's deadline comes before the prompt's own, and the
    /// dial it cuts off still fails as a pairing nobody accepted: an
    /// answer, not a TV that didn't respond.
    #[tokio::test]
    async fn a_wake_dial_left_at_the_pairing_prompt_is_a_pairing_timeout() {
        use crate::test_server::{FakeSsapServer, RegistrationOutcome};
        use crate::wake::WAKE_DEADLINE;
        let server = FakeSsapServer::start().await;
        server.set_registration_outcome(RegistrationOutcome::PromptUnaccepted);
        let url = server.ws_url();
        let mut config = LgVendorConfig::new("127.0.0.1");
        config.client_key = Some("forgotten".into());
        let deadline = tokio::time::Instant::now() + WAKE_DEADLINE;
        let wake = tokio::spawn(async move {
            let mut steps = LiveWake {
                config: &config,
                mac: None,
                registered: false,
                url: Some(url),
            };
            crate::wake::wake_and_confirm(&mut steps, deadline)
                .await
                .map(|_| ())
        });
        // Let the prompt arrive in real time, then run out the deadline.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        tokio::time::pause();
        tokio::time::advance(WAKE_DEADLINE).await;
        let result = wake.await.expect("the wake task ends");
        assert!(
            matches!(result, Err(Error::PairingTimeout)),
            "got {result:?}"
        );
    }

    /// LG pairing takes no input, so a submitted one changes nothing: the
    /// pairing goes on waiting for the prompt, and a cancel still ends it
    /// as cancelled.
    #[tokio::test]
    async fn pairing_keeps_waiting_after_a_submitted_input() {
        use crate::test_server::{FakeSsapServer, RegistrationOutcome};
        let server = FakeSsapServer::start().await;
        server.set_registration_outcome(RegistrationOutcome::PromptUnaccepted);
        let url = server.ws_url();
        let (session, command_rx, state_tx) = PairingSession::create();
        let mut states = session.subscribe();
        let commands = session.command_sender();
        let task = tokio::spawn(async move {
            pair(
                "127.0.0.1",
                WebOsClient::connect_url(&url, None),
                command_rx,
                state_tx,
            )
            .await;
        });

        commands
            .send(PairingCommand::SubmitInput("1234".into()))
            .await
            .unwrap();
        commands.send(PairingCommand::Cancel).await.unwrap();
        task.await.expect("the pairing task ends");
        let state = states.borrow_and_update().clone();
        assert_eq!(
            state.error().map(|e| e.code),
            Some(tisvlay_core::PairingErrorCode::Cancelled),
            "got {state:?}"
        );
    }

    // -----------------------------------------------------------------------
    // start_pairing accepts already-credentialed vendor_config
    //
    // Re-pair calls `start_pairing` against a TV's existing
    // vendor_config — which may include a `client_key` from a prior
    // pair. Verify the LG backend doesn't error on that input. Note:
    // LG's implementation hardcodes `WebOsClient::connect(&ip, None)` (the
    // existing key is ignored), so every re-pair triggers a fresh TV prompt;
    // that's documented behavior, not a bug to fix here.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn start_pairing_accepts_credentialed_vendor_config() {
        let connector = LgConnector;

        // Construct a vendor_config that includes a pre-existing client_key
        // (i.e., what re-pair would supply). The fake IP means the spawned
        // WebSocket task will fail asynchronously, but `start_pairing` itself
        // returns immediately with a session — that's what we're verifying.
        let mut vendor_config = VendorConfig::new();
        vendor_config.insert("ip", "192.0.2.99");
        vendor_config.insert("client_key", "preexisting-key");
        vendor_config.insert("mac", "AA:BB:CC:DD:EE:FF");

        let session1 = connector.start_pairing(&vendor_config);
        assert!(
            session1.is_ok(),
            "first start_pairing with credentialed config should return Ok; got {:?}",
            session1.as_ref().err(),
        );
        drop(session1);

        // Second call with the same input must also return Ok — re-pair
        // may be invoked multiple times against the same vendor_config.
        let session2 = connector.start_pairing(&vendor_config);
        assert!(
            session2.is_ok(),
            "second start_pairing with the same credentialed config should return Ok; got {:?}",
            session2.as_ref().err(),
        );
    }
}

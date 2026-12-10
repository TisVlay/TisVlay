//! High-level WebOS TV client.

// External-input profile: this module handles SSAP responses from the TV,
// so indexing, arithmetic, string slicing and narrowing casts must be
// checked here (docs/build.md, Lint policy).
#![warn(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    clippy::cast_possible_truncation
)]

use crate::endpoints::{
    audio, input, luna, network, notification, picture, power, system, timeouts,
};
use crate::protocol::{
    ExternalInputList, RegisterPayload, RegisteredPayload, Request, Response, ResponseType,
    VolumeInfo, VolumeResponse, payload_keys,
};
use crate::transport::Connection;
use serde_json::{Value, json};
use std::net::IpAddr;
use std::time::Duration;
use tisvlay_core::{Error, HardwareId, InputInfo, MacAddress, PowerState, Result, Secret, TvState};
use tokio::sync::mpsc;

/// Client for controlling an LG WebOS TV.
pub(crate) struct WebOsClient {
    /// WebSocket connection (None if closed).
    conn: Option<Connection>,
    /// Client key for authentication.
    client_key: Option<Secret>,
    /// Request ID counter.
    request_id: u64,
    /// Request timeout.
    timeout: Duration,
}

impl std::fmt::Debug for WebOsClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebOsClient")
            .field("connected", &self.conn.is_some())
            .field("has_client_key", &self.client_key.is_some())
            .field("request_id", &self.request_id)
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// Whether an LG error string represents the idempotent "screen
/// already in target state" case (`500 <message>`).
///
/// LG returns errors as `"<code> <message>"`. The `500` family is the
/// "method not allowed in current state" path that fires when
/// `turnOnScreen` / `turnOffScreen` is called while the TV is already
/// in the requested state. Masking it preserves the no-op UX for
/// direct callers (tray, GUI).
///
/// Other codes — notably `-102 not in screen-off substate`, which
/// fires when the TV has slipped past Screen Off into a deeper power
/// state — must NOT be masked: the reliable dispatch tier reads them
/// to decide whether to escalate to `power_on` with WoL.
fn is_idempotent_screen_error(error: &str) -> bool {
    error.split_whitespace().next() == Some("500")
}

impl WebOsClient {
    /// The pairing dial: connect and register, trying `wss://` first
    /// and falling back to `ws://`. Pairing records the scheme that
    /// answered, which later dials use.
    ///
    /// If `client_key` is provided, attempts to reconnect with
    /// existing pairing. If `None` or the key is invalid, a pairing
    /// prompt will be shown on the TV.
    pub(crate) async fn connect(host: &str, client_key: Option<Secret>) -> Result<Self> {
        let connect_timeout = Duration::from_millis(timeouts::CONNECT_MS);
        let conn = Connection::connect(host, connect_timeout).await?;
        Self::register_on(conn, client_key, None).await
    }

    /// Connect via a known `WebOsScheme` and register. Used on
    /// reconnects when the pairing flow has already recorded which
    /// scheme the TV speaks into `LgVendorConfig.scheme` — single
    /// dispatch, no fallback round-trip.
    ///
    /// `until` is the caller's own deadline for the dial, when it has one
    /// (a wake): a pairing prompt still unaccepted then fails the dial as
    /// the pairing timeout it is, where a caller that only dropped the
    /// dial couldn't tell it from a TV that never answered.
    pub(crate) async fn connect_with_scheme(
        host: &str,
        scheme: crate::config::WebOsScheme,
        client_key: Option<Secret>,
        until: Option<tokio::time::Instant>,
    ) -> Result<Self> {
        use crate::config::WebOsScheme;
        let connect_timeout = Duration::from_millis(timeouts::CONNECT_MS);
        let conn = match scheme {
            WebOsScheme::Wss => Connection::connect_wss(host, connect_timeout).await?,
            WebOsScheme::Ws => Connection::connect_ws(host, connect_timeout).await?,
        };
        Self::register_on(conn, client_key, until).await
    }

    async fn register_on(
        conn: Connection,
        client_key: Option<Secret>,
        until: Option<tokio::time::Instant>,
    ) -> Result<Self> {
        let mut client = Self {
            conn: Some(conn),
            client_key: client_key.clone(),
            request_id: 1,
            timeout: Duration::from_millis(timeouts::REQUEST_MS),
        };

        // Register with the TV
        let new_key = client.register(client_key, until).await?;
        client.client_key = Some(new_key);

        Ok(client)
    }

    /// Connect to a fake SSAP server at the given URL and register.
    ///
    /// Used by tests that run a [`FakeSsapServer`](crate::test_server::FakeSsapServer)
    /// on localhost. Bypasses the wss→ws fallback and connects directly.
    #[cfg(test)]
    pub(crate) async fn connect_url(url: &str, client_key: Option<Secret>) -> Result<Self> {
        Self::connect_url_until(url, client_key, None).await
    }

    /// [`connect_url`](Self::connect_url) with the caller's deadline for
    /// the dial, as [`connect_with_scheme`](Self::connect_with_scheme)
    /// takes it.
    #[cfg(test)]
    pub(crate) async fn connect_url_until(
        url: &str,
        client_key: Option<Secret>,
        until: Option<tokio::time::Instant>,
    ) -> Result<Self> {
        let connect_timeout = Duration::from_millis(timeouts::CONNECT_MS);
        let conn = Connection::connect_url_plain(url, connect_timeout).await?;
        Self::register_on(conn, client_key, until).await
    }

    /// Check if the connection is still active.
    pub(crate) fn is_connected(&self) -> bool {
        self.conn.as_ref().is_some_and(Connection::is_alive)
    }

    /// Get a reference to the connection, returning an error if closed.
    fn conn(&self) -> Result<&Connection> {
        self.conn.as_ref().ok_or(Error::ConnectionClosed)
    }

    /// Get a mutable reference to the connection, returning an error if closed.
    fn conn_mut(&mut self) -> Result<&mut Connection> {
        self.conn.as_mut().ok_or(Error::ConnectionClosed)
    }

    /// Register with the TV and get a client key.
    ///
    /// Reads every reply to the register request from one waiter, so the
    /// prompt's acknowledgment and the key that follows it can't race.
    /// Other messages (e.g., subscription updates) are routed by the
    /// background reader and don't interfere with registration.
    ///
    /// `until` ends the wait for someone to accept the prompt early, at
    /// the caller's own deadline.
    async fn register(
        &mut self,
        existing_key: Option<Secret>,
        until: Option<tokio::time::Instant>,
    ) -> Result<Secret> {
        let keyed = existing_key.is_some();
        let payload = RegisterPayload::new(existing_key);
        let request = Request::register(self.next_id(), payload);

        // The TV may send multiple messages for the same request ID:
        //   1. Response { pairingType: "PROMPT", returnValue: true } — prompt shown
        //   2. Registered { client-key: "..." } — user accepted
        //
        // Both phases are read from one waiter, registered before the send.
        let pairing_timeout = Duration::from_millis(timeouts::PAIRING_MS);

        // Phase 1: send the register request and get the first response. A
        // keyed register is a machine round-trip: the TV accepts the key, or
        // shows the prompt and says so, at once. Only a first pairing may
        // wait on a person before its first answer.
        let first_answer = if keyed { self.timeout } else { pairing_timeout };
        let conn = self.conn.as_ref().ok_or(Error::ConnectionClosed)?;
        let mut replies = conn.request_replies(&request).await?;
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "Instant plus the REQUEST_MS or PAIRING_MS constant cannot overflow"
        )]
        let response = replies
            .next(tokio::time::Instant::now() + first_answer)
            .await?;
        // The person at the TV gets the pairing timeout from the prompt,
        // or what the caller's own deadline leaves of it.
        #[expect(
            clippy::arithmetic_side_effects,
            reason = "Instant plus the PAIRING_MS constant cannot overflow"
        )]
        let deadline = tokio::time::Instant::now() + pairing_timeout;
        let deadline = until.map_or(deadline, |until| deadline.min(until));
        tracing::debug!(
            msg_type = ?response.msg_type,
            payload_keys = ?payload_keys(&response.payload),
            "Registration response (phase 1)"
        );

        match response.msg_type {
            ResponseType::Registered => {
                let payload: RegisteredPayload = serde_json::from_value(response.payload)?;
                tracing::info!("Registered with TV, got client key");
                return Ok(payload.client_key);
            }
            ResponseType::Response => {
                // Intermediate acknowledgment — pairing prompt shown on TV.
                // The user needs to accept; the TV will then send Registered.
                tracing::debug!("Pairing prompt shown on TV, waiting for user to accept");
            }
            ResponseType::Error => {
                if let Some(error) = response.error {
                    if error.contains("cancelled") || error.contains("rejected") {
                        return Err(Error::PairingRejected);
                    }
                    return Err(Error::TvError(error));
                }
                return Err(Error::PairingRejected);
            }
            _ => {
                return Err(Error::InvalidResponse(format!(
                    "Unexpected response type during registration: {:?}",
                    response.msg_type
                )));
            }
        }

        // Phase 2: wait for the Registered response (no re-send).
        // The TV answered and is asking someone to accept: running out of
        // time here is the pairing going unanswered, not the TV.
        let response = match replies.next(deadline).await {
            Err(Error::RequestTimeout) => return Err(Error::PairingTimeout),
            other => other?,
        };
        tracing::debug!(
            msg_type = ?response.msg_type,
            payload_keys = ?payload_keys(&response.payload),
            "Registration response (phase 2)"
        );

        match response.msg_type {
            ResponseType::Registered => {
                let payload: RegisteredPayload = serde_json::from_value(response.payload)?;
                tracing::info!("Registered with TV, got client key");
                Ok(payload.client_key)
            }
            ResponseType::Error => {
                if let Some(error) = response.error {
                    if error.contains("cancelled") || error.contains("rejected") {
                        return Err(Error::PairingRejected);
                    }
                    return Err(Error::TvError(error));
                }
                Err(Error::PairingRejected)
            }
            _ => Err(Error::InvalidResponse(format!(
                "Unexpected response type during registration: {:?}",
                response.msg_type
            ))),
        }
    }

    /// Get the client key (for saving to config).
    pub(crate) fn client_key(&self) -> Option<&Secret> {
        self.client_key.as_ref()
    }

    /// WebSocket scheme the underlying connection succeeded over.
    /// Returns `None` when the connection is closed. Read by the
    /// pairing flow so the working scheme can be persisted to
    /// `LgVendorConfig.scheme` and skip the wss→ws fallback on
    /// subsequent reconnects.
    pub(crate) fn scheme(&self) -> Option<crate::config::WebOsScheme> {
        self.conn.as_ref().map(Connection::scheme)
    }

    /// Shorten the request timeout, for tests that wait one out.
    #[cfg(test)]
    pub(crate) fn set_request_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Generate the next request ID.
    fn next_id(&mut self) -> String {
        let id = self.request_id;
        self.request_id = self.request_id.wrapping_add(1);
        format!("req_{id}")
    }

    /// Send a command and get the response.
    async fn command(&mut self, uri: &str, payload: Value) -> Result<Response> {
        let request = Request::command(self.next_id(), uri, payload);
        let timeout = self.timeout;
        let response = self.conn()?.request(&request, timeout).await?;

        // An error response is a failure whether or not it names one.
        if response.msg_type == ResponseType::Error {
            return Err(Error::TvError(
                response
                    .error
                    .unwrap_or_else(|| "unspecified TV error".into()),
            ));
        }

        Ok(response)
    }

    // -------------------------------------------------------------------------
    // Subscriptions
    // -------------------------------------------------------------------------

    /// Subscribe to all state endpoints used for push-based updates.
    ///
    /// Returns a mapping of request ID → endpoint URI so the caller can
    /// identify which subscription each update belongs to (SSAP subscription
    /// updates carry the request ID but not the URI), plus the raw initial
    /// responses from each successful subscription (which contain the current
    /// values at subscribe time).
    ///
    /// After calling this, subscription updates will arrive on the channel
    /// returned by [`take_subscription_rx`](Self::take_subscription_rx).
    pub(crate) async fn subscribe_state_updates(
        &mut self,
    ) -> Result<(
        std::collections::HashMap<String, String>,
        Vec<(String, Response)>,
    )> {
        use futures_util::future::join_all;
        use serde_json::json;

        // Build all the subscribe requests upfront. ID allocation
        // is the only `&mut self` step; the wire send + response
        // wait below run against a shared `&Connection` so the
        // requests can fly in parallel.
        let plain_endpoints: &[&str] = &[
            power::GET_POWER_STATE,
            audio::GET_VOLUME,
            audio::GET_MUTE,
            input::GET_EXTERNAL_INPUT_LIST,
            input::GET_CURRENT_INPUT,
        ];
        let payload_endpoints: Vec<(&str, Value)> = vec![(
            picture::GET_SYSTEM_SETTINGS,
            json!({"category": "picture", "keys": ["backlight"]}),
        )];

        // (request_id, uri-or-synthetic-uri-for-bookkeeping, request)
        let mut prepared: Vec<(String, String, Request)> = Vec::with_capacity(
            plain_endpoints
                .len()
                .saturating_add(payload_endpoints.len()),
        );

        for uri in plain_endpoints {
            let request = Request::subscribe(self.next_id(), *uri);
            prepared.push((request.id.clone(), uri.to_string(), request));
        }
        for (uri, payload) in &payload_endpoints {
            let request = Request::subscribe_with_payload(self.next_id(), *uri, payload.clone());
            // Synthetic URI distinguishes multiple `getSystemSettings`
            // calls at routing time — each (category, keys) pair
            // gets its own pseudo-URI so the state forwarder can
            // tell them apart.
            let synthetic_uri = format!("{uri}#picture/backlight");
            prepared.push((request.id.clone(), synthetic_uri, request));
        }

        let timeout = self.timeout;
        let conn = self.conn()?;

        // Fire every subscribe concurrently. WebSocket is full-duplex
        // and the response reader correlates by request `id`, so
        // multiple in-flight subscribes are fine. Total wall time is
        // max single-subscribe latency rather than the sum, which
        // compresses subscription bring-up after a power-cycle from
        // ~7 s of serialized round-trips to ~1 s.
        //
        // SSAP has no batch-fetch endpoint that returns
        // power+volume+input+backlight in one call (each lives under
        // its own service URI), so parallelism is the only knob.
        let results = join_all(
            prepared
                .iter()
                .map(|(_, _, req)| conn.request(req, timeout)),
        )
        .await;

        let mut id_to_uri = std::collections::HashMap::new();
        let mut initial_responses = Vec::new();
        for ((req_id, uri_string, _req), result) in prepared.into_iter().zip(results) {
            match result {
                Ok(response) if response.msg_type == ResponseType::Error => {
                    if let Some(error) = &response.error {
                        tracing::warn!(uri = %uri_string, error, "Subscribe returned error");
                    }
                }
                Ok(response) => {
                    initial_responses.push((uri_string.clone(), response));
                    id_to_uri.insert(req_id, uri_string);
                }
                // No first answer in time isn't a refusal: a waking TV may
                // still subscribe and answer late, so its pushes, the late
                // first answer included, are routed like any other. Only an
                // error response means the TV refused.
                Err(e) => {
                    tracing::warn!(uri = %uri_string, error = %e, "Subscribe request failed");
                    id_to_uri.insert(req_id, uri_string);
                }
            }
        }

        Ok((id_to_uri, initial_responses))
    }

    /// Take the subscription receiver from the underlying connection.
    ///
    /// Returns `Some` on the first call, `None` on subsequent calls.
    pub(crate) fn take_subscription_rx(&mut self) -> Option<mpsc::UnboundedReceiver<Response>> {
        self.conn_mut().ok()?.take_subscription_rx()
    }

    // -------------------------------------------------------------------------
    // Power Control
    // -------------------------------------------------------------------------

    /// Turn off the TV (standby).
    pub(crate) async fn power_off(&mut self) -> Result<()> {
        self.command(power::TURN_OFF, json!({})).await?;
        Ok(())
    }

    /// Turn off the screen (OLED-safe blank, TV stays on).
    ///
    /// Idempotent on the `500` "already in target state" path — masked
    /// as success so direct callers (tray, GUI) don't see spurious
    /// errors when toggling a no-op. Other error codes propagate so the
    /// reliable dispatch tier can react.
    pub(crate) async fn screen_off(&mut self) -> Result<()> {
        match self.command(power::TURN_OFF_SCREEN, json!({})).await {
            Ok(_) => Ok(()),
            Err(Error::TvError(msg)) if is_idempotent_screen_error(&msg) => {
                tracing::debug!(
                    error = %msg,
                    "screen_off returned idempotent 500 (screen likely already off), treating as success",
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Turn on the screen (resume from blank).
    ///
    /// Idempotent on the `500` "already in target state" path. **Does
    /// not** mask `-102 not in screen-off substate` — that error means
    /// the TV has slipped past Screen Off into a deeper power state
    /// (Active Standby etc.) and the screen-on command was refused; the
    /// reliable dispatch tier needs the error so it can escalate to
    /// `power_on` with WoL. See `docs/lg/firmware-quirks.md` — "Bug B".
    pub(crate) async fn screen_on(&mut self) -> Result<()> {
        match self.command(power::TURN_ON_SCREEN, json!({})).await {
            Ok(_) => Ok(()),
            Err(Error::TvError(msg)) if is_idempotent_screen_error(&msg) => {
                tracing::debug!(
                    error = %msg,
                    "screen_on returned idempotent 500 (screen likely already on), treating as success",
                );
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Get the current power state.
    ///
    /// Routes through `crate::connection::parse_power_state_payload`
    /// so the `processing` / `onOff` discriminators that LG ships
    /// during transitions take precedence over the stale `state`
    /// field. Without that, a `get_power_state` query issued during
    /// a remote-press power-off would return `Active` for ~3 s
    /// while the panel is actually going dark.
    pub(crate) async fn get_power_state(&mut self) -> Result<PowerState> {
        let response = self.command(power::GET_POWER_STATE, json!({})).await?;
        Ok(
            crate::connection::parse_power_state_payload(&response.payload)
                .unwrap_or(PowerState::Unknown),
        )
    }

    // -------------------------------------------------------------------------
    // Input Control
    // -------------------------------------------------------------------------

    /// Switch to a specific input.
    pub(crate) async fn switch_input(&mut self, input_id: &str) -> Result<()> {
        self.command(input::SWITCH_INPUT, json!({"inputId": input_id}))
            .await?;
        Ok(())
    }

    /// Get list of available inputs.
    pub(crate) async fn get_inputs(&mut self) -> Result<Vec<InputInfo>> {
        let response = self
            .command(input::GET_EXTERNAL_INPUT_LIST, json!({}))
            .await?;

        let input_list: ExternalInputList = serde_json::from_value(response.payload)?;

        Ok(input_list
            .devices
            .into_iter()
            .map(|d| InputInfo {
                id: d.id,
                label: d.label,
                connected: d.connected,
            })
            .collect())
    }

    /// The current input: the foreground app, mapped to its physical input
    /// ID through the input list. LG names an input's app
    /// `com.webos.app.hdmi1` but the input itself `HDMI_1`; a non-input app
    /// (a streaming app) reads as its app ID.
    pub(crate) async fn get_current_input(&mut self) -> Result<Option<String>> {
        let mut state = TvState::new();
        self.read_inputs(&mut state).await?;
        Ok(state.current_input)
    }

    /// Read the input list, then the foreground app, into `state` through
    /// the subscription parser, which maps the app to its input.
    async fn read_inputs(&mut self, state: &mut TvState) -> Result<()> {
        for uri in [input::GET_EXTERNAL_INPUT_LIST, input::GET_CURRENT_INPUT] {
            let response = self.command(uri, json!({})).await?;
            crate::connection::update_state_from_subscription(state, uri, &response.payload);
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Audio Control
    // -------------------------------------------------------------------------

    /// Set the volume (0-100).
    pub(crate) async fn set_volume(&mut self, volume: u8) -> Result<()> {
        let volume = i32::from(volume.min(100));
        self.command(audio::SET_VOLUME, json!({"volume": volume}))
            .await?;
        Ok(())
    }

    /// Get the current volume.
    pub(crate) async fn get_volume(&mut self) -> Result<VolumeInfo> {
        let response = self.command(audio::GET_VOLUME, json!({})).await?;
        let vol_response: VolumeResponse = serde_json::from_value(response.payload)?;
        vol_response
            .into_volume_info()
            .ok_or_else(|| Error::InvalidResponse("No volume in response".to_string()))
    }

    /// Set mute state.
    pub(crate) async fn set_mute(&mut self, mute: bool) -> Result<()> {
        self.command(audio::SET_MUTE, json!({"mute": mute})).await?;
        Ok(())
    }

    /// Get current mute state.
    pub(crate) async fn get_mute(&mut self) -> Result<bool> {
        let response = self.command(audio::GET_MUTE, json!({})).await?;
        response
            .payload
            .get("mute")
            .and_then(Value::as_bool)
            .ok_or_else(|| Error::InvalidResponse("No mute in response".to_string()))
    }

    // -------------------------------------------------------------------------
    // Picture Control
    // -------------------------------------------------------------------------

    /// Set backlight (OLED pixel brightness, 0-100).
    ///
    /// The SSAP `setSystemSettings` endpoint returns 401 even with
    /// `WRITE_SETTINGS` in the signed manifest. Uses the Luna service
    /// workaround via createAlert instead (shared by bscpylgtv,
    /// LGTVCompanion, etc.).
    pub(crate) async fn set_backlight(&mut self, backlight: u8) -> Result<()> {
        let backlight = i32::from(backlight.min(100));

        let luna_params = json!({
            "category": "picture",
            "settings": {
                "backlight": backlight
            }
        });

        let alert_payload = json!({
            "message": " ",
            "buttons": [{
                "label": "",
                "onClick": luna::SET_SYSTEM_SETTINGS,
                "params": luna_params
            }],
            "onclose": {
                "uri": luna::SET_SYSTEM_SETTINGS,
                "params": luna_params
            },
            "onfail": {
                "uri": luna::SET_SYSTEM_SETTINGS,
                "params": luna_params
            }
        });

        let response = self
            .command(notification::CREATE_ALERT, alert_payload)
            .await?;

        // Closing the alert is what runs its `onclose` call, and takes the
        // prompt off the TV: with no alert to close, or a close that
        // failed, nothing was set.
        let alert_id = response
            .payload
            .get("alertId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidResponse("createAlert returned no alertId".to_string()))?;
        tracing::debug!(alert_id, "Closing Luna alert");
        self.command(notification::CLOSE_ALERT, json!({"alertId": alert_id}))
            .await?;

        Ok(())
    }

    /// Get current backlight (OLED pixel brightness, 0-100).
    pub(crate) async fn get_backlight(&mut self) -> Result<u8> {
        let response = self
            .command(
                picture::GET_SYSTEM_SETTINGS,
                json!({
                    "category": "picture",
                    "keys": ["backlight"]
                }),
            )
            .await?;

        let raw = response
            .payload
            .get("settings")
            .and_then(|s| s.get("backlight"))
            .and_then(Value::as_i64)
            .ok_or_else(|| Error::InvalidResponse("No backlight in response".to_string()))?;

        Ok(raw.clamp(0, 100) as u8)
    }

    // -------------------------------------------------------------------------
    // System info
    // -------------------------------------------------------------------------

    /// MAC of the NIC carrying `dialed`, as the TV reports it.
    ///
    /// Joins `connectionmanager/getstatus` (which interface is connected,
    /// and its address) with `connectionmanager/getinfo` (each interface's
    /// MAC). Best-effort: `None` on any failed read, a connected interface
    /// whose address isn't `dialed`, or a missing block. Never the Wi-Fi
    /// Direct (`p2p`) interface — it's no WoL target.
    pub(crate) async fn get_link_mac(&mut self, dialed: IpAddr) -> Option<MacAddress> {
        let status = self.network_read(network::GET_STATUS).await?;
        let Some(iface) = ["wired", "wifi"].into_iter().find(|name| {
            let block = status.get(*name).unwrap_or(&Value::Null);
            block["state"] == "connected"
                && block["ipAddress"]
                    .as_str()
                    .and_then(|ip| ip.parse::<IpAddr>().ok())
                    == Some(dialed)
        }) else {
            tracing::debug!(%dialed, "no connected interface carries the dialed address");
            return None;
        };
        let info = self.network_read(network::GET_INFO).await?;
        let mac = info
            .get(format!("{iface}Info"))?
            .get("macAddress")?
            .as_str()?;
        MacAddress::parse(mac)
            .inspect_err(|e| tracing::debug!(iface, mac, error = %e, "unparsable link MAC"))
            .ok()
    }

    /// One network-state read: the payload, or `None` (logged) when the
    /// request failed or the TV answered `returnValue: false` — Luna-side
    /// failures can arrive as a normal response rather than an error.
    async fn network_read(&mut self, uri: &str) -> Option<Value> {
        match self.command(uri, json!({})).await {
            Ok(response) if response.payload.get("returnValue") == Some(&Value::Bool(true)) => {
                Some(response.payload)
            }
            Ok(response) => {
                tracing::debug!(uri, payload = %response.payload, "network read refused");
                None
            }
            Err(e) => {
                tracing::debug!(uri, error = %e, "network read failed");
                None
            }
        }
    }

    /// Fetch hardware identity from `ssap://system/getSystemInfo`.
    ///
    /// LG's `getSystemInfo` returns `modelName`, `serialNumber`, and
    /// related fields. Not every field is populated on every firmware —
    /// older sets may omit `serialNumber`. The returned [`HardwareId`]
    /// uses the EDID PNPID `"GSM"` for manufacturer (LG is always GSM)
    /// and fills model / serial from whichever fields the TV reports.
    pub(crate) async fn get_hardware_id(&mut self) -> Result<HardwareId> {
        let response = self.command(system::GET_SYSTEM_INFO, json!({})).await?;
        let payload = &response.payload;

        let model = payload
            .get("modelName")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let serial = payload
            .get("serialNumber")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        Ok(HardwareId {
            manufacturer: Some("GSM".to_string()),
            model,
            serial,
        })
    }

    // -------------------------------------------------------------------------
    // State
    // -------------------------------------------------------------------------

    /// Get the current TV state.
    ///
    /// Power is the field the world needs, so losing the link while reading
    /// it fails the read (and lets a caller's retry reconnect); the other
    /// fields are best effort.
    pub(crate) async fn get_state(&mut self) -> Result<TvState> {
        let mut state = TvState::new();

        match self.get_power_state().await {
            Ok(power_state) => state.update_power(power_state),
            Err(
                e @ (Error::ConnectionClosed
                | Error::Connection(_)
                | Error::Io(_)
                | Error::RequestTimeout),
            ) => return Err(e),
            Err(e) => tracing::debug!(error = %e, "get_state: power state failed"),
        }

        // Get volume and mute state separately — the getVolume response
        // doesn't always include the mute field on all LG TV firmware.
        match self.get_volume().await {
            Ok(volume_info) => state.volume = Some(volume_info.volume.clamp(0, 100) as u8),
            Err(e) => tracing::debug!(error = %e, "get_state: volume failed"),
        }
        match self.get_mute().await {
            Ok(muted) => state.muted = Some(muted),
            Err(e) => tracing::debug!(error = %e, "get_state: mute failed"),
        }

        if let Err(e) = self.read_inputs(&mut state).await {
            tracing::debug!(error = %e, "get_state: inputs failed");
        }

        // Get backlight
        match self.get_backlight().await {
            Ok(backlight) => state.backlight = Some(backlight),
            Err(e) => tracing::debug!(error = %e, "get_state: backlight failed"),
        }

        Ok(state)
    }

    /// Close the connection.
    pub(crate) async fn close(&mut self) -> Result<()> {
        if let Some(mut conn) = self.conn.take() {
            conn.close().await
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{FakeSsapServer, RegistrationOutcome};

    /// The registration log line names the `Registered` payload's keys,
    /// never the client key itself.
    #[test]
    fn registration_log_fields_omit_the_client_key() {
        let payload = json!({ "client-key": "secret-client-key-1234" });
        let shown = format!("{:?}", payload_keys(&payload));
        assert!(shown.contains("client-key"), "{shown}");
        assert!(!shown.contains("secret-client-key-1234"), "{shown}");
    }

    // -----------------------------------------------------------------------
    // Reader-loop fault injection — these exercise the WebOsClient reader
    // directly (malformed frame tolerance, socket-drop detection).
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn malformed_json_does_not_crash_reader() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        // Send garbage — the reader should log a warning and continue.
        server.send_raw_text("this is not JSON {{{");

        // A valid command after the garbage should still work.
        let state = client.get_power_state().await.unwrap();
        assert_eq!(state, PowerState::Active);
    }

    #[tokio::test]
    async fn connection_drop_detected_by_client() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();
        assert!(client.is_connected());

        // Server drops the WebSocket.
        server.drop_connection();

        // Give the reader loop time to notice the close.
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Next command should fail with a connection error.
        let result = client.get_power_state().await;
        assert!(result.is_err(), "should fail after server drops connection");
    }

    #[tokio::test]
    async fn connect_and_register_two_phase() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .expect("should connect and register");

        assert!(client.is_connected());
        assert_eq!(
            client.client_key().map(Secret::expose),
            Some("test-client-key")
        );
        client.close().await.unwrap();
    }

    #[tokio::test]
    async fn connect_with_existing_key_single_phase() {
        let server = FakeSsapServer::start().await;
        server.set_registration_outcome(RegistrationOutcome::AcceptImmediate {
            client_key: "returning-key".to_string(),
        });

        let mut client = WebOsClient::connect_url(&server.ws_url(), Some("returning-key".into()))
            .await
            .expect("should register immediately");

        assert_eq!(
            client.client_key().map(Secret::expose),
            Some("returning-key")
        );
        client.close().await.unwrap();
    }

    /// A TV that shows its pairing prompt and gets no one to accept it
    /// has answered: the dial fails as a pairing that timed out, not as
    /// a TV that didn't respond.
    #[tokio::test]
    async fn an_unaccepted_prompt_is_a_pairing_timeout() {
        let server = FakeSsapServer::start().await;
        server.set_registration_outcome(RegistrationOutcome::PromptUnaccepted);
        let url = server.ws_url();
        let dial =
            tokio::spawn(
                async move { WebOsClient::connect_url(&url, Some("forgotten".into())).await },
            );
        // Let the prompt arrive in real time, then run out the wait.
        tokio::time::sleep(Duration::from_millis(200)).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_millis(timeouts::PAIRING_MS + 1)).await;
        let result = dial.await.expect("the dial task ends");
        assert!(
            matches!(result, Err(Error::PairingTimeout)),
            "got {:?}",
            result.map(|_| ())
        );
    }

    #[tokio::test]
    async fn registration_rejection_returns_error() {
        let server = FakeSsapServer::start().await;
        server.set_registration_outcome(RegistrationOutcome::Reject);

        let result = WebOsClient::connect_url(&server.ws_url(), None).await;
        assert!(result.is_err(), "should fail with rejected registration");
    }

    #[tokio::test]
    async fn get_power_state() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let state = client.get_power_state().await.unwrap();
        assert_eq!(state, PowerState::Active);
    }

    #[tokio::test]
    async fn set_and_get_volume() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        // set_volume should succeed (server echoes success).
        client.set_volume(50).await.unwrap();

        // get_volume returns the server's canned response.
        let info = client.get_volume().await.unwrap();
        assert_eq!(info.volume, 30); // canned from fake server
        assert!(!info.muted);
    }

    #[tokio::test]
    async fn get_inputs() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let inputs = client.get_inputs().await.unwrap();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].id, "HDMI_1");
        assert_eq!(inputs[1].id, "HDMI_2");
    }

    /// The foreground app (`com.webos.app.hdmi2` in the fake's one-shot
    /// reply) reads as its physical input.
    #[tokio::test]
    async fn get_current_input_maps_the_foreground_app() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let current = client.get_current_input().await.unwrap();
        assert_eq!(current.as_deref(), Some("HDMI_2"));
    }

    #[tokio::test]
    async fn switch_input() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        client.switch_input("HDMI_2").await.unwrap();
    }

    #[tokio::test]
    async fn screen_off_and_on() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        client.screen_off().await.unwrap();
        client.screen_on().await.unwrap();
    }

    /// Idempotent-UX preservation: when the TV is already in the target
    /// state, LG returns `500 <message>` and the client masks that as
    /// success so direct callers (tray, GUI) don't see spurious errors
    /// on a no-op.
    #[tokio::test]
    async fn screen_on_masks_500_idempotent_error() {
        let server = FakeSsapServer::start().await;
        server.set_command_error(power::TURN_ON_SCREEN, "500 method not allowed");
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        // `500` is the "already in target state" idempotent case;
        // client should swallow it and return Ok.
        client
            .screen_on()
            .await
            .expect("500 idempotent error must be masked as success");
    }

    /// Bug B regression: `-102 not in screen-off substate` means the TV
    /// transitioned past Screen Off (to Active Standby / Standby / etc.)
    /// and the screen-on command was refused. This is NOT an idempotent
    /// success — the panel is dark and the caller needs to escalate to
    /// `power_on` with WoL. The original implementation masked every
    /// `TvError(_)` as success, hiding this signal from the reliable
    /// dispatch tier. See `docs/lg/firmware-quirks.md` — "Bug B".
    #[tokio::test]
    async fn screen_on_propagates_minus_102_not_in_screen_off_substate() {
        let server = FakeSsapServer::start().await;
        server.set_command_error(power::TURN_ON_SCREEN, "-102 not in screen-off substate");
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let err = client
            .screen_on()
            .await
            .expect_err("`-102` must propagate as Err so the reliable tier can escalate");
        match err {
            Error::TvError(msg) => assert!(
                msg.contains("-102"),
                "expected error to carry the -102 code, got {msg:?}",
            ),
            other => panic!("expected Error::TvError, got {other:?}"),
        }
    }

    /// An error-type response fails the command whether or not the TV
    /// names the error.
    #[tokio::test]
    async fn an_error_response_naming_no_error_fails_the_command() {
        let server = FakeSsapServer::start().await;
        server.set_command_error_unnamed(power::TURN_OFF_SCREEN);
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let err = client
            .screen_off()
            .await
            .expect_err("an error response is a failed command");
        assert!(matches!(err, Error::TvError(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn power_off() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        client.power_off().await.unwrap();
    }

    #[tokio::test]
    async fn get_backlight() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let backlight = client.get_backlight().await.unwrap();
        assert_eq!(backlight, 80); // canned from fake server
    }

    #[tokio::test]
    async fn set_backlight_via_luna_workaround() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        // set_backlight uses createAlert + closeAlert workaround.
        client.set_backlight(60).await.unwrap();
    }

    /// The setting rides on the alert's close, so a TV that makes no
    /// alert has set nothing.
    #[tokio::test]
    async fn set_backlight_fails_when_the_tv_makes_no_alert() {
        let server = FakeSsapServer::start().await;
        server.set_command_payload(notification::CREATE_ALERT, json!({ "returnValue": true }));
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let err = client
            .set_backlight(60)
            .await
            .expect_err("no alert, no write");
        assert!(matches!(err, Error::InvalidResponse(_)), "got {err:?}");
        assert_eq!(server.answered(notification::CLOSE_ALERT), 0);
    }

    /// An alert the TV wouldn't close never ran its close handler.
    #[tokio::test]
    async fn set_backlight_fails_when_the_alert_is_not_closed() {
        let server = FakeSsapServer::start().await;
        server.set_command_error(notification::CLOSE_ALERT, "404 no such service or method");
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let err = client
            .set_backlight(60)
            .await
            .expect_err("the close is the write");
        assert!(matches!(err, Error::TvError(_)), "got {err:?}");
    }

    #[tokio::test]
    async fn get_state_aggregates_all_endpoints() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let state = client.get_state().await.unwrap();
        assert!(state.is_on);
        assert!(state.is_screen_on);
        assert_eq!(state.volume, Some(30));
        assert_eq!(state.muted, Some(false));
        assert_eq!(state.backlight, Some(80));
        assert!(!state.inputs.is_empty());
        assert_eq!(state.current_input.as_deref(), Some("HDMI_2"));
    }

    #[tokio::test]
    async fn subscribe_state_updates() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let (id_to_uri, initial_responses) = client.subscribe_state_updates().await.unwrap();

        // Should have subscriptions for power, volume, mute, inputs,
        // current input, and backlight (6 total).
        assert_eq!(id_to_uri.len(), 6, "id_to_uri: {id_to_uri:?}");
        assert_eq!(initial_responses.len(), 6);
    }

    #[tokio::test]
    async fn subscription_push_arrives_on_channel() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        let (id_to_uri, _) = client.subscribe_state_updates().await.unwrap();
        let mut sub_rx = client.take_subscription_rx().expect("should have rx");

        // Find the request ID for the volume subscription.
        let vol_req_id = id_to_uri
            .iter()
            .find(|(_, uri)| uri.contains("getVolume"))
            .map(|(id, _)| id.clone())
            .expect("should have volume subscription");

        // Push a volume update from the server.
        server.push_subscription_update(
            &vol_req_id,
            serde_json::json!({
                "returnValue": true,
                "volumeStatus": { "volume": 75, "muteStatus": true }
            }),
        );

        // The update should arrive on the subscription channel.
        let update = tokio::time::timeout(Duration::from_secs(2), sub_rx.recv())
            .await
            .expect("should receive within 2s")
            .expect("channel should not be closed");

        assert_eq!(update.id.as_deref(), Some(vol_req_id.as_str()));
    }

    #[tokio::test]
    async fn mute_control() {
        let server = FakeSsapServer::start().await;
        let mut client = WebOsClient::connect_url(&server.ws_url(), None)
            .await
            .unwrap();

        client.set_mute(true).await.unwrap();
        let muted = client.get_mute().await.unwrap();
        assert!(!muted); // canned response from fake server
    }
}

/// On-demand field probe against a real TV, using the production client
/// and pairing manifest (a TV binds a client key to the permissions
/// requested at pairing, so a hand-rolled manifest can re-prompt or see a
/// different permission set). Read-only: queries endpoints and prints
/// the raw payloads. Ignored by default; run against a paired TV with
/// its stored address and client key (`daemon.toml`):
///
/// ```text
/// TISVLAY_PROBE_HOST=<ip> TISVLAY_PROBE_KEY=<client_key> [TISVLAY_PROBE_URIS=<uri,…>] \
///     cargo nextest run -p tisvlay-lg --run-ignored only \
///         -E 'test(field_probe)' --no-capture
/// ```
#[cfg(test)]
mod field_probe {
    use super::*;

    /// Endpoints under evaluation, printed with their raw responses.
    const ENDPOINTS: &[&str] = &[
        network::GET_INFO,
        network::GET_STATUS,
        system::GET_SYSTEM_INFO,
    ];

    #[tokio::test]
    #[ignore = "needs a real paired TV (TISVLAY_PROBE_HOST / TISVLAY_PROBE_KEY)"]
    async fn field_probe() {
        let host = std::env::var("TISVLAY_PROBE_HOST").expect("TISVLAY_PROBE_HOST");
        let key = std::env::var("TISVLAY_PROBE_KEY").expect("TISVLAY_PROBE_KEY");
        // `TISVLAY_PROBE_URIS` (comma-separated) overrides the list.
        let custom = std::env::var("TISVLAY_PROBE_URIS").ok();
        let uris: Vec<&str> = match &custom {
            Some(list) => list.split(',').map(str::trim).collect(),
            None => ENDPOINTS.to_vec(),
        };
        let mut client = WebOsClient::connect(&host, Some(key.into())).await.unwrap();
        for uri in uris {
            match client.command(uri, json!({})).await {
                Ok(response) => println!("{uri}\n  {}", response.payload),
                Err(error) => println!("{uri}\n  error: {error}"),
            }
        }
    }
}

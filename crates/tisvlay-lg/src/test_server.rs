//! Fake SSAP server for testing the LG backend.
//!
//! A lightweight `tokio-tungstenite` WebSocket server that speaks enough
//! SSAP to drive the LG client through its real code paths: connection,
//! registration, commands, and subscriptions. No external mock crate
//! needed — SSAP's stateful, ID-correlated protocol is simpler to
//! implement directly.
//!
//! # Architecture
//!
//! [`FakeSsapServer::start`] binds a TCP listener on `127.0.0.1:0`
//! (OS-assigned port) and spawns a background task that accepts one
//! WebSocket connection at a time. Each incoming message is parsed as
//! an SSAP [`Request`], dispatched by type (register / subscribe /
//! command), and answered with the appropriate [`Response`].
//!
//! Tests drive the server through [`FakeSsapHandle`], which controls
//! registration outcomes and injects subscription pushes.

use crate::protocol::{Request, RequestType};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// Registration outcome that the server will produce.
#[derive(Debug, Clone)]
pub(crate) enum RegistrationOutcome {
    /// Two-phase accept: Response (prompt shown) then Registered (key).
    Accept { client_key: String },
    /// Single-phase accept: Registered immediately (returning client).
    AcceptImmediate { client_key: String },
    /// The prompt is shown (Response) and nobody accepts it: no Registered.
    PromptUnaccepted,
    /// Reject with an error response.
    Reject,
}

impl Default for RegistrationOutcome {
    fn default() -> Self {
        Self::Accept {
            client_key: "test-client-key".to_string(),
        }
    }
}

/// Commands sent from the test handle to the server's active connection.
enum ServerCommand {
    /// Push a subscription update with the given request ID and payload.
    SubscriptionUpdate(String, Value),
    /// Send a raw text message (for malformed JSON testing).
    RawText(String),
    /// Drop the active WebSocket connection.
    DropConnection,
    /// Stop answering on the active connection, keeping it open: a link
    /// gone stale without a close.
    Stall,
}

/// Shared state between the server task and the test handle.
struct ServerState {
    registration: RegistrationOutcome,
    /// Per-URI error responses to return instead of the normal success
    /// payload. Keyed by SSAP URI (e.g.
    /// `com.webos.service.tvpower/power/turnOnScreen`), with the error
    /// string to send, or `None` for a response that names none. Used by
    /// tests that exercise the client's error-handling paths — notably
    /// the screen_on `-102 not in screen-off substate` discrimination.
    command_errors: std::collections::HashMap<String, Option<String>>,
    command_payloads: std::collections::HashMap<String, Value>,
    /// Requests answered, per URI. A stalled connection answers none.
    answered: std::collections::HashMap<String, usize>,
}

/// Test control surface for the fake SSAP server.
pub(crate) struct FakeSsapHandle {
    addr: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    /// Channel for sending commands to the server's active connection.
    cmd_tx: mpsc::UnboundedSender<ServerCommand>,
    _server_task: tokio::task::JoinHandle<()>,
}

impl FakeSsapHandle {
    /// The address the server is listening on (`127.0.0.1:{port}`).
    pub(crate) fn addr(&self) -> &SocketAddr {
        &self.addr
    }

    /// WebSocket URL for the LG client to connect to.
    pub(crate) fn ws_url(&self) -> String {
        format!("ws://{}", self.addr)
    }

    /// Set the registration outcome for the next connection.
    pub(crate) fn set_registration_outcome(&self, outcome: RegistrationOutcome) {
        self.state.lock().registration = outcome;
    }

    /// Configure the server to respond to commands on `uri` with an
    /// SSAP `error` response carrying the given error string.
    ///
    /// LG's error format is `"<code> <message>"` (e.g.
    /// `"-102 not in screen-off substate"`, `"500 method not allowed"`).
    /// The error string is sent verbatim in the `error` field of the
    /// response. Used to test client-side error discrimination paths.
    pub(crate) fn set_command_error(&self, uri: impl Into<String>, error: impl Into<String>) {
        self.state
            .lock()
            .command_errors
            .insert(uri.into(), Some(error.into()));
    }

    /// Configure the server to respond to commands on `uri` with an
    /// SSAP `error` response that carries no `error` field.
    pub(crate) fn set_command_error_unnamed(&self, uri: impl Into<String>) {
        self.state.lock().command_errors.insert(uri.into(), None);
    }

    /// Answer commands to `uri` with `payload` instead of the canned
    /// response, so a test can model a specific device reply.
    pub(crate) fn set_command_payload(&self, uri: impl Into<String>, payload: Value) {
        self.state
            .lock()
            .command_payloads
            .insert(uri.into(), payload);
    }

    /// Push a subscription update into the active connection.
    ///
    /// The `request_id` must match the ID the client sent when subscribing.
    /// The `payload` is the SSAP response payload.
    pub(crate) fn push_subscription_update(&self, request_id: &str, payload: Value) {
        let _ = self.cmd_tx.send(ServerCommand::SubscriptionUpdate(
            request_id.to_string(),
            payload,
        ));
    }

    /// Send a raw text message to the active connection (for malformed JSON testing).
    pub(crate) fn send_raw_text(&self, text: impl Into<String>) {
        let _ = self.cmd_tx.send(ServerCommand::RawText(text.into()));
    }

    /// Drop the active WebSocket connection (for reconnection testing).
    pub(crate) fn drop_connection(&self) {
        let _ = self.cmd_tx.send(ServerCommand::DropConnection);
    }

    /// How many `uri` requests the server has answered.
    pub(crate) fn answered(&self, uri: &str) -> usize {
        self.state.lock().answered.get(uri).copied().unwrap_or(0)
    }

    /// Stop answering on the active connection without closing it, as a
    /// TV does when an idle link goes stale. The next connection answers.
    pub(crate) fn stall(&self) {
        let _ = self.cmd_tx.send(ServerCommand::Stall);
    }
}

/// The fake SSAP server.
pub(crate) struct FakeSsapServer;

impl FakeSsapServer {
    /// Start a fake SSAP server and return a handle for driving it.
    pub(crate) async fn start() -> FakeSsapHandle {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind to ephemeral port");
        let addr = listener.local_addr().unwrap();

        let state = Arc::new(Mutex::new(ServerState {
            registration: RegistrationOutcome::default(),
            command_errors: std::collections::HashMap::new(),
            command_payloads: std::collections::HashMap::new(),
            answered: std::collections::HashMap::new(),
        }));

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let server_state = Arc::clone(&state);

        let server_task = tokio::spawn(async move {
            Self::accept_loop(listener, server_state, cmd_rx).await;
        });

        FakeSsapHandle {
            addr,
            state,
            cmd_tx,
            _server_task: server_task,
        }
    }

    async fn accept_loop(
        listener: TcpListener,
        state: Arc<Mutex<ServerState>>,
        mut cmd_rx: mpsc::UnboundedReceiver<ServerCommand>,
    ) {
        // Accept connections in a loop to support reconnection tests.
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };

            let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };

            let (mut sink, mut stream) = ws.split();
            let mut stalled = false;

            loop {
                tokio::select! {
                    // Handle incoming messages from the client.
                    msg = stream.next() => {
                        let msg = match msg {
                            Some(Ok(Message::Text(text))) => text,
                            Some(Ok(Message::Close(_))) | None => break,
                            Some(Ok(Message::Ping(data))) => {
                                let _ = sink.send(Message::Pong(data)).await;
                                continue;
                            }
                            _ => continue,
                        };

                        if stalled {
                            continue;
                        }
                        let request: Request = match serde_json::from_str(&msg) {
                            Ok(r) => r,
                            Err(_) => continue,
                        };

                        let responses = Self::handle_request(&request, &state);
                        for resp in responses {
                            let json = serde_json::to_string(&resp).unwrap();
                            if sink.send(Message::Text(json.into())).await.is_err() {
                                break;
                            }
                        }
                    }

                    // Handle commands from the test handle.
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            ServerCommand::SubscriptionUpdate(req_id, payload) => {
                                let resp = json!({
                                    "id": req_id,
                                    "type": "response",
                                    "payload": payload,
                                });
                                let json = serde_json::to_string(&resp).unwrap();
                                if sink.send(Message::Text(json.into())).await.is_err() {
                                    break;
                                }
                            }
                            ServerCommand::RawText(text) => {
                                if sink.send(Message::Text(text.into())).await.is_err() {
                                    break;
                                }
                            }
                            ServerCommand::DropConnection => {
                                let _ = sink.send(Message::Close(None)).await;
                                break;
                            }
                            ServerCommand::Stall => stalled = true,
                        }
                    }
                }
            }
        }
    }

    fn handle_request(request: &Request, state: &Arc<Mutex<ServerState>>) -> Vec<Value> {
        let id = &request.id;

        match request.msg_type {
            RequestType::Register => {
                let outcome = state.lock().registration.clone();
                match outcome {
                    RegistrationOutcome::Accept { client_key } => {
                        // Two-phase: Response then Registered.
                        vec![
                            json!({
                                "id": id,
                                "type": "response",
                                "payload": {
                                    "pairingType": "PROMPT",
                                    "returnValue": true
                                }
                            }),
                            json!({
                                "id": id,
                                "type": "registered",
                                "payload": {
                                    "client-key": client_key
                                }
                            }),
                        ]
                    }
                    RegistrationOutcome::AcceptImmediate { client_key } => {
                        // Single-phase: Registered immediately.
                        vec![json!({
                            "id": id,
                            "type": "registered",
                            "payload": {
                                "client-key": client_key
                            }
                        })]
                    }
                    RegistrationOutcome::PromptUnaccepted => {
                        vec![json!({
                            "id": id,
                            "type": "response",
                            "payload": {
                                "pairingType": "PROMPT",
                                "returnValue": true
                            }
                        })]
                    }
                    RegistrationOutcome::Reject => {
                        vec![json!({
                            "id": id,
                            "type": "error",
                            "error": "rejected",
                            "payload": {}
                        })]
                    }
                }
            }

            RequestType::Subscribe => {
                // Echo a success response. The subscription is now "active" —
                // future pushes with this request ID will be delivered as
                // subscription updates.
                let uri = request.uri.as_deref().unwrap_or("");
                // A scripted payload answers the subscription too, as the
                // TV's first answer is its current value.
                let scripted = state.lock().command_payloads.get(uri).cloned();
                let payload = scripted
                    .unwrap_or_else(|| Self::initial_subscribe_payload(uri, &request.payload));
                vec![json!({
                    "id": id,
                    "type": "response",
                    "payload": payload,
                })]
            }

            RequestType::Request => {
                let uri = request.uri.as_deref().unwrap_or("");
                *state.lock().answered.entry(uri.to_string()).or_default() += 1;
                // Check for a test-injected error response for this URI first.
                if let Some(error) = state.lock().command_errors.get(uri).cloned() {
                    let mut response = json!({
                        "id": id,
                        "type": "error",
                        "payload": {},
                    });
                    if let Some(error) = error {
                        response["error"] = error.into();
                    }
                    return vec![response];
                }
                // Generic command — echo success with returnValue: true,
                // unless the test scripted this endpoint's reply.
                let scripted = state.lock().command_payloads.get(uri).cloned();
                let payload = scripted
                    .unwrap_or_else(|| Self::command_response_payload(uri, &request.payload));
                vec![json!({
                    "id": id,
                    "type": "response",
                    "payload": payload,
                })]
            }
        }
    }

    /// Generate an initial subscribe response payload based on the endpoint.
    fn initial_subscribe_payload(uri: &str, _request_payload: &Option<Value>) -> Value {
        use crate::endpoints::{audio, input, picture, power};

        match uri {
            power::GET_POWER_STATE => json!({
                "returnValue": true,
                "state": "Active",
                "processing": "None"
            }),
            audio::GET_VOLUME => json!({
                "returnValue": true,
                "volumeStatus": { "volume": 30, "muteStatus": false }
            }),
            audio::GET_MUTE => json!({
                "returnValue": true,
                "mute": false
            }),
            input::GET_EXTERNAL_INPUT_LIST => json!({
                "returnValue": true,
                "devices": [
                    { "id": "HDMI_1", "label": "HDMI 1", "connected": true, "appId": "com.webos.app.hdmi1" },
                    { "id": "HDMI_2", "label": "HDMI 2", "connected": true, "appId": "com.webos.app.hdmi2" },
                ]
            }),
            input::GET_CURRENT_INPUT => json!({
                "returnValue": true,
                "appId": "com.webos.app.hdmi1"
            }),
            picture::GET_SYSTEM_SETTINGS => json!({
                "returnValue": true,
                "category": "picture",
                "settings": { "backlight": 80 }
            }),
            _ => json!({ "returnValue": true }),
        }
    }

    /// Generate a command response payload based on the endpoint.
    fn command_response_payload(uri: &str, _request_payload: &Option<Value>) -> Value {
        use crate::endpoints::{audio, input, notification, picture, power};

        match uri {
            power::GET_POWER_STATE => json!({
                "returnValue": true,
                "state": "Active",
                "processing": "None"
            }),
            audio::GET_VOLUME => json!({
                "returnValue": true,
                "volumeStatus": { "volume": 30, "muteStatus": false }
            }),
            audio::GET_MUTE => json!({
                "returnValue": true,
                "mute": false
            }),
            input::GET_EXTERNAL_INPUT_LIST => json!({
                "returnValue": true,
                "devices": [
                    { "id": "HDMI_1", "label": "HDMI 1", "connected": true, "appId": "com.webos.app.hdmi1" },
                    { "id": "HDMI_2", "label": "HDMI 2", "connected": true, "appId": "com.webos.app.hdmi2" },
                ]
            }),
            input::GET_CURRENT_INPUT => json!({
                "returnValue": true,
                "appId": "com.webos.app.hdmi2"
            }),
            picture::GET_SYSTEM_SETTINGS => json!({
                "returnValue": true,
                "category": "picture",
                "settings": { "backlight": 80 }
            }),
            notification::CREATE_ALERT => json!({
                "returnValue": true,
                "alertId": "com.webos.service.apiadapter-fake-12345"
            }),
            _ => json!({ "returnValue": true }),
        }
    }
}

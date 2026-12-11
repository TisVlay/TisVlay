#![expect(
    unsafe_code,
    reason = "sending SIGINT to the spawned CLI goes through libc::kill"
)]

use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tisvlay_core::{DEFAULT_SYSTEM_PROFILE_UUID, DEFAULT_USER_PROFILE_UUID};
use tisvlay_protocol::caller::Caller;
use tisvlay_protocol::endpoint::manager;
use tisvlay_protocol::rpc;
use tokio::io::{AsyncBufReadExt, BufReader};

/// How long `eventually` keeps polling a getter: a set's ack and the
/// state update it causes travel separately, so a read right after a
/// write can still see the old value.
const SETTLE: Duration = Duration::from_secs(10);

struct CliDaemon {
    _directory: tempfile::TempDir,
    _stack: tisvlay_daemon::Stack,
    session: Option<tisvlay_session::SessionStack>,
    mock: tisvlay_mock::MockHandle,
    socket: PathBuf,
    user_socket: PathBuf,
}

impl CliDaemon {
    async fn start() -> Self {
        Self::serve(None).await
    }

    /// A daemon that starts from `records`, the TV tables of a store file,
    /// and persists to that file.
    async fn with_store(records: &str) -> Self {
        Self::serve(Some(records)).await
    }

    fn store(&self) -> PathBuf {
        self.socket.with_file_name("daemon.toml")
    }

    async fn serve(records: Option<&str>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let store = records.map(|records| {
            let store = directory.path().join("daemon.toml");
            std::fs::write(&store, records).unwrap();
            store
        });
        let socket = directory.path().join("daemon.sock");
        let (connector, discovery, mock) = tisvlay_mock::new_test_parts();
        let stack = tisvlay_daemon::serve(
            &socket,
            "test",
            vec![
                tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                    .with_discovery(Arc::new(discovery)),
            ],
            store.as_deref(),
        )
        .await
        .unwrap();
        let user_socket = directory.path().join("session.sock");
        Self {
            _directory: directory,
            _stack: stack,
            session: None,
            mock,
            socket,
            user_socket,
        }
    }

    async fn with_session() -> Self {
        let mut rig = Self::start().await;
        rig.session = Some(
            tisvlay_session::serve(tisvlay_session::SessionOptions {
                system_socket: rig.socket.clone(),
                user_socket: rig.user_socket.clone(),
                site: "test".into(),
                store: None,
                sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
            })
            .await
            .unwrap(),
        );
        rig
    }

    fn cli(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"));
        command
            .env_remove("COMPLETE")
            .env("TOKIO_WORKER_THREADS", "2")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--user-socket")
            .arg(&self.user_socket)
            .args(["--site", "test"])
            .args(args)
            .kill_on_drop(true);
        command
    }

    async fn command(&self, args: &[&str]) -> Output {
        tokio::time::timeout(Duration::from_secs(15), self.cli(args).output())
            .await
            .expect("CLI command timed out")
            .expect("run tisvlay")
    }

    /// Run a command that must succeed: its stdout and stderr.
    async fn run(&self, args: &[&str]) -> (String, String) {
        let output = self.command(args).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{args:?} failed: {stderr}");
        (String::from_utf8(output.stdout).unwrap(), stderr)
    }

    async fn success(&self, args: &[&str]) -> String {
        self.run(args).await.0
    }

    /// Run a writer, which prints nothing on success.
    async fn silent(&self, args: &[&str]) {
        assert_eq!(self.success(args).await, "", "{args:?} printed output");
    }

    async fn json(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.insert(0, "--json");
        serde_json::from_str(&self.success(&args).await).unwrap()
    }

    async fn failure(&self, args: &[&str], expected: &str) {
        let output = self.command(args).await;
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.contains(expected),
            "{args:?}: expected {expected:?}, got {error:?}"
        );
    }

    /// Poll a getter until it prints `expected`.
    async fn eventually(&self, args: &[&str], expected: &str) {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let printed = self.success(args).await;
            if printed.trim() == expected {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{args:?} printed {printed:?}, expected {expected:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Pair a mock TV that accepts at once; `pair` prints its UUID.
    async fn pair(&self, name: &str, address: &str) -> String {
        let params = json!({ "address": address, "pairing": "accept" }).to_string();
        let id = self
            .success(&["pair", name, "--vendor", "mock", "--params", &params])
            .await;
        let id = id.trim().to_string();
        uuid::Uuid::parse_str(&id).unwrap();
        id
    }

    /// Enroll a mock TV without pairing, straight over the add-tv rpc (the
    /// CLI only pairs).
    async fn add(&self, name: &str, config: Value) -> String {
        let session =
            zenoh::open(tisvlay_protocol::bootstrap::client_config(&self.socket).unwrap())
                .await
                .unwrap();
        let request = rpc::AddTv {
            id: None,
            name: name.into(),
            vendor: "mock".into(),
            managed: true,
            config: serde_json::from_value(config).unwrap(),
        };
        let created = Caller::new(session, "test")
            .call::<manager::AddTv>(&(), &request)
            .await
            .unwrap();
        created.id.to_string()
    }

    /// Wait until `list` reports the TV's name and whether it's managed.
    /// Their rpcs answer before the daemon publishes the change, and the
    /// getters answer by rpc, so only `list` shows what a cache holds.
    async fn until_listed(&self, tv: &str, name: &str, managed: bool) {
        let deadline = tokio::time::Instant::now() + SETTLE;
        loop {
            let state = self.json(&["list"]).await;
            if state[tv]["meta/identity"]["name"] == name
                && state[tv]["meta/config"]["managed"] == managed
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{tv} never listed as {name:?}, managed {managed}: {state}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Wait until `list` reports the TV's link down.
    async fn until_disconnected(&self, tv: &str) {
        let deadline = tokio::time::Instant::now() + SETTLE;
        while self.json(&["list"]).await[tv]["state/link"]["connected"] != false {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{tv} never disconnected"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tv_attributes_set_read_back_and_toggle() {
    let rig = CliDaemon::start().await;
    assert!(rig.success(&["status"]).await.contains("daemon"));
    assert!(rig.json(&["status"]).await.is_object());
    assert_eq!(rig.json(&["vendor"]).await[0]["id"], "mock");
    let vendor = rig.json(&["vendor", "mock"]).await;
    assert_eq!(vendor["id"], "mock");
    assert!(
        vendor["schema"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field["name"] == "address")
    );
    assert!(rig.success(&["vendor", "mock"]).await.contains("address"));
    assert!(rig.success(&["list"]).await.contains("No TVs configured"));

    let tv = rig.pair("Office", "mock://office").await;
    let tv = tv.as_str();
    rig.eventually(&["power", tv], "on").await;
    assert_eq!(rig.json(&["power", tv]).await, "active");
    rig.eventually(&["screen", tv], "on").await;
    rig.eventually(&["volume", tv], "30").await;

    rig.silent(&["volume", tv, "64"]).await;
    rig.eventually(&["volume", tv], "64").await;
    assert_eq!(rig.json(&["volume", tv]).await, 64);
    rig.silent(&["backlight", tv, "24"]).await;
    rig.eventually(&["backlight", tv], "24").await;
    rig.silent(&["input", tv, "HDMI_2"]).await;
    rig.eventually(&["input", tv], "HDMI_2").await;
    assert_eq!(rig.json(&["input", tv]).await, "HDMI_2");
    rig.silent(&["mute", tv, "true"]).await;
    rig.eventually(&["mute", tv], "on").await;
    assert_eq!(rig.json(&["mute", tv]).await, true);
    assert_eq!(rig.success(&["mute", tv, "--toggle"]).await, "off\n");
    rig.eventually(&["mute", tv], "off").await;

    rig.silent(&["name", tv, "Renamed office"]).await;
    assert_eq!(rig.success(&["name", tv]).await, "Renamed office\n");
    rig.silent(&["managed", tv, "off"]).await;
    assert_eq!(rig.success(&["managed", tv]).await, "off\n");
    assert_eq!(rig.json(&["managed", tv]).await, false);

    rig.until_listed(tv, "Renamed office", false).await;
    rig.eventually(&["automation", tv], "unmanaged").await;
    assert_eq!(rig.json(&["automation", tv]).await, "unmanaged");
    let state = rig.json(&["list"]).await;
    assert_eq!(state[tv]["meta/identity"]["name"], "Renamed office");
    assert_eq!(state[tv]["state/volume"]["level"], 64);
    assert_eq!(state[tv]["state/backlight"]["level"], 24);
    let rendered = rig.success(&["list"]).await;
    assert!(rendered.contains("Renamed office"));
    assert!(rendered.contains("mock://office"));
    assert!(rendered.contains("[unmanaged]"));

    assert_eq!(rig.json(&["managed", tv, "--toggle"]).await, true);
    assert_eq!(rig.success(&["managed", tv]).await, "on\n");
    rig.silent(&["remove", tv]).await;
    assert!(rig.json(&["list"]).await.as_object().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn profiles_configuration_and_catalog_commands_round_trip() {
    let rig = CliDaemon::start().await;
    assert!(rig.success(&["vendor"]).await.contains("Mock"));
    assert!(
        rig.success(&["discover", "--vendor", "mock", "--timeout", "10ms"])
            .await
            .contains("nothing found")
    );
    assert_eq!(
        rig.json(&["discover", "--vendor", "mock", "--timeout", "10ms"])
            .await,
        json!([])
    );
    assert!(
        rig.json(&["profile", "system", "defaults"])
            .await
            .is_object()
    );

    let profile = rig.success(&["profile", "system", "create", "Work"]).await;
    let profile = profile.trim();
    uuid::Uuid::parse_str(profile).unwrap();
    rig.silent(&[
        "profile",
        "system",
        "update",
        profile,
        r#"{"name":"Work edited"}"#,
    ])
    .await;
    let duplicate = rig
        .success(&["profile", "system", "duplicate", profile, "Work copy"])
        .await;
    let duplicate = duplicate.trim();
    let catalog = rig.json(&["profile", "system", "list"]).await;
    assert_eq!(catalog[profile]["name"], "Work edited");
    assert_eq!(catalog[duplicate]["name"], "Work copy");
    assert!(
        rig.success(&["profile", "system", "list"])
            .await
            .contains("Work edited")
    );

    let tv = rig
        .add("Office", json!({ "address": "mock://office" }))
        .await;
    let tv = tv.as_str();
    let default = DEFAULT_SYSTEM_PROFILE_UUID.to_string();
    assert_eq!(rig.success(&["system-profile", tv]).await.trim(), default);
    rig.silent(&["system-profile", tv, profile]).await;
    assert_eq!(rig.success(&["system-profile", tv]).await.trim(), profile);
    assert_eq!(rig.json(&["system-profile", tv]).await, profile);
    assert!(
        rig.json(&["system-profile", tv, "--effective"])
            .await
            .is_object()
    );
    rig.silent(&["system-profile", tv, "--clear"]).await;
    assert_eq!(rig.success(&["system-profile", tv]).await.trim(), default);

    rig.silent(&[
        "config",
        tv,
        r#"{"name":"Configured office","pairing":"accept"}"#,
    ])
    .await;
    let config = rig.json(&["config", tv]).await;
    assert!(config.to_string().contains("Configured office"));
    assert!(rig.success(&["config", tv]).await.contains("mock://office"));

    assert_eq!(rig.success(&["primary-input", tv]).await, "");
    assert_eq!(rig.json(&["primary-input", tv]).await, Value::Null);
    rig.silent(&["primary-input", tv, "HDMI_1"]).await;
    assert_eq!(rig.success(&["primary-input", tv]).await, "HDMI_1\n");
    rig.silent(&["primary-input", tv, "--clear"]).await;
    assert_eq!(rig.success(&["primary-input", tv]).await, "");

    assert_eq!(rig.success(&["display-connector", tv]).await, "");
    assert_eq!(rig.json(&["display-connector", tv]).await, Value::Null);
    rig.silent(&["display-connector", tv, "pci-0000:01:00.0/HDMI-A-1"])
        .await;
    assert_eq!(
        rig.success(&["display-connector", tv]).await,
        "pci-0000:01:00.0/HDMI-A-1\n"
    );
    rig.silent(&["display-connector", tv, "--clear"]).await;
    assert_eq!(rig.success(&["display-connector", tv]).await, "");
    // The rig's daemon watches no displays.
    assert_eq!(rig.success(&["displays"]).await, "");
    assert_eq!(rig.json(&["displays"]).await, serde_json::json!([]));

    rig.silent(&["screen", tv, "off"]).await;
    rig.silent(&["screen", tv, "on"]).await;
    assert_eq!(rig.success(&["repair", tv]).await.trim(), tv);
    rig.silent(&["power", tv, "off"]).await;
    rig.silent(&["power", tv, "on"]).await;
    rig.silent(&["reconnect", tv]).await;
    rig.silent(&["profile", "system", "delete", duplicate])
        .await;
    assert!(
        rig.json(&["profile", "system", "list"])
            .await
            .get(duplicate)
            .is_none()
    );
    rig.silent(&["remove", tv]).await;
}

/// `display-connector --clear` forgets the match the daemon remembers for
/// a TV with no setting: the TV's identity stops carrying it, and the
/// store is written without it.
#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_display_connector_forgets_the_remembered_match() {
    let tv = "9a3f1b22-c4d8-4e90-b21f-7f1a2c8e5b40";
    let rig = CliDaemon::with_store(&format!(
        r#"
[[tv]]
id = "{tv}"
name = "Den"
vendor = "mock"
managed = true
matched_connector = "pci-0000:01:00.0/HDMI-A-1"

[tv.config]
address = "mock://den"
"#
    ))
    .await;
    let matched = async || rig.json(&["list"]).await[tv]["meta/identity"]["connector"].clone();
    let deadline = tokio::time::Instant::now() + SETTLE;
    while matched().await != "pci-0000:01:00.0/HDMI-A-1" {
        assert!(tokio::time::Instant::now() < deadline, "never listed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rig.success(&["display-connector", tv]).await, "");

    rig.silent(&["display-connector", tv, "--clear"]).await;
    let deadline = tokio::time::Instant::now() + SETTLE;
    while !matched().await.is_null()
        || std::fs::read_to_string(rig.store())
            .unwrap()
            .contains("matched_connector")
    {
        assert!(tokio::time::Instant::now() < deadline, "the match stayed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(rig.success(&["display-connector", tv]).await, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_input_and_rpc_refusals_exit_unsuccessfully() {
    let rig = CliDaemon::start().await;
    let missing = uuid::Uuid::new_v4().to_string();
    rig.failure(&["volume", "not-a-uuid", "20"], "invalid value")
        .await;
    rig.failure(&["config", &missing, "[]"], "JSON object")
        .await;
    rig.failure(
        &["profile", "system", "create", "Work", "--body", "[]"],
        "JSON object",
    )
    .await;
    rig.failure(
        &["pair", "Office", "--vendor", "mock", "--params", "[]"],
        "JSON object",
    )
    .await;
    rig.failure(&["vendor", "missing-vendor"], "unknown-vendor")
        .await;
    rig.failure(&["remove", &missing], "not-found").await;
    rig.failure(&["volume", &missing], "not-found").await;
    rig.failure(&["power", &missing], "not-found").await;
    rig.failure(&["power", &missing, "--toggle"], "not-found")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tv_that_never_connected_reads_off_and_reports_no_state() {
    let rig = CliDaemon::start().await;
    let tv = rig
        .add(
            "Unreachable",
            json!({ "address": "mock://unreachable", "refuse_connect": true }),
        )
        .await;
    let tv = tv.as_str();
    assert_eq!(rig.success(&["power", tv]).await, "off\n");
    assert_eq!(rig.success(&["screen", tv]).await, "off\n");
    rig.failure(&["volume", tv], "hasn't reported its volume")
        .await;
    rig.failure(&["mute", tv, "--toggle"], "disconnected").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disconnected_tv_reads_off_warns_on_stale_state_and_toggles_on() {
    let rig = CliDaemon::start().await;
    let tv = rig.pair("Den", "mock://den").await;
    let tv = tv.as_str();
    rig.eventually(&["volume", tv], "30").await;
    // The mock models a network TV: powering off drops its link.
    rig.silent(&["power", tv, "off"]).await;
    rig.until_disconnected(tv).await;

    assert_eq!(rig.success(&["power", tv]).await, "off\n");
    assert_eq!(rig.success(&["screen", tv]).await, "off\n");
    let (volume, warning) = rig.run(&["volume", tv]).await;
    assert_eq!(volume, "30\n");
    assert!(warning.contains("disconnected"), "{warning:?}");
    rig.failure(&["mute", tv, "--toggle"], "disconnected").await;

    // A toggle on a disconnected TV powers it on, through the wake path.
    assert_eq!(rig.success(&["power", tv, "--toggle"]).await, "on\n");
    rig.eventually(&["power", tv], "on").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn user_profiles_and_stream_sources_use_the_session_socket() {
    let rig = CliDaemon::with_session().await;
    assert!(rig.json(&["profile", "user", "defaults"]).await.is_object());
    let profile = rig
        .success(&["profile", "user", "create", "Personal"])
        .await;
    let profile = profile.trim();
    rig.silent(&[
        "profile",
        "user",
        "update",
        profile,
        r#"{"name":"Personal edited"}"#,
    ])
    .await;
    let duplicate = rig
        .success(&["profile", "user", "duplicate", profile, "Personal copy"])
        .await;
    let duplicate = duplicate.trim();
    let catalog = rig.json(&["profile", "user", "list"]).await;
    assert_eq!(catalog[profile]["name"], "Personal edited");
    assert_eq!(catalog[duplicate]["name"], "Personal copy");
    assert!(
        rig.success(&["profile", "user", "list"])
            .await
            .contains("Personal edited")
    );

    let tv = rig
        .add("Office", json!({ "address": "mock://office" }))
        .await;
    let tv = tv.as_str();
    let default = DEFAULT_USER_PROFILE_UUID.to_string();
    assert_eq!(rig.success(&["user-profile", tv]).await.trim(), default);
    rig.silent(&["user-profile", tv, profile]).await;
    rig.eventually(&["user-profile", tv], profile).await;
    assert!(
        rig.json(&["user-profile", tv, "--effective"])
            .await
            .is_object()
    );
    rig.silent(&["user-profile", tv, "--clear"]).await;
    rig.eventually(&["user-profile", tv], &default).await;
    let missing = uuid::Uuid::new_v4().to_string();
    rig.failure(&["user-profile", &missing], "not-found").await;
    rig.silent(&["profile", "user", "delete", duplicate]).await;
    assert!(
        rig.json(&["profile", "user", "list"])
            .await
            .get(duplicate)
            .is_none()
    );

    rig.silent(&["stream", "start", "--source", "cli-test"])
        .await;
    assert!(
        rig.json(&["stream", "status"])
            .await
            .to_string()
            .contains("cli-test")
    );
    assert!(
        rig.success(&["stream", "status"])
            .await
            .contains("cli-test")
    );
    rig.silent(&["stream", "stop", "--source", "cli-test"])
        .await;
    assert!(
        !rig.json(&["stream", "status"])
            .await
            .to_string()
            .contains("cli-test")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn discover_watch_streams_until_interrupted() {
    let rig = CliDaemon::start().await;
    let mut child = rig
        .cli(&["discover", "--watch", "--vendor", "mock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let banner = tokio::time::timeout(SETTLE, stderr.next_line())
        .await
        .expect("no discovery banner")
        .unwrap()
        .unwrap();
    assert!(banner.contains("ctrl-c stops"), "{banner:?}");
    let pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
    // SAFETY: `pid` is our own live child (it just printed its banner and
    // we hold its handle, so it can't have been reaped); SIGINT is the
    // ctrl-c the verb waits for.
    let sent = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(sent, 0);
    let status = tokio::time::timeout(SETTLE, child.wait())
        .await
        .expect("discover --watch didn't stop on SIGINT")
        .unwrap();
    assert!(status.success());
    let rest = stderr.next_line().await.unwrap().unwrap_or_default();
    assert_eq!(rest, "stopped");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_closing_the_pipe_ends_watch_quietly() {
    let rig = CliDaemon::start().await;
    let mut child = rig
        .cli(&["watch"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    // Stdout carries only samples; the banner goes to stderr.
    let sample = tokio::time::timeout(SETTLE, stdout.next_line())
        .await
        .expect("no sample")
        .unwrap()
        .unwrap();
    assert!(sample.starts_with("PUT"), "{sample:?}");
    drop(stdout);
    // A new TV publishes fresh samples, whose write hits the closed pipe.
    rig.pair("Living Room", "10.0.0.1").await;
    let output = tokio::time::timeout(SETTLE, child.wait_with_output())
        .await
        .expect("watch kept running after its reader left")
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert_eq!(stderr, "watching tisvlay/test/** (ctrl-c to stop)\n");
}

/// `discover --watch` prints each TV once, so after its first pass it
/// writes nothing a closed pipe could fail: it must notice the reader
/// leaving by itself, and stop the daemon's session on its way out.
#[tokio::test(flavor = "multi_thread")]
async fn a_reader_closing_the_pipe_ends_discover_watch() {
    let rig = CliDaemon::start().await;
    rig.mock.publish_tv(tisvlay_core::DiscoveredTv::new(
        "den",
        "Den",
        "mock://den",
        "mock",
    ));
    let mut child = rig
        .cli(&["discover", "--watch", "--vendor", "mock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let finding = tokio::time::timeout(SETTLE, stdout.next_line())
        .await
        .expect("no finding")
        .unwrap()
        .unwrap();
    assert!(finding.contains("mock://den"), "{finding:?}");
    // As `| head -1` does: the one TV is printed, and every later pass
    // republishes only it.
    drop(stdout);
    let output = tokio::time::timeout(SETTLE, child.wait_with_output())
        .await
        .expect("discover --watch kept running after its reader left")
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert!(stderr.ends_with("stopped\n"), "{stderr:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_stderr_doesnt_fail_the_command() {
    let rig = CliDaemon::start().await;
    let mut child = rig
        .cli(&["discover", "--watch", "--vendor", "mock"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    tokio::time::timeout(SETTLE, stderr.next_line())
        .await
        .expect("no discovery banner")
        .unwrap()
        .unwrap();
    drop(stderr);
    let pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
    // SAFETY: `pid` is our own live child (it just printed its banner and
    // we hold its handle, so it can't have been reaped); on SIGINT it
    // writes "stopped" to the stderr we just closed.
    let sent = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(sent, 0);
    let status = tokio::time::timeout(SETTLE, child.wait())
        .await
        .expect("discover --watch didn't stop on SIGINT")
        .unwrap();
    assert!(status.success(), "{status:?}");
}

type Stderr = tokio::io::Lines<BufReader<tokio::process::ChildStderr>>;

/// Read a spawned CLI's stderr up to the pairing prompt's line. `pair`
/// prints it from the loop that also takes ctrl-c, so from here on a
/// SIGINT reaches its handler.
async fn until_prompted(stderr: &mut Stderr) {
    loop {
        let line = tokio::time::timeout(SETTLE, stderr.next_line())
            .await
            .expect("no pairing prompt")
            .unwrap()
            .expect("pair exited before its prompt");
        if line.starts_with("[awaiting_tv]") {
            return;
        }
    }
}

/// Send `child` the SIGINT a ctrl-c would.
fn interrupt(child: &tokio::process::Child) {
    let pid = libc::pid_t::try_from(child.id().unwrap()).unwrap();
    // SAFETY: `pid` is our own child and we hold its handle, so it can't
    // have been reaped and the id can't name another process.
    let sent = unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(sent, 0);
}

/// The rest of a CLI's stderr, once it has exited.
async fn rest(mut stderr: Stderr) -> String {
    let mut rest = String::new();
    while let Some(line) = stderr.next_line().await.unwrap() {
        rest.push_str(&line);
        rest.push('\n');
    }
    rest
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_ends_a_pairing_whose_daemon_is_gone() {
    let rig = CliDaemon::start().await;
    // No outcome seeded: the mock's pairing waits to be cancelled.
    let params = json!({ "address": "10.0.0.9" }).to_string();
    let mut child = rig
        .cli(&["pair", "Den", "--vendor", "mock", "--params", &params])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    until_prompted(&mut stderr).await;
    // The daemon stops with the session open: no terminal sample is
    // published for it.
    let CliDaemon {
        _directory,
        _stack: stack,
        ..
    } = rig;
    stack.run_until(std::future::ready(())).await.unwrap();
    interrupt(&child);
    let status = tokio::time::timeout(SETTLE, child.wait())
        .await
        .expect("pair kept waiting for a daemon that's gone")
        .unwrap();
    assert_eq!(status.code(), Some(1), "{status:?}");
    let rest = rest(stderr).await;
    assert!(rest.contains("cancel the pairing"), "{rest:?}");
}

/// A stand-in daemon for the endings the real one can't be made to reach
/// on cue. It starts a pairing, publishes its prompt, and refuses every
/// cancel as naming no session, as a daemon restarted since would. With
/// `completes`, the attempt's `complete` sample follows the refusal, as
/// when the pairing ended just before the cancel arrived.
struct LostPairing {
    directory: tempfile::TempDir,
    /// Held open: the publisher and the queryable go with the session.
    _session: zenoh::Session,
    id: uuid::Uuid,
    /// One message per cancel refused.
    refused: tokio::sync::mpsc::UnboundedReceiver<()>,
}

impl LostPairing {
    async fn start(completes: bool) -> Self {
        use tisvlay_protocol::payload::{PairingPhase, PairingProgress};
        use zenoh_ext::{AdvancedPublisherBuilderExt, CacheConfig};

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let session = zenoh::open(tisvlay_protocol::bootstrap::peer_config(&socket).unwrap())
            .await
            .unwrap();
        let (id, attempt) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        // Cached, as the daemon's is: `pair` subscribes after the rpc
        // that starts the session, and reads the prompt from history.
        let publisher = session
            .declare_publisher(tisvlay_protocol::keys::pairing_progress("test", &id))
            .cache(CacheConfig::default().max_samples(8))
            .publisher_detection()
            .await
            .unwrap();
        let queryable = session
            .declare_queryable(manager::Incoming::wild("test"))
            .await
            .unwrap();
        let (refusals, refused) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let progress = |phase| {
                serde_json::to_vec(&PairingProgress {
                    attempt,
                    phase,
                    message: String::new(),
                    code: None,
                    path: None,
                    link_mac: None,
                })
                .unwrap()
            };
            while let Ok(query) = queryable.recv_async().await {
                match manager::Incoming::receive("test", query).await {
                    Some(((), manager::Incoming::Info((), responder))) => {
                        let info = rpc::ServiceInfo {
                            version: tisvlay_protocol::VERSION.into(),
                            state_path: String::new(),
                            sleep: None,
                            keys: Vec::new(),
                        };
                        responder.ok(&info).await;
                    }
                    Some(((), manager::Incoming::Pair(_, responder))) => {
                        publisher
                            .put(progress(PairingPhase::AwaitingTv))
                            .await
                            .unwrap();
                        responder.ok(&rpc::PairStarted { id, attempt }).await;
                    }
                    Some(((), manager::Incoming::CancelPair(tv, responder))) => {
                        let refusal = tisvlay_protocol::error::WireError::pairing_not_found(tv.id);
                        responder.err(&refusal).await;
                        if completes {
                            publisher
                                .put(progress(PairingPhase::Complete))
                                .await
                                .unwrap();
                        }
                        let _ = refusals.send(());
                    }
                    _ => {}
                }
            }
        });
        Self {
            directory,
            _session: session,
            id,
            refused,
        }
    }

    /// Spawn `pair` against this daemon and read it up to the prompt.
    async fn pair(&self) -> (tokio::process::Child, Stderr) {
        let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"))
            .env_remove("COMPLETE")
            .env("TOKIO_WORKER_THREADS", "2")
            .arg("--socket")
            .arg(self.directory.path().join("daemon.sock"))
            .arg("--user-socket")
            .arg(self.directory.path().join("session.sock"))
            .args(["--site", "test"])
            .args(["pair", "Den", "--vendor", "mock", "--params", "{}"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
        until_prompted(&mut stderr).await;
        (child, stderr)
    }

    /// Wait until the daemon has refused a cancel.
    async fn until_refused(&mut self) {
        tokio::time::timeout(SETTLE, self.refused.recv())
            .await
            .expect("no cancel reached the daemon")
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_ctrl_c_ends_a_pairing_the_daemon_no_longer_holds() {
    let mut daemon = LostPairing::start(false).await;
    let (mut child, stderr) = daemon.pair().await;
    interrupt(&child);
    daemon.until_refused().await;
    interrupt(&child);
    let status = tokio::time::timeout(SETTLE, child.wait())
        .await
        .expect("pair kept waiting for a sample that isn't coming")
        .unwrap();
    assert_eq!(status.code(), Some(1), "{status:?}");
    let rest = rest(stderr).await;
    assert!(rest.contains("interrupted"), "{rest:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_just_after_a_pairing_completed_still_prints_the_tv() {
    let mut daemon = LostPairing::start(true).await;
    let (child, _stderr) = daemon.pair().await;
    interrupt(&child);
    daemon.until_refused().await;
    let output = tokio::time::timeout(SETTLE, child.wait_with_output())
        .await
        .expect("pair didn't read the pairing's ending")
        .unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        daemon.id.to_string()
    );
}

/// What a [`SilentDaemon`] was asked.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    /// A pair call, with the id it named for its TV.
    Pair(Option<uuid::Uuid>),
    RePair(uuid::Uuid),
    Cancel(uuid::Uuid),
    Remove(uuid::Uuid),
}

/// How a [`SilentDaemon`] answers a cancel or a removal.
#[derive(Debug, Clone, Copy)]
enum Answer {
    /// Acked: there was a session to cancel, or a TV to remove.
    Ack,
    /// Refused as naming no session, or no TV.
    NotFound,
    /// Refused for another reason: the daemon is shutting down.
    Refused,
}

/// How a [`SilentDaemon`] answers the calls other than a pair.
#[derive(Debug, Clone, Copy)]
struct Answers {
    /// Whether a re-pair is refused as naming no TV, rather than left
    /// unanswered like a pair.
    refuse_re_pair: bool,
    cancel: Answer,
    remove: Answer,
}

impl Answers {
    /// A cancel answered `cancel`, a removal refused as naming no TV, and
    /// a re-pair left unanswered.
    fn cancel(cancel: Answer) -> Self {
        Self {
            refuse_re_pair: false,
            cancel,
            remove: Answer::NotFound,
        }
    }
}

/// A stand-in daemon that takes a pair call, and a re-pair unless told to
/// refuse it, and never answers it, as the CLI sees a daemon whose reply
/// was lost. It reports each call before answering it, and answers a
/// cancel and a removal as its [`Answers`] say.
struct SilentDaemon {
    directory: tempfile::TempDir,
    /// Held open: the queryables go with the session.
    _session: zenoh::Session,
    asked: tokio::sync::mpsc::UnboundedReceiver<Asked>,
}

/// What a command run against a [`SilentDaemon`] left: the calls the
/// daemon was asked, and the command's stderr.
struct Failed {
    asked: Vec<Asked>,
    stderr: String,
}

impl SilentDaemon {
    async fn start(answers: Answers) -> Self {
        use tisvlay_protocol::endpoint::tv;
        use tisvlay_protocol::error::WireError;

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.sock");
        let session = zenoh::open(tisvlay_protocol::bootstrap::peer_config(&socket).unwrap())
            .await
            .unwrap();
        let manager_calls = session
            .declare_queryable(manager::Incoming::wild("test"))
            .await
            .unwrap();
        let tv_calls = session
            .declare_queryable(tv::Incoming::wild("test"))
            .await
            .unwrap();
        let (calls, asked) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Ok(query) = manager_calls.recv_async() => {
                        match manager::Incoming::receive("test", query).await {
                            Some(((), manager::Incoming::Info((), responder))) => {
                                let info = rpc::ServiceInfo {
                                    version: tisvlay_protocol::VERSION.into(),
                                    state_path: String::new(),
                                    sleep: None,
                                    keys: Vec::new(),
                                };
                                responder.ok(&info).await;
                            }
                            // Dropped unanswered: the call ends with no reply.
                            Some(((), manager::Incoming::Pair(request, _responder))) => {
                                let _ = calls.send(Asked::Pair(request.id));
                            }
                            Some(((), manager::Incoming::CancelPair(tv, responder))) => {
                                let _ = calls.send(Asked::Cancel(tv.id));
                                match answers.cancel {
                                    Answer::Ack => responder.ok(&rpc::Ack {}).await,
                                    Answer::NotFound => {
                                        responder.err(&WireError::pairing_not_found(tv.id)).await;
                                    }
                                    Answer::Refused => {
                                        responder.err(&WireError::daemon_shutting_down()).await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(query) = tv_calls.recv_async() => {
                        match tv::Incoming::receive("test", query).await {
                            Some((id, tv::Incoming::RePair((), responder))) => {
                                let _ = calls.send(Asked::RePair(id));
                                if answers.refuse_re_pair {
                                    responder.err(&WireError::tv_not_found(id)).await;
                                }
                            }
                            Some((id, tv::Incoming::Remove((), responder))) => {
                                let _ = calls.send(Asked::Remove(id));
                                match answers.remove {
                                    Answer::Ack => responder.ok(&rpc::Ack {}).await,
                                    Answer::NotFound => {
                                        responder.err(&WireError::tv_not_found(id)).await;
                                    }
                                    Answer::Refused => {
                                        responder.err(&WireError::daemon_shutting_down()).await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    else => return,
                }
            }
        });
        Self {
            directory,
            _session: session,
            asked,
        }
    }

    /// Run a command against this daemon to its end, which must be a
    /// failure that prints no TV, and return everything the daemon was
    /// asked meanwhile, with the command's stderr.
    async fn fails(&mut self, args: &[&str]) -> Failed {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"))
            .env_remove("COMPLETE")
            .env("TOKIO_WORKER_THREADS", "2")
            .arg("--socket")
            .arg(self.directory.path().join("daemon.sock"))
            .arg("--user-socket")
            .arg(self.directory.path().join("session.sock"))
            .args(["--site", "test"])
            .args(args)
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(Duration::from_secs(30), output)
            .await
            .expect("the command never gave up on its unanswered call")
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert_eq!(output.stdout, b"", "no TV is printed");
        let mut asked = Vec::new();
        while let Ok(call) = self.asked.try_recv() {
            asked.push(call);
        }
        Failed {
            asked,
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// Run `pair` against this daemon to its failure, checking that it
    /// paired first, naming the TV's id itself.
    async fn pair_fails(&mut self) -> (uuid::Uuid, Failed) {
        let failed = self
            .fails(&["pair", "Den", "--vendor", "mock", "--params", "{}"])
            .await;
        let id = match failed.asked.first() {
            Some(Asked::Pair(id)) => *id,
            _ => None,
        };
        let id = id.expect("the command pairs first, naming the TV's id itself");
        (id, failed)
    }
}

/// A `pair` whose call the daemon never answers fails, and cancels the
/// session the daemon may hold for it, so no prompt is left up for a
/// command that has exited.
#[tokio::test(flavor = "multi_thread")]
async fn pair_with_no_answer_cancels_the_pairing_it_may_have_started() {
    let mut daemon = SilentDaemon::start(Answers::cancel(Answer::Ack)).await;
    let (id, failed) = daemon.pair_fails().await;
    assert_eq!(failed.asked[1..], [Asked::Cancel(id)], "{:?}", failed.asked);
    assert!(
        failed
            .stderr
            .contains("cancelled the pairing the daemon started"),
        "{}",
        failed.stderr
    );
}

/// With no session left to cancel, the pairing may have got as far as its
/// TV, so the command asks for that to be removed.
#[tokio::test(flavor = "multi_thread")]
async fn pair_with_no_answer_removes_the_tv_it_may_have_enrolled() {
    let mut daemon = SilentDaemon::start(Answers::cancel(Answer::NotFound)).await;
    let (id, failed) = daemon.pair_fails().await;
    assert_eq!(
        failed.asked[1..],
        [Asked::Cancel(id), Asked::Remove(id)],
        "{:?}",
        failed.asked
    );
    assert!(
        !failed.stderr.contains("removed the TV"),
        "a removal that found no TV removed nothing: {}",
        failed.stderr
    );
}

/// When the pairing did get as far as its TV, the command removes it and
/// says so, and still fails: it reported no pairing.
#[tokio::test(flavor = "multi_thread")]
async fn pair_with_no_answer_says_it_removed_the_tv_the_pairing_enrolled() {
    let mut daemon = SilentDaemon::start(Answers {
        remove: Answer::Ack,
        ..Answers::cancel(Answer::NotFound)
    })
    .await;
    let (id, failed) = daemon.pair_fails().await;
    assert_eq!(
        failed.asked[1..],
        [Asked::Cancel(id), Asked::Remove(id)],
        "{:?}",
        failed.asked
    );
    assert!(
        failed
            .stderr
            .contains("removed the TV the pairing enrolled"),
        "{}",
        failed.stderr
    );
}

/// A removal the daemon refuses is reported with its reason, since the
/// TV the pairing may have enrolled may still be there.
#[tokio::test(flavor = "multi_thread")]
async fn pair_with_no_answer_reports_a_removal_the_daemon_refused() {
    let mut daemon = SilentDaemon::start(Answers {
        remove: Answer::Refused,
        ..Answers::cancel(Answer::NotFound)
    })
    .await;
    let (id, failed) = daemon.pair_fails().await;
    assert_eq!(
        failed.asked[1..],
        [Asked::Cancel(id), Asked::Remove(id)],
        "{:?}",
        failed.asked
    );
    assert!(
        failed
            .stderr
            .contains("couldn't remove what the pairing may have enrolled"),
        "{}",
        failed.stderr
    );
}

/// A cancel the daemon refuses for another reason than holding no session
/// is reported, and doesn't read as there being none: the command asks
/// for no removal of a TV a session may still be pairing.
#[tokio::test(flavor = "multi_thread")]
async fn pair_with_no_answer_reports_a_cancel_the_daemon_refused() {
    let mut daemon = SilentDaemon::start(Answers::cancel(Answer::Refused)).await;
    let (id, failed) = daemon.pair_fails().await;
    assert_eq!(failed.asked[1..], [Asked::Cancel(id)], "{:?}", failed.asked);
    assert!(
        failed
            .stderr
            .contains("couldn't cancel the pairing the daemon may have started"),
        "{}",
        failed.stderr
    );
}

/// A `repair` with no answer cancels too, and never removes the TV.
#[tokio::test(flavor = "multi_thread")]
async fn repair_with_no_answer_cancels_and_keeps_the_tv() {
    let mut daemon = SilentDaemon::start(Answers::cancel(Answer::NotFound)).await;
    let tv = uuid::Uuid::new_v4();
    let failed = daemon.fails(&["repair", &tv.to_string()]).await;
    assert_eq!(failed.asked, [Asked::RePair(tv), Asked::Cancel(tv)]);
}

/// A `repair` the daemon refuses started nothing, so the command fails
/// with the refusal and cancels nothing.
#[tokio::test(flavor = "multi_thread")]
async fn repair_refused_cancels_nothing() {
    let mut daemon = SilentDaemon::start(Answers {
        refuse_re_pair: true,
        ..Answers::cancel(Answer::Ack)
    })
    .await;
    let tv = uuid::Uuid::new_v4();
    let failed = daemon.fails(&["repair", &tv.to_string()]).await;
    assert_eq!(failed.asked, [Asked::RePair(tv)]);
    assert!(
        !failed.stderr.contains("cancel"),
        "nothing is cancelled: {}",
        failed.stderr
    );
}

/// `status` answers for a daemon that is down: `--json` prints its object
/// with nothing on stderr, and the plain form says the daemon is
/// unreachable. Both exit unsuccessfully.
#[tokio::test(flavor = "multi_thread")]
async fn status_reports_a_daemon_that_is_down() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    // A socket nobody listens on, as a stopped daemon leaves it.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let status = |json: bool| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"));
        command
            .arg("--socket")
            .arg(&socket)
            .args(["--site", "test"]);
        if json {
            command.arg("--json");
        }
        command.arg("status").output()
    };

    let output = status(true).await.unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["alive"], false, "{report}");
    assert_eq!(report["reason"], "unreachable", "{report}");
    assert_eq!(report["site"], "test", "{report}");
    assert_eq!(report["release"], Value::Null, "{report}");
    assert_eq!(report["compatible"], Value::Null, "{report}");

    let output = status(false).await.unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("daemon unreachable"),
    );
}

/// `--json status` tells a socket the caller may not use from one nobody
/// answers at: a daemon is listening, behind permissions that refuse the
/// connect. The plain form points at `enable-access`.
#[tokio::test(flavor = "multi_thread")]
async fn status_says_when_access_to_the_socket_is_missing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Permissions don't bind root, who has nothing to tell apart here.
    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        return;
    }
    let status = |json: bool| {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"));
        command
            .arg("--socket")
            .arg(&socket)
            .args(["--site", "test"]);
        if json {
            command.arg("--json");
        }
        command.arg("status").output()
    };

    let output = status(true).await.unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["alive"], false, "{report}");
    assert_eq!(report["reason"], "no-access", "{report}");

    let output = status(false).await.unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("tisvlay enable-access"),
    );
}

/// A healthy daemon's object has no reason, and a socket that answers with
/// no daemon announcing itself for the site says so.
#[tokio::test(flavor = "multi_thread")]
async fn status_json_gives_a_healthy_daemon_no_reason_and_a_missing_token_one() {
    let rig = CliDaemon::start().await;
    let report = rig.json(&["status"]).await;
    assert_eq!(report["alive"], true, "{report}");
    assert_eq!(report["reason"], Value::Null, "{report}");

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"))
        .env_remove("COMPLETE")
        .arg("--socket")
        .arg(&rig.socket)
        .args(["--site", "another-site", "--json", "status"])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["alive"], false, "{report}");
    assert_eq!(report["reason"], "no-token", "{report}");
}

/// `status` for site `test` at `socket`, as JSON or plain.
async fn status_at(socket: &std::path::Path, json: bool) -> Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"));
    command
        .env_remove("COMPLETE")
        .arg("--socket")
        .arg(socket)
        .args(["--site", "test"]);
    if json {
        command.arg("--json");
    }
    command.arg("status").output().await.unwrap()
}

/// A socket path that isn't UTF-8 can't be asked, which is said either
/// way: as JSON it is still the object, the path printed with what isn't
/// UTF-8 replaced, and exit status 1.
#[tokio::test(flavor = "multi_thread")]
async fn status_reports_a_socket_path_that_is_not_utf8_as_json_too() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir
        .path()
        .join(std::ffi::OsStr::from_bytes(b"not-\xff-utf8"))
        .join("daemon.sock");

    let output = status_at(&socket, true).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["alive"], false, "{report}");
    assert_eq!(report["reason"], "unreachable", "{report}");
    assert_eq!(
        report["socket"],
        socket.to_string_lossy().into_owned(),
        "{report}"
    );

    let output = status_at(&socket, false).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("isn't valid UTF-8"), "{said}");
}

/// A daemon that announces itself and doesn't say its release isn't a
/// healthy one: `--json status` names that as the reason and exits 1, and
/// the plain form fails saying so.
#[tokio::test(flavor = "multi_thread")]
async fn status_fails_for_a_live_daemon_whose_release_cannot_be_read() {
    use tisvlay_protocol::keys;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("daemon.sock");
    let daemon = zenoh::open(tisvlay_protocol::bootstrap::peer_config(&socket).unwrap())
        .await
        .unwrap();
    let _alive = daemon
        .liveliness()
        .declare_token(keys::daemon_alive("test"))
        .await
        .unwrap();
    let queryable = daemon
        .declare_queryable(keys::manager_rpc_wild("test"))
        .await
        .unwrap();
    tokio::spawn(async move {
        while let Ok(query) = queryable.recv_async().await {
            let key = query.key_expr().clone();
            let _ = query.reply(key, "not a release").await;
        }
    });

    let output = status_at(&socket, true).await;
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["alive"], true, "{report}");
    assert_eq!(report["release"], Value::Null, "{report}");
    assert_eq!(report["compatible"], Value::Null, "{report}");
    assert_eq!(report["reason"], "no-release", "{report}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    let output = status_at(&socket, false).await;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("didn't say its release"), "{said}");
}
#[tokio::test(flavor = "multi_thread")]
async fn reload_reports_service_failures_and_absent_services() {
    let rig = CliDaemon::start().await;
    let output = rig.command(&["--json", "reload"]).await;
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["daemon"]["status"], "failed");
    assert_eq!(report["session"]["status"], "not-running");
    assert_eq!(report["tray"]["status"], "not-running");
    let rig = CliDaemon::with_session().await;
    let output = rig.command(&["--json", "reload"]).await;
    assert!(!output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["daemon"]["status"], "failed");
    assert_eq!(report["session"]["status"], "failed");
    assert_eq!(report["tray"]["status"], "not-running");
    let output = rig.command(&["reload"]).await;
    assert!(!output.status.success());
    let rendered = String::from_utf8(output.stdout).unwrap();
    assert!(rendered.contains("daemon:"));
    assert!(rendered.contains("session:"));
    assert!(rendered.contains("not running"));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("reload failed")
    );

    // With nothing running there's nothing to reload: reported, and not
    // a failure.
    let dir = tempfile::tempdir().unwrap();
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_tisvlay"))
        .arg("--socket")
        .arg(dir.path().join("daemon.sock"))
        .arg("--user-socket")
        .arg(dir.path().join("session.sock"))
        .args(["--json", "reload"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    for service in ["daemon", "session", "tray"] {
        assert_eq!(report[service]["status"], "not-running", "{report}");
    }
}

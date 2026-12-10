//! Consumed-D-Bus adapter test: a fake logind on a private bus drives the
//! world's sleep/resume actions end to end (signal → system event → stock
//! profile → mock backend → state publish on the wire), including after
//! the watcher's bus connection is dropped.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tisvlay_mock::new_test_parts;
use tisvlay_protocol::caller::Caller;
use tisvlay_protocol::endpoint::{manager, profile, tv};
use tisvlay_protocol::{bootstrap, keys, rpc};
use tisvlay_test::PrivateBus;
use tisvlay_test::fake_logind::FakeLogind;
use uuid::Uuid;
use zenoh_ext::{AdvancedSubscriberBuilderExt, HistoryConfig};

use crate::support::body;

type PowerSub =
    zenoh_ext::AdvancedSubscriber<zenoh::handlers::FifoChannelHandler<zenoh::sample::Sample>>;

/// A daemon with one managed mock TV, already active, plus a fake logind
/// on a private bus. The watcher is the test's to start.
struct Fixture {
    bus: PrivateBus,
    fake: FakeLogind,
    stack: tisvlay_daemon::Stack,
    sub: PowerSub,
    id: Uuid,
    _client: zenoh::Session,
    _dir: tempfile::TempDir,
    _service_conn: zbus::Connection,
}

async fn fixture() -> Fixture {
    fixture_with(json!({ "address": "mock://logind" })).await
}

/// [`fixture`] with the mock TV's vendor config given.
async fn fixture_with(config: Value) -> Fixture {
    let bus = PrivateBus::isolated();
    let service_conn = bus.connect().await.expect("private bus service conn");
    let fake = FakeLogind::register(&service_conn)
        .await
        .expect("fake logind");

    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("l.sock");
    let (connector, discovery, _handle) = new_test_parts();
    let stack = tisvlay_daemon::serve(
        &socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_discovery(Arc::new(discovery)),
        ],
        None,
    )
    .await
    .unwrap();

    let client = zenoh::open(bootstrap::client_config(&socket).unwrap())
        .await
        .unwrap();
    // Token-after-queryables ordering makes a visible liveliness token
    // mean the rpc surface is ready — required before the raw get
    // below (a get matching zero queryables returns instantly empty).
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let replies = client
                .liveliness()
                .get(keys::daemon_alive("t"))
                .await
                .unwrap();
            if replies.recv_async().await.is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "daemon liveliness never became visible"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let request = rpc::AddTv {
        id: None,
        name: "Den".into(),
        vendor: "mock".into(),
        managed: true,
        config: serde_json::from_value(config).unwrap(),
    };
    let id = Caller::new(client.clone(), "t")
        .call::<manager::AddTv>(&(), &request)
        .await
        .expect("add-tv ok")
        .id;

    let sub = client
        .declare_subscriber(keys::tv_all("t"))
        .history(HistoryConfig::default().detect_late_publishers())
        .await
        .unwrap();
    wait_power(&sub, id, "active").await;
    Fixture {
        bus,
        fake,
        stack,
        sub,
        id,
        _client: client,
        _dir: dir,
        _service_conn: service_conn,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn logind_sleep_resume_drive_profile_actions() {
    let f = fixture().await;
    let watcher_conn = f.bus.connect().await.expect("watcher conn");
    let world = f.stack.world.clone();
    tokio::spawn(async move {
        let _ = tisvlay_daemon::watch_logind(watcher_conn, world).await;
    });

    // Give the watcher a beat to be subscribed before emitting.
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Stock mapping (root-parity): sleep powers the TV off, resume wakes
    // it back through the wake dial.
    f.fake.emit_prepare_for_sleep(true).await.unwrap();
    wait_power(&f.sub, f.id, "standby").await;

    f.fake.emit_prepare_for_sleep(false).await.unwrap();
    wait_power(&f.sub, f.id, "active").await;
}

/// The delay inhibitor holds the sleep until the TV's power-off has run
/// at the TV, not just until the event is queued: released only after
/// the mock's slow power-off returns.
#[tokio::test(flavor = "multi_thread")]
async fn sleep_inhibitor_holds_until_the_power_off_ran() {
    let f = fixture_with(json!({ "address": "mock://logind", "power_off_delay_ms": 600 })).await;
    let watcher_conn = f.bus.connect().await.expect("watcher conn");
    let world = f.stack.world.clone();
    tokio::spawn(async move {
        let _ = tisvlay_daemon::watch_logind(watcher_conn, world).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let start = std::time::Instant::now();
    f.fake.emit_prepare_for_sleep(true).await.unwrap();
    let held = first_release(&f.fake).await.duration_since(start);
    assert!(
        held >= Duration::from_millis(500),
        "inhibitor released after {held:?}, before the 600 ms power-off ran"
    );
    wait_power(&f.sub, f.id, "standby").await;
}

/// A power-off that outlasts logind's `InhibitDelayMaxUSec` doesn't hold
/// the inhibitor past it: logind would proceed anyway.
#[tokio::test(flavor = "multi_thread")]
async fn sleep_inhibitor_releases_at_loginds_bound() {
    let f = fixture_with(json!({ "address": "mock://logind", "power_off_delay_ms": 10_000 })).await;
    f.fake
        .set_inhibit_delay_max(Duration::from_millis(300))
        .await;
    let watcher_conn = f.bus.connect().await.expect("watcher conn");
    let world = f.stack.world.clone();
    tokio::spawn(async move {
        let _ = tisvlay_daemon::watch_logind(watcher_conn, world).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let start = std::time::Instant::now();
    f.fake.emit_prepare_for_sleep(true).await.unwrap();
    let held = first_release(&f.fake).await.duration_since(start);
    assert!(
        held >= Duration::from_millis(250) && held < Duration::from_secs(5),
        "inhibitor held {held:?} against a 300 ms bound"
    );
}

/// The watcher holds one delay inhibitor per kind (the fake refuses a
/// combined `sleep:shutdown`, as an unpatched logind does), and a sleep
/// releases both.
#[tokio::test(flavor = "multi_thread")]
async fn watcher_takes_one_inhibitor_per_kind() {
    let f = fixture().await;
    let watcher_conn = f.bus.connect().await.expect("watcher conn");
    let world = f.stack.world.clone();
    tokio::spawn(async move {
        let _ = tisvlay_daemon::watch_logind(watcher_conn, world).await;
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while f.fake.inhibits().await.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "inhibitors taken: {:?}",
            f.fake.inhibits().await
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.fake.inhibits().await, ["sleep", "shutdown"]);

    f.fake.emit_prepare_for_sleep(true).await.unwrap();
    wait_power(&f.sub, f.id, "standby").await;
    while f.fake.inhibitor_releases().len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "inhibitors released: {}",
            f.fake.inhibitor_releases().len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A reboot runs the profile's `on_reboot`, not its `on_shutdown`, on a
/// watcher that has been through a sleep. The sleep's read of logind's
/// inhibit delay is the watcher's first property read, and logind doesn't
/// announce the kind it sets as a shutdown begins: a watcher answering
/// from what it read back then would take every shutdown for a power-off.
#[tokio::test(flavor = "multi_thread")]
async fn a_reboot_after_a_sleep_runs_the_reboot_action() {
    let f = fixture().await;
    // A reboot that blanks the screen, so the action that ran shows on
    // the wire: the stock `on_reboot` does nothing, and `on_shutdown`
    // powers the TV off.
    let caller = Caller::new(f._client.clone(), "t");
    let profile = caller
        .call::<profile::Create>(
            &(),
            &body(json!({ "body": { "name": "Reboot", "on_reboot": "screen_off" } })),
        )
        .await
        .expect("create ok")
        .id;
    caller
        .call::<tv::SetSystemProfile>(&f.id, &body(json!({ "profile": profile })))
        .await
        .expect("assign ok");

    let watcher_conn = f.bus.connect().await.expect("watcher conn");
    let world = f.stack.world.clone();
    tokio::spawn(async move {
        let _ = tisvlay_daemon::watch_logind(watcher_conn, world).await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    f.fake.emit_prepare_for_sleep(true).await.unwrap();
    wait_power(&f.sub, f.id, "standby").await;
    f.fake.emit_prepare_for_sleep(false).await.unwrap();
    wait_power(&f.sub, f.id, "active").await;

    f.fake.set_scheduled_shutdown("reboot").await;
    f.fake.emit_prepare_for_shutdown(true).await.unwrap();
    assert_eq!(
        next_power_after(&f.sub, f.id, "active").await,
        "screenoff",
        "the reboot ran another event's action"
    );
}

/// When the first inhibitor the fake handed out was released, polled to
/// a deadline.
async fn first_release(fake: &FakeLogind) -> std::time::Instant {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(&at) = fake.inhibitor_releases().first() {
            return at;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the inhibitor was never released"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The bus dropping the watcher's connection (as dbus-broker does to a
/// peer whose user is over quota) must not end sleep handling: the
/// supervisor reconnects and the next sleep still powers the TV off.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_bus_connection_reconnects() {
    let f = fixture().await;
    let address = f.bus.address().to_owned();
    let opened: Arc<Mutex<Vec<zbus::Connection>>> = Arc::default();
    let connect = {
        let opened = opened.clone();
        move || {
            let address = address.clone();
            let opened = opened.clone();
            async move {
                let connection = zbus::connection::Builder::address(address.as_str())?
                    .build()
                    .await?;
                opened.lock().unwrap().push(connection.clone());
                Ok(connection)
            }
        }
    };
    tokio::spawn(tisvlay_daemon::supervise_logind(
        f.stack.world.clone(),
        connect,
        Duration::from_millis(50),
    ));

    let first = wait_connections(&opened, 1).await;
    first.close().await.expect("close the watcher's connection");
    let _reconnected = wait_connections(&opened, 2).await;

    // Give the new watch a beat to subscribe before emitting.
    tokio::time::sleep(Duration::from_millis(300)).await;
    f.fake.emit_prepare_for_sleep(true).await.unwrap();
    wait_power(&f.sub, f.id, "standby").await;
}

/// The `n`th connection the supervisor opened, once it has opened that
/// many.
async fn wait_connections(opened: &Mutex<Vec<zbus::Connection>>, n: usize) -> zbus::Connection {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(connection) = opened.lock().unwrap().get(n - 1) {
            return connection.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the supervisor never opened connection {n}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_power(sub: &PowerSub, id: Uuid, want: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while next_power(sub, id, deadline).await != want {}
}

/// The first power state the TV publishes that isn't `current`.
async fn next_power_after(sub: &PowerSub, id: Uuid, current: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let state = next_power(sub, id, deadline).await;
        if state != current {
            return state;
        }
    }
}

/// The state in the TV's next `state/power` sample, by `deadline`.
async fn next_power(sub: &PowerSub, id: Uuid, deadline: tokio::time::Instant) -> String {
    loop {
        let sample = tokio::time::timeout_at(deadline, sub.recv_async())
            .await
            .expect("timed out waiting for power state")
            .expect("subscriber closed");
        if let Some((tv, path)) = keys::parse_tv_path("t", sample.key_expr().as_str())
            && tv == id
            && path == "state/power"
        {
            let value: Value =
                serde_json::from_slice(&sample.payload().to_bytes()).unwrap_or(Value::Null);
            return value["state"].as_str().unwrap_or_default().to_owned();
        }
    }
}

/// The sleeper turns each request into the matching logind method.
#[tokio::test(flavor = "multi_thread")]
async fn the_sleeper_calls_loginds_sleep_methods() {
    use tisvlay_world::{SleepMode, SleepRequest};

    let f = fixture().await;
    let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
    let conn = f.bus.connect().await.expect("sleeper conn");
    tokio::spawn(tisvlay_daemon::run_sleeper(conn, rx, f.stack.world.clone()));

    for mode in [SleepMode::Suspend, SleepMode::Sleep] {
        requests
            .send(SleepRequest { tv: f.id, mode })
            .expect("sleeper alive");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while f.fake.sleep_calls().await.len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "logind wasn't asked to sleep"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.fake.sleep_calls().await, ["Suspend", "Sleep"]);
}

/// A sleep logind refuses (no polkit rule, a blocking inhibitor) comes
/// back as `event/dispatch-failed`.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_sleep_reaches_dispatch_failed() {
    use tisvlay_world::{SleepMode, SleepRequest};

    let f = fixture().await;
    f.fake.set_refuse_sleep(true).await;
    // With history: the event can be put before a plain subscription
    // reaches the daemon (under load), and its cached publisher replays it.
    let failed = f
        ._client
        .declare_subscriber(keys::event("t", "dispatch-failed"))
        .history(HistoryConfig::default().detect_late_publishers())
        .await
        .unwrap();
    let (requests, rx) = tokio::sync::mpsc::unbounded_channel();
    let conn = f.bus.connect().await.expect("sleeper conn");
    tokio::spawn(tisvlay_daemon::run_sleeper(conn, rx, f.stack.world.clone()));

    requests
        .send(SleepRequest {
            tv: f.id,
            mode: SleepMode::Suspend,
        })
        .expect("sleeper alive");
    let sample = tokio::time::timeout(Duration::from_secs(10), failed.recv_async())
        .await
        .expect("a dispatch-failed sample")
        .expect("subscriber alive");
    let payload: Value = serde_json::from_slice(&sample.payload().to_bytes()).unwrap();
    assert_eq!(payload["tv"], f.id.to_string());
    assert_eq!(payload["action"], "suspend");
    assert!(f.fake.sleep_calls().await.is_empty());
}

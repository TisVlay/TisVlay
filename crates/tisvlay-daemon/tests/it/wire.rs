//! M2 wire tests: real zenoh sessions over a per-test Unix socket, real
//! daemon stack (world reactor + bridge), mock backend behind it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tisvlay_core::DiscoveredTv;
use tisvlay_mock::{MockHandle, new_test_parts};
use tisvlay_protocol::caller::Caller;
use tisvlay_protocol::endpoint::{manager, tv};
use tisvlay_protocol::error::ErrorCode;
use tisvlay_protocol::{bootstrap, keys, rpc};
use uuid::Uuid;
use zenoh::Session;
use zenoh::handlers::FifoChannelHandler;
use zenoh::sample::{Sample, SampleKind};
use zenoh_ext::{AdvancedSubscriber, AdvancedSubscriberBuilderExt, HistoryConfig};

use crate::support::{body, call, raw_refusal, refusal};

type Sub = AdvancedSubscriber<FifoChannelHandler<Sample>>;

struct Wire {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    stack: tisvlay_daemon::Stack,
    handle: MockHandle,
    client: Session,
    caller: Caller,
    site: String,
}

async fn wire() -> Wire {
    wire_with(false, None).await
}

/// [`wire`], persisting to `daemon.toml` in the fixture's directory when
/// `store` is set.
async fn wire_with_store(store: bool) -> Wire {
    wire_with(store, None).await
}

/// [`wire_with_store`], running the desktop probe over `displays` when given.
async fn wire_with(store: bool, displays: Option<tisvlay_daemon::Displays>) -> Wire {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("w.sock");
    let store = store.then(|| dir.path().join("daemon.toml"));
    let (connector, discovery, handle) = new_test_parts();
    let vendors = vec![
        tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
            .with_discovery(Arc::new(discovery)),
    ];
    let stack = match displays {
        Some(displays) => {
            tisvlay_daemon::serve_with_displays(&socket, "t", vendors, store.as_deref(), displays)
                .await
        }
        None => tisvlay_daemon::serve(&socket, "t", vendors, store.as_deref()).await,
    }
    .unwrap();
    let client = zenoh::open(bootstrap::client_config(&socket).unwrap())
        .await
        .unwrap();
    await_daemon_visible(&client, "t").await;
    Wire {
        _dir: dir,
        socket,
        stack,
        handle,
        caller: Caller::new(client.clone(), "t"),
        client,
        site: "t".into(),
    }
}

/// Wait until the daemon's liveliness token is visible from `client`.
/// `serve` declares the token only after its rpc queryables, and
/// declarations reach a late-joining session in order — so a visible
/// token means every rpc is ready and raw gets can't hit the
/// no-queryable instant-empty-reply case.
async fn await_daemon_visible(client: &Session, site: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let replies = client
            .liveliness()
            .get(keys::daemon_alive(site))
            .await
            .unwrap();
        if replies.recv_async().await.is_ok() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon liveliness never became visible"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn history_sub(session: &Session, key: String) -> Sub {
    session
        .declare_subscriber(key)
        .history(HistoryConfig::default().detect_late_publishers())
        .await
        .unwrap()
}

/// Receive samples until `pred` matches, panicking after 10 s.
async fn recv_until(sub: &Sub, mut pred: impl FnMut(&Sample) -> bool) -> Vec<Sample> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    loop {
        let sample = tokio::time::timeout_at(deadline, sub.recv_async())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out; saw: {:?}",
                    seen.iter()
                        .map(|s: &Sample| s.key_expr().to_string())
                        .collect::<Vec<_>>()
                )
            })
            .expect("subscriber closed");
        let done = pred(&sample);
        seen.push(sample);
        if done {
            return seen;
        }
    }
}

fn payload_json(sample: &Sample) -> Value {
    serde_json::from_slice(&sample.payload().to_bytes()).unwrap_or(Value::Null)
}

fn add_body(name: &str, address: &str) -> rpc::AddTv {
    rpc::AddTv {
        id: None,
        name: name.into(),
        vendor: "mock".into(),
        managed: true,
        config: serde_json::from_value(json!({ "address": address })).unwrap(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn add_tv_then_late_client_hydrates_via_history() {
    let w = wire().await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Den", "mock://den"))
        .await
        .expect("add-tv ok");
    let id = ok.id;

    // A brand-new session, opened after the fact, hydrates from the
    // publisher caches through subscriber history (plus live samples for
    // whatever is still in flight).
    let late = zenoh::open(bootstrap::client_config(&w.socket).unwrap())
        .await
        .unwrap();
    let sub = history_sub(&late, keys::tv_all(&w.site)).await;
    let mut name_seen = false;
    let mut connected_seen = false;
    recv_until(&sub, |sample| {
        if let Some((tv, path)) = keys::parse_tv_path(&w.site, sample.key_expr().as_str())
            && tv == id
        {
            let value = payload_json(sample);
            match path {
                "meta/identity" if value["name"] == "Den" => name_seen = true,
                "state/link" if value["connected"] == true => connected_seen = true,
                _ => {}
            }
        }
        name_seen && connected_seen
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_errors_are_typed() {
    let w = wire().await;
    let err = call::<tv::SetVolume>(&w.caller, &Uuid::new_v4(), &body(json!({ "level": 5 })))
        .await
        .expect_err("unknown tv must fail");
    assert_eq!(refusal(&err).code, ErrorCode::TvNotFound);

    let err = raw_refusal(
        &w.client,
        &keys::manager_rpc(&w.site, "add-tv"),
        json!({ "nonsense": true }),
    )
    .await;
    assert_eq!(err["code"], "bad-request");
    let err = raw_refusal(
        &w.client,
        &keys::manager_rpc(&w.site, "teleport"),
        Value::Null,
    )
    .await;
    assert_eq!(err["code"], "unknown-rpc");
}

#[tokio::test(flavor = "multi_thread")]
async fn volume_rpc_lands_as_state_publish() {
    let w = wire().await;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Den", "mock://vol"))
        .await
        .expect("add-tv ok");
    let id = ok.id;

    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    call::<tv::SetVolume>(&w.caller, &id, &body(json!({ "level": 55 })))
        .await
        .expect("set-volume ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/volume")
            && payload_json(s)["level"] == 55
    })
    .await;
    // The push originated from the backend, proving the full loop:
    // rpc → world → connection task → mock → subscription → publish.
}

/// The rpcs no other suite reaches, each through its typed endpoint.
#[tokio::test(flavor = "multi_thread")]
async fn remaining_rpcs_answer_typed() {
    let w = wire().await;
    let info = call::<manager::Info>(&w.caller, &(), &())
        .await
        .expect("info ok");
    assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(info.state_path, "", "an ephemeral daemon has no store");

    // A TEST-NET address the ARP cache can't know: the hint is empty.
    let request = rpc::Enrich {
        vendor: "mock".into(),
        ip: "192.0.2.1".into(),
    };
    let hint = call::<manager::Enrich>(&w.caller, &(), &request)
        .await
        .expect("enrich ok");
    assert_eq!(hint.mac, None);

    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    let id = call::<manager::AddTv>(&w.caller, &(), &add_body("Den", "mock://rest"))
        .await
        .expect("add-tv ok")
        .id;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;
    call::<tv::SetMuted>(&w.caller, &id, &rpc::SetMuted { muted: true })
        .await
        .expect("set-muted ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/volume")
            && payload_json(s)["muted"] == true
    })
    .await;
    // Reconnecting a connected TV is a no-op ack.
    call::<tv::Reconnect>(&w.caller, &id, &())
        .await
        .expect("reconnect ok");
}

/// A daemon restart keeps its TVs. The store file is written
/// debounced+atomic, and a second stack booted from it (`serve` applies the
/// store before the world runs) hydrates the same TV for a late client.
#[tokio::test(flavor = "multi_thread")]
async fn restart_preserves_tvs_via_store() {
    let dir = tisvlay_test::socket_tempdir();
    let store = dir.path().join("daemon.toml");
    let socket1 = dir.path().join("a.sock");
    let (connector, discovery, _handle) = new_test_parts();
    let stack1 = tisvlay_daemon::serve(
        &socket1,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_discovery(Arc::new(discovery)),
        ],
        Some(&store),
    )
    .await
    .unwrap();
    let client1 = zenoh::open(bootstrap::client_config(&socket1).unwrap())
        .await
        .unwrap();
    let caller1 = Caller::new(client1.clone(), "t");
    let ok = call::<manager::AddTv>(&caller1, &(), &add_body("Persisted", "mock://persist"))
        .await
        .expect("add-tv ok");
    let id = ok.id;

    // Wait for the debounced write to land.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if std::fs::read_to_string(&store).is_ok_and(|t| t.contains(&id.to_string())) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "store file never appeared"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(client1);
    stack1.daemon.close().await.unwrap();

    // Second life: fresh stack + mock, same store.
    let socket2 = dir.path().join("b.sock");
    let (connector2, discovery2, _handle2) = new_test_parts();
    let _stack2 = tisvlay_daemon::serve(
        &socket2,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector2))
                .with_discovery(Arc::new(discovery2)),
        ],
        Some(&store),
    )
    .await
    .unwrap();
    let late = zenoh::open(bootstrap::client_config(&socket2).unwrap())
        .await
        .unwrap();
    let sub = history_sub(&late, keys::tv_all("t")).await;
    let mut name_seen = false;
    let mut connected_seen = false;
    recv_until(&sub, |sample| {
        if let Some((tv, path)) = keys::parse_tv_path("t", sample.key_expr().as_str())
            && tv == id
        {
            let value = payload_json(sample);
            match path {
                "meta/identity" if value["name"] == "Persisted" => name_seen = true,
                "state/link" if value["connected"] == true => connected_seen = true,
                _ => {}
            }
        }
        name_seen && connected_seen
    })
    .await;
}

/// Wait until the daemon's store file mentions `needle`.
async fn await_store_contains(store: &std::path::Path, needle: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(store).is_ok_and(|t| t.contains(needle)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the store never mentioned {needle}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A hand edit of the store file applies on reload and reaches clients
/// like any other change.
#[tokio::test(flavor = "multi_thread")]
async fn reload_applies_a_hand_edited_store() {
    let w = wire_with_store(true).await;
    let store = w.socket.with_file_name("daemon.toml");
    let id = call::<manager::AddTv>(&w.caller, &(), &add_body("Before", "mock://reload"))
        .await
        .expect("add-tv ok")
        .id;
    await_store_contains(&store, "Before").await;
    let edited = std::fs::read_to_string(&store)
        .unwrap()
        .replace("\"Before\"", "\"After\"");
    std::fs::write(&store, edited).unwrap();

    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    let report = call::<manager::Reload>(&w.caller, &(), &())
        .await
        .expect("reload ok");
    assert!(report.changed);
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "meta/identity")
            && payload_json(s)["name"] == "After"
    })
    .await;
    // Nothing changed since: a second reload applies nothing.
    let again = call::<manager::Reload>(&w.caller, &(), &())
        .await
        .expect("reload ok");
    assert!(!again.changed);
}

#[tokio::test(flavor = "multi_thread")]
async fn reload_refuses_a_missing_store_and_an_ephemeral_daemon() {
    let w = wire_with_store(true).await;
    let store = w.socket.with_file_name("daemon.toml");
    await_store_contains(&store, "version").await;
    std::fs::remove_file(&store).unwrap();
    let err = call::<manager::Reload>(&w.caller, &(), &())
        .await
        .expect_err("a missing store is refused, not read as empty");
    assert_eq!(refusal(&err).code, ErrorCode::StoreUnreadable);

    let ephemeral = wire().await;
    let err = call::<manager::Reload>(&ephemeral.caller, &(), &())
        .await
        .expect_err("an ephemeral daemon has nothing to reload");
    assert_eq!(refusal(&err).code, ErrorCode::NoStore);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_rpcs_publish_and_unmanage_keeps_the_link() {
    let w = wire().await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Old Name", "mock://settings"))
        .await
        .expect("add-tv ok");
    let id = ok.id;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    call::<tv::SetName>(&w.caller, &id, &body(json!({ "name": "New Name" })))
        .await
        .expect("set-name ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "meta/identity")
            && payload_json(s)["name"] == "New Name"
    })
    .await;

    // Managed gates automation, not connectivity: unmanaging turns
    // the automation flag off while the link stays up (state remains
    // live and manual control still works). If unmanage dropped the
    // link, a link{connected:false} would precede the meta publish —
    // track that in the same drain.
    call::<tv::SetManaged>(&w.caller, &id, &body(json!({ "managed": false })))
        .await
        .expect("set-managed ok");
    let mut link_dropped = false;
    recv_until(&sub, |s| {
        let Some((tv, path)) = keys::parse_tv_path(&w.site, s.key_expr().as_str()) else {
            return false;
        };
        if tv != id {
            return false;
        }
        let value = payload_json(s);
        if path == "state/link" && value["connected"] == false {
            link_dropped = true;
        }
        path == "meta/config"
            && value["managed"] == false
            && value["eligible"] == false
            && value["automation"] == "unmanaged"
    })
    .await;
    assert!(
        !link_dropped,
        "unmanaging must not disconnect the TV (managed gates automation only)"
    );

    // Manual control still works while unmanaged.
    call::<tv::SetVolume>(&w.caller, &id, &body(json!({ "level": 33 })))
        .await
        .expect("set-volume ok on an unmanaged TV");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/volume")
            && payload_json(s)["level"] == 33
    })
    .await;

    // Managing again just flips automation back on.
    call::<tv::SetManaged>(&w.caller, &id, &body(json!({ "managed": true })))
        .await
        .expect("set-managed ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "meta/config")
            && payload_json(s)["managed"] == true
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn input_backlight_screen_round_trip() {
    let w = wire().await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Den", "mock://ibs"))
        .await
        .expect("add-tv ok");
    let id = ok.id;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    call::<tv::SwitchInput>(&w.caller, &id, &body(json!({ "input": "HDMI_2" })))
        .await
        .expect("switch-input ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/input")
            && payload_json(s)["current"] == "HDMI_2"
    })
    .await;

    call::<tv::SetBacklight>(&w.caller, &id, &body(json!({ "level": 42 })))
        .await
        .expect("set-backlight ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/backlight")
            && payload_json(s)["level"] == 42
    })
    .await;

    call::<tv::SetScreen>(&w.caller, &id, &body(json!({ "on": false })))
        .await
        .expect("set-screen ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/power")
            && payload_json(s)["state"] == "screenoff"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn get_config_reads_and_update_config_moves_the_tv() {
    let w = wire().await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Movable", "mock://before"))
        .await
        .expect("add-tv ok");
    let id = ok.id;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    let config = call::<tv::GetConfig>(&w.caller, &id, &())
        .await
        .expect("get-config ok");
    assert_eq!(config.name, "Movable");
    assert_eq!(config.config["address"], "mock://before");

    call::<tv::UpdateConfig>(
        &w.caller,
        &id,
        &body(json!({ "address": "mock://after", "name": "Moved" })),
    )
    .await
    .expect("update-config ok");
    // Vendor change forces a reconnect against the new address.
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == false
    })
    .await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;
    assert!(w.handle.connect_call_count("mock://after") >= 1);
    let config = call::<tv::GetConfig>(&w.caller, &id, &())
        .await
        .expect("get-config ok");
    assert_eq!(config.name, "Moved");
    assert_eq!(config.config["address"], "mock://after");

    // The connector-derived display state tracked the patch: a late
    // subscriber hydrates an identity whose primary descriptor is the
    // new address, and meta/vendor rows carrying the schema-ordered,
    // labeled projection (never the alphabetized config object).
    let late = zenoh::open(bootstrap::client_config(&w.socket).unwrap())
        .await
        .unwrap();
    let sub = history_sub(&late, keys::tv_all(&w.site)).await;
    let mut primary_seen = false;
    let mut rows_seen = false;
    recv_until(&sub, |sample| {
        if let Some((tv, path)) = keys::parse_tv_path(&w.site, sample.key_expr().as_str())
            && tv == id
        {
            let value = payload_json(sample);
            match path {
                "meta/identity" if value["primary"] == "mock://after" => primary_seen = true,
                "meta/vendor"
                    if value["config"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|r| r[1] == "mock://after")) =>
                {
                    rows_seen = true;
                }
                _ => {}
            }
        }
        primary_seen && rows_seen
    })
    .await;

    // Immutable and malformed patches are typed errors.
    let err = call::<tv::UpdateConfig>(&w.caller, &id, &body(json!({ "vendor": "lg" })))
        .await
        .expect_err("vendor is immutable");
    assert_eq!(refusal(&err).code, ErrorCode::BadRequest);
}

#[tokio::test(flavor = "multi_thread")]
async fn re_pair_refreshes_credentials_in_place() {
    let w = wire().await;
    let request = rpc::AddTv {
        id: None,
        name: "Repairable".into(),
        vendor: "mock".into(),
        managed: true,
        config: serde_json::from_value(json!({ "address": "mock://rp", "pairing": "accept" }))
            .unwrap(),
    };
    let ok = call::<manager::Pair>(&w.caller, &(), &request)
        .await
        .expect("pair ok");
    let id = ok.id;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    let progress = history_sub(&w.client, keys::pairing_progress(&w.site, &id)).await;
    let started = call::<tv::RePair>(&w.caller, &id, &())
        .await
        .expect("re-pair ok");
    let attempt = started.attempt.to_string();
    assert_ne!(
        started.attempt, ok.attempt,
        "each session mints its own attempt"
    );
    // The progress cache may replay the original session's `complete`
    // ahead of (or, once the re-pair's live samples win the race, never
    // alongside) the re-pair's — only the re-pair's attempt ends the wait.
    recv_until(&progress, |s| {
        let v = payload_json(s);
        v["phase"] == "complete" && v["attempt"] == attempt
    })
    .await;
    // Credentials refreshed in place: same uuid, reconnected.
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;
}

/// The M2b shape in action: one discover query, one reply per finding.
#[tokio::test(flavor = "multi_thread")]
async fn discover_streams_findings_as_multiple_replies() {
    let w = wire().await;
    w.handle
        .publish_tv(DiscoveredTv::new("tv-a", "Alpha", "mock://a", "mock"));
    w.handle
        .publish_tv(DiscoveredTv::new("tv-b", "Beta", "mock://b", "mock"));

    // One query, one reply per finding (consolidation off in the caller).
    let request = rpc::Discover {
        vendor: Some("mock".into()),
        timeout_ms: Some(200),
    };
    let found = w
        .caller
        .call_many::<manager::Discover>(&(), &request)
        .await
        .unwrap();
    let mut names: Vec<String> = found.into_iter().map(|tv| tv.name).collect();
    names.sort();
    assert_eq!(names, ["Alpha", "Beta"]);

    let request = rpc::Discover {
        vendor: Some("nope".into()),
        timeout_ms: None,
    };
    let err = w
        .caller
        .call_many::<manager::Discover>(&(), &request)
        .await
        .unwrap_err();
    assert_eq!(refusal(&err).code, ErrorCode::UnknownVendor);
}

/// Full loop: sysfs DPMS flip → watcher → world system event → stock
/// profile → mock backend → state publish on the wire.
#[tokio::test(flavor = "multi_thread")]
async fn dpms_transitions_drive_profile_actions_end_to_end() {
    let w = wire().await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Den", "mock://dpms"))
        .await
        .expect("add-tv ok");
    let id = ok.id;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    let sysfs = tempfile::tempdir().unwrap();
    let connector_dir = sysfs.path().join("card9-HDMI-A-9");
    std::fs::create_dir_all(&connector_dir).unwrap();
    std::fs::write(connector_dir.join("status"), "connected\n").unwrap();
    std::fs::write(connector_dir.join("dpms"), "On\n").unwrap();
    // Override-watcher semantics: unscoped events dispatch globally, so
    // the mock TV (which never EDID-matches a connector) still reacts.
    tokio::spawn(tisvlay_daemon::watch_dpms(
        sysfs.path().to_path_buf(),
        "card9/HDMI-A-9".into(),
        false,
        Duration::from_millis(25),
        w.stack.world.clone(),
    ));
    // Let the watcher take its baseline reading before flipping.
    tokio::time::sleep(Duration::from_millis(100)).await;

    std::fs::write(connector_dir.join("dpms"), "Off\n").unwrap();
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/power")
            && payload_json(s)["state"] == "screenoff"
    })
    .await;

    std::fs::write(connector_dir.join("dpms"), "On\n").unwrap();
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/power")
            && payload_json(s)["state"] == "active"
    })
    .await;
}

/// A fake DRM sysfs root whose connectors read connected and on.
fn fake_displays(connectors: &[&str]) -> (tempfile::TempDir, tisvlay_daemon::Displays) {
    let sysfs = tempfile::tempdir().unwrap();
    for connector in connectors {
        let dir = sysfs.path().join(connector);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("status"), "connected\n").unwrap();
        std::fs::write(dir.join("dpms"), "On\n").unwrap();
    }
    let displays = tisvlay_daemon::Displays {
        sysfs: sysfs.path().to_path_buf(),
        probe_period: Duration::from_millis(50),
        dpms_period: Duration::from_millis(25),
    };
    (sysfs, displays)
}

/// The displays rpc lists every connector directory, connected or not, and
/// nothing on a daemon that watches no displays.
#[tokio::test(flavor = "multi_thread")]
async fn displays_lists_the_connectors_the_daemon_sees() {
    let (sysfs, displays) = fake_displays(&["card9-HDMI-A-2", "card9-HDMI-A-1"]);
    std::fs::write(sysfs.path().join("card9-HDMI-A-2/status"), "disconnected\n").unwrap();
    std::fs::create_dir(sysfs.path().join("version")).unwrap();
    let w = wire_with(false, Some(displays)).await;
    let listed = call::<manager::Displays>(&w.caller, &(), &())
        .await
        .unwrap();
    // The fake cards hang off no device, so the card's name leads the
    // spelling.
    let display = |connector: &str, label: &str, connected| rpc::Display {
        connector: connector.into(),
        label: label.into(),
        connected,
        name: None,
    };
    assert_eq!(
        listed,
        [
            display("card9/HDMI-A-1", "HDMI-A-1", true),
            display("card9/HDMI-A-2", "HDMI-A-2", false)
        ]
    );

    let unwatched = wire().await;
    let listed = call::<manager::Displays>(&unwatched.caller, &(), &())
        .await
        .unwrap();
    assert_eq!(listed, []);
}

/// The display connector setting, end to end: two mock TVs, which report no
/// identity an EDID could match, are each set to a connector; the probe
/// matches them from the config key, and one connector's DPMS reaches only
/// its TV. The setting persists, and a name that can't be a connector's is
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_display_connector_setting_scopes_dpms_to_its_tv() {
    let (sysfs, displays) = fake_displays(&["card9-HDMI-A-1", "card9-HDMI-A-2"]);
    let w = wire_with(true, Some(displays)).await;
    let store = w._dir.path().join("daemon.toml");
    let mut tvs = Vec::new();
    for (name, address) in [("Den", "mock://den"), ("Hall", "mock://hall")] {
        let ok = call::<manager::AddTv>(&w.caller, &(), &add_body(name, address))
            .await
            .expect("add-tv ok");
        tvs.push(ok.id);
    }
    let (den, hall) = (tvs[0], tvs[1]);

    let err = call::<tv::SetDisplayConnector>(
        &w.caller,
        &den,
        &body(json!({ "connector": "card9-HDMI-A-1" })),
    )
    .await
    .expect_err("the kernel's directory name is no spelling");
    assert_eq!(refusal(&err).code, ErrorCode::InvalidField);
    let err = call::<tv::UpdateConfig>(&w.caller, &den, &body(json!({ "display_connector": 7 })))
        .await
        .expect_err("a number is no connector name");
    assert_eq!(refusal(&err).code, ErrorCode::BadRequest);

    call::<tv::SetDisplayConnector>(
        &w.caller,
        &den,
        &body(json!({ "connector": "card9/HDMI-A-1" })),
    )
    .await
    .expect("set ok");
    call::<tv::UpdateConfig>(
        &w.caller,
        &hall,
        &body(json!({ "display_connector": "card9/HDMI-A-2" })),
    )
    .await
    .expect("update-config ok");
    let view = call::<tv::GetConfig>(&w.caller, &den, &()).await.unwrap();
    assert_eq!(view.display_connector.as_deref(), Some("card9/HDMI-A-1"));
    await_store_contains(&store, "display_connector = \"card9/HDMI-A-2\"").await;

    // Both TVs connected and matched, in one drain: the keys arrive in no
    // order relative to each other.
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    let mut matched = std::collections::HashSet::new();
    let mut connected = std::collections::HashSet::new();
    recv_until(&sub, |s| {
        if let Some((tv, path)) = keys::parse_tv_path(&w.site, s.key_expr().as_str()) {
            let value = payload_json(s);
            match path {
                "meta/identity" if value["connector"].is_string() => {
                    let expected = if tv == den {
                        "card9/HDMI-A-1"
                    } else {
                        "card9/HDMI-A-2"
                    };
                    assert_eq!(value["connector"], expected);
                    matched.insert(tv);
                }
                "state/link" if value["connected"] == true => {
                    connected.insert(tv);
                }
                _ => {}
            }
        }
        matched.len() == 2 && connected.len() == 2
    })
    .await;
    // Let each watcher take its baseline reading before the flip.
    tokio::time::sleep(Duration::from_millis(200)).await;

    std::fs::write(sysfs.path().join("card9-HDMI-A-2/dpms"), "Off\n").unwrap();
    let power_of = |s: &Sample, wanted: Uuid| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == wanted && path == "state/power")
            .then(|| payload_json(s)["state"].clone())
    };
    let seen = recv_until(&sub, |s| {
        power_of(s, hall).is_some_and(|state| state == "screenoff")
    })
    .await;
    assert!(
        seen.iter()
            .all(|s| power_of(s, den).is_none_or(|state| state != "screenoff")),
        "the other connector's TV stayed on"
    );

    // Cleared, the TV has no match again: nothing the mock reports could
    // match an EDID.
    call::<tv::SetDisplayConnector>(&w.caller, &hall, &body(json!({})))
        .await
        .expect("clear ok");
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == hall && path == "meta/identity")
            && payload_json(s).get("connector").is_none()
    })
    .await;
}

/// A base EDID block naming its manufacturer and monitor, with no serial:
/// what two TVs of one make can both show.
fn twin_edid(manufacturer: &str, name: &str) -> Vec<u8> {
    let mut block = [0u8; 128];
    block[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
    let id = manufacturer
        .bytes()
        .fold(0u16, |id, letter| (id << 5) | u16::from(letter - b'A' + 1));
    block[8..10].copy_from_slice(&id.to_be_bytes());
    block[18] = 1;
    block[19] = 4;
    for start in [54, 90, 108] {
        block[start + 3] = 0x10;
    }
    let descriptor = &mut block[72..90];
    descriptor[3] = 0xFC;
    descriptor[5..].fill(b' ');
    descriptor[5..5 + name.len()].copy_from_slice(name.as_bytes());
    descriptor[5 + name.len()] = b'\n';
    let sum = block[..127].iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    block[127] = 0u8.wrapping_sub(sum);
    block.to_vec()
}

/// The latest `meta/identity` of each of `tvs`, once every one of them
/// satisfies `ready`.
async fn identities(
    session: &Session,
    tvs: &[Uuid],
    ready: impl Fn(&Value) -> bool,
) -> std::collections::HashMap<Uuid, Value> {
    let sub = history_sub(session, keys::tv_all("t")).await;
    let mut latest = std::collections::HashMap::new();
    recv_until(&sub, |s| {
        if let Some((tv, "meta/identity")) = keys::parse_tv_path("t", s.key_expr().as_str()) {
            latest.insert(tv, payload_json(s));
        }
        tvs.iter().all(|tv| latest.get(tv).is_some_and(&ready))
    })
    .await;
    latest
}

/// The match between two TVs the EDID can't tell apart is made once and
/// remembered. Both are on at the first start, so each takes a display.
/// The daemon then restarts on the same store with the lower id's display
/// off while that TV still reports its make (a network TV in standby): a
/// fresh guess would hand it the only display up, the other TV's. Each
/// keeps its own connector, only the TV that is on follows its display's
/// DPMS, and the restart writes nothing to the store.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_keeps_each_tvs_connector_match() {
    let dir = tisvlay_test::socket_tempdir();
    let store = dir.path().join("daemon.toml");
    let (sysfs, displays) = fake_displays(&["card9-HDMI-A-1", "card9-HDMI-A-2"]);
    let edid = twin_edid("GSM", "LG TV SSCR2");
    for connector in ["card9-HDMI-A-1", "card9-HDMI-A-2"] {
        std::fs::write(sysfs.path().join(connector).join("edid"), &edid).unwrap();
    }
    let serve = |socket: PathBuf| serve_twins(socket, store.clone(), displays.clone());
    let matched = |identity: &Value| identity["connector"].is_string();
    let reported = |identity: &Value| identity["make"] == "GSM";

    let (stack, client, _handle) = serve(dir.path().join("a.sock")).await;
    let caller = Caller::new(client.clone(), "t");
    let mut tvs = Vec::new();
    for (name, address) in [("Den", "mock://den"), ("Hall", "mock://hall")] {
        let ok = call::<manager::AddTv>(&caller, &(), &add_body(name, address))
            .await
            .expect("add-tv ok");
        tvs.push(ok.id);
    }
    tvs.sort();
    let (low, high) = (tvs[0], tvs[1]);
    let first = identities(&client, &tvs, matched).await;
    let connector_of =
        |seen: &std::collections::HashMap<Uuid, Value>, tv: Uuid| seen[&tv]["connector"].clone();
    // Each has one of the two; which is the first guess's to say.
    let (low_has, high_has) = (connector_of(&first, low), connector_of(&first, high));
    assert_ne!(low_has, high_has);
    await_store_contains(&store, &format!("matched_connector = {low_has}")).await;
    await_store_contains(&store, &format!("matched_connector = {high_has}")).await;
    drop(client);
    stack.daemon.close().await.unwrap();

    // The lower id's TV is off: its connector reads disconnected, with no
    // EDID. Only the higher id's display is up.
    let (off, on) = (
        low_has.as_str().unwrap().replace('/', "-"),
        high_has.as_str().unwrap().replace('/', "-"),
    );
    std::fs::write(sysfs.path().join(&off).join("status"), "disconnected\n").unwrap();
    std::fs::write(sysfs.path().join(&off).join("edid"), b"").unwrap();
    let written = std::fs::read_to_string(&store).unwrap();
    let written_at = std::fs::metadata(&store).unwrap().modified().unwrap();

    let (_stack, client, _handle) = serve(dir.path().join("b.sock")).await;
    // Both report their make, and the probe has passes to act on it.
    identities(&client, &tvs, reported).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let second = identities(&client, &tvs, reported).await;
    assert_eq!(connector_of(&second, low), low_has, "the TV that is off");
    assert_eq!(connector_of(&second, high), high_has, "the TV that is on");
    assert_eq!(std::fs::read_to_string(&store).unwrap(), written);
    assert_eq!(
        std::fs::metadata(&store).unwrap().modified().unwrap(),
        written_at,
        "a start that changes no match writes nothing"
    );

    // The display that is up blanks: only its own TV follows.
    let sub = history_sub(&client, keys::tv_all("t")).await;
    std::fs::write(sysfs.path().join(&on).join("dpms"), "Off\n").unwrap();
    let power_of = |s: &Sample, wanted: Uuid| {
        keys::parse_tv_path("t", s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == wanted && path == "state/power")
            .then(|| payload_json(s)["state"].clone())
    };
    let seen = recv_until(&sub, |s| {
        power_of(s, high).is_some_and(|state| state == "screenoff")
    })
    .await;
    assert!(
        seen.iter()
            .all(|s| power_of(s, low).is_none_or(|state| state != "screenoff")),
        "the TV that is off was left alone"
    );
}

/// A daemon over `store` and `displays` whose mock TVs at `mock://den` and
/// `mock://hall` report one make and model and no serial, so no EDID
/// tells them apart.
async fn serve_twins(
    socket: PathBuf,
    store: PathBuf,
    displays: tisvlay_daemon::Displays,
) -> (tisvlay_daemon::Stack, Session, MockHandle) {
    let (connector, discovery, handle) = new_test_parts();
    for address in ["mock://den", "mock://hall"] {
        handle.set_hardware_id(
            address,
            tisvlay_core::HardwareId {
                manufacturer: Some("GSM".into()),
                model: Some("OLED42C3PUA".into()),
                serial: None,
            },
        );
    }
    let vendors = vec![
        tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
            .with_discovery(Arc::new(discovery)),
    ];
    let stack = tisvlay_daemon::serve_with_displays(&socket, "t", vendors, Some(&store), displays)
        .await
        .unwrap();
    let client = zenoh::open(bootstrap::client_config(&socket).unwrap())
        .await
        .unwrap();
    await_daemon_visible(&client, "t").await;
    (stack, client, handle)
}

/// The twins of [`serve_twins`] added to a daemon and matched, each to one
/// of `card9-HDMI-A-1` and `card9-HDMI-A-2`: their ids, lower first, and
/// the connector each took, which the store holds by the time this
/// returns.
async fn matched_twins(client: &Session, store: &std::path::Path) -> [(Uuid, String); 2] {
    let caller = Caller::new(client.clone(), "t");
    let mut tvs = Vec::new();
    for (name, address) in [("Den", "mock://den"), ("Hall", "mock://hall")] {
        let ok = call::<manager::AddTv>(&caller, &(), &add_body(name, address))
            .await
            .expect("add-tv ok");
        tvs.push(ok.id);
    }
    tvs.sort();
    let first = identities(client, &tvs, |identity| identity["connector"].is_string()).await;
    let has = |tv: Uuid| first[&tv]["connector"].as_str().unwrap().to_string();
    let matched = [(tvs[0], has(tvs[0])), (tvs[1], has(tvs[1]))];
    assert_ne!(matched[0].1, matched[1].1);
    for (_, connector) in &matched {
        await_store_contains(store, &format!("matched_connector = \"{connector}\"")).await;
    }
    matched
}

/// Whether a connector's display is up, showing the twins' EDID, or off.
fn set_display(sysfs: &std::path::Path, connector: &str, up: bool) {
    let dir = sysfs.join(connector.replace('/', "-"));
    let (status, edid) = if up {
        ("connected\n", twin_edid("GSM", "LG TV SSCR2"))
    } else {
        ("disconnected\n", Vec::new())
    };
    std::fs::write(dir.join("edid"), edid).unwrap();
    std::fs::write(dir.join("status"), status).unwrap();
}

/// Wait until the store file no longer mentions `needle`.
async fn await_store_lacks(store: &std::path::Path, needle: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(store).is_ok_and(|t| t.contains(needle)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the store still mentions {needle}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Clearing a TV's display connector forgets the match the daemon
/// remembers for it, and the probe matches it afresh. One twin's cable
/// moves to a third connector, which its standing match doesn't follow.
/// Cleared, its identity carries no connector, then the one its display is
/// on now; the store holds the new match in place of the old; the other
/// twin is untouched; and a restart starts from the new match.
#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_display_connector_has_the_tv_matched_afresh() {
    let dir = tisvlay_test::socket_tempdir();
    let store = dir.path().join("daemon.toml");
    let (sysfs, displays) = fake_displays(&["card9-HDMI-A-1", "card9-HDMI-A-2", "card9-HDMI-A-3"]);
    set_display(sysfs.path(), "card9/HDMI-A-1", true);
    set_display(sysfs.path(), "card9/HDMI-A-2", true);
    set_display(sysfs.path(), "card9/HDMI-A-3", false);
    let (stack, client, _handle) =
        serve_twins(dir.path().join("a.sock"), store.clone(), displays.clone()).await;
    let [(low, low_had), (high, high_has)] = matched_twins(&client, &store).await;
    let tvs = [low, high];
    let connector_of =
        |seen: &std::collections::HashMap<Uuid, Value>, tv: Uuid| seen[&tv]["connector"].clone();

    set_display(sysfs.path(), &low_had, false);
    set_display(sysfs.path(), "card9/HDMI-A-3", true);
    // The probe has passes to follow the cable in, and doesn't.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let standing = identities(&client, &tvs, |_| true).await;
    assert_eq!(connector_of(&standing, low), low_had.as_str());

    let sub = history_sub(&client, keys::tv_all("t")).await;
    let caller = Caller::new(client.clone(), "t");
    call::<tv::SetDisplayConnector>(&caller, &low, &body(json!({})))
        .await
        .expect("clear ok");
    let identity_of = |s: &Sample, wanted: Uuid| {
        keys::parse_tv_path("t", s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == wanted && path == "meta/identity")
            .then(|| payload_json(s))
    };
    let seen = recv_until(&sub, |s| {
        identity_of(s, low).is_some_and(|identity| identity["connector"] == "card9/HDMI-A-3")
    })
    .await;
    assert!(
        seen.iter()
            .filter_map(|s| identity_of(s, low))
            .any(|identity| identity.get("connector").is_none()),
        "no connector shows between the forgetting and the new match"
    );
    assert!(
        seen.iter()
            .filter_map(|s| identity_of(s, high))
            .all(|identity| identity["connector"] == high_has.as_str()),
        "the other twin keeps its connector"
    );
    await_store_contains(&store, "matched_connector = \"card9/HDMI-A-3\"").await;
    let written = std::fs::read_to_string(&store).unwrap();
    assert!(!written.contains(&low_had), "{written}");
    assert!(written.contains(&high_has), "{written}");
    assert!(!written.contains("display_connector"), "{written}");
    drop(sub);
    drop(client);
    stack.daemon.close().await.unwrap();

    let (_stack, client, _handle) =
        serve_twins(dir.path().join("b.sock"), store.clone(), displays).await;
    let restarted = identities(&client, &tvs, |identity| identity["make"] == "GSM").await;
    assert_eq!(connector_of(&restarted, low), "card9/HDMI-A-3");
    assert_eq!(connector_of(&restarted, high), high_has.as_str());
    assert_eq!(std::fs::read_to_string(&store).unwrap(), written);
}

/// A match forgotten while the TV's display is off leaves the TV with
/// none: the store is written without it, a restart doesn't bring it
/// back, and the TV isn't given its twin's display. Once its own display
/// is up it takes that one, the twin's being held, and the match is
/// remembered again.
#[tokio::test(flavor = "multi_thread")]
async fn a_match_forgotten_with_the_display_off_stays_forgotten() {
    let dir = tisvlay_test::socket_tempdir();
    let store = dir.path().join("daemon.toml");
    let (sysfs, displays) = fake_displays(&["card9-HDMI-A-1", "card9-HDMI-A-2"]);
    set_display(sysfs.path(), "card9/HDMI-A-1", true);
    set_display(sysfs.path(), "card9/HDMI-A-2", true);
    let (stack, client, _handle) =
        serve_twins(dir.path().join("a.sock"), store.clone(), displays.clone()).await;
    let [(low, low_had), (high, high_has)] = matched_twins(&client, &store).await;
    let tvs = [low, high];
    let unmatched = |identity: &Value| identity.get("connector").is_none();

    set_display(sysfs.path(), &low_had, false);
    let caller = Caller::new(client.clone(), "t");
    call::<tv::SetDisplayConnector>(&caller, &low, &body(json!({})))
        .await
        .expect("clear ok");
    await_store_lacks(&store, &low_had).await;
    identities(&client, &[low], unmatched).await;
    drop(client);
    stack.daemon.close().await.unwrap();

    let (_stack, client, _handle) =
        serve_twins(dir.path().join("b.sock"), store.clone(), displays).await;
    // Both report their make, and the probe has passes to act on it.
    identities(&client, &tvs, |identity| identity["make"] == "GSM").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let restarted = identities(&client, &tvs, |identity| identity["make"] == "GSM").await;
    assert!(unmatched(&restarted[&low]), "{restarted:#?}");
    assert_eq!(restarted[&high]["connector"], high_has.as_str());

    set_display(sysfs.path(), &low_had, true);
    let back = identities(&client, &[low], |identity| {
        identity["connector"].is_string()
    })
    .await;
    assert_eq!(back[&low]["connector"], low_had.as_str());
    await_store_contains(&store, &format!("matched_connector = \"{low_had}\"")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn remove_emits_deletes_and_late_joiners_see_nothing() {
    let w = wire().await;
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Doomed", "mock://rm"))
        .await
        .expect("add-tv ok");
    let id = ok.id;

    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "state/link")
            && payload_json(s)["connected"] == true
    })
    .await;

    call::<tv::Remove>(&w.caller, &id, &())
        .await
        .expect("remove ok");
    // Live subscribers see the tombstones.
    recv_until(&sub, |s| {
        s.kind() == SampleKind::Delete
            && keys::parse_tv_path(&w.site, s.key_expr().as_str()).is_some_and(|(tv, _)| tv == id)
    })
    .await;

    // A late joiner hydrates nothing for the removed TV — its publishers
    // (and their caches) are gone.
    let late = zenoh::open(bootstrap::client_config(&w.socket).unwrap())
        .await
        .unwrap();
    let late_sub = history_sub(&late, keys::tv_all(&w.site)).await;
    while let Ok(Ok(sample)) =
        tokio::time::timeout(Duration::from_millis(600), late_sub.recv_async()).await
    {
        if sample.kind() == SampleKind::Put
            && let Some((tv, path)) = keys::parse_tv_path(&w.site, sample.key_expr().as_str())
        {
            assert_ne!(tv, id, "removed TV leaked {path} to a late joiner");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_progress_liveliness_and_cancel_over_wire() {
    let w = wire().await;
    let request = rpc::AddTv {
        id: None,
        name: "Pairing".into(),
        vendor: "mock".into(),
        managed: true,
        config: serde_json::from_value(
            json!({ "address": "mock://pairwire", "pairing": "manual" }),
        )
        .unwrap(),
    };
    let ok = call::<manager::Pair>(&w.caller, &(), &request)
        .await
        .expect("pair accepted");
    let id = ok.id;

    // Progress replays from the deep pairing cache.
    let sub = history_sub(&w.client, keys::pairing_progress(&w.site, &id)).await;
    recv_until(&sub, |s| payload_json(s)["phase"] == "awaiting_tv").await;

    // The session is alive on the liveliness plane.
    let replies = w
        .client
        .liveliness()
        .get(keys::alive_pairing(&w.site, &id).as_str())
        .timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert!(
        replies.recv_async().await.is_ok_and(|r| r.result().is_ok()),
        "pairing liveliness token must be present mid-session"
    );

    call::<manager::CancelPair>(&w.caller, &(), &body(json!({ "id": id })))
        .await
        .expect("cancel ok");
    let seen = recv_until(&sub, |s| payload_json(s)["phase"] == "failed").await;
    let failed = payload_json(seen.last().unwrap());
    assert_eq!(failed["code"], "pairing.cancelled");

    // Token gone after the terminal phase.
    let replies = w
        .client
        .liveliness()
        .get(keys::alive_pairing(&w.site, &id).as_str())
        .timeout(Duration::from_secs(2))
        .await
        .unwrap();
    assert!(
        replies.recv_async().await.is_err(),
        "pairing liveliness token must drop on terminal phase"
    );
}

/// The daemon puts a pairing's terminal sample before it withdraws the
/// pairing's token. Heard on the daemon's own session, where each
/// subscriber's callback runs inside the call that feeds it: across a
/// link zenoh keeps no order between a sample and a token on another key.
#[tokio::test(flavor = "multi_thread")]
async fn a_pairings_token_is_withdrawn_after_its_terminal_sample() {
    let w = wire().await;
    let request = rpc::AddTv {
        id: None,
        name: "Pairing".into(),
        vendor: "mock".into(),
        managed: true,
        config: serde_json::from_value(
            json!({ "address": "mock://pairorder", "pairing": "manual" }),
        )
        .unwrap(),
    };
    let id = call::<manager::Pair>(&w.caller, &(), &request)
        .await
        .expect("pair accepted")
        .id;
    let sub = history_sub(&w.client, keys::pairing_progress(&w.site, &id)).await;
    recv_until(&sub, |s| payload_json(s)["phase"] == "awaiting_tv").await;

    let (heard, mut order) = tokio::sync::mpsc::unbounded_channel();
    let origin = w.stack.daemon.session();
    let terminal = heard.clone();
    let _progress = origin
        .declare_subscriber(keys::pairing_progress(&w.site, &id))
        .callback(move |sample| {
            if payload_json(&sample)["phase"] == "failed" {
                let _ = terminal.send("terminal sample");
            }
        })
        .await
        .unwrap();
    let _token = origin
        .liveliness()
        .declare_subscriber(keys::alive_pairing(&w.site, &id))
        .callback(move |sample| {
            if sample.kind() == SampleKind::Delete {
                let _ = heard.send("token withdrawn");
            }
        })
        .await
        .unwrap();

    call::<manager::CancelPair>(&w.caller, &(), &body(json!({ "id": id })))
        .await
        .expect("cancel ok");
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let event = tokio::time::timeout(Duration::from_secs(10), order.recv())
            .await
            .expect("the pairing's end reaches the daemon's own session")
            .expect("the subscribers are alive");
        seen.push(event);
    }
    assert_eq!(seen, ["terminal sample", "token withdrawn"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn vendor_field_validation_rejects_blank_required_fields() {
    let w = wire().await;

    // add-tv with the mock's required `address` field absent: rejected
    // before the world sees it, with the field routed in the message.
    let err = call::<manager::AddTv>(
        &w.caller,
        &(),
        &rpc::AddTv {
            id: None,
            name: "Blank".into(),
            vendor: "mock".into(),
            managed: true,
            config: serde_json::from_value(json!({})).unwrap(),
        },
    )
    .await
    .expect_err("missing required vendor field must be rejected");
    assert_eq!(refusal(&err).code, ErrorCode::InvalidField);
    assert_eq!(refusal(&err).message, "address: required");

    // A valid TV, then a patch blanking the required field. The bridge
    // learns the TV's vendor from the identity publish, so wait for it
    // before patching.
    let ok = call::<manager::AddTv>(&w.caller, &(), &add_body("Valid", "mock://valid"))
        .await
        .expect("add-tv ok");
    let id = ok.id;
    let sub = history_sub(&w.client, keys::tv_all(&w.site)).await;
    recv_until(&sub, |s| {
        keys::parse_tv_path(&w.site, s.key_expr().as_str())
            .is_some_and(|(tv, path)| tv == id && path == "meta/identity")
    })
    .await;

    let err = call::<tv::UpdateConfig>(&w.caller, &id, &body(json!({ "address": "  " })))
        .await
        .expect_err("blanking a required vendor field must be rejected");
    assert_eq!(refusal(&err).code, ErrorCode::InvalidField);
    assert_eq!(refusal(&err).message, "address: required");

    // Untouched required fields don't block partial patches.
    call::<tv::UpdateConfig>(&w.caller, &id, &body(json!({ "name": "Still Valid" })))
        .await
        .expect("partial patch without the required field is fine");
}

/// End to end over the wire: a pairing whose device reports its link MAC
/// stores it (canonical form) when none was configured, and the terminal
/// sample tells the client what happened.
#[tokio::test(flavor = "multi_thread")]
async fn pair_fills_the_mac_the_device_reports() {
    let w = wire().await;
    let request = rpc::AddTv {
        id: None,
        name: "Routed".into(),
        vendor: "mock".into(),
        managed: true,
        config: serde_json::from_value(json!({
            "address": "mock://routed",
            "pairing": "accept",
            "link_mac": "84-90-0a-63-a9-94",
        }))
        .unwrap(),
    };
    let ok = call::<manager::Pair>(&w.caller, &(), &request)
        .await
        .expect("pair ok");
    let id = ok.id;
    let progress = history_sub(&w.client, keys::pairing_progress(&w.site, &id)).await;
    let seen = recv_until(&progress, |s| {
        let v = payload_json(s);
        v["phase"] == "complete" && v["attempt"] == ok.attempt.to_string()
    })
    .await;
    let complete = payload_json(seen.last().unwrap());
    assert_eq!(
        complete["link_mac"],
        json!({ "reported": "84:90:0A:63:A9:94", "outcome": { "kind": "filled" } })
    );

    let config = call::<tv::GetConfig>(&w.caller, &id, &())
        .await
        .expect("get-config ok");
    assert_eq!(config.config["mac"], "84:90:0A:63:A9:94");
}

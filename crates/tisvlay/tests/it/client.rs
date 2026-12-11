//! The GUI-facing SDK against a live daemon + session service: mirror
//! hydration into `TvInfo`, watcher events, rpcs, and profile bodies.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tisvlay::{DaemonClient, SessionClient, StateEvent, StateWatcher, StateWatcherConfig};
use tisvlay_mock::new_test_parts;
use tisvlay_protocol::error::WireError;

use crate::fake::{FakeService, Family};

/// A vendor config object from a JSON literal.
fn config(json: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    serde_json::from_value(json).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn sdk_mirrors_rpcs_and_watches() {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let user_socket = dir.path().join("user.sock");
    let (connector, discovery, _handle) = new_test_parts();
    let _daemon = tisvlay_daemon::serve(
        &system_socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_capabilities(vec!["power".into()])
                .with_discovery(Arc::new(discovery)),
        ],
        None,
    )
    .await
    .unwrap();
    let _session = tisvlay_session::serve(tisvlay_session::SessionOptions {
        system_socket: system_socket.clone(),
        user_socket: user_socket.clone(),
        site: "t".into(),
        store: None,
        sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
    })
    .await
    .unwrap();

    let daemon = DaemonClient::connect(&system_socket, "t").await.unwrap();
    let session = SessionClient::connect(&user_socket, "t").await.unwrap();
    let mut watcher =
        StateWatcher::new(&daemon, Some(&session), None, StateWatcherConfig::default());

    // The resilient link dials in the background; wait for liveliness
    // before the first rpc (real clients ride availability the same way).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !daemon.is_available() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon never became available"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Catalog reads work before any TV exists.
    let vendors = daemon.get_supported_vendors().await.unwrap();
    let names: Vec<(&str, &str)> = vendors
        .iter()
        .map(|vendor| (vendor.id.as_str(), vendor.name.as_str()))
        .collect();
    assert_eq!(names, [("mock", "Mock")]);
    let schema = daemon.get_pairing_schema("mock").await.unwrap();
    assert!(schema.iter().any(|field| field.name == "address"));
    assert!(daemon.get_pairing_schema("nope").await.is_err());

    // Pair a TV (mock auto-accepts) and wait for the mirror to see it up.
    let tv = daemon
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://sdk", "pairing": "accept" })),
            true,
        )
        .await
        .unwrap()
        .id;
    wait_for(&daemon, |tvs| {
        tvs.iter()
            .any(|info| info.uuid == tv && info.connected && info.volume == Some(30))
    })
    .await;

    // The watcher carried TV change events while that happened (other
    // variants — liveliness, session — may interleave first).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, watcher.next())
            .await
            .expect("watcher timed out")
            .expect("watcher closed");
        if matches!(event, StateEvent::DaemonStateChanged(_)) {
            break;
        }
    }

    // Writes round-trip and land back in the mirror.
    daemon.set_volume(tv, 12).await.unwrap();
    // Each fact asserted below is its own key, and keys arrive in no
    // order: wait for all of them, not for the volume alone.
    wait_for(&daemon, |tvs| {
        tvs.iter().any(|info| {
            info.uuid == tv
                && info.volume == Some(12)
                && info
                    .capabilities
                    .contains(tisvlay_core::Capabilities::VOLUME)
                && info.power_state == tisvlay_core::PowerState::Active
                && info.automation == tisvlay::Automation::Automated
                && !info.vendor_config.is_empty()
                && !info.primary_descriptor.is_empty()
        })
    })
    .await;
    let info = daemon
        .list_tvs()
        .unwrap()
        .into_iter()
        .find(|info| info.uuid == tv)
        .unwrap();
    assert!(
        info.capabilities
            .contains(tisvlay_core::Capabilities::VOLUME)
    );
    assert_eq!(info.power_state, tisvlay_core::PowerState::Active);
    assert!(
        info.vendor_config
            .iter()
            .any(|(label, value)| label == "Address" && value == "mock://sdk"),
        "vendor rows are the connector's labeled display projection, via the mirror: {:?}",
        info.vendor_config
    );
    assert_eq!(
        info.primary_descriptor, "mock://sdk",
        "primary descriptor rides the published identity",
    );

    // System + user profile bodies flow through both clients.
    let profile = daemon.create_system_profile("Cinema").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if daemon.get_system_profile(profile).is_some() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "profile never mirrored"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let defaults = daemon.get_resolved_system_profile_defaults().await.unwrap();
    // DPMS-off is an off-going blank: ungated at the floor (fires while
    // armed) since a blank is always safe to let through.
    assert_eq!(
        defaults.on_dpms_off,
        Some(tisvlay_core::EventAction::ungated(
            tisvlay_core::SessionAction::ScreenOff
        ))
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !session.is_available() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "session never became available"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let user_profile = session.create_user_profile("Quiet").await.unwrap();
    session
        .set_tv_user_profile(tv, Some(user_profile))
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        // The assignment and the profile's body are two keys.
        if session.get_tv_user_profile(tv) == Some(user_profile)
            && session.get_user_profile(user_profile).is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "assignment and profile never mirrored"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let bodies = session.list_user_profile_bodies();
    assert_eq!(
        bodies.get(&user_profile).map(|b| b.name.as_str()),
        Some("Quiet")
    );

    // Removal drains the mirror row.
    daemon.remove_tv(tv).await.unwrap();
    wait_for(&daemon, |tvs| !tvs.iter().any(|info| info.uuid == tv)).await;
}

/// The stream surface end to end: the manual verb rpc arms a
/// source, the user-socket fact hydrates the session mirror (and the
/// `status` rpc reflects it), and the per-TV armed flag rides the full
/// round-trip through the world back into `TvInfo.stream_armed`.
#[tokio::test(flavor = "multi_thread")]
async fn sdk_stream_arms_and_mirrors() {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let user_socket = dir.path().join("user.sock");
    let (connector, discovery, _handle) = new_test_parts();
    let _daemon = tisvlay_daemon::serve(
        &system_socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_discovery(Arc::new(discovery)),
        ],
        None,
    )
    .await
    .unwrap();
    let _session = tisvlay_session::serve(tisvlay_session::SessionOptions {
        system_socket: system_socket.clone(),
        user_socket: user_socket.clone(),
        site: "t".into(),
        store: None,
        sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
    })
    .await
    .unwrap();

    let daemon = DaemonClient::connect(&system_socket, "t").await.unwrap();
    let session = SessionClient::connect(&user_socket, "t").await.unwrap();
    let mut watcher =
        StateWatcher::new(&daemon, Some(&session), None, StateWatcherConfig::default());

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !daemon.is_available() || !session.is_available() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "peers never became available"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A connected TV the session knows about — the arming set is computed
    // over the session's fleet mirror, so the TV must be up first.
    let tv = daemon
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://remote", "pairing": "accept" })),
            true,
        )
        .await
        .unwrap()
        .id;
    let tv_id = tv;
    wait_for(&daemon, |tvs| {
        tvs.iter().any(|info| info.uuid == tv && info.connected)
    })
    .await;

    // No source yet: the fact is empty (or absent) and nothing is armed.
    assert!(session.stream_status().await.unwrap().sources.is_empty());

    // Arm a manual source. `manual` always arms, so the connected TV
    // enters the armed set.
    session.stream_set("laptop", true).await.unwrap();

    // The user-socket fact hydrates the session mirror: one manual source
    // tagged `laptop`, the TV in the armed list. Drain the watcher until
    // the mirror slot converges (StreamChanged rides the same
    // stream as the other user deltas).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(state) = session.stream_state()
            && state
                .sources
                .iter()
                .any(|s| s.kind == tisvlay::StreamSourceKind::Manual && s.detail == "laptop")
            && state.armed.contains(&tv_id)
        {
            break;
        }
        let event = tokio::time::timeout_at(deadline, watcher.next())
            .await
            .expect("watcher timed out for stream")
            .expect("watcher closed");
        let _ = event;
    }
    // The status rpc reports the same live fact.
    let status = session.stream_status().await.unwrap();
    assert!(status.armed.contains(&tv_id));

    // The armed flag completes the round-trip through the world and lands
    // on the per-TV meta projection the daemon mirror carries.
    wait_for(&daemon, |tvs| {
        tvs.iter().any(|info| info.uuid == tv && info.stream_armed)
    })
    .await;

    // Disarm: the source clears and the TV disarms both in the fact and
    // in the meta projection.
    session.stream_set("laptop", false).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if session
            .stream_state()
            .is_some_and(|state| state.sources.is_empty() && state.armed.is_empty())
        {
            break;
        }
        let event = tokio::time::timeout_at(deadline, watcher.next())
            .await
            .expect("watcher timed out for disarm")
            .expect("watcher closed");
        let _ = event;
    }
    wait_for(&daemon, |tvs| {
        tvs.iter().any(|info| info.uuid == tv && !info.stream_armed)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_restart_discards_previous_lifetime_tvs_and_profiles() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("restart.sock");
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
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    let mut watcher = StateWatcher::new(&daemon, None, None, StateWatcherConfig::default());
    next_matching(&mut watcher, |event| {
        matches!(event, StateEvent::DaemonAppeared)
    })
    .await;
    let old_tv = daemon
        .pair_tv(
            "Old TV",
            "mock",
            config(json!({"address": "mock://old", "pairing": "accept"})),
            false,
        )
        .await
        .unwrap()
        .id;
    wait_for(&daemon, |tvs| {
        tvs.iter().any(|tv| tv.uuid == old_tv && tv.connected)
    })
    .await;
    let old_profile = daemon.create_system_profile("Old profile").await.unwrap();
    next_matching(
        &mut watcher,
        |event| matches!(event, StateEvent::SystemProfileAdded(id) if *id == old_profile),
    )
    .await;
    assert!(
        daemon
            .list_system_profile_bodies()
            .contains_key(&old_profile)
    );
    stack.run_until(std::future::ready(())).await.unwrap();
    next_matching(&mut watcher, |event| {
        matches!(event, StateEvent::DaemonDisappeared)
    })
    .await;
    assert!(daemon.list_system_profile_bodies().is_empty());
    let (connector, discovery, _handle) = new_test_parts();
    let restarted = tisvlay_daemon::serve(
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
    next_matching(&mut watcher, |event| {
        matches!(event, StateEvent::DaemonAppeared)
    })
    .await;
    assert!(daemon.list_tvs().unwrap().is_empty());
    assert!(
        !daemon
            .list_system_profile_bodies()
            .contains_key(&old_profile)
    );
    let new_tv = daemon
        .pair_tv(
            "New TV",
            "mock",
            config(json!({"address": "mock://new", "pairing": "accept"})),
            false,
        )
        .await
        .unwrap()
        .id;
    wait_for(&daemon, |tvs| {
        tvs.len() == 1 && tvs[0].uuid == new_tv && tvs[0].connected
    })
    .await;
    restarted.run_until(std::future::ready(())).await.unwrap();
}

async fn wait_for(daemon: &DaemonClient, pred: impl Fn(&[tisvlay::TvInfo]) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let tvs = daemon.list_tvs().unwrap();
        if pred(&tvs) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "mirror never converged; last: {tvs:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// No start-order assumptions: a client opened before the daemon's
/// socket even exists must connect once the daemon appears (background
/// retry), flip availability via liveliness, and hydrate the catalog —
/// including the seeded editable default profile.
#[tokio::test(flavor = "multi_thread")]
async fn client_before_daemon_connects_when_it_appears() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("late.sock");

    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    assert!(!daemon.is_available(), "nothing is listening yet");
    // Start the daemon only once the client has found nothing there.
    tokio::time::timeout(Duration::from_secs(10), daemon.presence_known())
        .await
        .expect("the lookup answers for a daemon that isn't there");
    assert!(
        !daemon.is_available(),
        "known as absent means not available"
    );

    let (connector, discovery, _handle) = new_test_parts();
    let _stack = tisvlay_daemon::serve(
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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !daemon.is_available() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "client never noticed the daemon appearing"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Catalog hydration through the late-established link: the seeded
    // default profile is visible and editable-shaped.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(body) = daemon.get_system_profile(tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID) {
            assert_eq!(body.name, "default");
            assert_eq!(
                body.on_dpms_off,
                Some(tisvlay_core::EventAction::ungated(
                    tisvlay_core::SessionAction::ScreenOff
                ))
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "default profile never hydrated"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The startup-race regression the querier-matching rework closes: an
/// rpc fired immediately after `connect` — before any liveliness wait,
/// while queryable routes may still be propagating to the fresh peer —
/// succeeds within the matching deadline instead of failing with an
/// instant no-reply. (Asserting eventual success only: routes may also
/// legitimately land before the first attempt.)
#[tokio::test(flavor = "multi_thread")]
async fn first_rpc_races_route_propagation_and_still_lands() {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let (connector, discovery, _handle) = new_test_parts();
    let _daemon = tisvlay_daemon::serve(
        &system_socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_capabilities(vec!["power".into()])
                .with_discovery(Arc::new(discovery)),
        ],
        None,
    )
    .await
    .unwrap();

    let daemon = DaemonClient::connect(&system_socket, "t").await.unwrap();
    // No liveliness wait — this is the whole point.
    let vendors = daemon.get_supported_vendors().await.unwrap();
    let names: Vec<(&str, &str)> = vendors
        .iter()
        .map(|vendor| (vendor.id.as_str(), vendor.name.as_str()))
        .collect();
    assert_eq!(names, [("mock", "Mock")]);

    // Typed service errors stay terminal and fast — the matching gate
    // must not swallow them into retries.
    let error = daemon.get_pairing_schema("nope").await.unwrap_err();
    assert_eq!(error.rpc_code(), Some(tisvlay::ErrorCode::UnknownVendor));
}

async fn next_matching(
    watcher: &mut StateWatcher,
    want: impl Fn(&StateEvent) -> bool,
) -> StateEvent {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = watcher.next().await.expect("watcher open");
            if want(&event) {
                return event;
            }
        }
    })
    .await
    .expect("the event never arrived")
}

/// Dropping every copy of a client releases its session: its link, and
/// the tasks that follow the service, don't outlive it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_client_closes_its_link() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("sys.sock");
    let stub = FakeService::start(&socket, Family::Daemon, tisvlay_protocol::VERSION).await;
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    let copy = daemon.clone();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !daemon.is_hydrated() || stub.peers().await == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never linked"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    drop(daemon);
    // A round trip after the drop: the copy still reaches the service.
    assert!(!copy.reload_config().await.unwrap().changed);
    assert_eq!(stub.peers().await, 1, "a remaining copy keeps the link");
    drop(copy);
    while stub.peers().await != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dropped client's link stayed up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A client dropped while its service's release check is still unanswered
/// releases its session all the same: the check, which holds the session
/// to ask again, doesn't outlive the client. The service here holds its
/// liveliness token and never serves `info`.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_dropped_mid_release_check_closes_its_link() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("sys.sock");
    let service = zenoh::open(tisvlay_protocol::bootstrap::peer_config(&socket).unwrap())
        .await
        .unwrap();
    let _token = service
        .liveliness()
        .declare_token(tisvlay_protocol::keys::daemon_alive("t"))
        .await
        .unwrap();
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !daemon.is_available() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never found the service"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(daemon.service_info().is_none(), "nothing answers the check");

    drop(daemon);
    while service.info().peers_zid().await.count() != 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the dropped client's link stayed up"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A daemon on another release line is refused, gated reads included,
/// until it restarts on a matching release.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_on_another_release_is_refused_until_it_restarts() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("sys.sock");
    let stub = FakeService::start(&socket, Family::Daemon, "99.0.0").await;
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    let mut watcher = StateWatcher::new(&daemon, None, None, StateWatcherConfig::default());

    // The check runs as soon as the daemon appears, so the watcher hears
    // of its release, and of the mismatch, without a call.
    next_matching(&mut watcher, |e| {
        matches!(e, StateEvent::ReleaseChecked(tisvlay::Service::Daemon))
    })
    .await;
    let event = next_matching(&mut watcher, |e| {
        matches!(e, StateEvent::VersionMismatch { .. })
    })
    .await;
    let StateEvent::VersionMismatch {
        service,
        ours,
        theirs,
    } = event
    else {
        unreachable!()
    };
    assert_eq!(service, tisvlay::Service::Daemon);
    assert_eq!(ours, tisvlay_protocol::VERSION);
    assert_eq!(theirs, "99.0.0");
    assert!(matches!(
        daemon.reload_config().await,
        Err(tisvlay::Error::VersionMismatch { .. })
    ));
    assert!(matches!(
        daemon.list_tvs(),
        Err(tisvlay::Error::VersionMismatch { .. })
    ));
    assert!(matches!(
        daemon.pairing_progress_stream().await,
        Err(tisvlay::Error::VersionMismatch { .. })
    ));
    assert!(matches!(
        daemon.discovery_found_stream().await,
        Err(tisvlay::Error::VersionMismatch { .. })
    ));
    assert_eq!(
        daemon.version().await.unwrap(),
        "99.0.0",
        "version() is ungated"
    );
    assert_eq!(
        daemon.service_info().unwrap().version,
        "99.0.0",
        "service_info() is ungated"
    );

    // The service restarts on this release: its next lifetime is checked
    // afresh, and calls go through.
    stub.stop().await;
    next_matching(&mut watcher, |e| matches!(e, StateEvent::DaemonDisappeared)).await;
    assert!(
        daemon.service_info().is_none(),
        "the release clears before the disappearance is announced"
    );
    let _restarted = FakeService::start(&socket, Family::Daemon, tisvlay_protocol::VERSION).await;
    next_matching(&mut watcher, |e| matches!(e, StateEvent::DaemonAppeared)).await;
    next_matching(&mut watcher, |e| {
        matches!(e, StateEvent::ReleaseChecked(tisvlay::Service::Daemon))
    })
    .await;
    assert_eq!(
        daemon.service_info().unwrap().version,
        tisvlay_protocol::VERSION
    );
    assert!(!daemon.reload_config().await.unwrap().changed);
    assert!(daemon.list_tvs().is_ok());
}

/// A release check that fails is retried while the service stays up, so
/// its release is known without any call: here the daemon's liveliness
/// token comes up before it serves its `info` rpc.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_release_check_is_retried() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("sys.sock");
    let session = zenoh::open(tisvlay_protocol::bootstrap::peer_config(&socket).unwrap())
        .await
        .unwrap();
    let _token = session
        .liveliness()
        .declare_token(tisvlay_protocol::keys::daemon_alive("t"))
        .await
        .unwrap();
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    let mut watcher = StateWatcher::new(&daemon, None, None, StateWatcherConfig::default());
    next_matching(&mut watcher, |e| matches!(e, StateEvent::DaemonAppeared)).await;
    // A call waits for the check in flight, then asks again itself: once
    // it has failed, the first check has failed too.
    assert!(matches!(
        daemon.reload_config().await,
        Err(tisvlay::Error::Unavailable {
            service: tisvlay::Service::Daemon
        })
    ));
    assert!(daemon.service_info().is_none());
    let queryable = session
        .declare_queryable(tisvlay_protocol::keys::manager_rpc_wild("t"))
        .await
        .unwrap();
    let _serve = tokio::spawn(async move {
        use tisvlay_protocol::endpoint::manager;
        while let Ok(query) = queryable.recv_async().await {
            if let Some(((), manager::Incoming::Info((), responder))) =
                manager::Incoming::receive("t", query).await
            {
                let info = tisvlay::ServiceInfo {
                    version: tisvlay_protocol::VERSION.into(),
                    state_path: "/var/lib/tisvlay/state.toml".into(),
                    sleep: None,
                    keys: Vec::new(),
                };
                responder.ok(&info).await;
            }
        }
    });
    next_matching(&mut watcher, |e| {
        matches!(e, StateEvent::ReleaseChecked(tisvlay::Service::Daemon))
    })
    .await;
    let info = daemon.service_info().unwrap();
    assert_eq!(info.version, tisvlay_protocol::VERSION);
    assert_eq!(info.state_path, "/var/lib/tisvlay/state.toml");
}

/// `try_next` hands over a queued event without waiting, and nothing when
/// the queue is empty.
#[tokio::test(flavor = "multi_thread")]
async fn try_next_drains_without_waiting() {
    let dir = tisvlay_test::socket_tempdir();
    let daemon = DaemonClient::connect(&dir.path().join("sys.sock"), "t")
        .await
        .unwrap();
    let mut idle = StateWatcher::new(&daemon, None, None, StateWatcherConfig::default());
    assert!(idle.try_next().is_none(), "no service, no events");
    let mut config = StateWatcherConfig::default();
    config.fallback_poll_interval = Duration::from_millis(20);
    let mut polling = StateWatcher::new(&daemon, None, None, config);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let event = loop {
        if let Some(event) = polling.try_next() {
            break event;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no poll was ever queued"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert!(matches!(event, StateEvent::FallbackPoll));
}

/// A watcher built after the mismatch is already known still hears of it:
/// the announcement went out before it subscribed, so it replays it.
#[tokio::test(flavor = "multi_thread")]
async fn a_watcher_built_late_still_hears_of_a_known_mismatch() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("sys.sock");
    let _stub = FakeService::start(&socket, Family::Daemon, "99.0.0").await;
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    // A call settles the verdict before any watcher exists.
    assert!(matches!(
        daemon.reload_config().await,
        Err(tisvlay::Error::VersionMismatch { .. })
    ));
    let mut watcher = StateWatcher::new(&daemon, None, None, StateWatcherConfig::default());
    next_matching(&mut watcher, |e| {
        matches!(e, StateEvent::ReleaseChecked(tisvlay::Service::Daemon))
    })
    .await;
    let event = next_matching(&mut watcher, |e| {
        matches!(e, StateEvent::VersionMismatch { .. })
    })
    .await;
    assert!(matches!(
        event,
        StateEvent::VersionMismatch { theirs, .. } if theirs == "99.0.0"
    ));
}

/// The user-socket clients refuse a mismatched service the same way.
#[tokio::test(flavor = "multi_thread")]
async fn the_session_and_tray_clients_refuse_another_release() {
    let dir = tisvlay_test::socket_tempdir();
    let session_socket = dir.path().join("session.sock");
    let tray_socket = dir.path().join("tray.sock");
    let _session_stub = FakeService::start(&session_socket, Family::Session, "99.0.0").await;
    let _tray_stub = FakeService::start(&tray_socket, Family::Tray, "99.0.0").await;
    let session = SessionClient::connect(&session_socket, "t").await.unwrap();
    let tray = tisvlay::TrayClient::connect(&tray_socket, "t")
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(session.is_available() && tray.is_available()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the stubs never appeared"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(matches!(
        session.reload_config().await,
        Err(tisvlay::Error::VersionMismatch {
            service: tisvlay::Service::Session,
            ..
        })
    ));
    assert_eq!(
        session.version().await.unwrap(),
        "99.0.0",
        "version() is ungated"
    );
    assert!(matches!(
        tray.reload_config().await,
        Err(tisvlay::Error::VersionMismatch {
            service: tisvlay::Service::Tray,
            ..
        })
    ));
    assert_eq!(session.service_info().unwrap().version, "99.0.0");
    assert_eq!(tray.service_info().unwrap().version, "99.0.0");
    assert!(
        tray.notification_settings().is_none(),
        "the settings mirror is gated like the others"
    );
}

/// Pairing progress replayed from the caches, past what zenoh's own queue
/// holds, doesn't stop the client's session: an rpc made before the
/// stream is first read is answered, and the stream then yields every
/// sample.
#[tokio::test(flavor = "multi_thread")]
async fn a_deep_pairing_history_leaves_the_session_reading() {
    use futures_util::StreamExt;

    const SAMPLES: usize = 300;
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("sys.sock");
    let mut stub = FakeService::start(&socket, Family::Daemon, tisvlay_protocol::VERSION).await;
    let progress = json!({
        "attempt": uuid::Uuid::new_v4(),
        "phase": "awaiting_tv",
        "message": "",
    });
    for _ in 0..SAMPLES {
        let key = tisvlay_protocol::keys::pairing_progress("t", &uuid::Uuid::new_v4());
        stub.put(&key, &progress).await;
    }
    let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !daemon.is_hydrated() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the client never hydrated"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let stream = daemon.pairing_progress_stream().await.unwrap();
    // Leave the history time to arrive with nothing reading the stream.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let answered = daemon.reload_config().await;
    // Read before judging the rpc: a session whose reader the unread
    // stream had stopped would hang the test's teardown.
    let mut stream = std::pin::pin!(stream);
    for seen in 0..SAMPLES {
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap_or_else(|_| panic!("the stream stopped after {seen} samples"))
            .expect("the stream stays open");
    }
    answered.expect("an rpc beside an unread stream is answered");
}

/// A new client reads as not available before it has found out either
/// way. With no daemon, its presence is known once the lookup at the
/// socket has answered, and the client reads as not available on that
/// answer.
#[tokio::test(flavor = "multi_thread")]
async fn presence_is_known_once_the_lookup_finds_no_daemon() {
    let dir = tisvlay_test::socket_tempdir();
    // Once for a socket that was never there, once for one a stopped
    // daemon left behind.
    for stale in [false, true] {
        let socket = dir.path().join(format!("absent-{stale}.sock"));
        if stale {
            drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        }
        let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), daemon.presence_known())
            .await
            .expect("the lookup answers for a daemon that isn't there");
        assert!(daemon.is_presence_known());
        assert!(!daemon.is_available());
    }
}

/// With a daemon up before the client, its presence is never known as
/// absent: the moment it is known, the client reads as available.
#[tokio::test(flavor = "multi_thread")]
async fn presence_is_known_as_available_for_a_daemon_already_up() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("up.sock");
    let (connector, discovery, _handle) = new_test_parts();
    let _stack = tisvlay_daemon::serve(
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
    // Each client dials a link of its own, so each run races the lookup
    // against the mirror's first lifetime anew.
    for _ in 0..20 {
        let daemon = DaemonClient::connect(&socket, "t").await.unwrap();
        assert!(!daemon.is_available() || daemon.is_presence_known());
        tokio::time::timeout(Duration::from_secs(10), daemon.presence_known())
            .await
            .expect("a running daemon is found");
        assert!(
            daemon.is_available(),
            "known with the daemon up means available"
        );
    }
}

/// A client over a session it was handed looks the daemon up at the
/// socket it is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_over_its_callers_session_looks_up_where_told() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("handed.sock");
    let session =
        zenoh::open(tisvlay_protocol::bootstrap::client_config_resilient(&socket).unwrap())
            .await
            .unwrap();
    let daemon = DaemonClient::with_session(session, "t").await.unwrap();
    assert!(!daemon.is_presence_known(), "nothing has been asked yet");
    daemon.look_up(&socket);
    tokio::time::timeout(Duration::from_secs(10), daemon.presence_known())
        .await
        .expect("the lookup answers for a daemon that isn't there");
    assert!(!daemon.is_available());
}

/// The user-socket clients find out the same way. With nothing serving
/// the socket, each one's presence is known once its lookup has
/// answered, and it reads as not available on that answer.
#[tokio::test(flavor = "multi_thread")]
async fn presence_is_known_once_the_lookup_finds_no_session_service_or_tray() {
    let dir = tisvlay_test::socket_tempdir();
    // Once for a socket that was never there, once for one a stopped
    // session service left behind.
    for stale in [false, true] {
        let socket = dir.path().join(format!("absent-user-{stale}.sock"));
        if stale {
            drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        }
        let session = SessionClient::connect(&socket, "t").await.unwrap();
        let tray = tisvlay::TrayClient::connect(&socket, "t").await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), session.presence_known())
            .await
            .expect("the lookup answers for a session service that isn't there");
        tokio::time::timeout(Duration::from_secs(10), tray.presence_known())
            .await
            .expect("the lookup answers for a tray that isn't there");
        assert!(session.is_presence_known() && !session.is_available());
        assert!(tray.is_presence_known() && !tray.is_available());
    }
}

/// With the session service up before its client, its presence is never
/// known as absent: the moment it is known, the client reads as
/// available. A tray that isn't on that service's socket is known as
/// absent from the lookup there.
#[tokio::test(flavor = "multi_thread")]
async fn presence_is_known_as_available_for_a_session_service_already_up() {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let user_socket = dir.path().join("user.sock");
    let _service = tisvlay_session::serve(tisvlay_session::SessionOptions {
        system_socket,
        user_socket: user_socket.clone(),
        site: "t".into(),
        store: None,
        sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
    })
    .await
    .unwrap();
    // Each client dials a link of its own, so each run races the lookup
    // against the mirror's first lifetime anew.
    for _ in 0..20 {
        let session = SessionClient::connect(&user_socket, "t").await.unwrap();
        assert!(!session.is_available() || session.is_presence_known());
        tokio::time::timeout(Duration::from_secs(10), session.presence_known())
            .await
            .expect("a running session service is found");
        assert!(
            session.is_available(),
            "known with the session service up means available"
        );
    }
    let tray = tisvlay::TrayClient::connect(&user_socket, "t")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), tray.presence_known())
        .await
        .expect("the lookup answers for a tray that isn't on the socket");
    assert!(!tray.is_available());
}

/// With a tray up before its client, the tray's presence is never known
/// as absent either.
#[tokio::test(flavor = "multi_thread")]
async fn presence_is_known_as_available_for_a_tray_already_up() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("tray-up.sock");
    let _tray_stub = FakeService::start(&socket, Family::Tray, tisvlay_protocol::VERSION).await;
    for _ in 0..20 {
        let tray = tisvlay::TrayClient::connect(&socket, "t").await.unwrap();
        assert!(!tray.is_available() || tray.is_presence_known());
        tokio::time::timeout(Duration::from_secs(10), tray.presence_known())
            .await
            .expect("a running tray is found");
        assert!(
            tray.is_available(),
            "known with the tray up means available"
        );
    }
}

/// A session client over a session it was handed looks the service up
/// at the socket it is told.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_client_over_its_callers_session_looks_up_where_told() {
    let dir = tisvlay_test::socket_tempdir();
    let socket = dir.path().join("handed-user.sock");
    let session =
        zenoh::open(tisvlay_protocol::bootstrap::client_config_resilient(&socket).unwrap())
            .await
            .unwrap();
    let client = SessionClient::with_session(session, "t").await.unwrap();
    assert!(!client.is_presence_known(), "nothing has been asked yet");
    client.look_up(&socket);
    tokio::time::timeout(Duration::from_secs(10), client.presence_known())
        .await
        .expect("the lookup answers for a session service that isn't there");
    assert!(!client.is_available());
}

/// A pairing the backend ends as timed out reaches the client as a failed
/// attempt carrying the timeout's code, with no TV enrolled, and the same
/// TV pairs on the next try.
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_that_times_out_fails_with_the_timeouts_code() {
    let rig = relayed_daemon().await;
    let daemon = &rig.direct;
    let stream = daemon.pairing_progress_stream().await.unwrap();
    let mut stream = std::pin::pin!(stream);

    let started = daemon
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://unanswered", "pairing": "timeout" })),
            true,
        )
        .await
        .unwrap();
    let terminal =
        DaemonClient::drain_pair_to_terminal(&mut stream, started.id, started.attempt, |_, _| {})
            .await
            .unwrap();
    let tisvlay::PairTerminal::Failed { progress, .. } = terminal else {
        panic!("a timed-out pairing must fail: {terminal:?}");
    };
    assert_eq!(progress.code, Some(tisvlay::FailureCode::PairingTimeout));
    assert!(daemon.list_tvs().unwrap().is_empty());

    let started = daemon
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://unanswered", "pairing": "accept" })),
            true,
        )
        .await
        .unwrap();
    let terminal =
        DaemonClient::drain_pair_to_terminal(&mut stream, started.id, started.attempt, |_, _| {})
            .await
            .unwrap();
    assert!(
        matches!(terminal, tisvlay::PairTerminal::Complete { .. }),
        "{terminal:?}"
    );
}

/// A daemon behind a relay, a client that dials it through the relay, and
/// one that dials it directly.
struct RelayedDaemon {
    _dir: tempfile::TempDir,
    relay: tisvlay_test::Relay,
    _stack: tisvlay_daemon::Stack,
    mock: tisvlay_mock::MockHandle,
    relayed: DaemonClient,
    direct: DaemonClient,
}

async fn relayed_daemon() -> RelayedDaemon {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let relay = tisvlay_test::Relay::start(&dir.path().join("relay.sock"), &system_socket);
    let (connector, discovery, mock) = new_test_parts();
    let stack = tisvlay_daemon::serve(
        &system_socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", Arc::new(connector))
                .with_discovery(Arc::new(discovery)),
        ],
        None,
    )
    .await
    .unwrap();
    let relayed = DaemonClient::connect(relay.front(), "t").await.unwrap();
    let direct = DaemonClient::connect(&system_socket, "t").await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(relayed.is_available() && direct.is_available()) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the daemon never became available"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    RelayedDaemon {
        _dir: dir,
        relay,
        _stack: stack,
        mock,
        relayed,
        direct,
    }
}

/// The next sample of `stream` that `wanted` picks, within ten seconds.
async fn next_progress<T>(
    stream: &mut (impl futures_core::Stream<Item = (uuid::Uuid, tisvlay::PairingProgress)> + Unpin),
    mut wanted: impl FnMut(uuid::Uuid, &tisvlay::PairingProgress) -> Option<T>,
    what: &str,
) -> T {
    use futures_util::StreamExt;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (tv, progress) = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect(what)
            .expect("the progress stream stays open");
        if let Some(found) = wanted(tv, &progress) {
            return found;
        }
    }
}

/// A pair call whose answer never arrives fails as a timeout, and the
/// pairing the daemon started for it is ended: the TV's prompt isn't left
/// up for a client that has already reported a failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_call_with_no_answer_ends_the_pairing_it_started() {
    let rig = relayed_daemon().await;
    let stream = rig.direct.pairing_progress_stream().await.unwrap();
    let mut stream = std::pin::pin!(stream);

    // The reply's JSON, lost on its way back.
    rig.relay.drop_batch_containing(br#"","id":""#);
    let error = rig
        .relayed
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://lost-reply", "pairing": "manual" })),
            true,
        )
        .await
        .expect_err("the reply never arrives");
    assert!(rig.relay.dropped(), "the relay never saw the reply");
    assert!(
        matches!(
            error,
            tisvlay::Error::Timeout {
                service: tisvlay::Service::Daemon
            }
        ),
        "{error:?}"
    );

    let code = next_progress(
        &mut stream,
        |_, progress| (progress.phase == tisvlay::PairingPhase::Failed).then_some(progress.code),
        "the pairing behind the unanswered call was left waiting",
    )
    .await;
    assert_eq!(code, Some(tisvlay::FailureCode::PairingCancelled));
    assert!(rig.direct.list_tvs().unwrap().is_empty());
}

/// The same for a pairing whose prompt was accepted at once: however far
/// it had got when the call gave up, no TV stays enrolled, since the
/// client reported no pairing. The pairing ends cancelled, or completes
/// and loses its TV.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_call_with_no_answer_leaves_no_tv_enrolled() {
    let rig = relayed_daemon().await;
    let stream = rig.direct.pairing_progress_stream().await.unwrap();
    let mut stream = std::pin::pin!(stream);

    rig.relay.drop_batch_containing(br#"","id":""#);
    let error = rig
        .relayed
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://lost-reply-enrolled", "pairing": "accept" })),
            true,
        )
        .await
        .expect_err("the reply never arrives");
    assert!(rig.relay.dropped(), "the relay never saw the reply");
    assert!(matches!(error, tisvlay::Error::Timeout { .. }), "{error:?}");

    let (tv, code) = next_progress(
        &mut stream,
        |tv, progress| progress.phase.is_terminal().then_some((tv, progress.code)),
        "the pairing never ended",
    )
    .await;
    assert!(
        matches!(code, None | Some(tisvlay::FailureCode::PairingCancelled)),
        "{code:?}"
    );
    // Asked of the daemon, not read from the mirror, which may not have
    // shown the TV yet.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match rig.direct.get_tv_config(tv).await {
            Err(error) if error.rpc_code() == Some(tisvlay::ErrorCode::TvNotFound) => break,
            outcome => assert!(
                tokio::time::Instant::now() < deadline,
                "the TV stayed enrolled: {outcome:?}"
            ),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A re-pair call whose answer never arrives ends its pairing too, and
/// keeps the TV.
#[tokio::test(flavor = "multi_thread")]
async fn a_re_pair_call_with_no_answer_ends_the_pairing_it_started() {
    let rig = relayed_daemon().await;
    let stream = rig.direct.pairing_progress_stream().await.unwrap();
    let mut stream = std::pin::pin!(stream);
    // The first prompt is accepted; the re-pair's waits for an answer.
    rig.mock.simulate_user_accept("mock://lost-re-pair");
    let tv = rig
        .direct
        .pair_tv(
            "Den",
            "mock",
            config(json!({ "address": "mock://lost-re-pair", "pairing": "manual" })),
            true,
        )
        .await
        .unwrap()
        .id;
    wait_for(&rig.relayed, |tvs| {
        tvs.iter().any(|info| info.uuid == tv && info.connected)
    })
    .await;

    // The reply's JSON, lost on its way back; no progress sample crosses
    // the relay, whose client follows none.
    rig.relay.drop_batch_containing(br#"{"attempt":""#);
    let error = rig
        .relayed
        .re_pair(tv)
        .await
        .expect_err("the reply never arrives");
    assert!(rig.relay.dropped(), "the relay never saw the reply");
    assert!(matches!(error, tisvlay::Error::Timeout { .. }), "{error:?}");

    let code = next_progress(
        &mut stream,
        |_, progress| (progress.phase == tisvlay::PairingPhase::Failed).then_some(progress.code),
        "the re-pair behind the unanswered call was left waiting",
    )
    .await;
    assert_eq!(code, Some(tisvlay::FailureCode::PairingCancelled));
    assert!(
        rig.direct
            .list_tvs()
            .unwrap()
            .iter()
            .any(|info| info.uuid == tv),
        "the TV is kept"
    );
}

/// What a [`SilentDaemon`] was asked.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    /// A pair call, with the id it named for its TV.
    Pair(Option<uuid::Uuid>),
    Cancel(uuid::Uuid),
    Remove(uuid::Uuid),
}

/// How a [`SilentDaemon`] refuses a cancel or a removal.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    /// As naming no session, or no TV.
    NotFound,
    /// For another reason: the daemon is shutting down.
    ShuttingDown,
}

impl Refusal {
    /// The refusal, given the one that names nothing.
    fn or(self, not_found: WireError) -> WireError {
        match self {
            Self::NotFound => not_found,
            Self::ShuttingDown => WireError::daemon_shutting_down(),
        }
    }
}

/// A stand-in daemon that takes a pair call and never answers it, as the
/// client sees a daemon whose reply was lost, and refuses a cancel and a
/// removal as told. It reports each call before answering it.
struct SilentDaemon {
    _dir: tempfile::TempDir,
    /// Held open: the queryables and the token go with the session.
    _session: zenoh::Session,
    _token: zenoh::liveliness::LivelinessToken,
    asked: tokio::sync::mpsc::UnboundedReceiver<Asked>,
    client: DaemonClient,
}

impl SilentDaemon {
    async fn start(cancel: Refusal, remove: Refusal) -> Self {
        use tisvlay_protocol::endpoint::{manager, tv};

        let dir = tisvlay_test::socket_tempdir();
        let socket = dir.path().join("sys.sock");
        let session = zenoh::open(tisvlay_protocol::bootstrap::peer_config(&socket).unwrap())
            .await
            .unwrap();
        let manager_calls = session
            .declare_queryable(manager::Incoming::wild(crate::fake::SITE))
            .await
            .unwrap();
        let tv_calls = session
            .declare_queryable(tv::Incoming::wild(crate::fake::SITE))
            .await
            .unwrap();
        let token = session
            .liveliness()
            .declare_token(tisvlay_protocol::keys::daemon_alive(crate::fake::SITE))
            .await
            .unwrap();
        let (calls, asked) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Ok(query) = manager_calls.recv_async() => {
                        match manager::Incoming::receive(crate::fake::SITE, query).await {
                            Some(((), manager::Incoming::Info((), responder))) => {
                                let info = tisvlay_protocol::rpc::ServiceInfo {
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
                                responder
                                    .err(&cancel.or(WireError::pairing_not_found(tv.id)))
                                    .await;
                            }
                            _ => {}
                        }
                    }
                    Ok(query) = tv_calls.recv_async() => {
                        if let Some((id, tv::Incoming::Remove((), responder))) =
                            tv::Incoming::receive(crate::fake::SITE, query).await
                        {
                            let _ = calls.send(Asked::Remove(id));
                            responder.err(&remove.or(WireError::tv_not_found(id))).await;
                        }
                    }
                    else => return,
                }
            }
        });
        let client = DaemonClient::connect(&socket, crate::fake::SITE)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !client.is_available() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the stand-in never became available"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Self {
            _dir: dir,
            _session: session,
            _token: token,
            asked,
            client,
        }
    }

    /// Make a pair call, which must fail as a timeout, the call's own
    /// error whatever the cleanup after it met. Returns the id it named
    /// for its TV, and every call made after the pair.
    async fn pair_times_out(&mut self) -> (uuid::Uuid, Vec<Asked>) {
        let error = self
            .client
            .pair_tv("Den", "mock", config(json!({})), true)
            .await
            .expect_err("the pair call is never answered");
        assert!(
            matches!(
                error,
                tisvlay::Error::Timeout {
                    service: tisvlay::Service::Daemon
                }
            ),
            "{error:?}"
        );
        let mut asked = Vec::new();
        while let Ok(call) = self.asked.try_recv() {
            asked.push(call);
        }
        let id = match asked.first() {
            Some(Asked::Pair(id)) => *id,
            _ => None,
        };
        let id = id.expect("the client pairs first, naming the TV's id itself");
        (id, asked.split_off(1))
    }
}

/// A pair call with no answer whose pairing left nothing behind, no
/// session to cancel and no TV to remove, asks for both and still fails
/// as the timeout it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_call_with_no_answer_and_nothing_left_behind_fails_as_a_timeout() {
    let mut daemon = SilentDaemon::start(Refusal::NotFound, Refusal::NotFound).await;
    let (id, after) = daemon.pair_times_out().await;
    assert_eq!(after, [Asked::Cancel(id), Asked::Remove(id)]);
}

/// A removal the daemon refuses leaves the call failing as the timeout it
/// was, not as the removal's refusal.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_call_with_no_answer_whose_removal_is_refused_fails_as_a_timeout() {
    let mut daemon = SilentDaemon::start(Refusal::NotFound, Refusal::ShuttingDown).await;
    let (id, after) = daemon.pair_times_out().await;
    assert_eq!(after, [Asked::Cancel(id), Asked::Remove(id)]);
}

/// A cancel the daemon refuses for another reason than holding no session
/// doesn't read as there being none: the client asks for no removal of a
/// TV a session may still be pairing, and fails as the timeout it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_pair_call_with_no_answer_whose_cancel_is_refused_removes_nothing() {
    let mut daemon = SilentDaemon::start(Refusal::ShuttingDown, Refusal::NotFound).await;
    let (id, after) = daemon.pair_times_out().await;
    assert_eq!(after, [Asked::Cancel(id)]);
}

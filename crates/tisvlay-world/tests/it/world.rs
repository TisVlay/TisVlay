//! Headless world tests: drive the reactor with commands + the mock
//! backend's test handle, assert on the wire-effects tap. The wire IS the
//! observable contract — no reaching into world internals.

use crate::support;

use std::time::{Duration, Instant};

use support::*;
use tisvlay_core::PowerState;
use tisvlay_world::{BackendEvent, Command, InEvent, Reply, WireEffect};
use uuid::Uuid;

#[tokio::test]
async fn add_tv_connects_and_publishes_initial_state() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", mock_config("mock://den"))),
        reply: Some(Reply::new(1)),
    });

    let seen = collect_until(&mut effects, |e| link_connected(e, true)).await;

    assert!(
        seen.iter().any(|e| matches!(
            e,
            WireEffect::Reply {
                to: 1,
                result: Ok(_)
            }
        )),
        "AddTv must reply ok; saw {seen:#?}"
    );
    let identity = seen
        .iter()
        .find_map(|e| is_publish_on(e, "/meta/identity"))
        .expect("identity published");
    assert_eq!(identity["name"], "Den");
    assert_eq!(identity["vendor"], "mock");
    let meta = seen
        .iter()
        .find_map(|e| is_publish_on(e, "/meta/config"))
        .expect("meta published");
    assert_eq!(meta["managed"], true);
    let volume = seen
        .iter()
        .find_map(|e| is_publish_on(e, "/state/volume"))
        .expect("volume published");
    assert_eq!(volume["level"], 30, "mock default volume");
    let power = seen
        .iter()
        .find_map(|e| is_publish_on(e, "/state/power"))
        .expect("power published");
    assert_eq!(power["is_on"], true);
    let key_prefix = format!("tisvlay/test/tv/{id}/");
    assert!(
        seen.iter().all(|e| match e {
            WireEffect::Publish { key, .. } =>
                key.starts_with(&key_prefix) || key == "tisvlay/test/greeter/timeout",
            _ => true,
        }),
        "all publishes live under the TV's key prefix (or the greeter timeout)"
    );
}

#[tokio::test]
async fn backend_push_becomes_state_publish() {
    let (mut effects, client, handle) = spawn_reactor();
    add_connected_tv(&mut effects, &client, "mock://push").await;

    handle.inject_power_state("mock://push", PowerState::ScreenOff);

    let seen = collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/power").is_some_and(|p| p["is_screen_on"] == false)
    })
    .await;
    let power = seen
        .iter()
        .rev()
        .find_map(|e| is_publish_on(e, "/state/power"))
        .expect("power publish");
    assert_eq!(power["is_on"], true, "ScreenOff is still on");
    assert_eq!(power["state"], "screenoff");
}

/// A config change during a dial supersedes it: the TV connects on the
/// new config, not on the one it replaced.
#[tokio::test]
async fn a_config_change_mid_dial_dials_the_new_config() {
    let (mut effects, client, handle) = spawn_reactor();
    handle.set_connect_delay(Duration::from_millis(300));
    let id = Uuid::new_v4();
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", mock_config("mock://old"))),
        reply: None,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.command(Command::UpdateConfig {
        id,
        patch: serde_json::from_value(serde_json::json!({ "address": "mock://new" })).unwrap(),
        reply: Some(Reply::new(2)),
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    settle(&mut effects, &client, 3).await;
    assert_eq!(handle.connect_call_count("mock://old"), 1);
    assert_eq!(handle.connect_call_count("mock://new"), 1);
}

/// A command still running when its TV is removed answers its caller,
/// which would otherwise wait out its timeout.
#[tokio::test]
async fn a_command_running_at_removal_still_answers() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let mut config = mock_config("mock://slow-off");
    config.insert("power_off_delay_ms", 300);
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", config)),
        reply: None,
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    client.command(Command::PowerOff {
        id,
        reply: Some(Reply::new(2)),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.command(Command::RemoveTv {
        id,
        reply: Some(Reply::new(3)),
    });
    collect_until(&mut effects, |e| reply_to(e, 2)).await;
}

/// Commands queued behind a power-off that closes the link answer their
/// callers too: a setting fails, since it never ran, and a second
/// power-off is done, since the TV is off as asked.
#[tokio::test]
async fn commands_queued_behind_a_closing_power_off_still_answer() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let mut config = mock_config("mock://slow-off");
    config.insert("power_off_delay_ms", 300);
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", config)),
        reply: None,
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    client.command(Command::PowerOff {
        id,
        reply: Some(Reply::new(2)),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.command(Command::SetVolume {
        id,
        level: 10,
        reply: Some(Reply::new(3)),
    });
    client.command(Command::PowerOff {
        id,
        reply: Some(Reply::new(4)),
    });
    let mut pending = vec![2, 3, 4];
    let seen = collect_until(&mut effects, |e| {
        pending.retain(|to| !reply_to(e, *to));
        pending.is_empty()
    })
    .await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 3)),
        Some(tisvlay_protocol::error::ErrorCode::CommandFailed),
        "the volume never ran: {seen:#?}"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            WireEffect::Reply {
                to: 4,
                result: Ok(_)
            }
        )),
        "the second power-off found the TV off: {seen:#?}"
    );
}

/// Commands queued when the link is cut under a running one answer their
/// callers, whether they ran before the task saw the cut or not.
#[tokio::test]
async fn commands_queued_when_the_link_is_cut_still_answer() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = Uuid::new_v4();
    // A standby-reachable link stays up through the slow power-off, so
    // the cut is what ends it.
    let mut config = mock_config("mock://cut");
    config.insert("power_off_delay_ms", 300);
    config.insert("reachable_in_standby", true);
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", config)),
        reply: None,
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    client.command(Command::PowerOff {
        id,
        reply: Some(Reply::new(2)),
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Enough of them that the task all but surely sees the cut with some
    // still queued.
    let mut pending: Vec<u64> = (10..26).collect();
    for to in &pending {
        client.command(Command::SetVolume {
            id,
            level: 10,
            reply: Some(Reply::new(*to)),
        });
    }
    handle.cut_link("mock://cut");
    collect_until(&mut effects, |e| {
        pending.retain(|to| !reply_to(e, *to));
        pending.is_empty()
    })
    .await;
}

/// The M1 exit criterion: remove-during-in-flight is a boring test.
/// Removal despawns at a sync point; late commands and stale backend events
/// for the dead uuid just miss the index — typed error out, silent drop in.
#[tokio::test]
async fn remove_tv_is_boring() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://gone").await;

    client.command(Command::RemoveTv {
        id,
        reply: Some(Reply::new(2)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 2)).await;
    let deletes: Vec<&str> = seen
        .iter()
        .filter_map(|e| match e {
            WireEffect::Delete { key } => Some(key.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(deletes.len(), 9, "one DELETE per per-TV key: {deletes:?}");
    assert!(deletes.iter().all(|k| k.contains(&id.to_string())));

    // A command against the dead uuid gets a typed error, not a hang.
    client.command(Command::SetVolume {
        id,
        level: 10,
        reply: Some(Reply::new(3)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 3)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 3)),
        Some(tisvlay_protocol::error::ErrorCode::TvNotFound)
    );

    // A stale backend event for the dead uuid is dropped silently — no
    // publish, no panic, reactor keeps serving.
    client.send(InEvent::Backend {
        tv: id,
        dial: 0,
        event: BackendEvent::State(Box::new(tisvlay_core::TvState::new())),
    });
    client.command(Command::SetVolume {
        id,
        level: 11,
        reply: Some(Reply::new(4)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 4)).await;
    assert!(
        seen.iter()
            .all(|e| !matches!(e, WireEffect::Publish { .. })),
        "stale event must not publish: {seen:#?}"
    );
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 4)),
        Some(tisvlay_protocol::error::ErrorCode::TvNotFound)
    );
}

/// A link that closes behind the daemon's own power-off (a network-style
/// transport) stays down — no auto-redial fighting a TV the user turned
/// off. `Reconnect` brings it back on request.
#[tokio::test]
async fn disconnect_stays_down_until_reconnect_command() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://den").await;
    assert_eq!(handle.connect_call_count("mock://den"), 1);

    client.command(Command::PowerOff { id, reply: None });
    collect_until(&mut effects, |e| link_connected(e, false)).await;

    // Even with time advancing well past any backoff, no dial happens.
    client.tick(Instant::now() + Duration::from_secs(60));
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        link_connected(e, true)
    })
    .await;
    assert_eq!(
        handle.connect_call_count("mock://den"),
        1,
        "no auto-redial after disconnect"
    );

    client.command(Command::Reconnect {
        id,
        reply: Some(Reply::new(5)),
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert_eq!(handle.connect_call_count("mock://den"), 2);
}

/// Failed dials back off and give up after the attempt budget — observable
/// as `event/connect-failed` publishes gated by world time.
#[tokio::test]
async fn connect_failure_backs_off_and_gives_up() {
    let (mut effects, client, _handle) = spawn_reactor();
    let base = Instant::now();

    // An `address` of the wrong TOML type makes the mock connector's config
    // parse fail — the only reliable dial-failure knob the mock offers.
    let mut table = toml::value::Table::new();
    table.insert("address".into(), toml::Value::Integer(42));
    client.command(Command::AddTv {
        record: Box::new(tv_record(Uuid::new_v4(), "Broken", table.into())),
        reply: None,
    });

    let failed = |e: &WireEffect| is_publish_on(e, "event/connect-failed").is_some();
    let seen = collect_until(&mut effects, failed).await;
    let attempt = seen
        .iter()
        .find_map(|e| is_publish_on(e, "event/connect-failed"))
        .unwrap();
    assert_eq!(attempt["attempt"], 1);

    // Backoff holds until world time advances.
    assert_quiet(&mut effects, Duration::from_millis(300), failed).await;

    client.tick(base + Duration::from_secs(4));
    let seen = collect_until(&mut effects, failed).await;
    assert_eq!(
        seen.iter()
            .find_map(|e| is_publish_on(e, "event/connect-failed"))
            .unwrap()["attempt"],
        2
    );

    client.tick(base + Duration::from_secs(8));
    let seen = collect_until(&mut effects, failed).await;
    assert_eq!(
        seen.iter()
            .find_map(|e| is_publish_on(e, "event/connect-failed"))
            .unwrap()["attempt"],
        3
    );

    // Attempt budget spent: further time advances dial nothing.
    client.tick(base + Duration::from_secs(20));
    assert_quiet(&mut effects, Duration::from_millis(300), failed).await;
}

/// A dial whose state subscription fails is a failed dial, with the
/// reason: a link that can't report the TV's state can't report its own
/// end either. The redial retries it on the usual budget.
#[tokio::test]
async fn a_failed_state_subscription_fails_the_dial_and_is_retried() {
    let (mut effects, client, handle) = spawn_reactor();
    let base = Instant::now();
    handle.set_subscribe_state_fails("mock://deaf", true);
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            Uuid::new_v4(),
            "Deaf",
            mock_config("mock://deaf"),
        )),
        reply: None,
    });

    let failed = |e: &WireEffect| is_publish_on(e, "event/connect-failed").is_some();
    let seen = collect_until(&mut effects, failed).await;
    assert!(
        !seen.iter().any(|e| link_connected(e, true)),
        "a link without its state stream never reads connected: {seen:#?}"
    );
    let report = seen
        .last()
        .and_then(|e| is_publish_on(e, "event/connect-failed"))
        .expect("the drain ends on the failure");
    assert_eq!(report["attempt"], 1);
    assert!(
        report["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("state subscription failed")),
        "the failure names the subscription: {report}"
    );

    // The subscription works again: the backoff's redial connects.
    handle.set_subscribe_state_fails("mock://deaf", false);
    client.tick(base + Duration::from_secs(4));
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert_eq!(handle.connect_call_count("mock://deaf"), 2);
}

/// A poll-only backend refuses the subscription with `NotSupported`, which
/// is an answer and no failure: its dial connects.
#[tokio::test]
async fn a_poll_only_backend_connects_without_a_state_subscription() {
    let (mut effects, client, handle) = spawn_reactor();
    let mut config = mock_config("mock://polled");
    config.insert("disable_subscription", true);
    client.command(Command::AddTv {
        record: Box::new(tv_record(Uuid::new_v4(), "Polled", config)),
        reply: None,
    });
    let seen = collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert!(
        !seen
            .iter()
            .any(|e| is_publish_on(e, "event/connect-failed").is_some()),
        "a refused subscription isn't a failed dial: {seen:#?}"
    );
    assert_eq!(handle.connect_call_count("mock://polled"), 1);
}

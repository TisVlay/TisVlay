//! Slice B world tests: pairing lifecycle, the wake path, and system-event
//! profile dispatch — all asserted on the wire-effects tap.

use crate::support;

use std::time::Duration;

use support::*;
use tisvlay_core::{SystemProfileConfig, VendorConfig};
use tisvlay_world::{Command, InEvent, ProfileRecord, Reply, SystemEvent, WireEffect};
use uuid::Uuid;

fn pairing_config(address: &str, mode: &str) -> VendorConfig {
    let mut config = mock_config(address);
    config.insert("pairing", mode);
    config
}

fn progress_on<'a>(
    effect: &'a WireEffect,
    key: &str,
    phase: &str,
) -> Option<&'a serde_json::Value> {
    match effect {
        WireEffect::Publish { key: k, payload } if k == key && payload["phase"] == phase => {
            Some(payload)
        }
        _ => None,
    }
}

#[tokio::test]
async fn pair_accept_creates_tv_with_redacted_progress() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    client.command(Command::Pair {
        id,
        attempt,
        name: "Paired".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair1", "accept"),
        managed: true,
        reply: Some(Reply::new(10)),
    });

    // The paired TV comes up managed: pairing completes, the TV entity
    // spawns, dials, and connects.
    let seen = collect_until(&mut effects, |e| link_connected(e, true)).await;

    assert!(
        seen.iter().any(|e| matches!(
            e,
            WireEffect::Reply {
                to: 10,
                result: Ok(_)
            }
        )),
        "Pair must reply accepted"
    );
    let complete = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "complete"))
        .expect("terminal complete progress");
    assert!(
        complete.get("credentials").is_none() && !complete.to_string().contains("mock-key"),
        "credentials must never reach the wire: {complete}"
    );
    assert_eq!(
        complete["attempt"],
        attempt.to_string(),
        "terminal carries the attempt"
    );
    assert!(
        seen.iter()
            .any(|e| is_publish_on(e, "/meta/identity").is_some_and(|p| p["name"] == "Paired")),
        "paired TV's identity published"
    );
}

/// The pairing terminal is gated on the first dial: a handshake that
/// succeeds against a TV the daemon can't actually connect to must
/// fail the pairing with the dial's reason and roll the TV back —
/// nothing left on the wire, nothing in the catalog.
#[tokio::test]
async fn pair_fails_and_rolls_back_when_first_dial_fails() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    let mut config = pairing_config("mock://pair-dead", "accept");
    config.insert("refuse_connect", true);
    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Dead".into(),
        vendor: "mock".into(),
        config,
        managed: true,
        reply: Some(Reply::new(20)),
    });

    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
    let failed = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "failed"))
        .unwrap();
    assert_eq!(failed["code"], "pairing.connection-failed");
    assert!(
        !seen
            .iter()
            .any(|e| progress_on(e, &progress_key, "complete").is_some()),
        "no complete may precede the dial outcome"
    );

    // Rollback: the TV's published keys are swept…
    let link_key = format!("tisvlay/test/tv/{id}/state/link");
    collect_until(
        &mut effects,
        |e| matches!(e, WireEffect::Delete { key } if *key == link_key),
    )
    .await;
    // …and the entity is gone from the catalog.
    client.command(Command::SetVolume {
        id,
        level: 1,
        reply: Some(Reply::new(21)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 21)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 21)),
        Some(tisvlay_protocol::error::ErrorCode::TvNotFound)
    );
}

/// Config-derived wake support reaches the wire at enrollment — no
/// successful dial required. This TV's dial always fails, yet its
/// link must still say it can be woken (the mock always can), so
/// clients don't misreport "no wake path" for TVs that never
/// connected.
#[tokio::test]
async fn transport_facts_reach_the_link_without_a_dial() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let mut config = pairing_config("mock://idle", "manual");
    config.insert("refuse_connect", true);
    let mut record = tv_record(id, "Idle", config);
    record.managed = false;

    client.command(Command::AddTv {
        record: Box::new(record),
        reply: Some(Reply::new(30)),
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/link")
            .is_some_and(|p| p["supports_wake"] == true && p["connected"] == false)
    })
    .await;
}

#[tokio::test]
async fn pair_reject_publishes_typed_failure_and_no_tv() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Rejected".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair2", "reject"),
        managed: true,
        reply: Some(Reply::new(11)),
    });

    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
    let failed = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "failed"))
        .unwrap();
    assert_eq!(failed["code"], "pairing.rejected");

    // No TV entity was created.
    client.command(Command::SetVolume {
        id,
        level: 1,
        reply: Some(Reply::new(12)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 12)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 12)),
        Some(tisvlay_protocol::error::ErrorCode::TvNotFound)
    );
}

/// The session ends when the backend ends the attempt: a pairing the vendor
/// session ends as timed out fails with the timeout's own code and leaves
/// no session and no TV behind, so the same TV pairs on the next try.
#[tokio::test]
async fn pair_timeout_publishes_typed_failure_and_leaves_nothing_behind() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Unanswered".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair-timeout", "timeout"),
        managed: true,
        reply: Some(Reply::new(40)),
    });
    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
    let failed = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "failed"))
        .unwrap();
    assert_eq!(failed["code"], "pairing.timeout");

    // No session is left to cancel, and no TV was created.
    client.command(Command::CancelPair {
        id,
        reply: Some(Reply::new(41)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 41)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 41)),
        Some(tisvlay_protocol::error::ErrorCode::PairingNotFound)
    );
    client.command(Command::SetVolume {
        id,
        level: 1,
        reply: Some(Reply::new(42)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 42)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 42)),
        Some(tisvlay_protocol::error::ErrorCode::TvNotFound)
    );

    // The same TV, under the same id, pairs once its prompt is accepted.
    let attempt = Uuid::new_v4();
    client.command(Command::Pair {
        id,
        attempt,
        name: "Answered".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair-timeout", "accept"),
        managed: true,
        reply: Some(Reply::new(43)),
    });
    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "complete").is_some()
    })
    .await;
    let complete = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "complete"))
        .unwrap();
    assert_eq!(complete["attempt"], attempt.to_string());
}

/// A re-pair that times out fails the same way and keeps the TV, which
/// takes another re-pair and goes on taking commands.
#[tokio::test]
async fn re_pair_timeout_fails_and_keeps_the_tv() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            id,
            "Den",
            pairing_config("mock://repair-timeout", "timeout"),
        )),
        reply: Some(Reply::new(1)),
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;

    for reply in [50, 51] {
        let attempt = Uuid::new_v4();
        client.command(Command::RePair {
            id,
            attempt,
            reply: Some(Reply::new(reply)),
        });
        let seen = collect_until(&mut effects, |e| {
            progress_on(e, &progress_key, "failed")
                .is_some_and(|p| p["attempt"] == attempt.to_string())
        })
        .await;
        assert_eq!(
            seen.iter().find_map(|e| reply_err_code(e, reply)),
            None,
            "the re-pair starts"
        );
        let failed = seen
            .iter()
            .find_map(|e| progress_on(e, &progress_key, "failed"))
            .unwrap();
        assert_eq!(failed["code"], "pairing.timeout");
    }

    client.command(Command::SetVolume {
        id,
        level: 7,
        reply: Some(Reply::new(52)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 52)).await;
    assert_eq!(seen.iter().find_map(|e| reply_err_code(e, 52)), None);
}

/// The mock's "manual" mode, with no outcome seeded, keeps its prompt up
/// until a client cancels, which is what the pairing wizard's waiting
/// screen needs on a dev stack with no TV. The daemon puts no deadline on
/// it: the session holds the TV's pairing until the cancel ends it.
#[tokio::test]
async fn cancel_pair_terminates_manual_session() {
    // A daemon holds no handle, so nothing seeds an outcome.
    let (mut effects, client, handle) = spawn_reactor();
    drop(handle);
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Cancelled".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair3", "manual"),
        managed: true,
        reply: Some(Reply::new(13)),
    });
    collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "awaiting_tv").is_some()
    })
    .await;

    // The session is live and waiting: a second pair for the TV is refused.
    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Cancelled".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair3", "manual"),
        managed: true,
        reply: Some(Reply::new(15)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 15)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 15)),
        Some(tisvlay_protocol::error::ErrorCode::PairingExists),
        "the waiting session still holds the TV's pairing"
    );
    assert!(
        !seen
            .iter()
            .any(|e| progress_on(e, &progress_key, "failed").is_some()),
        "nothing but a cancel ends the wait"
    );

    client.command(Command::CancelPair {
        id,
        reply: Some(Reply::new(14)),
    });
    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            WireEffect::Reply {
                to: 14,
                result: Ok(_)
            }
        )),
        "CancelPair replies ok"
    );
    let failed = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "failed"))
        .unwrap();
    assert_eq!(failed["code"], "pairing.cancelled");
}

/// A cancel the world acked ends the pairing even when the vendor session
/// was already past stopping: the prompt accepted as the cancel came in
/// enrolls no TV.
#[tokio::test]
async fn an_acked_cancel_fails_a_pairing_the_tv_accepted_anyway() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    client.command(Command::Pair {
        id,
        attempt,
        name: "Accepted late".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pair-cancel-accepted", "accept"),
        managed: true,
        reply: Some(Reply::new(60)),
    });
    client.command(Command::CancelPair {
        id,
        reply: Some(Reply::new(61)),
    });
    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
            || progress_on(e, &progress_key, "complete").is_some()
    })
    .await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 61)),
        None,
        "the cancel is acked"
    );
    let failed = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "failed"))
        .expect("the cancelled pairing fails");
    assert_eq!(failed["code"], "pairing.cancelled");
    assert_eq!(failed["attempt"], attempt.to_string());

    client.command(Command::SetVolume {
        id,
        level: 1,
        reply: Some(Reply::new(62)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 62)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 62)),
        Some(tisvlay_protocol::error::ErrorCode::TvNotFound)
    );
}

/// The same for a re-pair: the TV keeps the credentials it had.
#[tokio::test]
async fn an_acked_cancel_fails_a_re_pair_the_tv_accepted_anyway() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            id,
            "Den",
            pairing_config("mock://repair-cancel-accepted", "accept"),
        )),
        reply: Some(Reply::new(1)),
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    wait_for_dials(&handle, "mock://repair-cancel-accepted", 1).await;

    client.command(Command::RePair {
        id,
        attempt,
        reply: Some(Reply::new(63)),
    });
    client.command(Command::CancelPair {
        id,
        reply: Some(Reply::new(64)),
    });
    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
            || progress_on(e, &progress_key, "complete").is_some()
    })
    .await;
    let failed = seen
        .iter()
        .find_map(|e| progress_on(e, &progress_key, "failed"))
        .expect("the cancelled re-pair fails");
    assert_eq!(failed["code"], "pairing.cancelled");
    // No verification dial: the link the TV had stays as it was.
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        link_connected(e, false)
    })
    .await;
    assert_eq!(
        handle.connect_call_count("mock://repair-cancel-accepted"),
        1,
        "no verification dial"
    );
}

/// A pairing whose TV was added another way while it ran, under the id the
/// pairing named, hands what the TV gave it to no one: the TV that was
/// added stays as it was, takes commands, and gets no second identity, and
/// the session ends. The config arrives as the reactor delivers a vendor
/// session's once its TV accepts.
#[tokio::test]
async fn a_pairing_whose_tv_was_added_meanwhile_enrolls_nothing() {
    let (mut effects, client, _handle, logs) = spawn_reactor_capturing_logs();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Paired".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://pairing-outrun", "manual"),
        managed: true,
        reply: Some(Reply::new(70)),
    });
    collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "awaiting_tv").is_some()
    })
    .await;
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            id,
            "Added",
            mock_config("mock://added-meanwhile"),
        )),
        reply: Some(Reply::new(71)),
    });
    let seen = collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 71)),
        None,
        "the add is taken while the pairing runs"
    );

    client.send(InEvent::PairingUpdate {
        id,
        update: tisvlay_world::PairingUpdate::ConfigReady(pairing_config(
            "mock://pairing-outrun",
            "manual",
        )),
    });
    // Behind the config: its reply comes once the config has been handled.
    client.command(Command::SetVolume {
        id,
        level: 1,
        reply: Some(Reply::new(72)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 72)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 72)),
        None,
        "the added TV takes commands"
    );
    assert!(
        !seen
            .iter()
            .any(|e| is_publish_on(e, "/meta/identity").is_some_and(|p| p["name"] == "Paired")),
        "no TV is enrolled from the pairing: {seen:#?}"
    );
    assert!(logs.contain("pairing outcome had no home, dropped"));

    client.command(Command::CancelPair {
        id,
        reply: Some(Reply::new(73)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 73)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 73)),
        Some(tisvlay_protocol::error::ErrorCode::PairingNotFound),
        "the session ended"
    );
}

/// A connected TV whose pairing prompt waits for an answer, for a re-pair.
async fn add_manually_paired_tv(
    effects: &mut tokio::sync::mpsc::UnboundedReceiver<WireEffect>,
    client: &tisvlay_world::WorldClient,
    address: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", pairing_config(address, "manual"))),
        reply: Some(Reply::new(1)),
    });
    collect_until(effects, |e| link_connected(e, true)).await;
    id
}

/// The one `failed` sample on `key` in `seen`, checked as a removal's.
fn removal_terminal(seen: &[WireEffect], key: &str, attempt: Uuid) {
    let failed: Vec<_> = seen
        .iter()
        .filter_map(|e| progress_on(e, key, "failed"))
        .collect();
    assert_eq!(failed.len(), 1, "one terminal: {seen:#?}");
    assert_eq!(failed[0]["code"], "pairing.cancelled");
    assert_eq!(failed[0]["attempt"], attempt.to_string());
}

/// Removing a TV ends a re-pair under way for it with a terminal sample,
/// so a client following the pairing stops waiting, and only the one: the
/// cancelled vendor session's own failure has no session left to report.
#[tokio::test]
async fn removing_a_tv_fails_the_re_pair_under_way() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_manually_paired_tv(&mut effects, &client, "mock://removed").await;
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::RePair {
        id,
        attempt,
        reply: Some(Reply::new(2)),
    });
    collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "awaiting_tv").is_some()
    })
    .await;

    client.command(Command::RemoveTv {
        id,
        reply: Some(Reply::new(3)),
    });
    let mut seen = collect_until(&mut effects, |e| reply_to(e, 3)).await;
    // A later step's reply: the vendor session's failure has come by then.
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.command(Command::SetVolume {
        id: Uuid::new_v4(),
        level: 1,
        reply: Some(Reply::new(4)),
    });
    seen.extend(collect_until(&mut effects, |e| reply_to(e, 4)).await);
    removal_terminal(&seen, &progress_key, attempt);
}

/// The same for a removal right behind the re-pair's start, before the
/// vendor session has reported in.
#[tokio::test]
async fn removing_a_tv_behind_its_re_pair_fails_the_pairing() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_manually_paired_tv(&mut effects, &client, "mock://removed-early").await;
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::RePair {
        id,
        attempt,
        reply: Some(Reply::new(2)),
    });
    client.command(Command::RemoveTv {
        id,
        reply: Some(Reply::new(3)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 3)).await;
    removal_terminal(&seen, &progress_key, attempt);
}

/// A vendor session that reports in for a pairing the world no longer has
/// (its TV was removed first) is cancelled, not left with its prompt up.
#[tokio::test]
async fn a_vendor_session_reporting_in_for_no_pairing_is_cancelled() {
    let (_effects, client, _handle) = spawn_reactor();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    client.send(InEvent::PairingUpdate {
        id: Uuid::new_v4(),
        update: tisvlay_world::PairingUpdate::Handle(tx),
    });
    let command = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the handle is answered or dropped within 5 s");
    assert!(
        matches!(command, Some(tisvlay_core::PairingCommand::Cancel)),
        "got {command:?}"
    );
}

/// Removing a freshly paired TV while its first dial is still verifying
/// the pairing ends that pairing with a terminal sample too.
#[tokio::test]
async fn removing_a_tv_fails_the_pairing_its_dial_was_verifying() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    handle.set_connect_delay(Duration::from_millis(600));
    client.command(Command::Pair {
        id,
        attempt,
        name: "Brief".into(),
        vendor: "mock".into(),
        config: pairing_config("mock://removed-verifying", "accept"),
        managed: true,
        reply: Some(Reply::new(2)),
    });
    wait_for_dials(&handle, "mock://removed-verifying", 1).await;

    client.command(Command::RemoveTv {
        id,
        reply: Some(Reply::new(3)),
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 3)).await;
    removal_terminal(&seen, &progress_key, attempt);
    // The dial's late outcome settles nothing.
    assert_quiet(&mut effects, Duration::from_millis(800), |e| {
        progress_on(e, &progress_key, "complete").is_some()
            || progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
}

/// PowerOn against a disconnected, wake-capable TV takes the wake path
/// (`wake_and_connect`) instead of erroring — the WoL flow's shape.
#[tokio::test]
async fn power_on_wakes_disconnected_tv() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://wake").await;
    assert_eq!(handle.connect_call_count("mock://wake"), 1);

    client.command(Command::PowerOff { id, reply: None });
    collect_until(&mut effects, |e| link_connected(e, false)).await;

    client.command(Command::PowerOn {
        id,
        restore_input: false,
        from_profile: false,
        reply: Some(Reply::new(20)),
    });
    let seen = collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            WireEffect::Reply {
                to: 20,
                result: Ok(_)
            }
        )),
        "wake-path PowerOn replies accepted"
    );
    assert_eq!(handle.connect_call_count("mock://wake"), 2);
    assert!(
        seen.iter()
            .any(|e| is_publish_on(e, "/state/power").is_some_and(|p| p["is_on"] == true)),
        "TV reports on after wake"
    );
}

/// System events flow through the profile to every managed, connected TV:
/// DPMS off blanks the panel, DPMS on restores it.
#[tokio::test]
async fn system_events_dispatch_profile_actions() {
    let (mut effects, client, _handle) = spawn_reactor();
    add_connected_tv(&mut effects, &client, "mock://prof").await;

    client.send(InEvent::System {
        event: SystemEvent::DpmsOff,
        connector: None,
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/power").is_some_and(|p| p["state"] == "screenoff")
    })
    .await;

    client.send(InEvent::System {
        event: SystemEvent::DpmsOn,
        connector: None,
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/power")
            .is_some_and(|p| p["state"] == "active" && p["is_screen_on"] == true)
    })
    .await;

    // Sanity: quiet afterwards — no action loops.
    assert_quiet(&mut effects, Duration::from_millis(200), |e| {
        is_publish_on(e, "/state/power").is_some()
    })
    .await;
}

/// A vendor-config patch refreshes transport facts even when no dial
/// follows: adding wake capability to a TV whose retry budget is spent
/// (off and unreachable — exactly the state you add a MAC in) must
/// light `supports_wake` up immediately, not at the next successful
/// dial.
#[tokio::test]
async fn config_patch_refreshes_wake_support_without_a_dial() {
    let (mut effects, client, handle) = spawn_reactor();
    let base = std::time::Instant::now();
    let id = Uuid::new_v4();
    let mut config = pairing_config("mock://wakeless", "manual");
    config.insert("refuse_connect", true);
    config.insert("wake", false);
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Wakeless", config)),
        reply: None,
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/link")
            .is_some_and(|p| p["supports_wake"] == false && p["connected"] == false)
    })
    .await;

    // Exhaust the dial budget so the TV sits disconnected with no
    // pending dial — the state where the old facts path never fired.
    for attempt in 1..=u64::from(tisvlay_world::CONNECT_MAX_ATTEMPTS) {
        client.tick(base + tisvlay_world::CONNECT_BACKOFF * u32::try_from(attempt).unwrap() * 2);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let dials_before = handle.connect_call_count("mock://wakeless");

    client.command(Command::UpdateConfig {
        id,
        patch: serde_json::from_value(serde_json::json!({ "wake": true })).unwrap(),
        reply: Some(Reply::new(31)),
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/link").is_some_and(|p| p["supports_wake"] == true)
    })
    .await;
    // The facts came from the patch, not from a fresh dial.
    assert_eq!(handle.connect_call_count("mock://wakeless"), dials_before);
}

/// A re-pair supersedes a dial already in flight on the old credentials:
/// the stale dial's outcome is dropped, the verification dial spawns, and
/// only its connect settles the pairing. Without the supersede the stale
/// dial would publish `complete` — having verified the old credentials —
/// and the verification dial would never run.
#[tokio::test]
async fn re_pair_supersedes_an_in_flight_dial() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");

    // Enrollment's dial stalls in connect: it's in flight when the
    // re-pair lands.
    handle.set_connect_delay(Duration::from_millis(600));
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            id,
            "Den",
            pairing_config("mock://superseded", "accept"),
        )),
        reply: Some(Reply::new(1)),
    });
    collect_until(&mut effects, |e| reply_to(e, 1)).await;
    client.command(Command::RePair {
        id,
        attempt,
        reply: Some(Reply::new(2)),
    });

    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "complete").is_some()
    })
    .await;
    assert_eq!(
        seen.iter()
            .find_map(|e| progress_on(e, &progress_key, "complete"))
            .map(|p| p["attempt"].clone()),
        Some(serde_json::json!(attempt.to_string())),
    );
    assert_eq!(
        handle.connect_call_count("mock://superseded"),
        2,
        "the stale dial and the verification dial both connected"
    );
    // The stale dial's late outcome, if still in flight, settles nothing.
    assert_quiet(&mut effects, Duration::from_millis(800), |e| {
        progress_on(e, &progress_key, "complete").is_some()
    })
    .await;
}

/// A re-pair keeps the TV in the store throughout: while the
/// verification dial runs, and after it fails. Only a fresh enrollment
/// is withheld from the store until verified.
#[tokio::test]
async fn failed_re_pair_keeps_the_tv_in_the_store() {
    let (mut effects, mut store, client, _handle) = spawn_reactor_with_store();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            id,
            "Den",
            pairing_config("mock://repair-fails", "accept"),
        )),
        reply: Some(Reply::new(1)),
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    // The verification dial will be refused.
    client.command(Command::UpdateConfig {
        id,
        patch: serde_json::from_value(serde_json::json!({ "refuse_connect": true })).unwrap(),
        reply: Some(Reply::new(2)),
    });
    collect_until(&mut effects, |e| reply_to(e, 2)).await;
    let mut last = drain_snapshots(&mut store).pop();

    client.command(Command::RePair {
        id,
        attempt: Uuid::new_v4(),
        reply: Some(Reply::new(3)),
    });
    collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
    // A later step's reply proves the failure step's effects all went out.
    client.command(Command::SetVolume {
        id: Uuid::new_v4(),
        level: 1,
        reply: Some(Reply::new(4)),
    });
    collect_until(&mut effects, |e| reply_to(e, 4)).await;

    let since = drain_snapshots(&mut store);
    for snapshot in &since {
        assert!(
            snapshot.tv.iter().any(|tv| tv.id == id),
            "a snapshot taken during the re-pair dropped the TV"
        );
    }
    last = since.into_iter().last().or(last);
    assert!(
        last.expect("adding the TV persisted it")
            .tv
            .iter()
            .any(|tv| tv.id == id),
        "the store no longer holds the TV after a failed re-pair"
    );
}

/// An update in the same batch as the create it follows applies: the
/// body published last is the updated one.
#[tokio::test]
async fn update_profile_in_the_create_batch_applies() {
    let id = Uuid::new_v4();
    let mut created = SystemProfileConfig::full_default();
    created.name = "Created".into();
    let mut updated = created.clone();
    updated.name = "Updated".into();
    let (mut effects, _client, _handle) = spawn_reactor_after(|client| {
        client.command(Command::AddProfile {
            record: Box::new(ProfileRecord { id, body: created }),
            reply: Some(Reply::new(1)),
        });
        client.command(Command::UpdateProfile {
            id,
            body: Box::new(updated),
            reply: Some(Reply::new(2)),
        });
    });
    let seen = collect_until(&mut effects, |e| reply_to(e, 2)).await;
    assert!(
        seen.iter()
            .all(|e| reply_err_code(e, 1).is_none() && reply_err_code(e, 2).is_none()),
        "both commands succeed: {seen:#?}"
    );
    let key = format!("tisvlay/test/profile/system/{id}");
    let last_name = seen
        .iter()
        .rev()
        .find_map(|e| match e {
            WireEffect::Publish { key: k, payload } if *k == key => Some(payload["name"].clone()),
            _ => None,
        })
        .expect("the profile was published");
    assert_eq!(last_name, "Updated");
}

fn with(mut config: VendorConfig, key: &str, value: &str) -> VendorConfig {
    config.insert(key, value);
    config
}

/// The published display row for `label`, if this effect is a vendor-rows
/// publish carrying one.
fn vendor_row(effect: &WireEffect, label: &str) -> Option<String> {
    is_publish_on(effect, "/meta/vendor")?["config"]
        .as_array()?
        .iter()
        .find(|row| row[0] == label)
        .and_then(|row| row[1].as_str().map(str::to_string))
}

/// A pairing dial reads the device's link MAC and fills an unset `mac`,
/// canonicalized — and the config-derived facts refresh at once (the
/// display rows republish), not at the next dial.
#[tokio::test]
async fn pair_fills_an_unset_mac_from_the_device() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Office".into(),
        vendor: "mock".into(),
        config: with(
            pairing_config("mock://routed", "accept"),
            "link_mac",
            "84-90-0a-63-a9-94",
        ),
        managed: true,
        reply: Some(Reply::new(1)),
    });
    let mut report = None;
    let mut filled = false;
    collect_until(&mut effects, |e| {
        if let Some(complete) = progress_on(e, &progress_key, "complete") {
            report = Some(complete["link_mac"].clone());
        }
        filled |= vendor_row(e, "MAC").as_deref() == Some("84:90:0A:63:A9:94");
        report.is_some() && filled
    })
    .await;
    assert_eq!(
        report,
        Some(serde_json::json!({
            "reported": "84:90:0A:63:A9:94",
            "outcome": { "kind": "filled" },
        }))
    );
    assert_eq!(handle.link_mac_call_count("mock://routed"), 1);
}

/// A configured MAC — typed, or auto-filled by ARP — is never overwritten
/// by the device's report.
#[tokio::test]
async fn pair_keeps_a_configured_mac() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    let config = with(
        with(
            pairing_config("mock://typed", "accept"),
            "mac",
            "64:E4:A5:6C:AB:B4",
        ),
        "link_mac",
        "84:90:0A:63:A9:94",
    );
    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Office".into(),
        vendor: "mock".into(),
        config,
        managed: true,
        reply: Some(Reply::new(1)),
    });
    let seen = collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "complete").is_some()
    })
    .await;
    assert_eq!(
        seen.iter()
            .find_map(|e| progress_on(e, &progress_key, "complete"))
            .map(|p| p["link_mac"].clone()),
        Some(serde_json::json!({
            "reported": "84:90:0A:63:A9:94",
            "outcome": { "kind": "differs", "configured": "64:E4:A5:6C:AB:B4" },
        }))
    );
    assert!(
        seen.iter()
            .all(|e| vendor_row(e, "MAC").as_deref() != Some("84:90:0A:63:A9:94")),
        "the device's MAC must not replace the configured one"
    );
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        vendor_row(e, "MAC").as_deref() == Some("84:90:0A:63:A9:94")
    })
    .await;
}

/// Only pairing dials read the link MAC: an ordinary enrollment dial
/// never asks.
#[tokio::test]
async fn plain_dial_never_reads_the_link_mac() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = Uuid::new_v4();
    client.command(Command::AddTv {
        record: Box::new(tv_record(
            id,
            "Den",
            with(mock_config("mock://plain"), "link_mac", "84:90:0A:63:A9:94"),
        )),
        reply: Some(Reply::new(1)),
    });
    collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert_eq!(handle.link_mac_call_count("mock://plain"), 0);
}

/// Commands apply in arrival order across families, each seeing the
/// ones before it: a profile deleted ahead of an assignment is gone by
/// the time the assignment runs, so the delete isn't refused as in use
/// and the assignment is refused as naming no profile.
#[tokio::test]
async fn commands_apply_in_arrival_order() {
    let tv = Uuid::new_v4();
    let profile = Uuid::new_v4();
    let mut body = SystemProfileConfig::full_default();
    body.name = "Evening".into();
    let record = tv_record(tv, "Den", mock_config("mock://ordered"));
    let mut stored = tisvlay_world::StoreSnapshot::default();
    stored.tv.push(record.clone());
    stored.system_profile.push(ProfileRecord {
        id: profile,
        body: body.clone(),
    });
    let (mut effects, _store, _client, _handle) = spawn_seeded_reactor(
        stored,
        vec![
            Command::AddProfile {
                record: Box::new(ProfileRecord { id: profile, body }),
                reply: None,
            },
            Command::AddTv {
                record: Box::new(record.clone()),
                reply: None,
            },
        ],
        |client| {
            client.command(Command::DeleteProfile {
                id: profile,
                reply: Some(Reply::new(1)),
            });
            client.command(Command::SetSystemProfile {
                id: tv,
                profile: Some(profile),
                reply: Some(Reply::new(2)),
            });
            client.command(Command::AddTv {
                record: Box::new(record),
                reply: Some(Reply::new(3)),
            });
        },
    );
    let seen = collect_until(&mut effects, |e| reply_to(e, 3)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 1)),
        None,
        "delete"
    );
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 2)),
        Some(tisvlay_protocol::error::ErrorCode::ProfileNotFound),
        "assign"
    );
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 3)),
        Some(tisvlay_protocol::error::ErrorCode::TvExists),
        "a second add of the same TV"
    );
}

/// A fresh pairing whose verification dial fails rolls the TV back, and
/// the rollback releases the TV's route monitoring with its keys.
#[tokio::test]
async fn a_rolled_back_pairing_releases_its_route() {
    let (mut effects, mut routes, client, _handle) = spawn_reactor_with_routes();
    let id = Uuid::new_v4();
    let progress_key = format!("tisvlay/test/pairing/{id}/progress");
    let mut config = pairing_config("mock://rolled-back", "accept");
    config.insert("refuse_connect", true);
    client.command(Command::Pair {
        id,
        attempt: Uuid::new_v4(),
        name: "Office".into(),
        vendor: "mock".into(),
        config,
        managed: true,
        reply: Some(Reply::new(1)),
    });
    collect_until(&mut effects, |e| {
        progress_on(e, &progress_key, "failed").is_some()
    })
    .await;
    settle(&mut effects, &client, 2).await;
    let released = std::iter::from_fn(|| routes.try_recv().ok())
        .any(|request| matches!(request, tisvlay_world::RouteRequest::Forget { tv } if tv == id));
    assert!(released, "the rollback released the TV's route");
}

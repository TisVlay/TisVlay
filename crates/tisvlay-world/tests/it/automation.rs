//! A TV's automation: the derived projection on `meta/config` that says
//! whether the automation set up for the TV can do its job.

use crate::support;

use std::time::{Duration, Instant};

use support::*;
use tisvlay_core::SystemProfileConfig;
use tisvlay_world::{Command, InEvent, ProfileRecord, Reply, SystemEvent, WireEffect, WorldClient};
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

fn shows(effect: &WireEffect, automation: &str) -> bool {
    is_publish_on(effect, "/meta/config").is_some_and(|p| p["automation"] == automation)
}

async fn wait_automation(effects: &mut UnboundedReceiver<WireEffect>, automation: &str) {
    collect_until(effects, |e| shows(e, automation)).await;
}

fn arm(client: &WorldClient, armed: &[Uuid]) {
    client.send(InEvent::Stream {
        armed: armed.to_vec(),
    });
}

/// Blank the TV as a profile would, or as a person would, on a mock that
/// ignores the blank: the verify spends its budget and gives up.
async fn a_blank_that_doesnt_take(
    effects: &mut UnboundedReceiver<WireEffect>,
    client: &WorldClient,
    id: Uuid,
    from_profile: bool,
    t0: Instant,
) {
    client.tick(t0);
    if from_profile {
        client.send(InEvent::System {
            event: SystemEvent::DpmsOff,
            connector: None,
        });
    } else {
        client.command(Command::SetScreen {
            id,
            on: false,
            restore_input: false,
            from_profile: false,
            reply: None,
        });
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.tick(t0 + Duration::from_millis(400));
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.tick(t0 + Duration::from_millis(800));
    collect_until(effects, |e| {
        is_publish_on(e, "event/dispatch-failed").is_some()
    })
    .await;
}

/// A managed TV follows; unmanaged, it's out of play, and back in once
/// managed again.
#[tokio::test]
async fn a_managed_tv_follows_and_an_unmanaged_one_is_out_of_play() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = Uuid::new_v4();
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", mock_config("mock://stands"))),
        reply: None,
    });
    let seen = collect_until(&mut effects, |e| link_connected(e, true)).await;
    assert!(
        seen.iter().any(|e| shows(e, "automated")),
        "a fresh managed TV follows: {seen:#?}"
    );

    client.command(Command::SetManaged {
        id,
        managed: false,
        reply: None,
    });
    wait_automation(&mut effects, "unmanaged").await;
    client.command(Command::SetManaged {
        id,
        managed: true,
        reply: None,
    });
    wait_automation(&mut effects, "automated").await;
}

/// A stream that arms the TV holds it, for as long as it does.
#[tokio::test]
async fn a_stream_holds_the_tv() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://stream-paused").await;
    arm(&client, &[id]);
    wait_automation(&mut effects, "paused").await;
    arm(&client, &[]);
    wait_automation(&mut effects, "automated").await;
}

/// A TV on another input than its primary, under a profile that automates
/// only on the primary, is paused until it's switched back.
#[tokio::test]
async fn another_input_holds_the_tv() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://input-paused").await;
    // The mock sits on HDMI_1; the primary is HDMI_2.
    client.command(Command::SetPrimaryInput {
        id,
        input: Some("HDMI_2".into()),
        reply: None,
    });
    let mut body = SystemProfileConfig::full_default();
    body.name = "On primary".into();
    body.automate_when = Some(tisvlay_core::AutomateWhen::OnPrimary);
    let profile = Uuid::new_v4();
    client.command(Command::AddProfile {
        record: Box::new(ProfileRecord { id: profile, body }),
        reply: None,
    });
    client.command(Command::SetSystemProfile {
        id,
        profile: Some(profile),
        reply: None,
    });
    wait_automation(&mut effects, "paused").await;

    client.command(Command::SwitchInput {
        id,
        input: "HDMI_2".into(),
        reply: None,
    });
    wait_automation(&mut effects, "automated").await;
}

/// An eligible TV whose route is known gone is unreachable, and follows again
/// once it's back.
#[tokio::test]
async fn an_unreachable_automated_tv_is_blocked() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://unreachable").await;
    client.send(InEvent::RouteResolved {
        tv: id,
        interface: Some("eth0".into()),
    });
    settle(&mut effects, &client, 20).await;
    client.send(InEvent::RouteResolved {
        tv: id,
        interface: None,
    });
    wait_automation(&mut effects, "unreachable").await;
    client.send(InEvent::RouteResolved {
        tv: id,
        interface: Some("eth0".into()),
    });
    wait_automation(&mut effects, "automated").await;
}

/// A TV whose link dropped unannounced, with its route still there, can't
/// be reached either: it may well be on, and nothing arrives until a dial
/// lands. It is automated again once one does.
#[tokio::test]
async fn a_tv_in_an_outage_is_unreachable() {
    let (mut effects, client, handle) = spawn_reactor();
    add_connected_tv(&mut effects, &client, "mock://outage-stands").await;
    let t0 = Instant::now();
    client.tick(t0);
    handle.set_unreachable("mock://outage-stands", true);
    handle.cut_link("mock://outage-stands");
    wait_automation(&mut effects, "unreachable").await;

    handle.set_unreachable("mock://outage-stands", false);
    client.tick(t0 + Duration::from_secs(600));
    wait_automation(&mut effects, "automated").await;
}

/// A TV that announced its standby and dropped its link, as a network TV
/// does, is no outage: a wake reaches it, and its automation stands as it
/// did.
#[tokio::test]
async fn a_tv_in_standby_isnt_unreachable() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://standby-stands").await;
    client.command(Command::PowerOff { id, reply: None });
    collect_until(&mut effects, |e| link_connected(e, false)).await;
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "unreachable")
    })
    .await;
}

/// An unmanaged TV that can't be reached stays out of play: nothing is on
/// its way to it.
#[tokio::test]
async fn an_unreachable_unmanaged_tv_isnt_blocked() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://unmanaged-away").await;
    set_managed(&mut effects, &client, id, false).await;
    client.send(InEvent::RouteResolved {
        tv: id,
        interface: Some("eth0".into()),
    });
    settle(&mut effects, &client, 20).await;
    client.send(InEvent::RouteResolved {
        tv: id,
        interface: None,
    });
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "unreachable")
    })
    .await;
}

/// A profile's action that doesn't take effect leaves the TV unresponsive, above
/// a stream's hold, until an action on the TV does take effect.
#[tokio::test]
async fn a_profiles_failed_action_breaks_until_one_takes() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://breaks").await;
    handle.set_screen_off_noop("mock://breaks", true);
    a_blank_that_doesnt_take(&mut effects, &client, id, true, Instant::now()).await;
    wait_automation(&mut effects, "unresponsive").await;

    // Worse than paused: a stream arming the TV doesn't hide it.
    arm(&client, &[id]);
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "paused")
    })
    .await;
    arm(&client, &[]);

    // The next action that takes, a person's here, ends it.
    handle.set_screen_off_noop("mock://breaks", false);
    let t0 = Instant::now() + Duration::from_secs(2);
    client.tick(t0);
    client.command(Command::SetScreen {
        id,
        on: false,
        restore_input: false,
        from_profile: false,
        reply: None,
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.tick(t0 + Duration::from_millis(400));
    wait_automation(&mut effects, "automated").await;
}

/// Any command the TV acknowledges ends it too, and so does unmanaging
/// the TV, which starts clean when it is managed again.
#[tokio::test]
async fn an_acknowledged_command_or_unmanaging_ends_unresponsive() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://acks").await;
    handle.set_screen_off_noop("mock://acks", true);
    a_blank_that_doesnt_take(&mut effects, &client, id, true, Instant::now()).await;
    wait_automation(&mut effects, "unresponsive").await;
    client.command(Command::SetVolume {
        id,
        level: 12,
        reply: Some(Reply::new(70)),
    });
    wait_automation(&mut effects, "automated").await;

    // The world's clock has moved on past the first try's ticks.
    let later = Instant::now() + Duration::from_secs(10);
    a_blank_that_doesnt_take(&mut effects, &client, id, true, later).await;
    wait_automation(&mut effects, "unresponsive").await;
    set_managed(&mut effects, &client, id, false).await;
    set_managed(&mut effects, &client, id, true).await;
    let seen = collect_until(&mut effects, |e| shows(e, "automated")).await;
    assert!(
        !seen.iter().any(|e| shows(e, "unresponsive")),
        "managed again, the TV starts clean: {seen:#?}"
    );
}

/// A person's action that doesn't take effect is answered to that person:
/// it isn't for the TV's automation to say.
#[tokio::test]
async fn a_persons_failed_action_doesnt_break() {
    let (mut effects, client, handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://manual-fails").await;
    handle.set_screen_off_noop("mock://manual-fails", true);
    a_blank_that_doesnt_take(&mut effects, &client, id, false, Instant::now()).await;
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "unresponsive")
    })
    .await;
}

/// Wake the TV as a profile would.
fn profile_wake(client: &WorldClient, id: Uuid) {
    client.command(Command::PowerOn {
        id,
        restore_input: false,
        from_profile: true,
        reply: None,
    });
}

/// Let the three dials after `before` fail, each tick ending the backoff
/// the failure before it set.
async fn spend_dial_budget(
    client: &WorldClient,
    handle: &tisvlay_mock::MockHandle,
    address: &str,
    before: usize,
    t0: Instant,
) {
    for n in 1..=3 {
        wait_for_dials(handle, address, before + n).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        client.tick(t0 + Duration::from_secs(4) * n as u32);
    }
}

/// A connected network TV that announces its standby and drops its link.
async fn tv_in_standby(
    effects: &mut UnboundedReceiver<WireEffect>,
    client: &WorldClient,
    handle: &tisvlay_mock::MockHandle,
    address: &str,
) -> Uuid {
    let id = add_connected_tv(effects, client, address).await;
    handle.inject_power_state(address, tisvlay_core::PowerState::Standby);
    collect_until(effects, |e| {
        is_publish_on(e, "/state/power").is_some_and(|p| p["state"] == "standby")
    })
    .await;
    handle.cut_link(address);
    collect_until(effects, |e| link_connected(e, false)).await;
    id
}

/// A local-device TV that isn't on its bus: its first dials go unanswered.
fn absent_local_tv(client: &WorldClient, handle: &tisvlay_mock::MockHandle, address: &str) -> Uuid {
    let id = Uuid::new_v4();
    let mut config = mock_config(address);
    config.insert("local_device", "/dev/cec-absent");
    handle.set_unreachable(address, true);
    client.command(Command::AddTv {
        record: Box::new(tv_record(id, "Den", config)),
        reply: None,
    });
    id
}

/// A profile's wake that nothing answers, as for a TV unplugged from the
/// wall, leaves the TV unreachable and never unresponsive: it wasn't there
/// to comply. It is automated again once a dial lands.
#[tokio::test]
async fn a_wake_nothing_answers_leaves_the_tv_unreachable() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://unplugged";
    let id = tv_in_standby(&mut effects, &client, &handle, address).await;
    handle.set_unreachable(address, true);
    let t0 = Instant::now();
    client.tick(t0);
    profile_wake(&client, id);
    spend_dial_budget(&client, &handle, address, 1, t0).await;
    let seen = collect_until(&mut effects, |e| shows(e, "unreachable")).await;
    assert!(
        seen.iter().any(|e| phase_published(e, "failed")),
        "the wake reports failed: {seen:#?}"
    );
    assert!(
        !seen.iter().any(|e| shows(e, "unresponsive")),
        "nothing answered, so nothing failed to comply: {seen:#?}"
    );
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "unresponsive")
    })
    .await;

    handle.set_unreachable(address, false);
    client.tick(t0 + Duration::from_secs(600));
    wait_automation(&mut effects, "automated").await;
}

/// A wake the TV answers and stays off through is the TV not complying.
#[tokio::test]
async fn a_wake_the_tv_answers_and_ignores_is_unresponsive() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://stays-off";
    let id = tv_in_standby(&mut effects, &client, &handle, address).await;
    handle.set_initial_power_state_override(address, tisvlay_core::PowerState::Standby);
    profile_wake(&client, id);
    wait_automation(&mut effects, "unresponsive").await;
}

/// A wake whose dial the TV turns down got an answer too.
#[tokio::test]
async fn a_wake_the_tv_turns_down_is_unresponsive() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://turns-down";
    let id = tv_in_standby(&mut effects, &client, &handle, address).await;
    handle.set_key_rejected(address, true);
    let t0 = Instant::now();
    client.tick(t0);
    profile_wake(&client, id);
    spend_dial_budget(&client, &handle, address, 1, t0).await;
    let seen = collect_until(&mut effects, |e| shows(e, "unresponsive")).await;
    assert!(
        !seen.iter().any(|e| shows(e, "unreachable")),
        "the TV answered: {seen:#?}"
    );
}

/// What was last known of the TV wins: unresponsive after a blank that
/// didn't take, it is unreachable once a wake finds nothing answering.
#[tokio::test]
async fn an_unanswered_wake_replaces_unresponsive() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://then-unplugged";
    let id = add_connected_tv(&mut effects, &client, address).await;
    handle.set_screen_off_noop(address, true);
    a_blank_that_doesnt_take(&mut effects, &client, id, true, Instant::now()).await;
    wait_automation(&mut effects, "unresponsive").await;

    handle.inject_power_state(address, tisvlay_core::PowerState::Standby);
    handle.cut_link(address);
    collect_until(&mut effects, |e| link_connected(e, false)).await;
    handle.set_unreachable(address, true);
    let t0 = Instant::now() + Duration::from_secs(10);
    client.tick(t0);
    profile_wake(&client, id);
    spend_dial_budget(&client, &handle, address, 1, t0).await;
    wait_automation(&mut effects, "unreachable").await;
}

/// A local-device TV has no outage to say it: one that isn't on its bus
/// spends its dial budget, then nothing dials, and it is unreachable all
/// the same. A wake that goes unanswered leaves it so, a person's or a
/// profile's, and a dial that lands ends it.
#[tokio::test]
async fn a_local_device_tv_nothing_answers_is_unreachable() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://off-the-bus";
    let t0 = Instant::now();
    client.tick(t0);
    let id = absent_local_tv(&client, &handle, address);
    spend_dial_budget(&client, &handle, address, 0, t0).await;
    wait_automation(&mut effects, "unreachable").await;

    // Nothing dials it meanwhile.
    client.tick(t0 + Duration::from_secs(600));
    settle(&mut effects, &client, 40).await;
    assert_eq!(handle.connect_call_count(address), 3);

    let t1 = t0 + Duration::from_secs(700);
    client.tick(t1);
    profile_wake(&client, id);
    spend_dial_budget(&client, &handle, address, 3, t1).await;
    let seen = collect_until(&mut effects, |e| phase_published(e, "failed")).await;
    assert!(
        !seen.iter().any(|e| shows(e, "unresponsive")),
        "the wake found nobody: {seen:#?}"
    );
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "unresponsive") || shows(e, "automated")
    })
    .await;

    handle.set_unreachable(address, false);
    client.command(Command::Reconnect { id, reply: None });
    wait_automation(&mut effects, "automated").await;
}

/// A dial the TV turns down is an answer: the TV is no longer one nothing
/// answers for.
#[tokio::test]
async fn an_answer_that_refuses_ends_unanswered() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://back-and-refusing";
    let t0 = Instant::now();
    client.tick(t0);
    let id = absent_local_tv(&client, &handle, address);
    spend_dial_budget(&client, &handle, address, 0, t0).await;
    wait_automation(&mut effects, "unreachable").await;

    handle.set_unreachable(address, false);
    handle.set_key_rejected(address, true);
    client.command(Command::Reconnect { id, reply: None });
    wait_automation(&mut effects, "automated").await;
}

/// A profile's screen-on that rides a wake nothing answers dies with it,
/// observably, and isn't the TV failing to comply.
#[tokio::test]
async fn a_screen_on_riding_an_unanswered_wake_isnt_unresponsive() {
    let (mut effects, client, handle) = spawn_reactor();
    let address = "mock://dark-and-gone";
    let t0 = Instant::now();
    client.tick(t0);
    let id = absent_local_tv(&client, &handle, address);
    spend_dial_budget(&client, &handle, address, 0, t0).await;
    wait_automation(&mut effects, "unreachable").await;

    let t1 = t0 + Duration::from_secs(100);
    client.tick(t1);
    client.command(Command::SetScreen {
        id,
        on: true,
        restore_input: false,
        from_profile: true,
        reply: None,
    });
    spend_dial_budget(&client, &handle, address, 3, t1).await;
    let seen = collect_until(&mut effects, |e| {
        is_publish_on(e, "event/dispatch-failed").is_some()
    })
    .await;
    assert!(
        !seen.iter().any(|e| shows(e, "unresponsive")),
        "nobody was there to light the screen: {seen:#?}"
    );
    assert_quiet(&mut effects, Duration::from_millis(300), |e| {
        shows(e, "unresponsive")
    })
    .await;
}

/// A TV parked because its interface lost carrier waits for the network,
/// as one whose route went does, though the route is still in the table.
#[tokio::test]
async fn a_tv_parked_by_a_carrier_loss_waits_for_the_network() {
    let (mut effects, client, _handle) = spawn_reactor();
    let id = add_connected_tv(&mut effects, &client, "mock://cable-out").await;
    client.send(InEvent::RouteResolved {
        tv: id,
        interface: Some("eth0".into()),
    });
    settle(&mut effects, &client, 20).await;
    client.send(InEvent::Carrier {
        interface: "eth0".into(),
        up: false,
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/link")
            .is_some_and(|p| p["connected"] == false && p["waiting_for"] == "network")
    })
    .await;
    client.send(InEvent::Carrier {
        interface: "eth0".into(),
        up: true,
    });
    collect_until(&mut effects, |e| {
        is_publish_on(e, "/state/link")
            .is_some_and(|p| p["connected"] == true && p["waiting_for"].is_null())
    })
    .await;
}

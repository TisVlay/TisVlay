//! Connector matches the desktop probe makes itself are remembered: kept
//! on the TV's record, in effect again from the next start, and handed
//! back to the probe.

use crate::support;

use support::*;
use tisvlay_protocol::error::ErrorCode;
use tisvlay_world::{
    Command, InEvent, Reply, StoreEdit, StoreMsg, StoreSnapshot, StoredMatch, TvRecord, WireEffect,
    WorldClient,
};
use tokio::sync::mpsc::UnboundedReceiver;
use uuid::Uuid;

const HDMI_1: &str = "pci-0000:01:00.0/HDMI-A-1";
const HDMI_2: &str = "pci-0000:01:00.0/HDMI-A-2";

struct World {
    effects: UnboundedReceiver<WireEffect>,
    store: UnboundedReceiver<StoreMsg>,
    matches: UnboundedReceiver<StoredMatch>,
    client: WorldClient,
}

/// A world booted from `tvs` as its store, the way the daemon boots, with
/// the probe's outlet attached.
fn boot(tvs: Vec<TvRecord>) -> World {
    let stored = StoreSnapshot {
        tv: tvs,
        ..StoreSnapshot::default()
    };
    let commands = stored
        .tv
        .iter()
        .map(|tv| Command::AddTv {
            record: Box::new(tv.clone()),
            reply: None,
        })
        .collect();
    let (effects, store, matches, client, _handle) =
        spawn_seeded_reactor_with_matches(stored, commands);
    World {
        effects,
        store,
        matches,
        client,
    }
}

impl World {
    /// Wait out every effect so far; the snapshots persisted meanwhile.
    async fn settled(&mut self, barrier: u64) -> Vec<StoreSnapshot> {
        settle(&mut self.effects, &self.client, barrier).await;
        drain_snapshots(&mut self.store)
    }

    fn stored_matches(&mut self) -> Vec<StoredMatch> {
        std::iter::from_fn(|| self.matches.try_recv().ok()).collect()
    }

    fn matched(&self, tv: Uuid, connector: Option<&str>, remembered: bool) {
        self.client.send(InEvent::ConnectorMatched {
            tv,
            connector: connector.map(str::to_string),
            remembered,
        });
    }
}

fn identity_connector(effects: &[WireEffect], tv: Uuid) -> Option<serde_json::Value> {
    let key = format!("/tv/{tv}/meta/identity");
    effects
        .iter()
        .filter_map(|e| is_publish_on(e, &key))
        .next_back()
        .map(|identity| identity["connector"].clone())
}

/// The probe's own match is written to the TV's record once, a repeat of
/// it writes nothing, a match the setting made is not kept, and an ended
/// match leaves the record.
#[tokio::test]
async fn a_probe_match_is_stored_once_and_a_settings_match_never() {
    let tv = Uuid::new_v4();
    let mut w = boot(vec![tv_record(tv, "Den", mock_config("mock://den"))]);
    collect_until(&mut w.effects, |e| link_connected(e, true)).await;
    assert!(w.settled(1).await.is_empty());
    assert!(w.stored_matches().is_empty());

    w.matched(tv, Some(HDMI_1), true);
    let snapshots = w.settled(2).await;
    assert_eq!(snapshots.len(), 1, "{snapshots:#?}");
    assert_eq!(
        snapshots[0].tv[0].matched_connector.as_deref(),
        Some(HDMI_1)
    );
    w.matched(tv, Some(HDMI_1), true);
    assert!(w.settled(3).await.is_empty(), "a repeat writes nothing");

    w.matched(tv, Some(HDMI_2), false);
    let snapshots = w.settled(4).await;
    assert_eq!(snapshots.len(), 1, "{snapshots:#?}");
    assert_eq!(snapshots[0].tv[0].matched_connector, None);

    w.matched(tv, Some(HDMI_2), true);
    assert_eq!(
        w.settled(5).await[0].tv[0].matched_connector.as_deref(),
        Some(HDMI_2)
    );
    w.matched(tv, None, false);
    assert_eq!(w.settled(6).await[0].tv[0].matched_connector, None);
    assert!(
        w.stored_matches().is_empty(),
        "what the probe reported never flows back to it"
    );
}

/// A record's match is in effect from the start, before any probe pass:
/// on the identity, and handed to the probe before the reactor runs.
/// Booting from it writes nothing back.
#[tokio::test]
async fn a_stored_match_is_in_effect_from_the_start() {
    let tv = Uuid::new_v4();
    let mut record = tv_record(tv, "Den", mock_config("mock://den"));
    record.matched_connector = Some(HDMI_1.into());
    let mut w = boot(vec![record]);
    assert_eq!(
        w.stored_matches(),
        [StoredMatch {
            tv,
            connector: Some(HDMI_1.into())
        }],
        "queued by the boot step itself"
    );
    let seen = collect_until(&mut w.effects, |e| link_connected(e, true)).await;
    assert_eq!(identity_connector(&seen, tv), Some(HDMI_1.into()));
    assert!(w.settled(1).await.is_empty());
}

/// A record that holds a setting and a match, or a match that can't spell
/// a connector (hand edits both), boots without the match, and the next
/// write drops it.
#[tokio::test]
async fn a_stored_match_yields_to_the_setting_and_to_its_own_misspelling() {
    let (set, misspelled) = (Uuid::new_v4(), Uuid::new_v4());
    let mut with_setting = tv_record(set, "Den", mock_config("mock://den"));
    with_setting.display_connector = Some(HDMI_2.into());
    with_setting.matched_connector = Some(HDMI_1.into());
    let mut with_typo = tv_record(misspelled, "Hall", mock_config("mock://hall"));
    with_typo.matched_connector = Some("card1-HDMI-A-1".into());
    let mut w = boot(vec![with_setting, with_typo]);
    assert!(w.stored_matches().is_empty());
    let mut connected = 0;
    let seen = collect_until(&mut w.effects, |e| {
        connected += usize::from(link_connected(e, true));
        connected == 2
    })
    .await;
    for tv in [set, misspelled] {
        assert_eq!(
            identity_connector(&seen, tv),
            Some(serde_json::Value::Null),
            "{seen:#?}"
        );
    }
    let snapshots = w.settled(1).await;
    let last = snapshots.last().expect("the cleaned records are written");
    assert!(last.tv.iter().all(|tv| tv.matched_connector.is_none()));
    assert!(
        last.tv
            .iter()
            .any(|tv| tv.display_connector.as_deref() == Some(HDMI_2))
    );
}

/// A reload's hand edit of a stored match wins: it is in effect at once
/// and handed to the probe, changed or removed. One that can't spell a
/// connector refuses the reload, and a TV with a setting ignores it.
#[tokio::test]
async fn a_reload_applies_an_edited_match() {
    let (tv, set) = (Uuid::new_v4(), Uuid::new_v4());
    let mut record = tv_record(tv, "Den", mock_config("mock://den"));
    record.matched_connector = Some(HDMI_1.into());
    let mut with_setting = tv_record(set, "Hall", mock_config("mock://hall"));
    with_setting.display_connector = Some(HDMI_2.into());
    let base = StoreSnapshot {
        tv: vec![record.clone(), with_setting.clone()],
        ..StoreSnapshot::default()
    };
    let mut w = boot(base.tv.clone());
    let mut connected = 0;
    collect_until(&mut w.effects, |e| {
        connected += usize::from(link_connected(e, true));
        connected == 2
    })
    .await;
    w.stored_matches();

    let reload = |w: &World, base: &StoreSnapshot, tvs: Vec<TvRecord>, reply: u64| {
        w.client.command(Command::ReloadStore {
            edit: Ok(Box::new(StoreEdit {
                base: base.clone(),
                disk: StoreSnapshot {
                    tv: tvs,
                    ..StoreSnapshot::default()
                },
            })),
            reply: Some(Reply::new(reply)),
        });
    };

    let mut moved = record.clone();
    moved.matched_connector = Some(HDMI_2.into());
    let mut hinted = with_setting.clone();
    hinted.matched_connector = Some(HDMI_1.into());
    reload(&w, &base, vec![moved.clone(), hinted.clone()], 100);
    let seen = collect_until(&mut w.effects, |e| reply_to(e, 100)).await;
    assert!(seen.iter().all(|e| reply_err_code(e, 100).is_none()));
    let mut seen = seen;
    seen.extend(
        collect_until(&mut w.effects, |e| {
            is_publish_on(e, "/meta/identity").is_some()
        })
        .await,
    );
    assert_eq!(identity_connector(&seen, tv), Some(HDMI_2.into()));
    assert_eq!(
        w.stored_matches(),
        [StoredMatch {
            tv,
            connector: Some(HDMI_2.into())
        }],
        "the TV with a setting sends none"
    );
    let snapshots = w.settled(101).await;
    let last = snapshots.last().expect("the edit is in the next snapshot");
    let stored = |id: Uuid| last.tv.iter().find(|tv| tv.id == id).unwrap();
    assert_eq!(stored(tv).matched_connector.as_deref(), Some(HDMI_2));
    assert_eq!(stored(set).matched_connector, None);

    let base = StoreSnapshot {
        tv: vec![moved, hinted.clone()],
        ..StoreSnapshot::default()
    };
    let mut misspelled = record.clone();
    misspelled.matched_connector = Some("card1-HDMI-A-1".into());
    reload(&w, &base, vec![misspelled, hinted.clone()], 102);
    let seen = collect_until(&mut w.effects, |e| reply_to(e, 102)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 102)),
        Some(ErrorCode::InvalidField)
    );

    let mut forgotten = record;
    forgotten.matched_connector = None;
    reload(&w, &base, vec![forgotten, hinted], 103);
    let mut seen = collect_until(&mut w.effects, |e| reply_to(e, 103)).await;
    seen.extend(
        collect_until(&mut w.effects, |e| {
            is_publish_on(e, "/meta/identity").is_some()
        })
        .await,
    );
    assert_eq!(identity_connector(&seen, tv), Some(serde_json::Value::Null));
    assert_eq!(
        w.stored_matches(),
        [StoredMatch {
            tv,
            connector: None
        }]
    );
}

/// A TV's record never holds a setting and a match together. Setting the
/// connector drops the remembered match in the same write, before the
/// probe says anything, and a match the probe sent before it heard of the
/// setting is not remembered. `update-config` doesn't take the match.
#[tokio::test]
async fn a_setting_replaces_the_remembered_match_at_once() {
    let tv = Uuid::new_v4();
    let mut record = tv_record(tv, "Den", mock_config("mock://den"));
    record.matched_connector = Some(HDMI_1.into());
    let mut w = boot(vec![record]);
    collect_until(&mut w.effects, |e| link_connected(e, true)).await;

    w.client.command(Command::SetDisplayConnector {
        id: tv,
        connector: Some(HDMI_2.into()),
        reply: Some(Reply::new(10)),
    });
    collect_until(&mut w.effects, |e| reply_to(e, 10)).await;
    let snapshots = w.settled(11).await;
    assert_eq!(snapshots.len(), 1, "{snapshots:#?}");
    assert_eq!(
        snapshots[0].tv[0].display_connector.as_deref(),
        Some(HDMI_2)
    );
    assert_eq!(snapshots[0].tv[0].matched_connector, None);

    w.matched(tv, Some(HDMI_1), true);
    assert!(w.settled(12).await.is_empty(), "the late match isn't kept");

    w.client.command(Command::UpdateConfig {
        id: tv,
        patch: serde_json::from_value(serde_json::json!({ "matched_connector": HDMI_1 })).unwrap(),
        reply: Some(Reply::new(13)),
    });
    let seen = collect_until(&mut w.effects, |e| reply_to(e, 13)).await;
    assert_eq!(
        seen.iter().find_map(|e| reply_err_code(e, 13)),
        Some(ErrorCode::BadRequest)
    );
}

/// Clearing the setting forgets the match in effect, whoever made it: a
/// TV with no setting loses the match its record remembers, in the same
/// write, and the probe is told to drop it. A TV with a setting loses the
/// setting's match with the setting, which the probe ends itself. Either
/// way the identity carries no connector until the probe matches again,
/// and that match is remembered as any other.
#[tokio::test]
async fn clearing_the_setting_forgets_the_match() {
    let tv = Uuid::new_v4();
    let mut record = tv_record(tv, "Den", mock_config("mock://den"));
    record.matched_connector = Some(HDMI_1.into());
    let mut w = boot(vec![record]);
    collect_until(&mut w.effects, |e| link_connected(e, true)).await;
    w.stored_matches();

    let clear = |w: &World, reply: u64| {
        w.client.command(Command::SetDisplayConnector {
            id: tv,
            connector: None,
            reply: Some(Reply::new(reply)),
        });
    };
    clear(&w, 10);
    let mut seen = collect_until(&mut w.effects, |e| reply_to(e, 10)).await;
    seen.extend(
        collect_until(&mut w.effects, |e| {
            is_publish_on(e, "/meta/identity").is_some()
        })
        .await,
    );
    assert_eq!(identity_connector(&seen, tv), Some(serde_json::Value::Null));
    let snapshots = w.settled(11).await;
    assert_eq!(snapshots.len(), 1, "{snapshots:#?}");
    assert_eq!(snapshots[0].tv[0].matched_connector, None);
    assert_eq!(
        w.stored_matches(),
        [StoredMatch {
            tv,
            connector: None
        }]
    );

    w.matched(tv, Some(HDMI_2), true);
    assert_eq!(
        w.settled(12).await[0].tv[0].matched_connector.as_deref(),
        Some(HDMI_2)
    );

    // Under a setting the match is the setting's, and nothing is stored
    // for the probe to drop.
    w.client.command(Command::SetDisplayConnector {
        id: tv,
        connector: Some(HDMI_1.into()),
        reply: Some(Reply::new(13)),
    });
    collect_until(&mut w.effects, |e| reply_to(e, 13)).await;
    w.matched(tv, Some(HDMI_1), false);
    w.settled(14).await;
    clear(&w, 15);
    let mut seen = collect_until(&mut w.effects, |e| reply_to(e, 15)).await;
    seen.extend(
        collect_until(&mut w.effects, |e| {
            is_publish_on(e, "/meta/identity").is_some()
        })
        .await,
    );
    assert_eq!(identity_connector(&seen, tv), Some(serde_json::Value::Null));
    let snapshots = w.settled(16).await;
    let last = snapshots.last().expect("the cleared setting is written");
    assert_eq!(last.tv[0].display_connector, None);
    assert_eq!(last.tv[0].matched_connector, None);
    assert!(w.stored_matches().is_empty());

    // With neither, clearing changes nothing in the store.
    clear(&w, 17);
    collect_until(&mut w.effects, |e| reply_to(e, 17)).await;
    assert!(w.settled(18).await.is_empty());
}

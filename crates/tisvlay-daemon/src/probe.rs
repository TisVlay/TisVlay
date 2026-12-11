//! Desktop identity probe: decide which DRM connector each TV mirrors, from
//! the TV's display connector setting or, without one, by comparing each
//! connected display's EDID with the TV's reported identity. Settings and
//! identities are consumed from our own wire (the config and identity
//! keys), and the matches feed back into the world, where they scope DPMS
//! events per TV.
//!
//! A match the comparison made is remembered: the world keeps it on the
//! TV's record, and hands the probe each match it takes from the store, so
//! a TV is matched once and not again at each start.
//!
//! A connector is named by its stable spelling everywhere outside this
//! module's scan: the device its card hangs off, then the connector's own
//! name ([`spelling`]). The kernel's directory name leads with the card's
//! number, which follows driver probe order.

// External-input profile: this module handles EDID and sysfs data from the
// kernel, so indexing, arithmetic, string slicing and narrowing casts must
// be checked here (docs/build.md, Lint policy).
#![warn(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::string_slice,
    clippy::cast_possible_truncation
)]

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tisvlay_core::HardwareId;
use tisvlay_protocol::keys;
use tisvlay_protocol::payload::{self, StatePayload};
use tisvlay_world::{InEvent, StoredMatch, WorldClient, is_display_connector};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;
use zenoh::Session;
use zenoh::sample::SampleKind;
use zenoh_ext::{AdvancedSubscriberBuilderExt, HistoryConfig};

/// Where the probe looks and how often: the DRM sysfs root, the period of
/// its own passes and the poll period of the DPMS watchers it spawns.
#[derive(Debug, Clone)]
pub struct Displays {
    pub sysfs: PathBuf,
    pub probe_period: Duration,
    pub dpms_period: Duration,
}

/// One DRM connector directory as a scan finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Display {
    /// Its stable spelling: what settings, matches and DPMS events name
    /// it by.
    pub connector: String,
    /// Its directory under the root (`card1-HDMI-A-1`), as the kernel
    /// numbered its card this boot.
    pub dir: String,
    /// Whether its `status` reads `connected`. A powered-off TV drops its
    /// EDID link and reads `disconnected`.
    pub connected: bool,
    /// The display's EDID identity: present only while connected, with an
    /// EDID that parses.
    pub hardware_id: Option<HardwareId>,
}

/// A connector directory's name split into its card and the connector's
/// own name: `card1-HDMI-A-1` is `card1` and `HDMI-A-1`. `None` for the
/// root's other entries (the cards themselves, render nodes, `version`).
fn split_dir(name: &str) -> Option<(&str, &str)> {
    let (card, own) = name.split_once('-')?;
    let number = card.strip_prefix("card")?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) && !own.is_empty())
        .then_some((card, own))
}

/// The stable name of the device a card hangs off: its bus and its address
/// there (`pci-0000:01:00.0`), read from the card's `device` link. An
/// address is unique on its bus and doesn't follow probe order, where the
/// card's number does. A virtio device is itself numbered in probe order,
/// so the device beneath it stands in. A card with no parent device has
/// nothing steadier than its own name.
fn card_device(root: &Path, card: &str) -> String {
    let Ok(mut device) = std::fs::canonicalize(root.join(card).join("device")) else {
        return card.to_string();
    };
    loop {
        let bus = std::fs::canonicalize(device.join("subsystem"))
            .ok()
            .and_then(|bus| Some(bus.file_name()?.to_string_lossy().into_owned()));
        if bus.as_deref() == Some("virtio")
            && let Some(parent) = device.parent()
        {
            device = parent.to_path_buf();
            continue;
        }
        let Some(address) = device.file_name().map(|name| name.to_string_lossy()) else {
            return card.to_string();
        };
        return match bus {
            Some(bus) => format!("{bus}-{address}"),
            None => address.into_owned(),
        };
    }
}

/// A connector's stable spelling: its card's device, a slash, and the
/// connector's own name (`pci-0000:01:00.0/HDMI-A-1`). Neither part can
/// hold a slash, and both hold hyphens.
fn spelling(device: &str, own: &str) -> String {
    format!("{device}/{own}")
}

/// Every connector directory under `root`, by spelling. `None` when the
/// root can't be listed: nothing is known then, which is not the same as
/// no connectors.
pub(crate) fn scan(root: &Path) -> Option<Vec<Display>> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut devices: HashMap<String, String> = HashMap::new();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.file_name().to_string_lossy().into_owned();
        let Some((card, own)) = split_dir(&dir) else {
            continue;
        };
        let device = devices
            .entry(card.to_string())
            .or_insert_with(|| card_device(root, card));
        let connector = spelling(device, own);
        let path = entry.path();
        let connected = std::fs::read_to_string(path.join("status"))
            .map(|s| s.trim() == "connected")
            .unwrap_or(false);
        let hardware_id = connected
            .then(|| std::fs::read(path.join("edid")).ok())
            .flatten()
            .filter(|edid| !edid.is_empty())
            .and_then(|edid| match parse_hardware_id(&edid) {
                Ok(hardware_id) => Some(hardware_id),
                Err(e) => {
                    debug!(%connector, error = %e, "EDID parse failed");
                    None
                }
            });
        out.push(Display {
            connector,
            dir,
            connected,
            hardware_id,
        });
    }
    out.sort_by(|a, b| (&a.connector, &a.dir).cmp(&(&b.connector, &b.dir)));
    // Two cards on one device would spell a connector alike; the first
    // directory by name keeps the spelling.
    out.dedup_by(|later, first| {
        let same = later.connector == first.connector;
        if same {
            debug!(connector = %later.connector, dir = %later.dir, "connector spelled like another, skipped");
        }
        same
    });
    Some(out)
}

/// The directory under `root` of the connector spelled `connector`, as the
/// cards are numbered now.
pub(crate) fn resolve(root: &Path, connector: &str) -> Option<PathBuf> {
    let (device, own) = connector.split_once('/')?;
    let mut found: Vec<String> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|dir| {
            split_dir(dir)
                .is_some_and(|(card, dir_own)| dir_own == own && card_device(root, card) == device)
        })
        .collect();
    found.sort();
    found.first().map(|dir| root.join(dir))
}

/// Short names for a scan's connectors, for people: the connector's own
/// name, or its directory's where two cards each have one of that name.
/// They are this boot's, and identify nothing.
pub(crate) fn labels(displays: &[Display]) -> Vec<String> {
    let own = |display: &Display| split_dir(&display.dir).map(|(_, own)| own.to_string());
    displays
        .iter()
        .map(|display| match own(display) {
            Some(name)
                if displays
                    .iter()
                    .filter(|other| own(other).as_ref() == Some(&name))
                    .count()
                    == 1 =>
            {
                name
            }
            _ => display.dir.clone(),
        })
        .collect()
}

fn parse_hardware_id(edid: &[u8]) -> Result<HardwareId, edidkit::EdidError> {
    let parsed = edidkit::Edid::parse(edid)?;
    let product = parsed.product();
    let manufacturer =
        (!product.manufacturer_id.is_empty()).then(|| product.manufacturer_id.clone());
    let model = product
        .monitor_name
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| (product.product_code != 0).then(|| format!("{:04X}", product.product_code)));
    let serial = product
        .monitor_serial
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| (product.serial_number != 0).then(|| product.serial_number.to_string()));
    Ok(HardwareId {
        manufacturer,
        model,
        serial,
    })
}

/// Manufacturer is the anchor (both sides agree); model/serial often
/// diverge in practice (EDID monitor-name vs product-level model, EDID
/// boilerplate serials), so they only contribute to the score.
fn identity_matches(tv: &HardwareId, edid: &HardwareId) -> bool {
    match (&tv.manufacturer, &edid.manufacturer) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// What an equal serial adds to a score. No two units share one, so a
/// score that includes it is one no other TV can reach on that display.
const SERIAL_SCORE: u32 = 2;

fn match_score(tv: &HardwareId, edid: &HardwareId) -> u32 {
    let mut score: u32 = 0;
    if let (Some(a), Some(b)) = (&tv.model, &edid.model)
        && a == b
    {
        score = score.saturating_add(1);
    }
    if let (Some(a), Some(b)) = (&tv.serial, &edid.serial)
        && a == b
    {
        score = score.saturating_add(SERIAL_SCORE);
    }
    score
}

/// What the probe knows of a TV, from either of its keys.
#[derive(Debug, Default)]
struct Tv {
    /// Its reported identity, once one named a manufacturer.
    identity: Option<HardwareId>,
    /// Its display connector setting.
    setting: Option<String>,
}

/// A TV's standing match.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Match {
    connector: String,
    basis: Basis,
}

/// What a match rests on.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Basis {
    /// The TV's display connector setting.
    Setting,
    /// The probe's own EDID comparison, on this run or an earlier one:
    /// the match the store remembers. `display` is the display the
    /// connector last showed on this run, and `None` until it shows one.
    Edid { display: Option<HardwareId> },
}

/// A TV gaining or (`None`) losing its connector, or keeping it on
/// another basis.
type Change = (Uuid, Option<String>);

/// Whether `score` on another display beats a match that stands at
/// `standing`. A match with no standing score (its connector shows no
/// display, or its TV has reported no make) is beaten only by a score that
/// includes the serial: a serial says which unit a display is, where a
/// model is shared by every TV of that model.
fn beats(score: u32, standing: Option<u32>) -> bool {
    match standing {
        Some(standing) => score > standing,
        None => score >= SERIAL_SCORE,
    }
}

/// Which TV mirrors which connector.
///
/// A TV with a display connector setting is matched to that connector
/// while its directory exists, whatever any EDID says and with or without
/// a reported identity, and the connector isn't offered to other TVs.
///
/// The rest are matched by EDID, once: an unmatched TV takes an unclaimed
/// connected display of its make ([`Self::assign`]), and that match is
/// remembered. A pass leaves it alone, and so does a restart, which
/// starts from the matches the store kept ([`Self::remember`]). It stands
/// through its display reading `disconnected` (a powered-off TV drops its
/// EDID link), its connector's directory being absent and its TV not
/// having reported yet. It ends when its TV is removed, a setting takes
/// the TV or the connector, the connector shows a display of another make
/// than the TV reports, or a display that scores strictly higher for the
/// TV turns up elsewhere.
#[derive(Debug, Default)]
pub(crate) struct Matcher {
    tvs: BTreeMap<Uuid, Tv>,
    matches: BTreeMap<Uuid, Match>,
    /// TVs whose setting names no connector, as of the last pass: the
    /// warning is logged when one joins.
    unmet: BTreeSet<Uuid>,
}

impl Matcher {
    /// A TV's identity sample. An identity without a manufacturer can't
    /// anchor a match and is not kept, so a connect that reports less
    /// than the last one changes nothing.
    pub(crate) fn set_identity(&mut self, tv: Uuid, identity: HardwareId) {
        let known = self.tvs.entry(tv).or_default();
        if identity.manufacturer.is_some() {
            known.identity = Some(identity);
        }
    }

    /// A TV's display connector setting. One that can't spell a connector
    /// (a hand edit of the store; the rpcs refuse it) is left out.
    pub(crate) fn set_setting(&mut self, tv: Uuid, setting: Option<String>) {
        let setting = setting.filter(|name| {
            let usable = is_display_connector(name);
            if !usable {
                warn!(%tv, setting = %name, "ignoring a display connector setting that can't name a connector");
            }
            usable
        });
        self.tvs.entry(tv).or_default().setting = setting;
    }

    /// The match the store holds for a TV: what an earlier run remembered,
    /// or what a hand edit made of it (`None`: removed, as it also is when
    /// a client clears the display connector, so the TV is matched
    /// afresh). It becomes the TV's standing match. The world
    /// hands over a match only for a TV with no setting, so one the probe
    /// still knows of is out of date, and its config sample is on the way.
    /// A removed match leaves a setting's alone.
    pub(crate) fn remember(&mut self, tv: Uuid, connector: Option<String>) {
        let known = self.tvs.entry(tv).or_default();
        match connector {
            Some(connector) => {
                known.setting = None;
                self.matches.insert(
                    tv,
                    Match {
                        connector,
                        basis: Basis::Edid { display: None },
                    },
                );
            }
            None if known.setting.is_none() => {
                self.matches.remove(&tv);
            }
            None => {}
        }
    }

    /// The connector a TV is matched to.
    pub(crate) fn connector(&self, tv: &Uuid) -> Option<String> {
        self.matches.get(tv).map(|held| held.connector.clone())
    }

    /// Whether a TV's match is the probe's own, which the store keeps.
    pub(crate) fn remembers(&self, tv: &Uuid) -> bool {
        self.matches
            .get(tv)
            .is_some_and(|held| held.basis != Basis::Setting)
    }

    pub(crate) fn remove(&mut self, tv: &Uuid) {
        self.tvs.remove(tv);
        self.matches.remove(tv);
        self.unmet.remove(tv);
    }

    /// The connectors some TV is matched to.
    pub(crate) fn connectors(&self) -> HashSet<&String> {
        self.matches.values().map(|m| &m.connector).collect()
    }

    /// Bring the matches up to date with a scan, and return what changed:
    /// nothing, on a pass that moved no TV.
    pub(crate) fn pass(&mut self, displays: &[Display]) -> Vec<Change> {
        let before: BTreeMap<Uuid, (String, bool)> = self
            .matches
            .iter()
            .map(|(tv, m)| (*tv, (m.connector.clone(), m.basis == Basis::Setting)))
            .collect();
        let reserved = self.apply_settings(displays);
        self.end_contradicted(displays);
        self.settle_collisions();
        self.yield_to_better(displays, &reserved);
        self.assign(displays, &reserved);
        self.tvs
            .keys()
            .filter_map(|tv| {
                let now = self.matches.get(tv);
                let same = match (before.get(tv), now) {
                    (None, None) => true,
                    (Some((connector, by_setting)), Some(now)) => {
                        *connector == now.connector && *by_setting == (now.basis == Basis::Setting)
                    }
                    _ => false,
                };
                (!same).then(|| (*tv, now.map(|m| m.connector.clone())))
            })
            .collect()
    }

    /// Match each TV with a setting to its connector while that exists,
    /// end the matches a setting no longer backs, and take the named
    /// connectors from any TV matched to them by EDID. Returns those
    /// connectors, which EDID matching leaves alone.
    fn apply_settings(&mut self, displays: &[Display]) -> HashSet<String> {
        let mut reserved = HashSet::new();
        for (tv, known) in &self.tvs {
            let Some(setting) = &known.setting else {
                self.unmet.remove(tv);
                if self
                    .matches
                    .get(tv)
                    .is_some_and(|m| m.basis == Basis::Setting)
                {
                    self.matches.remove(tv);
                }
                continue;
            };
            reserved.insert(setting.clone());
            if displays.iter().any(|d| d.connector == *setting) {
                self.unmet.remove(tv);
                self.matches.insert(
                    *tv,
                    Match {
                        connector: setting.clone(),
                        basis: Basis::Setting,
                    },
                );
            } else {
                if self.unmet.insert(*tv) {
                    warn!(%tv, %setting, "the TV's display connector isn't on this PC now, so it mirrors none");
                }
                self.matches.remove(tv);
            }
        }
        self.matches
            .retain(|_, held| held.basis == Basis::Setting || !reserved.contains(&held.connector));
        reserved
    }

    /// Note the display each EDID match's connector shows now, and end the
    /// matches one contradicts: a display of another make than the TV
    /// reports. A connector that is absent, reads `disconnected` or shows
    /// an EDID that doesn't parse contradicts nothing, and neither does
    /// anything while the TV has reported no make.
    fn end_contradicted(&mut self, displays: &[Display]) {
        let tvs = &self.tvs;
        self.matches.retain(|tv, held| {
            let Basis::Edid { display } = &mut held.basis else {
                return true;
            };
            let Some(seen) = displays
                .iter()
                .find(|d| d.connector == held.connector)
                .and_then(|d| d.hardware_id.as_ref())
            else {
                return true;
            };
            *display = Some(seen.clone());
            let Some(identity) = tvs.get(tv).and_then(|known| known.identity.as_ref()) else {
                return true;
            };
            let other_make = seen.manufacturer.is_some() && seen.manufacturer != identity.manufacturer;
            if other_make {
                info!(%tv, connector = %held.connector, "match ended: another make's display is on the connector");
            }
            !other_make
        });
    }

    /// What a TV scores on the display its EDID match's connector last
    /// showed, where both are known.
    fn standing_score(&self, tv: &Uuid, held: &Match) -> Option<u32> {
        let Basis::Edid {
            display: Some(display),
        } = &held.basis
        else {
            return None;
        };
        let identity = self.tvs.get(tv)?.identity.as_ref()?;
        identity_matches(identity, display).then(|| match_score(identity, display))
    }

    /// Leave each connector to one EDID match. The probe never gives a
    /// held connector to a second TV, so two can only hold one after a
    /// hand edit of the store. Where every one of them has a score on the
    /// connector's display, the highest keeps it; otherwise, and on equal
    /// scores, the lowest id does, since nothing says which match came
    /// first.
    fn settle_collisions(&mut self) {
        let mut holders: BTreeMap<&str, Vec<(Uuid, Option<u32>)>> = BTreeMap::new();
        for (tv, held) in &self.matches {
            if held.basis != Basis::Setting {
                holders
                    .entry(&held.connector)
                    .or_default()
                    .push((*tv, self.standing_score(tv, held)));
            }
        }
        let keepers: BTreeMap<String, Uuid> = holders
            .into_iter()
            .filter_map(|(connector, holders)| {
                let scored: Option<Vec<(Reverse<u32>, Uuid)>> = holders
                    .iter()
                    .map(|(tv, score)| Some((Reverse((*score)?), *tv)))
                    .collect();
                let keeper = match scored {
                    Some(scored) => scored.into_iter().min().map(|(_, tv)| tv),
                    None => holders.iter().map(|(tv, _)| *tv).min(),
                };
                Some((connector.to_string(), keeper?))
            })
            .collect();
        self.matches.retain(|tv, held| {
            let keeps = held.basis == Basis::Setting
                || keepers.get(&held.connector).is_none_or(|keeper| keeper == tv);
            if !keeps {
                info!(%tv, connector = %held.connector, "match ended: another TV holds the connector");
            }
            keeps
        });
    }

    /// Release a TV whose standing match a connected display elsewhere
    /// beats ([`beats`]), along with that display's holder when the TV
    /// beats it there too. Displays the EDID can't tell apart never score
    /// higher than each other, so this never moves a tie.
    fn yield_to_better(&mut self, displays: &[Display], reserved: &HashSet<String>) {
        let mut released: Vec<Uuid> = Vec::new();
        for (tv, held) in &self.matches {
            if held.basis == Basis::Setting {
                continue;
            }
            let Some(identity) = self.tvs.get(tv).and_then(|known| known.identity.as_ref()) else {
                continue;
            };
            let standing = self.standing_score(tv, held);
            for display in displays {
                let Some(seen) = &display.hardware_id else {
                    continue;
                };
                if display.connector == held.connector
                    || reserved.contains(&display.connector)
                    || !identity_matches(identity, seen)
                {
                    continue;
                }
                let score = match_score(identity, seen);
                let holder = self
                    .matches
                    .iter()
                    .find(|(_, other)| other.connector == display.connector);
                if beats(score, standing)
                    && holder.is_none_or(|(other, theirs)| {
                        beats(score, self.standing_score(other, theirs))
                    })
                {
                    let to = &display.connector;
                    info!(%tv, from = %held.connector, %to, "a better-matching display turned up");
                    released.push(*tv);
                    released.extend(holder.map(|(other, _)| *other));
                    break;
                }
            }
        }
        for tv in released {
            self.matches.remove(&tv);
        }
    }

    /// Give each unmatched TV that has reported a make an unclaimed
    /// connected display of that make: best score first, then lowest TV
    /// id, then connector name. Where the EDIDs can't tell a TV's display
    /// from another this is a guess, made once: the match is remembered,
    /// so no later pass and no restart makes it again.
    fn assign(&mut self, displays: &[Display], reserved: &HashSet<String>) {
        let mut claimed: HashSet<String> = self.connectors().into_iter().cloned().collect();
        let mut pairs: Vec<(u32, Uuid, &Display, &HardwareId)> = Vec::new();
        for (tv, known) in &self.tvs {
            let Some(identity) = &known.identity else {
                continue;
            };
            if known.setting.is_some() || self.matches.contains_key(tv) {
                continue;
            }
            for display in displays {
                if let Some(seen) = &display.hardware_id
                    && !claimed.contains(&display.connector)
                    && !reserved.contains(&display.connector)
                    && identity_matches(identity, seen)
                {
                    pairs.push((match_score(identity, seen), *tv, display, seen));
                }
            }
        }
        pairs.sort_by(|a, b| {
            (Reverse(a.0), a.1, &a.2.connector).cmp(&(Reverse(b.0), b.1, &b.2.connector))
        });
        for (score, tv, display, seen) in &pairs {
            if self.matches.contains_key(tv) || claimed.contains(&display.connector) {
                continue;
            }
            let tied = pairs.iter().any(|(other_score, other_tv, other, _)| {
                other_score == score
                    && !claimed.contains(&other.connector)
                    && ((other_tv == tv && other.connector != display.connector)
                        || (other_tv != tv
                            && other.connector == display.connector
                            && !self.matches.contains_key(other_tv)))
            });
            if tied {
                let connector = &display.connector;
                info!(%tv, %connector, "matched on a tie: the EDIDs can't tell this TV's display from another, so set its display connector if this one is wrong");
            }
            claimed.insert(display.connector.clone());
            self.matches.insert(
                *tv,
                Match {
                    connector: display.connector.clone(),
                    basis: Basis::Edid {
                        display: Some((*seen).clone()),
                    },
                },
            );
        }
    }
}

/// Consume identity and config keys from our own wire, scan sysfs, feed matches
/// into the world, and keep one DPMS watcher per matched connector.
/// The periodic pass catches displays plugged in later.
///
/// `stored` carries the matches the world takes from the store. The ones
/// of the TVs the daemon started with are queued before this task is
/// spawned, so they are in place before the first pass can match those TVs
/// afresh, and a later one (a reload's, or a client forgetting a match) is
/// taken ahead of the keys.
///
/// Watcher lifecycle rides the match table: a connector gains a watcher
/// when some TV matches it and loses it when no TV holds it anymore.
/// Matches persist across a display reading `disconnected` or its
/// directory being absent, and the watcher itself idles on both, so
/// watchers don't churn with TV power state.
pub(crate) async fn probe_task(
    session: Session,
    site: String,
    world: WorldClient,
    displays: Displays,
    mut stored: mpsc::UnboundedReceiver<StoredMatch>,
) {
    let subscriber = match session
        .declare_subscriber(keys::tv_path_wild(&site, payload::Identity::PATH))
        .history(HistoryConfig::default().detect_late_publishers())
        .await
    {
        Ok(subscriber) => subscriber,
        Err(e) => {
            warn!(%e, "desktop probe could not subscribe, exiting");
            return;
        }
    };
    let settings = match session
        .declare_subscriber(keys::tv_path_wild(&site, payload::Meta::PATH))
        .history(HistoryConfig::default().detect_late_publishers())
        .await
    {
        Ok(subscriber) => subscriber,
        Err(e) => {
            warn!(%e, "desktop probe could not subscribe, exiting");
            return;
        }
    };
    let mut matcher = Matcher::default();
    while let Ok(StoredMatch { tv, connector }) = stored.try_recv() {
        matcher.remember(tv, connector);
    }
    let mut watchers: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    // TVs whose match the world handed over since the last pass.
    let mut adopted: Vec<Uuid> = Vec::new();
    let mut ticker = tokio::time::interval(displays.probe_period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    info!("desktop probe started");
    loop {
        tokio::select! {
            biased;
            Some(StoredMatch { tv, connector }) = stored.recv() => {
                matcher.remember(tv, connector);
                adopted.push(tv);
            }
            sample = subscriber.recv_async() => {
                let Ok(sample) = sample else { break };
                let Some((tv, _)) = keys::parse_tv_path(&site, sample.key_expr().as_str())
                else {
                    continue;
                };
                match sample.kind() {
                    SampleKind::Delete => matcher.remove(&tv),
                    SampleKind::Put => {
                        let identity = match serde_json::from_slice::<payload::Identity>(
                            &sample.payload().to_bytes(),
                        ) {
                            Ok(identity) => identity,
                            Err(e) => {
                                warn!(%tv, %e, "undecodable identity sample");
                                continue;
                            }
                        };
                        matcher.set_identity(tv, HardwareId {
                            manufacturer: identity.make,
                            model: identity.model,
                            serial: identity.serial,
                        });
                    }
                }
            }
            // The two keys arrive in no order relative to each other, so
            // each sample only updates what it carries and the pass below
            // works from the latest of both.
            sample = settings.recv_async() => {
                let Ok(sample) = sample else { break };
                let Some((tv, _)) = keys::parse_tv_path(&site, sample.key_expr().as_str())
                else {
                    continue;
                };
                match sample.kind() {
                    SampleKind::Delete => matcher.remove(&tv),
                    SampleKind::Put => {
                        match serde_json::from_slice::<payload::Meta>(&sample.payload().to_bytes()) {
                            Ok(meta) => matcher.set_setting(tv, meta.display_connector),
                            Err(e) => {
                                warn!(%tv, %e, "undecodable config sample");
                                continue;
                            }
                        }
                    }
                }
            }
            _ = ticker.tick() => {}
        }
        // An unreadable root says nothing about the connectors, so the
        // matches stand.
        if let Some(scanned) = scan(&displays.sysfs) {
            let mut changes = matcher.pass(&scanned);
            // The world applied the match it handed over itself, but a match
            // the probe sent just before can land after it there. Saying where
            // such a TV stands now leaves the two agreeing.
            for tv in adopted.drain(..) {
                if !changes.iter().any(|(changed, _)| *changed == tv) {
                    changes.push((tv, matcher.connector(&tv)));
                }
            }
            for (tv, connector) in changes {
                let remembered = matcher.remembers(&tv);
                world.send(InEvent::ConnectorMatched {
                    tv,
                    connector,
                    remembered,
                });
            }
        }
        reconcile_watchers(&matcher, &mut watchers, &displays, &world);
    }
    for (_, watcher) in watchers.drain() {
        watcher.abort();
    }
}

/// Align the running DPMS watchers with the match table: one scoped
/// watcher per connector some TV is matched to.
fn reconcile_watchers(
    matcher: &Matcher,
    watchers: &mut HashMap<String, tokio::task::JoinHandle<()>>,
    displays: &Displays,
    world: &WorldClient,
) {
    let desired = matcher.connectors();
    watchers.retain(|connector, watcher| {
        let keep = desired.contains(connector);
        if !keep {
            info!(connector, "DPMS watcher stopped (no TV matched)");
            watcher.abort();
        }
        keep
    });
    for connector in desired {
        if !watchers.contains_key(connector) {
            watchers.insert(
                connector.clone(),
                tokio::spawn(crate::dpms::watch_dpms(
                    displays.sysfs.clone(),
                    connector.clone(),
                    true,
                    displays.dpms_period,
                    world.clone(),
                )),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hw(manufacturer: &str, model: &str, serial: Option<&str>) -> HardwareId {
        HardwareId {
            manufacturer: Some(manufacturer.into()),
            model: Some(model.into()),
            serial: serial.map(str::to_string),
        }
    }

    /// A base EDID block naming its manufacturer, monitor and (when
    /// nonzero) serial number.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "fixed offsets into one 128-byte block, from literal inputs"
    )]
    fn edid(manufacturer: &str, name: &str, serial: u32) -> Vec<u8> {
        let mut block = [0u8; 128];
        block[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        let id = manufacturer
            .bytes()
            .fold(0u16, |id, letter| (id << 5) | u16::from(letter - b'A' + 1));
        block[8..10].copy_from_slice(&id.to_be_bytes());
        block[12..16].copy_from_slice(&serial.to_le_bytes());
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

    /// A fake sysfs: a DRM root, and the devices and buses its cards hang
    /// off. A card it was never told about has no parent device, so its
    /// connectors are spelled by the card's own name.
    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new() -> Self {
            let tree = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir_all(tree.root()).unwrap();
            tree
        }

        fn root(&self) -> PathBuf {
            self.0.path().join("class/drm")
        }

        /// A device at `path` under the tree's devices, on `bus`.
        fn device(&self, path: &str, bus: &str) -> PathBuf {
            let device = self.0.path().join("devices").join(path);
            let bus = self.0.path().join("bus").join(bus);
            std::fs::create_dir_all(&device).unwrap();
            std::fs::create_dir_all(&bus).unwrap();
            std::os::unix::fs::symlink(&bus, device.join("subsystem")).unwrap();
            device
        }

        /// Number `device` as `card`.
        fn card(&self, card: &str, device: &Path) {
            let dir = self.root().join(card);
            std::fs::create_dir_all(&dir).unwrap();
            std::os::unix::fs::symlink(device, dir.join("device")).unwrap();
        }

        /// A connected connector directory showing `edid`.
        fn connect_dir(&self, dir: &str, edid: &[u8]) {
            let dir = self.root().join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), "connected\n").unwrap();
            std::fs::write(dir.join("edid"), edid).unwrap();
        }

        /// A connected connector showing `edid`, on a parentless card.
        fn connect(&self, connector: &str, edid: &[u8]) {
            self.connect_dir(&dir(connector), edid);
        }

        /// What a powered-off TV leaves: the directory, no EDID.
        fn disconnect(&self, connector: &str) {
            let dir = self.root().join(dir(connector));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), "disconnected\n").unwrap();
            std::fs::write(dir.join("edid"), b"").unwrap();
        }

        fn remove(&self, connector: &str) {
            std::fs::remove_dir_all(self.root().join(dir(connector))).unwrap();
        }

        fn scan(&self) -> Vec<Display> {
            scan(&self.root()).expect("the root is readable")
        }
    }

    /// The directory of a connector on a parentless card: its spelling
    /// leads with the card's own name.
    fn dir(connector: &str) -> String {
        connector.replacen('/', "-", 1)
    }

    const HDMI_1: &str = "card1/HDMI-A-1";
    const HDMI_2: &str = "card1/HDMI-A-2";
    const HDMI_3: &str = "card1/HDMI-A-3";
    const TWIN: &str = "LG TV SSCR2";

    fn ids() -> (Uuid, Uuid) {
        (Uuid::from_u128(1), Uuid::from_u128(2))
    }

    /// One of the twins reporting: a make, and a model no EDID carries.
    fn report(matcher: &mut Matcher, tv: Uuid) {
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", None));
    }

    fn held(matcher: &Matcher) -> Vec<(Uuid, &str)> {
        matcher
            .matches
            .iter()
            .map(|(tv, held)| (*tv, held.connector.as_str()))
            .collect()
    }

    /// The matcher a restarted daemon begins with: nothing but the
    /// matches `before` remembered, as the store hands them back.
    fn restarted(before: &Matcher) -> Matcher {
        let mut matcher = Matcher::default();
        for (tv, held) in &before.matches {
            if before.remembers(tv) {
                matcher.remember(*tv, Some(held.connector.clone()));
            }
        }
        matcher
    }

    /// Two TVs of one make whose EDIDs match neither model nor serial,
    /// both on at their first match: the lower id on the first connector.
    fn twins() -> (Tree, Matcher, Uuid, Uuid) {
        let tree = Tree::new();
        tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        report(&mut matcher, b);
        report(&mut matcher, a);
        let changes = matcher.pass(&tree.scan());
        assert_eq!(
            changes,
            [(a, Some(HDMI_1.into())), (b, Some(HDMI_2.into()))],
            "a first tie resolves in id order"
        );
        assert!(matcher.remembers(&a) && matcher.remembers(&b));
        (tree, matcher, a, b)
    }

    #[test]
    fn the_synthesized_edid_parses() {
        assert_eq!(
            parse_hardware_id(&edid("GSM", TWIN, 123)).unwrap(),
            hw("GSM", TWIN, Some("123"))
        );
    }

    #[test]
    fn manufacturer_anchors_the_match() {
        assert!(identity_matches(
            &hw("GSM", "OLED42C3PUA", None),
            &hw("GSM", TWIN, None)
        ));
        assert!(!identity_matches(
            &hw("GSM", "OLED42C3PUA", None),
            &hw("SAM", "OLED42C3PUA", None)
        ));
    }

    /// A connector is spelled by the device its card hangs off, whatever
    /// the bus, and by the card's name where there is none.
    #[test]
    fn a_connector_is_spelled_by_its_cards_device() {
        let tree = Tree::new();
        tree.card("card0", &tree.device("platform/fe0a0000.hdmi", "platform"));
        tree.card("card1", &tree.device("pci0000:00/0000:01:00.0", "pci"));
        // A virtio device is numbered in probe order: the device beneath
        // it names the card.
        tree.device("pci0000:00/0000:00:02.0", "pci");
        tree.card(
            "card2",
            &tree.device("pci0000:00/0000:00:02.0/virtio0", "virtio"),
        );
        for dir in [
            "card0-HDMI-A-1",
            "card1-HDMI-A-1",
            "card2-Virtual-1",
            "card3-Virtual-1",
        ] {
            tree.connect_dir(dir, &edid("GSM", TWIN, 0));
        }
        // The root's other entries are no connectors.
        std::fs::create_dir(tree.root().join("renderD128")).unwrap();
        std::fs::write(tree.root().join("version"), "drm 1.1.0").unwrap();
        let spelled: Vec<(String, String)> = tree
            .scan()
            .into_iter()
            .map(|display| (display.connector, display.dir))
            .collect();
        let expected = [
            ("card3/Virtual-1", "card3-Virtual-1"),
            ("pci-0000:00:02.0/Virtual-1", "card2-Virtual-1"),
            ("pci-0000:01:00.0/HDMI-A-1", "card1-HDMI-A-1"),
            ("platform-fe0a0000.hdmi/HDMI-A-1", "card0-HDMI-A-1"),
        ];
        assert_eq!(
            spelled,
            expected.map(|(connector, dir)| (connector.to_string(), dir.to_string()))
        );
        for (connector, dir) in expected {
            assert!(is_display_connector(connector), "{connector}");
            assert_eq!(
                resolve(&tree.root(), connector),
                Some(tree.root().join(dir))
            );
        }
        assert_eq!(resolve(&tree.root(), "pci-0000:01:00.0/HDMI-A-2"), None);
        assert_eq!(resolve(&tree.root(), "card1-HDMI-A-1"), None);
    }

    /// The card's number follows probe order: with the cards numbered the
    /// other way round on the next pass, a setting and an EDID match both
    /// stay on their connectors, and the watcher's lookup finds the new
    /// directories.
    #[test]
    fn a_renumbered_card_keeps_its_setting_and_its_match() {
        let tree = Tree::new();
        let inner = tree.device("pci0000:00/0000:00:02.0", "pci");
        let outer = tree.device("pci0000:00/0000:01:00.0", "pci");
        tree.card("card0", &inner);
        tree.card("card1", &outer);
        tree.connect_dir("card0-HDMI-A-1", &edid("SAM", "Odyssey", 0));
        tree.connect_dir("card1-HDMI-A-1", &edid("GSM", TWIN, 0));
        let (set, matched) = ids();
        let mut matcher = Matcher::default();
        matcher.set_setting(set, Some("pci-0000:00:02.0/HDMI-A-1".into()));
        report(&mut matcher, matched);
        assert_eq!(
            matcher.pass(&tree.scan()),
            [
                (set, Some("pci-0000:00:02.0/HDMI-A-1".into())),
                (matched, Some("pci-0000:01:00.0/HDMI-A-1".into()))
            ]
        );
        assert_eq!(
            resolve(&tree.root(), "pci-0000:01:00.0/HDMI-A-1"),
            Some(tree.root().join("card1-HDMI-A-1"))
        );

        std::fs::remove_dir_all(tree.root()).unwrap();
        std::fs::create_dir_all(tree.root()).unwrap();
        tree.card("card0", &outer);
        tree.card("card1", &inner);
        tree.connect_dir("card1-HDMI-A-1", &edid("SAM", "Odyssey", 0));
        tree.connect_dir("card0-HDMI-A-1", &edid("GSM", TWIN, 0));
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(
            resolve(&tree.root(), "pci-0000:01:00.0/HDMI-A-1"),
            Some(tree.root().join("card0-HDMI-A-1"))
        );
        assert_eq!(
            resolve(&tree.root(), "pci-0000:00:02.0/HDMI-A-1"),
            Some(tree.root().join("card1-HDMI-A-1"))
        );
    }

    /// Two cards each have an `HDMI-A-1`: two spellings, a setting for
    /// each, and labels that fall back to the directory names, since the
    /// connector's own name no longer says which.
    #[test]
    fn two_cards_each_with_an_hdmi_a_1() {
        let tree = Tree::new();
        tree.card("card0", &tree.device("pci0000:00/0000:00:02.0", "pci"));
        tree.card("card1", &tree.device("pci0000:00/0000:01:00.0", "pci"));
        tree.connect_dir("card0-HDMI-A-1", &edid("GSM", TWIN, 0));
        tree.connect_dir("card1-HDMI-A-1", &edid("GSM", TWIN, 0));
        tree.connect_dir("card1-DP-1", &edid("GSM", "LG ULTRAFINE", 0));
        let displays = tree.scan();
        assert_eq!(
            labels(&displays),
            ["card0-HDMI-A-1", "DP-1", "card1-HDMI-A-1"]
        );
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        matcher.set_setting(a, Some("pci-0000:01:00.0/HDMI-A-1".into()));
        matcher.set_setting(b, Some("pci-0000:00:02.0/HDMI-A-1".into()));
        assert_eq!(
            matcher.pass(&displays),
            [
                (a, Some("pci-0000:01:00.0/HDMI-A-1".into())),
                (b, Some("pci-0000:00:02.0/HDMI-A-1".into()))
            ]
        );
    }

    /// The reported bug: a powered-off TV's display reads `disconnected`,
    /// and neither it nor its twin may move, whichever is off and however
    /// often the identities and the periodic pass come round.
    #[test]
    fn a_powered_off_twin_claims_nothing() {
        for off in [HDMI_1, HDMI_2] {
            let (tree, mut matcher, a, b) = twins();
            tree.disconnect(off);
            assert_eq!(matcher.pass(&tree.scan()), []);
            report(&mut matcher, b);
            report(&mut matcher, a);
            assert_eq!(matcher.pass(&tree.scan()), []);
            assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
            assert_eq!(matcher.connectors().len(), 2, "both watchers stay");
        }
    }

    /// The same across a daemon restart, where the matcher starts from
    /// what the store remembered: one twin is off but still reports its
    /// make (a network TV in standby), only the other's display is up,
    /// and each keeps its own connector, whichever is off and whichever
    /// reports first. Before either reports, too.
    #[test]
    fn a_restart_keeps_each_twins_connector() {
        for off in [HDMI_1, HDMI_2] {
            let (tree, before, a, b) = twins();
            tree.disconnect(off);
            for order in [[a, b], [b, a]] {
                let mut matcher = restarted(&before);
                assert_eq!(matcher.pass(&tree.scan()), []);
                for tv in order {
                    report(&mut matcher, tv);
                    assert_eq!(matcher.pass(&tree.scan()), []);
                }
                assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
                assert!(matcher.remembers(&a) && matcher.remembers(&b));
                assert_eq!(matcher.connectors().len(), 2, "both watchers run");
            }
        }
    }

    /// A first start with one twin on: whichever reports first takes the
    /// only display up, the twin gets none meanwhile, and when its own
    /// display comes up it takes that one. The first is not moved.
    #[test]
    fn the_second_twin_up_takes_what_is_left() {
        let (a, b) = ids();
        for [first, second] in [[a, b], [b, a]] {
            let tree = Tree::new();
            tree.disconnect(HDMI_1);
            tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
            let mut matcher = Matcher::default();
            report(&mut matcher, first);
            assert_eq!(matcher.pass(&tree.scan()), [(first, Some(HDMI_2.into()))]);
            report(&mut matcher, second);
            assert_eq!(matcher.pass(&tree.scan()), []);
            tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
            assert_eq!(matcher.pass(&tree.scan()), [(second, Some(HDMI_1.into()))]);
            // And a restart finds them there.
            let mut matcher = restarted(&matcher);
            report(&mut matcher, second);
            report(&mut matcher, first);
            assert_eq!(matcher.pass(&tree.scan()), []);
            assert_eq!(matcher.matches[&first].connector, HDMI_2);
            assert_eq!(matcher.matches[&second].connector, HDMI_1);
        }
    }

    /// A third TV of the make paired later takes the display nothing
    /// holds, whatever its id, and moves neither twin.
    #[test]
    fn a_third_twin_takes_what_is_left() {
        for third in [Uuid::from_u128(0), Uuid::from_u128(9)] {
            let (tree, mut matcher, a, b) = twins();
            tree.connect(HDMI_3, &edid("GSM", TWIN, 0));
            assert_eq!(matcher.pass(&tree.scan()), []);
            report(&mut matcher, third);
            assert_eq!(matcher.pass(&tree.scan()), [(third, Some(HDMI_3.into()))]);
            assert_eq!(matcher.matches[&a].connector, HDMI_1);
            assert_eq!(matcher.matches[&b].connector, HDMI_2);
        }
    }

    /// A remembered connector whose directory is absent at start (a dock
    /// unplugged, a card not yet probed) keeps its TV, offers its TV no
    /// other display meanwhile, and is simply there again when the
    /// directory is.
    #[test]
    fn a_remembered_connector_absent_at_start_comes_back() {
        let (tree, before, a, b) = twins();
        tree.remove(HDMI_1);
        tree.connect(HDMI_3, &edid("GSM", TWIN, 0));
        let mut matcher = restarted(&before);
        report(&mut matcher, a);
        report(&mut matcher, b);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
        tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
    }

    /// A pass with no news reports nothing, so nothing reaches the world
    /// or the store: repeated passes, identities reported again with
    /// another model or serial, displays going dark and coming back.
    #[test]
    fn a_pass_that_changes_nothing_reports_nothing() {
        let (tree, mut matcher, a, b) = twins();
        for _ in 0..3 {
            assert_eq!(matcher.pass(&tree.scan()), []);
        }
        matcher.set_identity(a, hw("GSM", "LG TV", Some("S1")));
        matcher.set_identity(b, HardwareId::default());
        assert_eq!(matcher.pass(&tree.scan()), []);
        tree.disconnect(HDMI_1);
        tree.disconnect(HDMI_2);
        assert_eq!(matcher.pass(&tree.scan()), []);
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        tree.connect("card1/DP-1", &edid("GSM", "LG ULTRAFINE", 0));
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
    }

    /// A display of another make on a TV's connector ends its match. The
    /// TV that lost it takes no twin's connector.
    #[test]
    fn another_makes_display_on_the_connector_ends_the_match() {
        let (tree, mut matcher, a, _) = twins();
        tree.connect(HDMI_1, &edid("SAM", "Odyssey", 0));
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
        assert!(!matcher.remembers(&a));
    }

    /// After a restart nothing says what make a TV is until it reports,
    /// so another make's display on its remembered connector ends the
    /// match only then.
    #[test]
    fn a_contradiction_waits_for_the_tv_to_report() {
        let (tree, before, a, b) = twins();
        tree.connect(HDMI_1, &edid("SAM", "Odyssey", 0));
        let mut matcher = restarted(&before);
        assert_eq!(matcher.pass(&tree.scan()), []);
        report(&mut matcher, b);
        assert_eq!(matcher.pass(&tree.scan()), []);
        report(&mut matcher, a);
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
    }

    /// A TV that reports another make than before is contradicted by its
    /// own display once that shows, and not while the connector is dark.
    /// Another model or serial contradicts nothing.
    #[test]
    fn only_another_make_contradicts() {
        let (tree, mut matcher, a, _) = twins();
        matcher.set_identity(a, hw("GSM", "LG TV", Some("S1")));
        assert_eq!(matcher.pass(&tree.scan()), []);
        tree.disconnect(HDMI_1);
        matcher.set_identity(a, hw("SNY", "LG TV", Some("S1")));
        assert_eq!(matcher.pass(&tree.scan()), []);
        tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
    }

    /// A connector whose directory goes (a dock unplugged) keeps its
    /// match, and its watcher.
    #[test]
    fn a_removed_connector_keeps_the_match() {
        let (tree, mut matcher, _, _) = twins();
        tree.remove(HDMI_2);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(matcher.connectors().len(), 2);
    }

    /// A TV matched on a guess before its own display came up moves to
    /// the display whose serial it reports.
    #[test]
    fn a_better_matching_display_takes_over() {
        let tree = Tree::new();
        tree.connect("card1/DP-1", &edid("GSM", "LG ULTRAFINE", 0));
        tree.disconnect(HDMI_1);
        let tv = Uuid::from_u128(1);
        let mut matcher = Matcher::default();
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", Some("123")));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1/DP-1".into()))]
        );
        tree.connect(HDMI_1, &edid("GSM", TWIN, 123));
        assert_eq!(matcher.pass(&tree.scan()), [(tv, Some(HDMI_1.into()))]);
    }

    /// While a remembered connector shows no display there is no score to
    /// beat, and a display elsewhere of the TV's model doesn't move it:
    /// a twin has that model too. One carrying its serial does.
    #[test]
    fn a_dark_match_moves_only_for_the_tvs_serial() {
        let tree = Tree::new();
        tree.disconnect(HDMI_1);
        tree.connect("card1/DP-1", &edid("GSM", TWIN, 0));
        let tv = Uuid::from_u128(1);
        let mut matcher = Matcher::default();
        matcher.remember(tv, Some(HDMI_1.into()));
        matcher.set_identity(tv, hw("GSM", TWIN, Some("123")));
        assert_eq!(matcher.pass(&tree.scan()), []);
        tree.connect("card1/DP-2", &edid("GSM", "other", 123));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1/DP-2".into()))]
        );
    }

    /// Two TVs whose displays carry their serials, with the cables then
    /// swapped: each follows its own display.
    #[test]
    fn swapped_cables_are_followed_by_serial() {
        let tree = Tree::new();
        tree.connect(HDMI_1, &edid("GSM", TWIN, 111));
        tree.connect(HDMI_2, &edid("GSM", TWIN, 222));
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        matcher.set_identity(a, hw("GSM", "OLED42C3PUA", Some("111")));
        matcher.set_identity(b, hw("GSM", "OLED42C3PUA", Some("222")));
        matcher.pass(&tree.scan());
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
        tree.connect(HDMI_1, &edid("GSM", TWIN, 222));
        tree.connect(HDMI_2, &edid("GSM", TWIN, 111));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_2.into())), (b, Some(HDMI_1.into()))]
        );
        assert_eq!(matcher.pass(&tree.scan()), []);
    }

    #[test]
    fn serial_agreement_outranks_model() {
        let tree = Tree::new();
        tree.connect("card1/DP-1", &edid("GSM", "OLED42C3PUA", 0));
        tree.connect("card1/DP-2", &edid("GSM", "other", 123));
        let tv = Uuid::from_u128(1);
        let mut matcher = Matcher::default();
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", Some("123")));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1/DP-2".into()))]
        );
    }

    /// A removed twin frees its connector and moves no one: the other
    /// keeps its own, and a TV paired later takes the free one.
    #[test]
    fn a_removed_tv_frees_its_connector() {
        let (tree, mut matcher, a, b) = twins();
        matcher.remove(&a);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(b, HDMI_2)]);
        let later = Uuid::from_u128(7);
        report(&mut matcher, later);
        assert_eq!(matcher.pass(&tree.scan()), [(later, Some(HDMI_1.into()))]);
    }

    /// Two remembered matches on one connector, which only a hand edit of
    /// the store produces: the lower id keeps it where the EDID doesn't
    /// decide, and the other is matched afresh.
    #[test]
    fn two_tvs_remembering_one_connector_are_told_apart() {
        let tree = Tree::new();
        tree.disconnect(HDMI_1);
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        matcher.remember(a, Some(HDMI_1.into()));
        matcher.remember(b, Some(HDMI_1.into()));
        assert_eq!(matcher.pass(&tree.scan()), [(b, None)]);
        report(&mut matcher, b);
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_2.into()))]);
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
    }

    /// The same where both have reported and the connector's display
    /// carries one TV's serial: that TV keeps it, whatever its id.
    #[test]
    fn a_collision_goes_to_the_tv_the_display_names() {
        let tree = Tree::new();
        tree.connect(HDMI_1, &edid("GSM", TWIN, 123));
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        matcher.remember(a, Some(HDMI_1.into()));
        matcher.remember(b, Some(HDMI_1.into()));
        report(&mut matcher, a);
        matcher.set_identity(b, hw("GSM", "OLED42C3PUA", Some("123")));
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
        assert_eq!(held(&matcher), [(b, HDMI_1)]);
    }

    /// A reload's hand edit of a stored match: a changed one is adopted,
    /// with nothing to report since the world applied the edit itself,
    /// and a removed one has the TV matched afresh in the next pass. A
    /// match handed over for a TV replaces what the probe had for it.
    #[test]
    fn a_hand_edited_match_is_adopted() {
        let (tree, mut matcher, a, b) = twins();
        tree.connect(HDMI_3, &edid("GSM", TWIN, 0));
        matcher.remember(b, Some(HDMI_3.into()));
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_3)]);
        matcher.remember(b, None);
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_2.into()))]);

        // A removed match leaves a setting's match alone.
        matcher.set_setting(a, Some(HDMI_3.into()));
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_3.into()))]);
        matcher.remember(a, None);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert!(!matcher.remembers(&a));
        // A match handed over says the world holds no setting any more,
        // ahead of the config sample that will say so too.
        matcher.remember(a, Some(HDMI_1.into()));
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert!(matcher.remembers(&a));
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
    }

    /// A forgotten match is made again from the displays that are up: a
    /// TV whose cable moved to another connector follows it, which a
    /// standing match doesn't, and a twin whose displays are as they were
    /// gets its own connector back, the other being held. Forgotten while
    /// its display is off, a TV stays unmatched until one it can take is
    /// up.
    #[test]
    fn a_forgotten_match_is_made_afresh() {
        let (tree, mut matcher, a, b) = twins();
        matcher.remember(a, None);
        assert_eq!(matcher.connector(&a), None);
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_1.into()))]);
        assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
        assert!(matcher.remembers(&a));

        tree.disconnect(HDMI_1);
        tree.connect(HDMI_3, &edid("GSM", TWIN, 0));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [],
            "a moved cable isn't followed"
        );
        matcher.remember(a, None);
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_3.into()))]);
        assert_eq!(held(&matcher), [(a, HDMI_3), (b, HDMI_2)]);

        tree.disconnect(HDMI_3);
        matcher.remember(a, None);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(matcher.connector(&a), None);
        let mut matcher = restarted(&matcher);
        report(&mut matcher, a);
        report(&mut matcher, b);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(b, HDMI_2)]);
        tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_1.into()))]);
    }

    /// The setting wins over the EDID and corrects a wrong first guess:
    /// one TV's setting takes the connector from the twin matched to it,
    /// which is matched afresh to what is left. The setting's own match
    /// is not remembered, and clearing the setting matches the TV afresh
    /// rather than returning it to the connector it was corrected from.
    #[test]
    fn a_setting_corrects_a_wrong_guess() {
        let (tree, mut matcher, a, b) = twins();
        matcher.set_setting(a, Some(HDMI_2.into()));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_2.into())), (b, Some(HDMI_1.into()))]
        );
        assert!(!matcher.remembers(&a) && matcher.remembers(&b));
        // A restart starts from the setting and the twin's new match.
        let mut matcher = restarted(&matcher);
        assert_eq!(held(&matcher), [(b, HDMI_1)]);
        matcher.set_setting(a, Some(HDMI_2.into()));
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_2.into()))]);

        // Cleared: the same connector, now as a match of the probe's own,
        // which is a change the world must hear of to remember it.
        matcher.set_setting(a, None);
        report(&mut matcher, a);
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_2.into()))]);
        assert!(matcher.remembers(&a));
        assert_eq!(held(&matcher), [(a, HDMI_2), (b, HDMI_1)]);
    }

    /// Cleared while the TV's display is off, the setting leaves the TV
    /// unmatched until a display it can take is up.
    #[test]
    fn a_cleared_setting_forgets_its_connector() {
        let (tree, mut matcher, a, b) = twins();
        matcher.set_setting(a, Some(HDMI_2.into()));
        matcher.pass(&tree.scan());
        tree.disconnect(HDMI_2);
        matcher.set_setting(a, None);
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_2.into()))]);
        assert_eq!(held(&matcher), [(a, HDMI_2), (b, HDMI_1)]);
    }

    /// A TV that never reported an identity (off since the daemon
    /// started) is matched by its setting alone, to a display that is off
    /// or another make's.
    #[test]
    fn a_setting_needs_no_identity_and_no_edid() {
        let tree = Tree::new();
        tree.disconnect(HDMI_1);
        tree.connect(HDMI_2, &edid("SAM", "Odyssey", 0));
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        matcher.set_setting(a, Some(HDMI_1.into()));
        matcher.set_setting(b, Some(HDMI_2.into()));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_1.into())), (b, Some(HDMI_2.into()))]
        );
    }

    /// A setting naming a connector this PC doesn't have matches nothing,
    /// not even by EDID, until the connector appears; and it goes again
    /// with the connector. The twin is not moved meanwhile.
    #[test]
    fn a_setting_for_a_missing_connector_matches_nothing() {
        let (tree, mut matcher, a, b) = twins();
        matcher.set_setting(a, Some("card2/DP-5".into()));
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
        assert_eq!(held(&matcher), [(b, HDMI_2)]);
        tree.disconnect("card2/DP-5");
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some("card2/DP-5".into()))]);
        tree.remove("card2/DP-5");
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
    }

    /// The two keys arrive in either order: an identity first lets the EDID
    /// match stand for a moment, and the setting then replaces it with the
    /// same result as the setting arriving first.
    #[test]
    fn identity_and_setting_converge_in_either_order() {
        let tree = Tree::new();
        tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        let tv = Uuid::from_u128(1);

        let mut identity_first = Matcher::default();
        report(&mut identity_first, tv);
        assert_eq!(
            identity_first.pass(&tree.scan()),
            [(tv, Some(HDMI_1.into()))]
        );
        identity_first.set_setting(tv, Some(HDMI_2.into()));
        assert_eq!(
            identity_first.pass(&tree.scan()),
            [(tv, Some(HDMI_2.into()))]
        );

        let mut setting_first = Matcher::default();
        setting_first.set_setting(tv, Some(HDMI_2.into()));
        assert_eq!(
            setting_first.pass(&tree.scan()),
            [(tv, Some(HDMI_2.into()))]
        );
        report(&mut setting_first, tv);
        assert_eq!(setting_first.pass(&tree.scan()), []);
        assert_eq!(setting_first.matches, identity_first.matches);
    }

    /// Two TVs behind a splitter name one connector, and both mirror it.
    #[test]
    fn two_tvs_may_name_one_connector() {
        let tree = Tree::new();
        tree.disconnect(HDMI_1);
        let (a, b) = ids();
        let mut matcher = Matcher::default();
        matcher.set_setting(a, Some(HDMI_1.into()));
        matcher.set_setting(b, Some(HDMI_1.into()));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_1.into())), (b, Some(HDMI_1.into()))]
        );
        assert_eq!(matcher.connectors().len(), 1);
    }

    /// A value that can't spell a connector, the kernel's directory name
    /// among them, is dropped.
    #[test]
    fn a_setting_that_cant_name_a_connector_is_ignored() {
        let (tree, mut matcher, a, _) = twins();
        for unusable in [
            "card1-HDMI-A-1",
            "pci-0000:01:00.0/../HDMI-A-1",
            "/HDMI-A-1",
        ] {
            matcher.set_setting(a, Some(unusable.into()));
            assert_eq!(matcher.pass(&tree.scan()), [], "{unusable}");
            assert_eq!(matcher.matches[&a].connector, HDMI_1);
        }
    }

    /// A root that can't be listed says nothing about the connectors.
    #[test]
    fn an_unreadable_root_is_not_an_empty_one() {
        let tree = Tree::new();
        assert_eq!(scan(&tree.root().join("missing")), None);
        assert_eq!(tree.scan(), []);
    }

    /// A connector's `edid` file is read straight from sysfs; any bytes a
    /// monitor or adapter reports must parse or be refused, never panic.
    mod props {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn parse_hardware_id_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
                let _ = parse_hardware_id(&bytes);
            }

            /// Whole 128-byte blocks with a valid header, a matching
            /// extension count and correct checksums pass every framing
            /// check, so the base block and the CTA-861 and DisplayID
            /// extension decoders see the random bytes.
            #[test]
            fn parse_hardware_id_never_panics_past_the_framing(
                mut blocks in prop::collection::vec(prop::array::uniform::<_, 128>(any::<u8>()), 1..=4)
            ) {
                let extensions = u8::try_from(blocks.len().saturating_sub(1)).unwrap();
                if let Some(base) = blocks.first_mut() {
                    base[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
                    base[126] = extensions;
                }
                for (block, tag) in blocks.iter_mut().skip(1).zip([0x02, 0x70].into_iter().cycle()) {
                    block[0] = tag;
                }
                for block in &mut blocks {
                    let sum = block[..127].iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
                    block[127] = 0u8.wrapping_sub(sum);
                }
                let _ = parse_hardware_id(blocks.as_flattened());
            }
        }
    }
}

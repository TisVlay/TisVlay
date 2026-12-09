//! Desktop identity probe: decide which DRM connector each TV mirrors, from
//! the TV's display connector setting or, without one, by comparing each
//! connected display's EDID with the TV's reported identity. Settings and
//! identities are consumed from our own wire (the config and identity
//! keys), and the matches feed back into the world, where they scope DPMS
//! events per TV.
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
use tisvlay_world::{InEvent, WorldClient, is_display_connector};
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
    /// Whether it has connected since the daemon started. Until then
    /// nothing says what make it is: the store keeps no reported
    /// identity.
    reported: bool,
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
    /// The EDID comparison: the display identity it matched, how well
    /// that scored, and whether the comparison alone decided it. A match
    /// it didn't decide is tie-broken: another display or another TV
    /// would have scored as well, and id and name order chose.
    Edid {
        display: HardwareId,
        score: u32,
        tied: bool,
    },
}

impl Match {
    fn edid_score(&self) -> Option<u32> {
        match self.basis {
            Basis::Setting => None,
            Basis::Edid { score, .. } => Some(score),
        }
    }

    fn is_tied(&self) -> bool {
        matches!(self.basis, Basis::Edid { tied: true, .. })
    }
}

/// A TV gaining, changing or (`None`) losing its connector.
type Change = (Uuid, Option<String>);

/// What is known of a setting-less TV's make.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Make {
    /// It hasn't connected since the daemon started, so it could be any.
    Unreported,
    /// What it reported: `None` for a TV that names no manufacturer,
    /// which no EDID can be compared with.
    Reported(Option<String>),
}

/// The setting-less TVs in play.
type Roster = BTreeMap<Uuid, Make>;

/// A display a hand can be dealt: its connector and its EDID identity.
type Card<'a> = (&'a str, &'a HardwareId);

/// What a deal gives one TV.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seat {
    /// The dealt display, by its place in the hand.
    card: usize,
    score: u32,
    tied: bool,
}

/// Deal `cards` (sorted by connector) to `members`, the TVs of one make
/// the EDID comparison hasn't settled: best score first, then lowest TV
/// id, then connector name. `stand_ins` are TVs that haven't reported and
/// so could be any member's twin: each is dealt as if it scored what the
/// best member does, which holds its place in id order. `unreported` says
/// whether any TV is unreported, dealt in or not: while one is, only a
/// score no other unit can reach is evidence.
fn deal_once(
    members: &BTreeMap<Uuid, &HardwareId>,
    stand_ins: &[Uuid],
    unreported: bool,
    cards: &[Card<'_>],
) -> BTreeMap<Uuid, Seat> {
    let score = |tv: &Uuid, card: usize| -> Option<u32> {
        let (_, display) = cards.get(card)?;
        members
            .get(tv)
            .map(|identity| match_score(identity, display))
    };
    let mut pairs: Vec<(Reverse<u32>, Uuid, usize)> = Vec::new();
    for (card, _) in cards.iter().enumerate() {
        let scores = members
            .keys()
            .filter_map(|tv| Some((score(tv, card)?, *tv)));
        let mut best = 0;
        for (score, tv) in scores {
            best = best.max(score);
            pairs.push((Reverse(score), tv, card));
        }
        pairs.extend(stand_ins.iter().map(|tv| (Reverse(best), *tv, card)));
    }
    pairs.sort();

    // Who took each card, and whether the comparison alone decided it.
    let mut taken: Vec<Option<bool>> = vec![None; cards.len()];
    let mut seated: BTreeSet<Uuid> = BTreeSet::new();
    let mut seats = BTreeMap::new();
    for (Reverse(pair_score), tv, card) in pairs {
        if seated.contains(&tv) || taken.get(card).is_none_or(Option::is_some) {
            continue;
        }
        seated.insert(tv);
        let tied = if members.contains_key(&tv) {
            // Evidence: no other display still in play scores as well for
            // this TV, no other TV still unseated scores as well on this
            // one, and no unreported TV could.
            let another_display = (0..cards.len()).any(|other| {
                other != card
                    && taken.get(other) != Some(&Some(false))
                    && score(&tv, other).is_some_and(|s| s >= pair_score)
            });
            let another_tv = members.keys().any(|other| {
                *other != tv
                    && !seated.contains(other)
                    && score(other, card).is_some_and(|s| s >= pair_score)
            });
            let unreported_could = unreported && pair_score < SERIAL_SCORE;
            let tied = another_display || another_tv || unreported_could;
            seats.insert(
                tv,
                Seat {
                    card,
                    score: pair_score,
                    tied,
                },
            );
            tied
        } else {
            true
        };
        if let Some(slot) = taken.get_mut(card) {
            *slot = Some(tied);
        }
    }
    seats
}

/// [`deal_once`], with the stand-ins that cost no member anything: while
/// some member gets no display, or a lower-scoring one, than it would
/// without them, the highest-id stand-in is dropped.
fn deal(
    members: &BTreeMap<Uuid, &HardwareId>,
    stand_ins: &[Uuid],
    cards: &[Card<'_>],
) -> BTreeMap<Uuid, Seat> {
    let unreported = !stand_ins.is_empty();
    let alone = deal_once(members, &[], unreported, cards);
    let mut kept = stand_ins;
    loop {
        let dealt = deal_once(members, kept, unreported, cards);
        let costs = members
            .keys()
            .any(|tv| dealt.get(tv).map(|seat| seat.score) < alone.get(tv).map(|seat| seat.score));
        match kept.split_last() {
            Some((_, fewer)) if costs => kept = fewer,
            _ => return dealt,
        }
    }
}

/// Which TV mirrors which connector.
///
/// A TV with a display connector setting is matched to that connector
/// while its directory exists, whatever any EDID says and with or without
/// a reported identity, and the connector isn't offered to other TVs.
///
/// The rest are matched by EDID, and such a match is sticky: a pass leaves
/// it alone, through its display reading `disconnected` (a powered-off TV
/// drops its EDID link). It ends when its TV is removed, the TV's
/// manufacturer no longer equals the display's, the connector's display
/// now contradicts it, the connector's directory is gone, a display that
/// scores strictly higher for the TV turns up, or a setting takes the TV
/// or the connector.
///
/// Where the EDID comparison can't tell TVs or displays apart, id and name
/// order decide, over every paired TV that could be in the tie, so the
/// result doesn't follow the order identities arrive in. Such a tie-broken
/// match is dealt again when the TVs in play change ([`Self::assign`]); a
/// match the comparison decided is not, while it still decides it.
#[derive(Debug, Default)]
pub(crate) struct Matcher {
    tvs: BTreeMap<Uuid, Tv>,
    matches: BTreeMap<Uuid, Match>,
    /// TVs whose setting names no connector, as of the last pass: the
    /// warning is logged when one joins.
    unmet: BTreeSet<Uuid>,
    /// The setting-less TVs and their makes as of the last pass.
    roster: Roster,
}

impl Matcher {
    /// A TV's identity sample. `connected` says the TV has connected
    /// since the daemon started, whatever it reported. An identity
    /// without a manufacturer can't anchor a match and is not kept, so a
    /// connect that reports less than the last one doesn't unseat the TV.
    pub(crate) fn set_identity(&mut self, tv: Uuid, identity: HardwareId, connected: bool) {
        let known = self.tvs.entry(tv).or_default();
        known.reported |= connected;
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

    pub(crate) fn remove(&mut self, tv: &Uuid) {
        self.tvs.remove(tv);
        self.matches.remove(tv);
        self.unmet.remove(tv);
    }

    /// The connectors some TV is matched to.
    pub(crate) fn connectors(&self) -> HashSet<&String> {
        self.matches.values().map(|m| &m.connector).collect()
    }

    /// Bring the matches up to date with a scan, and return what changed.
    pub(crate) fn pass(&mut self, displays: &[Display]) -> Vec<Change> {
        let before: BTreeMap<Uuid, String> = self
            .matches
            .iter()
            .map(|(tv, m)| (*tv, m.connector.clone()))
            .collect();
        let reserved = self.apply_settings(displays);
        self.end_stale(displays);
        self.yield_to_better(displays, &reserved);
        self.assign(displays, &reserved);
        self.tvs
            .keys()
            .filter_map(|tv| {
                let now = self.matches.get(tv).map(|m| &m.connector);
                (before.get(tv) != now).then(|| (*tv, now.cloned()))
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

    /// End the EDID matches the TV's identity or the connector's display
    /// no longer bears out, and re-score the rest against both.
    fn end_stale(&mut self, displays: &[Display]) {
        let tvs = &self.tvs;
        self.matches.retain(|tv, held| {
            let Basis::Edid { display: matched, score: held_score, .. } = &mut held.basis else {
                return true;
            };
            let Some(identity) = tvs.get(tv).and_then(|known| known.identity.as_ref()) else {
                return false;
            };
            if !identity_matches(identity, matched) {
                info!(%tv, connector = %held.connector, "match ended: the TV reports another manufacturer");
                return false;
            }
            *held_score = match_score(identity, matched);
            let Some(display) = displays.iter().find(|d| d.connector == held.connector) else {
                info!(%tv, connector = %held.connector, "match ended: the connector is gone");
                return false;
            };
            // Disconnected, or an EDID that doesn't parse, contradicts
            // nothing.
            let Some(seen) = &display.hardware_id else {
                return true;
            };
            if !identity_matches(identity, seen) || match_score(identity, seen) < *held_score {
                info!(%tv, connector = %held.connector, "match ended: another display is on the connector");
                return false;
            }
            *matched = seen.clone();
            *held_score = match_score(identity, seen);
            true
        });
    }

    /// Release a TV whose standing match a connected display beats
    /// outright, along with that display's holder when the TV outscores
    /// it there. Displays the EDID can't tell apart never score higher
    /// than each other, so this never moves a tie.
    fn yield_to_better(&mut self, displays: &[Display], reserved: &HashSet<String>) {
        let mut released: Vec<Uuid> = Vec::new();
        for (tv, held) in &self.matches {
            let Some(held_score) = held.edid_score() else {
                continue;
            };
            let Some(identity) = self.tvs.get(tv).and_then(|known| known.identity.as_ref()) else {
                continue;
            };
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
                if score > held_score
                    && holder.is_none_or(|(_, other)| other.edid_score().is_some_and(|s| s < score))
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

    /// Evidence is what holds now: make tie-broken each match the
    /// comparison decided that a TV now in play could claim as well. That
    /// is an unreported TV, unless the score includes a serial, or a
    /// reported one that scores as high on the display and holds no such
    /// match of its own.
    fn rejudge(&mut self, unreported: bool) {
        let rivaled: Vec<Uuid> = self
            .matches
            .iter()
            .filter(|(tv, held)| {
                let Basis::Edid {
                    display,
                    score,
                    tied: false,
                } = &held.basis
                else {
                    return false;
                };
                (unreported && *score < SERIAL_SCORE)
                    || self.tvs.iter().any(|(other, known)| {
                        other != *tv
                            && known.setting.is_none()
                            && self.matches.get(other).is_none_or(Match::is_tied)
                            && known.identity.as_ref().is_some_and(|identity| {
                                identity_matches(identity, display)
                                    && match_score(identity, display) >= *score
                            })
                    })
            })
            .map(|(tv, _)| *tv)
            .collect();
        for tv in rivaled {
            if let Some(Match {
                basis: Basis::Edid { tied, .. },
                ..
            }) = self.matches.get_mut(&tv)
            {
                *tied = true;
            }
        }
    }

    /// Match by EDID what the passes before left open. For each make, the
    /// TVs without a setting or a match the comparison decided are dealt
    /// that make's displays ([`deal`]): the connectors their tie-broken
    /// matches hold, and the connected displays nothing else claims.
    ///
    /// The deal replaces those TVs' matches when the TVs in play changed
    /// since the last pass, or when it seats more of them than have a
    /// match. Otherwise the matches stand, so a display going dark, or
    /// turning up when no TV is waiting for one, moves no TV off its
    /// connector.
    fn assign(&mut self, displays: &[Display], reserved: &HashSet<String>) {
        let roster: Roster = self
            .tvs
            .iter()
            .filter(|(_, known)| known.setting.is_none())
            .map(|(tv, known)| {
                let make = match &known.identity {
                    Some(identity) => Make::Reported(identity.manufacturer.clone()),
                    None if known.reported => Make::Reported(None),
                    None => Make::Unreported,
                };
                (*tv, make)
            })
            .collect();
        let changed = roster != self.roster;
        let stand_ins: Vec<Uuid> = roster
            .iter()
            .filter_map(|(tv, make)| (*make == Make::Unreported).then_some(*tv))
            .collect();
        if changed {
            self.rejudge(!stand_ins.is_empty());
        }
        let makes: BTreeSet<&String> = roster
            .values()
            .filter_map(|make| match make {
                Make::Reported(Some(make)) => Some(make),
                _ => None,
            })
            .collect();
        let mut adopted: Vec<(Uuid, Option<Match>)> = Vec::new();
        for make in makes {
            let members: BTreeMap<Uuid, &HardwareId> = self
                .tvs
                .iter()
                .filter(|(tv, known)| {
                    known.setting.is_none() && self.matches.get(tv).is_none_or(Match::is_tied)
                })
                .filter_map(|(tv, known)| Some((*tv, known.identity.as_ref()?)))
                .filter(|(_, identity)| identity.manufacturer.as_ref() == Some(make))
                .collect();
            let mut cards: Vec<Card<'_>> = Vec::new();
            for (tv, held) in &self.matches {
                if let Basis::Edid { display, .. } = &held.basis
                    && members.contains_key(tv)
                {
                    cards.push((&held.connector, display));
                }
            }
            let claimed = self.connectors();
            for display in displays {
                if let Some(seen) = &display.hardware_id
                    && seen.manufacturer.as_ref() == Some(make)
                    && !claimed.contains(&display.connector)
                    && !reserved.contains(&display.connector)
                {
                    cards.push((&display.connector, seen));
                }
            }
            cards.sort_by_key(|(connector, _)| *connector);
            let dealt = deal(&members, &stand_ins, &cards);
            let matched = members
                .keys()
                .filter(|tv| self.matches.contains_key(tv))
                .count();
            if !(changed || dealt.len() > matched) {
                continue;
            }
            for tv in members.keys() {
                let seat = dealt.get(tv).and_then(|seat| {
                    let (connector, display) = cards.get(seat.card)?;
                    Some(Match {
                        connector: (*connector).to_string(),
                        basis: Basis::Edid {
                            display: (*display).clone(),
                            score: seat.score,
                            tied: seat.tied,
                        },
                    })
                });
                adopted.push((*tv, seat));
            }
        }
        for (tv, seat) in adopted {
            let held = self.matches.get(&tv).map(|held| &held.connector);
            if let Some(new) = &seat
                && new.is_tied()
                && held != Some(&new.connector)
            {
                let connector = &new.connector;
                info!(%tv, %connector, "matched on a tie: the EDIDs can't tell this TV's display from another, so set its display connector if this one is wrong");
            }
            match seat {
                Some(seat) => self.matches.insert(tv, seat),
                None => self.matches.remove(&tv),
            };
        }
        self.roster = roster;
    }
}

/// Consume identity and config keys from our own wire, scan sysfs, feed matches
/// into the world, and keep one DPMS watcher per matched connector.
/// The periodic pass catches displays plugged in later.
///
/// Watcher lifecycle rides the match table: a connector gains a watcher
/// when some TV matches it and loses it when no TV holds it anymore.
/// Matches persist across a display reading `disconnected`, and the
/// watcher itself idles on disconnected status, so watchers don't churn
/// with TV power state.
pub(crate) async fn probe_task(
    session: Session,
    site: String,
    world: WorldClient,
    displays: Displays,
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
    let mut watchers: HashMap<String, tokio::task::JoinHandle<()>> = HashMap::new();
    let mut ticker = tokio::time::interval(displays.probe_period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    info!("desktop probe started");
    loop {
        tokio::select! {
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
                        // The capability list is empty until the first
                        // connect.
                        let connected = !identity.capabilities.is_empty();
                        matcher.set_identity(tv, HardwareId {
                            manufacturer: identity.make,
                            model: identity.model,
                            serial: identity.serial,
                        }, connected);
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
            for (tv, connector) in matcher.pass(&scanned) {
                world.send(InEvent::ConnectorMatched { tv, connector });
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
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", None), true);
    }

    /// A paired TV as the daemon's start publishes it, before it
    /// connects: known, with nothing reported.
    fn pair(matcher: &mut Matcher, tv: Uuid) {
        matcher.set_identity(tv, HardwareId::default(), false);
    }

    fn held(matcher: &Matcher) -> Vec<(Uuid, &str)> {
        matcher
            .matches
            .iter()
            .map(|(tv, held)| (*tv, held.connector.as_str()))
            .collect()
    }

    /// Two TVs of one make whose EDIDs match neither model nor serial,
    /// both on: the lower id on the first connector.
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
            "a tie resolves in id order"
        );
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

    /// Identities arrive one at a time, as each TV connects, and the
    /// result must not follow their order: every paired TV is known from
    /// the start, so the higher id reporting first leaves the first
    /// connector to the lower.
    #[test]
    fn twins_match_the_same_whichever_reports_first() {
        let (a, b) = ids();
        for order in [[a, b], [b, a]] {
            let tree = Tree::new();
            tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
            tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
            let mut matcher = Matcher::default();
            pair(&mut matcher, a);
            pair(&mut matcher, b);
            assert_eq!(matcher.pass(&tree.scan()), []);
            let [first, second] = order;
            let its = |tv: Uuid| if tv == a { HDMI_1 } else { HDMI_2 };
            report(&mut matcher, first);
            assert_eq!(
                matcher.pass(&tree.scan()),
                [(first, Some(its(first).into()))],
                "the first to report takes its own place"
            );
            report(&mut matcher, second);
            assert_eq!(
                matcher.pass(&tree.scan()),
                [(second, Some(its(second).into()))],
                "and is not moved by the second"
            );
        }
    }

    /// The same with one display up before the other: whichever TV
    /// reports first has the only display, and once both are up the
    /// twins are in id order either way.
    #[test]
    fn twins_match_the_same_with_one_display_up_first() {
        let (a, b) = ids();
        for order in [[a, b], [b, a]] {
            let tree = Tree::new();
            tree.disconnect(HDMI_1);
            tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
            let mut matcher = Matcher::default();
            pair(&mut matcher, a);
            pair(&mut matcher, b);
            let [first, second] = order;
            report(&mut matcher, first);
            assert_eq!(
                matcher.pass(&tree.scan()),
                [(first, Some(HDMI_2.into()))],
                "an unreported TV costs a reported one no display"
            );
            report(&mut matcher, second);
            matcher.pass(&tree.scan());
            assert_eq!(
                held(&matcher),
                [(a, HDMI_2)],
                "the lower id has the one display"
            );
            tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
            matcher.pass(&tree.scan());
            assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);
        }
    }

    /// A third TV of the make paired later, with an id below, between or
    /// above the twins': the three end in id order, as a restart would
    /// put them.
    #[test]
    fn a_third_twin_added_later_joins_in_id_order() {
        let (low, mid, high) = (Uuid::from_u128(1), Uuid::from_u128(5), Uuid::from_u128(9));
        for third in [low, mid, high] {
            let tree = Tree::new();
            for connector in [HDMI_1, HDMI_2, HDMI_3] {
                tree.connect(connector, &edid("GSM", TWIN, 0));
            }
            let mut matcher = Matcher::default();
            let first_two: Vec<Uuid> = [low, mid, high]
                .into_iter()
                .filter(|tv| *tv != third)
                .collect();
            for tv in &first_two {
                report(&mut matcher, *tv);
            }
            matcher.pass(&tree.scan());
            assert_eq!(
                held(&matcher),
                [(first_two[0], HDMI_1), (first_two[1], HDMI_2)]
            );
            report(&mut matcher, third);
            matcher.pass(&tree.scan());
            assert_eq!(
                held(&matcher),
                [(low, HDMI_1), (mid, HDMI_2), (high, HDMI_3)]
            );
        }
    }

    /// One twin has a setting: it takes that connector, and the other is
    /// dealt what is left, in either order of their keys.
    #[test]
    fn a_twin_with_a_setting_leaves_the_other_the_rest() {
        let (a, b) = ids();
        for set_first in [true, false] {
            let tree = Tree::new();
            tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
            tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
            let mut matcher = Matcher::default();
            pair(&mut matcher, a);
            pair(&mut matcher, b);
            if set_first {
                matcher.set_setting(a, Some(HDMI_1.into()));
                matcher.pass(&tree.scan());
            }
            report(&mut matcher, b);
            matcher.pass(&tree.scan());
            matcher.set_setting(a, Some(HDMI_1.into()));
            report(&mut matcher, a);
            matcher.pass(&tree.scan());
            assert_eq!(held(&matcher), [(a, HDMI_1), (b, HDMI_2)]);

            // The setting on the other connector takes it from the twin.
            matcher.set_setting(a, Some(HDMI_2.into()));
            matcher.pass(&tree.scan());
            assert_eq!(held(&matcher), [(a, HDMI_2), (b, HDMI_1)]);
        }
    }

    /// An unreported TV holds its place only while it could be a twin.
    /// Reporting another make, or none, it leaves the hand, and the
    /// tie-broken match moves to what the deal gives without it: the same
    /// as had it reported first.
    #[test]
    fn an_unreported_tv_that_is_no_twin_gives_its_place_back() {
        let (a, b) = ids();
        for other in [hw("SAM", "QN90", None), HardwareId::default()] {
            let tree = Tree::new();
            tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
            tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
            let mut matcher = Matcher::default();
            pair(&mut matcher, a);
            report(&mut matcher, b);
            assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_2.into()))]);
            matcher.set_identity(a, other, true);
            assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_1.into()))]);
        }
    }

    /// A match the comparison decided is not dealt while it still
    /// decides it. A TV alone of its make on the only such display keeps
    /// it through another display turning up and another make's TV
    /// reporting, and is dealt in id order once a twin is paired, so the
    /// result never depends on which TV was seen first.
    #[test]
    fn a_lone_tvs_match_stands_until_a_twin_is_paired() {
        let (a, b) = ids();
        let tree = Tree::new();
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        let mut matcher = Matcher::default();
        report(&mut matcher, b);
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_2.into()))]);
        assert!(!matcher.matches[&b].is_tied());
        tree.connect(HDMI_1, &edid("GSM", TWIN, 0));
        matcher.set_identity(Uuid::from_u128(7), hw("SAM", "QN90", None), true);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(held(&matcher), [(b, HDMI_2)]);

        tree.remove(HDMI_1);
        report(&mut matcher, a);
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_2.into())), (b, None)],
            "the twin's lower id has the one display, as if it had reported first"
        );
    }

    /// A serial the EDID carries decides a match whatever else is in
    /// play: no unreported TV can share it, and a twin paired later is
    /// dealt the rest.
    #[test]
    fn a_serial_match_is_never_dealt_again() {
        let (a, b) = ids();
        let tree = Tree::new();
        tree.connect(HDMI_1, &edid("GSM", TWIN, 123));
        tree.connect(HDMI_2, &edid("GSM", TWIN, 0));
        let mut matcher = Matcher::default();
        pair(&mut matcher, a);
        matcher.set_identity(b, hw("GSM", "OLED42C3PUA", Some("123")), true);
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_1.into()))]);
        assert!(!matcher.matches[&b].is_tied());
        report(&mut matcher, a);
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_2.into()))]);
    }

    /// A deal of an unchanged roster is a fixed point: passes without
    /// news change nothing, stand-ins in the hand or not.
    #[test]
    fn a_second_deal_changes_nothing() {
        let (a, b) = ids();
        let tree = Tree::new();
        for connector in [HDMI_1, HDMI_2, HDMI_3] {
            tree.connect(connector, &edid("GSM", TWIN, 0));
        }
        let mut matcher = Matcher::default();
        pair(&mut matcher, a);
        pair(&mut matcher, Uuid::from_u128(3));
        report(&mut matcher, b);
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_2.into()))]);
        for _ in 0..3 {
            assert_eq!(matcher.pass(&tree.scan()), []);
        }
        tree.disconnect(HDMI_1);
        tree.disconnect(HDMI_3);
        assert_eq!(matcher.pass(&tree.scan()), []);
    }

    /// A display turning up while every TV has a match moves none of
    /// them, tie-broken or not.
    #[test]
    fn a_display_turning_up_moves_nothing() {
        let (tree, mut matcher, _, _) = twins();
        tree.connect("card1/DP-1", &edid("GSM", "LG ULTRAFINE", 0));
        assert_eq!(matcher.pass(&tree.scan()), []);
        tree.disconnect(HDMI_1);
        assert_eq!(matcher.pass(&tree.scan()), []);
    }

    /// The TV that lost its match takes no twin's connector: a deal that
    /// seats no more TVs than have a match is not applied.
    #[test]
    fn another_makes_display_on_the_connector_ends_the_match() {
        let (tree, mut matcher, a, _) = twins();
        tree.connect(HDMI_1, &edid("SAM", "Odyssey", 0));
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
    }

    #[test]
    fn a_removed_connector_ends_the_match() {
        let (tree, mut matcher, _, b) = twins();
        tree.remove(HDMI_2);
        assert_eq!(matcher.pass(&tree.scan()), [(b, None)]);
        assert_eq!(matcher.connectors().len(), 1);
    }

    /// A reconnect can report a different model or serial; only another
    /// manufacturer ends the match, even while the display is off.
    #[test]
    fn only_a_changed_manufacturer_ends_the_match() {
        let (tree, mut matcher, a, _) = twins();
        tree.disconnect(HDMI_1);
        matcher.set_identity(a, hw("GSM", "LG TV", Some("S1")), true);
        assert_eq!(matcher.pass(&tree.scan()), []);
        matcher.set_identity(a, hw("SNY", "LG TV", Some("S1")), true);
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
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
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", Some("123")), true);
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1/DP-1".into()))]
        );
        tree.connect(HDMI_1, &edid("GSM", TWIN, 123));
        assert_eq!(matcher.pass(&tree.scan()), [(tv, Some(HDMI_1.into()))]);
    }

    #[test]
    fn serial_agreement_outranks_model() {
        let tree = Tree::new();
        tree.connect("card1/DP-1", &edid("GSM", "OLED42C3PUA", 0));
        tree.connect("card1/DP-2", &edid("GSM", "other", 123));
        let tv = Uuid::from_u128(1);
        let mut matcher = Matcher::default();
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", Some("123")), true);
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1/DP-2".into()))]
        );
    }

    /// A removed twin leaves the hand, and the other is dealt alone: onto
    /// the first connector, where a restart would put it.
    #[test]
    fn a_removed_tv_frees_its_connector() {
        let (tree, mut matcher, a, b) = twins();
        matcher.remove(&a);
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_1.into()))]);
        assert_eq!(matcher.connectors().len(), 1);
    }

    /// The setting wins over the EDID: the twins' guessed order is
    /// reversed by one TV's setting, which takes the connector from the
    /// TV matched to it and leaves that TV the other.
    #[test]
    fn a_setting_wins_and_reserves_its_connector() {
        let (tree, mut matcher, a, b) = twins();
        matcher.set_setting(a, Some(HDMI_2.into()));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_2.into())), (b, Some(HDMI_1.into()))]
        );
        // Cleared, the TV is dealt with its twin again, in id order.
        matcher.set_setting(a, None);
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, Some(HDMI_1.into())), (b, Some(HDMI_2.into()))]
        );
        assert!(matches!(matcher.matches[&a].basis, Basis::Edid { .. }));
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
    /// with the connector.
    #[test]
    fn a_setting_for_a_missing_connector_matches_nothing() {
        let (tree, mut matcher, a, b) = twins();
        matcher.set_setting(a, Some("card2/DP-5".into()));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(a, None), (b, Some(HDMI_1.into()))],
            "the twin is dealt alone meanwhile"
        );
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

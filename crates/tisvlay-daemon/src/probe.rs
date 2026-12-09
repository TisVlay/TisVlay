//! Desktop identity probe: read each DRM connector's EDID into a
//! `HardwareId`, match the connected displays against TV identities
//! (consumed from our own wire, the identity keys) and feed the matches
//! into the world, where they scope DPMS events per TV.
//!
//! Connector names use the full sysfs directory name (`card1-HDMI-A-1`),
//! matching what the DPMS watcher is configured with.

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
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tisvlay_core::HardwareId;
use tisvlay_protocol::keys;
use tisvlay_protocol::payload::{self, StatePayload};
use tisvlay_world::{InEvent, WorldClient};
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
    pub connector: String,
    /// Whether its `status` reads `connected`. A powered-off TV drops its
    /// EDID link and reads `disconnected`.
    pub connected: bool,
    /// The display's EDID identity: present only while connected, with an
    /// EDID that parses.
    pub hardware_id: Option<HardwareId>,
}

/// Every connector directory under `root`, by name. `None` when the root
/// can't be listed: nothing is known then, which is not the same as no
/// connectors.
pub(crate) fn scan(root: &Path) -> Option<Vec<Display>> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // DRM connector dirs look like `card1-HDMI-A-1`.
        if !name.starts_with("card") || !name.contains('-') {
            continue;
        }
        let dir = entry.path();
        let connected = std::fs::read_to_string(dir.join("status"))
            .map(|s| s.trim() == "connected")
            .unwrap_or(false);
        let hardware_id = connected
            .then(|| std::fs::read(dir.join("edid")).ok())
            .flatten()
            .filter(|edid| !edid.is_empty())
            .and_then(|edid| match parse_hardware_id(&edid) {
                Ok(hardware_id) => Some(hardware_id),
                Err(e) => {
                    debug!(connector = %name, error = %e, "EDID parse failed");
                    None
                }
            });
        out.push(Display {
            connector: name,
            connected,
            hardware_id,
        });
    }
    out.sort_by(|a, b| a.connector.cmp(&b.connector));
    Some(out)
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
        score = score.saturating_add(2);
    }
    score
}

/// A TV's standing match: the connector, the display identity it was
/// matched on and how well that scored.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Match {
    connector: String,
    display: HardwareId,
    score: u32,
}

/// A TV gaining, changing or (`None`) losing its connector.
type Change = (Uuid, Option<String>);

/// Which TV mirrors which connector. A match is sticky: a pass leaves a
/// standing match alone, through its display reading `disconnected` (a
/// powered-off TV drops its EDID link), and assigns only unmatched TVs to
/// unclaimed connected displays. A match ends when its TV is removed, the
/// TV's manufacturer no longer equals the display's, the connector's
/// display now contradicts it, the connector's directory is gone, or a
/// display that scores strictly higher for the TV turns up.
#[derive(Debug, Default)]
pub(crate) struct Matcher {
    tvs: BTreeMap<Uuid, HardwareId>,
    matches: BTreeMap<Uuid, Match>,
}

impl Matcher {
    /// A TV's reported identity. One without a manufacturer can't anchor a
    /// match and is ignored, so a connect that reports less than the last
    /// one doesn't unseat the TV.
    pub(crate) fn set_identity(&mut self, tv: Uuid, identity: HardwareId) {
        if identity.manufacturer.is_some() {
            self.tvs.insert(tv, identity);
        }
    }

    pub(crate) fn remove(&mut self, tv: &Uuid) {
        self.tvs.remove(tv);
        self.matches.remove(tv);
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
        self.end_stale(displays);
        self.yield_to_better(displays);
        self.assign(displays);
        self.tvs
            .keys()
            .filter_map(|tv| {
                let now = self.matches.get(tv).map(|m| &m.connector);
                (before.get(tv) != now).then(|| (*tv, now.cloned()))
            })
            .collect()
    }

    /// End the matches the TV's identity or the connector's display no
    /// longer bears out, and re-score the rest against both.
    fn end_stale(&mut self, displays: &[Display]) {
        let tvs = &self.tvs;
        self.matches.retain(|tv, held| {
            let Some(identity) = tvs.get(tv) else {
                return false;
            };
            if !identity_matches(identity, &held.display) {
                info!(%tv, connector = %held.connector, "match ended: the TV reports another manufacturer");
                return false;
            }
            held.score = match_score(identity, &held.display);
            let Some(display) = displays.iter().find(|d| d.connector == held.connector) else {
                info!(%tv, connector = %held.connector, "match ended: the connector is gone");
                return false;
            };
            // Disconnected, or an EDID that doesn't parse, contradicts
            // nothing.
            let Some(seen) = &display.hardware_id else {
                return true;
            };
            if !identity_matches(identity, seen) || match_score(identity, seen) < held.score {
                info!(%tv, connector = %held.connector, "match ended: another display is on the connector");
                return false;
            }
            held.display = seen.clone();
            held.score = match_score(identity, seen);
            true
        });
    }

    /// Release a TV whose standing match a connected display beats
    /// outright, along with that display's holder when the TV outscores
    /// it there. Displays the EDID can't tell apart never score higher
    /// than each other, so this never moves a tie.
    fn yield_to_better(&mut self, displays: &[Display]) {
        let mut released: Vec<Uuid> = Vec::new();
        for (tv, held) in &self.matches {
            let Some(identity) = self.tvs.get(tv) else {
                continue;
            };
            for display in displays {
                let Some(seen) = &display.hardware_id else {
                    continue;
                };
                if display.connector == held.connector || !identity_matches(identity, seen) {
                    continue;
                }
                let score = match_score(identity, seen);
                let holder = self
                    .matches
                    .iter()
                    .find(|(_, other)| other.connector == display.connector);
                if score > held.score && holder.is_none_or(|(_, other)| other.score < score) {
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

    /// Give unmatched TVs the unclaimed connected displays: best score
    /// first, then lowest TV id, then connector name, so the same TVs and
    /// displays always match the same way.
    fn assign(&mut self, displays: &[Display]) {
        let mut claimed: HashSet<String> = self.connectors().into_iter().cloned().collect();
        let mut pairs: Vec<(u32, Uuid, &Display, &HardwareId)> = Vec::new();
        for (tv, identity) in &self.tvs {
            if self.matches.contains_key(tv) {
                continue;
            }
            for display in displays {
                if let Some(seen) = &display.hardware_id
                    && !claimed.contains(&display.connector)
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
                other_tv == tv
                    && other_score == score
                    && other.connector != display.connector
                    && !claimed.contains(&other.connector)
            });
            if tied {
                let connector = &display.connector;
                info!(%tv, %connector, "matched on a tie: the EDIDs can't tell this TV's display from another");
            }
            claimed.insert(display.connector.clone());
            self.matches.insert(
                *tv,
                Match {
                    connector: display.connector.clone(),
                    display: (*seen).clone(),
                    score: *score,
                },
            );
        }
    }
}

/// Consume identity keys from our own wire, scan sysfs, feed matches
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
                        matcher.set_identity(tv, HardwareId {
                            manufacturer: identity.make,
                            model: identity.model,
                            serial: identity.serial,
                        });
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

    /// A fake DRM sysfs root.
    struct Tree(tempfile::TempDir);

    impl Tree {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        /// A connected connector showing `edid`.
        fn connect(&self, connector: &str, edid: &[u8]) {
            let dir = self.0.path().join(connector);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), "connected\n").unwrap();
            std::fs::write(dir.join("edid"), edid).unwrap();
        }

        /// What a powered-off TV leaves: the directory, no EDID.
        fn disconnect(&self, connector: &str) {
            let dir = self.0.path().join(connector);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("status"), "disconnected\n").unwrap();
            std::fs::write(dir.join("edid"), b"").unwrap();
        }

        fn remove(&self, connector: &str) {
            std::fs::remove_dir_all(self.0.path().join(connector)).unwrap();
        }

        fn scan(&self) -> Vec<Display> {
            scan(self.0.path()).expect("the root is readable")
        }
    }

    const HDMI_1: &str = "card1-HDMI-A-1";
    const HDMI_2: &str = "card1-HDMI-A-2";

    /// Two TVs of one make whose EDIDs match neither model nor serial,
    /// both on: the lower id on the first connector.
    fn twins() -> (Tree, Matcher, Uuid, Uuid) {
        let tree = Tree::new();
        tree.connect(HDMI_1, &edid("GSM", "LG TV SSCR2", 0));
        tree.connect(HDMI_2, &edid("GSM", "LG TV SSCR2", 0));
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut matcher = Matcher::default();
        matcher.set_identity(b, hw("GSM", "OLED65G4SUB", None));
        matcher.set_identity(a, hw("GSM", "OLED42C3PUA", None));
        let changes = matcher.pass(&tree.scan());
        assert_eq!(
            changes,
            [(a, Some(HDMI_1.into())), (b, Some(HDMI_2.into()))],
            "a first-time tie resolves in id order"
        );
        (tree, matcher, a, b)
    }

    #[test]
    fn the_synthesized_edid_parses() {
        assert_eq!(
            parse_hardware_id(&edid("GSM", "LG TV SSCR2", 123)).unwrap(),
            hw("GSM", "LG TV SSCR2", Some("123"))
        );
    }

    #[test]
    fn manufacturer_anchors_the_match() {
        assert!(identity_matches(
            &hw("GSM", "OLED42C3PUA", None),
            &hw("GSM", "LG TV SSCR2", None)
        ));
        assert!(!identity_matches(
            &hw("GSM", "OLED42C3PUA", None),
            &hw("SAM", "OLED42C3PUA", None)
        ));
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
            matcher.set_identity(b, hw("GSM", "OLED65G4SUB", None));
            matcher.set_identity(a, hw("GSM", "OLED42C3PUA", None));
            assert_eq!(matcher.pass(&tree.scan()), []);
            assert_eq!(matcher.matches[&a].connector, HDMI_1);
            assert_eq!(matcher.matches[&b].connector, HDMI_2);
            assert_eq!(matcher.connectors().len(), 2, "both watchers stay");
        }
    }

    /// A TV matched while its twin's display was off keeps its connector
    /// when the twin's appears; the twin takes the other.
    #[test]
    fn a_standing_match_is_left_alone() {
        let tree = Tree::new();
        tree.disconnect(HDMI_1);
        tree.connect(HDMI_2, &edid("GSM", "LG TV SSCR2", 0));
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut matcher = Matcher::default();
        matcher.set_identity(a, hw("GSM", "OLED42C3PUA", None));
        assert_eq!(matcher.pass(&tree.scan()), [(a, Some(HDMI_2.into()))]);
        tree.connect(HDMI_1, &edid("GSM", "LG TV SSCR2", 0));
        matcher.set_identity(b, hw("GSM", "OLED65G4SUB", None));
        assert_eq!(matcher.pass(&tree.scan()), [(b, Some(HDMI_1.into()))]);
    }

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
        matcher.set_identity(a, hw("GSM", "LG TV", Some("S1")));
        assert_eq!(matcher.pass(&tree.scan()), []);
        matcher.set_identity(a, hw("SNY", "LG TV", Some("S1")));
        assert_eq!(matcher.pass(&tree.scan()), [(a, None)]);
    }

    /// A TV matched on a guess before its own display came up moves to
    /// the display whose serial it reports.
    #[test]
    fn a_better_matching_display_takes_over() {
        let tree = Tree::new();
        tree.connect("card1-DP-1", &edid("GSM", "LG ULTRAFINE", 0));
        tree.disconnect(HDMI_1);
        let tv = Uuid::from_u128(1);
        let mut matcher = Matcher::default();
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", Some("123")));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1-DP-1".into()))]
        );
        tree.connect(HDMI_1, &edid("GSM", "LG TV SSCR2", 123));
        assert_eq!(matcher.pass(&tree.scan()), [(tv, Some(HDMI_1.into()))]);
    }

    #[test]
    fn serial_agreement_outranks_model() {
        let tree = Tree::new();
        tree.connect("card1-DP-1", &edid("GSM", "OLED42C3PUA", 0));
        tree.connect("card1-DP-2", &edid("GSM", "other", 123));
        let tv = Uuid::from_u128(1);
        let mut matcher = Matcher::default();
        matcher.set_identity(tv, hw("GSM", "OLED42C3PUA", Some("123")));
        assert_eq!(
            matcher.pass(&tree.scan()),
            [(tv, Some("card1-DP-2".into()))]
        );
    }

    #[test]
    fn a_removed_tv_frees_its_connector() {
        let (tree, mut matcher, a, _) = twins();
        matcher.remove(&a);
        assert_eq!(matcher.pass(&tree.scan()), []);
        assert_eq!(matcher.connectors().len(), 1);
    }

    /// A root that can't be listed says nothing about the connectors.
    #[test]
    fn an_unreadable_root_is_not_an_empty_one() {
        let tree = Tree::new();
        assert_eq!(scan(&tree.0.path().join("missing")), None);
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

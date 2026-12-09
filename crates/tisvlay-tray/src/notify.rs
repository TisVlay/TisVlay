//! Desktop notifications + the per-user settings service.
//!
//! The notifier funnels every emit through one worker task (flap-storm
//! hardening: at most one in-flight `show_async`, category gate checked
//! lock-free before enqueue). The worker keeps the desktop's handle for a
//! toast shown in a slot, so a later one replaces it and a withdrawal
//! closes it. Settings persist to
//! `tray.toml` and are served on the user socket — a cached pub at
//! `user/tray/settings`, rpcs under `user/tray/rpc/*`, and a liveliness
//! token — so the GUI personalizes them per user, live.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use notify_rust::Notification;
use serde::{Deserialize, Serialize};
use tisvlay::NotificationCategory;
use tisvlay_protocol::endpoint::user_tray;
use tisvlay_protocol::error::WireError;
use tisvlay_protocol::{keys, rpc};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use uuid::Uuid;
use zenoh::Session;
use zenoh::bytes::Encoding;
use zenoh::query::Query;
use zenoh_ext::{AdvancedPublisherBuilderExt, CacheConfig, MissDetectionConfig};

pub use tisvlay_protocol::rpc::NotificationSettings;

/// On-disk wrapper for the settings file: the schema version tag rides
/// the persisted form only, never the wire body. Absence *defines*
/// version 1; migration logic waits until a v2 exists. Written whole, and
/// read through [`SettingsFile`].
#[derive(Serialize, Deserialize)]
#[serde(from = "SettingsFile")]
struct PersistedSettings {
    version: u32,
    #[serde(flatten)]
    settings: NotificationSettings,
}

/// The settings file as read. A switch the file leaves out is at its
/// default, so a hand edit may hold only what it changes, and a file
/// written before a switch existed still reads. The switches are the
/// update rpc's patch type for its optional fields, applied here over the
/// defaults and never over the live settings: deleting a line resets it.
#[derive(Deserialize)]
struct SettingsFile {
    #[serde(default = "schema_v1")]
    version: u32,
    #[serde(flatten)]
    switches: rpc::NotificationSettingsPatch,
}

impl From<SettingsFile> for PersistedSettings {
    fn from(file: SettingsFile) -> Self {
        Self {
            version: file.version,
            settings: NotificationSettings::default().merged_with(&file.switches),
        }
    }
}

fn schema_v1() -> u32 {
    1
}

/// The settings as the notifier's gate bits, one per category at its
/// discriminant.
fn bits(settings: NotificationSettings) -> u8 {
    NotificationCategory::ALL
        .into_iter()
        .filter(|category| category.get(&settings))
        .fold(0, |bits, category| bits | 1 << category as u8)
}

/// One queued toast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub summary: String,
    pub body: String,
    /// A theme's icon by its name, or the file of one of the tray's own.
    pub icon: String,
    /// The standing notification this one is, if any: it replaces the
    /// last toast shown in the same slot, and [`Notifier::withdraw`]
    /// closes it. A TV's id, for what is said of that TV for as long as
    /// it holds.
    pub slot: Option<Uuid>,
}

/// What the notifier's worker is asked to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Emit {
    /// Show a toast.
    Show(Toast),
    /// Close the toast last shown in this slot, if the desktop still
    /// holds it.
    Withdraw(Uuid),
}

/// Lock-free category gate + single-worker emit queue.
#[derive(Clone)]
pub struct Notifier {
    enabled: Arc<AtomicU8>,
    tx: mpsc::UnboundedSender<Emit>,
}

impl std::fmt::Debug for Notifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notifier").finish_non_exhaustive()
    }
}

impl Notifier {
    /// A notifier that shows its toasts on the desktop (the session bus's
    /// notification daemon).
    pub fn new(initial: NotificationSettings) -> Self {
        let (notifier, mut rx) = Self::capturing(initial);
        tokio::spawn(async move {
            let mut shown: HashMap<Uuid, notify_rust::NotificationHandle> = HashMap::new();
            while let Some(emit) = rx.recv().await {
                let toast = match emit {
                    Emit::Show(toast) => toast,
                    Emit::Withdraw(slot) => {
                        if let Some(handle) = shown.remove(&slot) {
                            handle.close_async().await;
                        }
                        continue;
                    }
                };
                let mut notification = Notification::new();
                notification
                    .appname("TisVlay")
                    .summary(&toast.summary)
                    .body(&toast.body)
                    .icon(&toast.icon);
                if let Some(before) = toast.slot.and_then(|slot| shown.remove(&slot)) {
                    notification.id(before.id());
                }
                // One in-flight show at a time: a flap storm while the
                // notification daemon is absent collapses to sequential
                // short failures instead of N concurrent stalls.
                match notification.show_async().await {
                    Ok(handle) => {
                        if let Some(slot) = toast.slot {
                            shown.insert(slot, handle);
                        }
                    }
                    Err(e) => debug!(%e, summary = %toast.summary, "notification emit failed"),
                }
            }
        });
        notifier
    }

    /// A notifier whose emits (category gate applied) arrive on the
    /// returned receiver instead of the desktop — what tests assert on,
    /// with no real notification popping up.
    pub fn capturing(initial: NotificationSettings) -> (Self, mpsc::UnboundedReceiver<Emit>) {
        let enabled = Arc::new(AtomicU8::new(bits(initial)));
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { enabled, tx }, rx)
    }

    pub fn set_enabled(&self, settings: NotificationSettings) {
        self.enabled.store(bits(settings), Ordering::Release);
    }

    pub fn notify(&self, category: NotificationCategory, summary: &str, body: &str, icon: &str) {
        self.show(category, summary, body, icon, None);
    }

    /// Show a standing notification in `slot`, in place of the one shown
    /// there before.
    pub fn notify_in_slot(
        &self,
        category: NotificationCategory,
        slot: Uuid,
        summary: &str,
        body: &str,
        icon: &str,
    ) {
        self.show(category, summary, body, icon, Some(slot));
    }

    /// Close the notification standing in `slot`. Past the category gate:
    /// one shown before its switch was turned off still goes when it no
    /// longer holds.
    pub fn withdraw(&self, slot: Uuid) {
        let _ = self.tx.send(Emit::Withdraw(slot));
    }

    fn show(
        &self,
        category: NotificationCategory,
        summary: &str,
        body: &str,
        icon: &str,
        slot: Option<Uuid>,
    ) {
        if self.enabled.load(Ordering::Acquire) & (1 << category as u8) == 0 {
            return;
        }
        let _ = self.tx.send(Emit::Show(Toast {
            summary: summary.to_string(),
            body: body.to_string(),
            icon: icon.to_string(),
            slot,
        }));
    }

    /// Bypasses the category gate — the settings pane's test button.
    fn notify_test(&self) {
        let _ = self.tx.send(Emit::Show(Toast {
            summary: "Test notification".into(),
            body: "TisVlay tray notifications are working.".into(),
            icon: "video-display".into(),
            slot: None,
        }));
    }
}

/// Default `tray.toml` location.
pub fn default_config_path() -> PathBuf {
    directories::ProjectDirs::from("", "", "tisvlay")
        .map(|dirs| dirs.config_dir().join("tray.toml"))
        .unwrap_or_else(|| PathBuf::from("tisvlay-tray.toml"))
}

pub fn load_settings(path: &Path) -> Result<NotificationSettings> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str::<PersistedSettings>(&text)
            .map(|p| p.settings)
            .with_context(|| format!("parse {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(NotificationSettings::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// `tray.toml` as a reload sees it. A missing or unparsable file is
/// refused rather than read as the defaults, unless `record` (what the
/// tray last wrote or loaded) is still the defaults: nothing has been
/// written yet (a fresh install), so there's no file to have edited.
fn read_for_reload(
    path: &Path,
    record: NotificationSettings,
) -> Result<NotificationSettings, WireError> {
    if matches!(path.try_exists(), Ok(false)) && record == NotificationSettings::default() {
        return Ok(record);
    }
    tisvlay_runtime::fs::read_toml::<PersistedSettings>(path)
        .map(|persisted| persisted.settings)
        .map_err(WireError::store_unreadable)
}

/// Durably write `tray.toml`, keeping a hand edit's comments and layout
/// (`write_toml`), off the async runtime since the fsyncs block. A file
/// that no longer holds `record`, what the tray last wrote, carries an
/// edit nobody reloaded: it's kept aside first, as the daemon and session
/// do. Returns whether the file now holds `settings`.
async fn save_settings(
    path: &Path,
    settings: NotificationSettings,
    record: NotificationSettings,
) -> bool {
    let persisted = PersistedSettings {
        version: schema_v1(),
        settings,
    };
    let path = path.to_path_buf();
    let written = tokio::task::spawn_blocking(move || {
        let may_write =
            tisvlay_runtime::fs::keep_unreloaded_edit::<PersistedSettings>(&path, |disk| {
                disk.settings == record
            });
        may_write
            && tisvlay_runtime::fs::write_toml(&path, &persisted)
                .map_err(|e| warn!(%e, "tray config write failed"))
                .is_ok()
    })
    .await;
    written.unwrap_or_else(|e| {
        warn!(%e, "tray config write task failed");
        false
    })
}

/// Serve the settings on the user socket: cached pub + rpcs +
/// liveliness. Runs for the process lifetime; needs no ksni, so tests
/// drive it headlessly.
pub async fn serve_settings(
    user: Session,
    site: String,
    config_path: PathBuf,
    notifier: Notifier,
) -> Result<()> {
    let mut settings = load_settings(&config_path).unwrap_or_default();
    // What the file holds, as far as the tray knows: the base for its
    // set-aside and its reloads. It trails `settings` only after a failed
    // write.
    let mut record = settings;
    notifier.set_enabled(settings);

    let publisher = user
        .declare_publisher(keys::user_tray_settings(&site))
        .encoding(Encoding::APPLICATION_JSON)
        .cache(CacheConfig::default().max_samples(1))
        .sample_miss_detection(
            MissDetectionConfig::default().sporadic_heartbeat(Duration::from_millis(500)),
        )
        .publisher_detection()
        .await
        .map_err(|e| anyhow!("declare tray settings publisher: {e}"))?;
    let publish = |settings: NotificationSettings| {
        let publisher = &publisher;
        async move {
            let bytes = serde_json::to_vec(&settings).unwrap_or_default();
            if let Err(e) = publisher.put(bytes).await {
                warn!(%e, "tray settings publish failed");
            }
        }
    };
    publish(settings).await;

    let (query_tx, mut queries) = mpsc::unbounded_channel::<Query>();
    let _queryable = user
        .declare_queryable(user_tray::Incoming::wild(&site))
        .complete(true)
        .callback(move |query| {
            let _ = query_tx.send(query);
        })
        .await
        .map_err(|e| anyhow!("declare tray rpc queryable: {e}"))?;

    // Liveliness after the rpc queryable: a client that observes the
    // tray alive must find the rpc surface already declared.
    let _alive = user
        .liveliness()
        .declare_token(keys::user_alive_tray(&site))
        .await
        .map_err(|e| anyhow!("declare tray liveliness: {e}"))?;

    info!(site, config = %config_path.display(), "tray settings service running");
    while let Some(query) = queries.recv().await {
        let Some(((), incoming)) = user_tray::Incoming::receive(&site, query).await else {
            continue;
        };
        match incoming {
            user_tray::Incoming::Get((), responder) => responder.ok(&settings).await,
            user_tray::Incoming::Update(patch, responder) => {
                settings = settings.merged_with(&patch);
                notifier.set_enabled(settings);
                if save_settings(&config_path, settings, record).await {
                    record = settings;
                }
                publish(settings).await;
                responder.ok(&settings).await;
            }
            user_tray::Incoming::Test((), responder) => {
                notifier.notify_test();
                responder.ok(&rpc::Ack {}).await;
            }
            user_tray::Incoming::Info((), responder) => {
                let info = rpc::ServiceInfo {
                    version: tisvlay_protocol::VERSION.into(),
                    state_path: config_path.display().to_string(),
                    sleep: None,
                    keys: vec![keys::user_tray_settings(&site)],
                };
                responder.ok(&info).await;
            }
            user_tray::Incoming::Reload((), responder) => {
                // Every update is written before it's answered, so the
                // file only differs from `settings` after a hand edit,
                // which then applies whole. Unlike boot, a missing or
                // unparsable file is refused rather than defaulted.
                let reloaded = read_for_reload(&config_path, record).map(|disk| {
                    record = disk;
                    let changed = disk != settings;
                    if changed {
                        settings = disk;
                        notifier.set_enabled(settings);
                    }
                    changed
                });
                if reloaded == Ok(true) {
                    info!("applied a hand edit of the tray settings");
                    publish(settings).await;
                }
                responder
                    .answer(reloaded.map(|changed| rpc::ReloadReport { changed }))
                    .await;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each switch gates its own category and no other.
    #[test]
    fn each_switch_gates_its_category() {
        for off in NotificationCategory::ALL {
            let mut patch = rpc::NotificationSettingsPatch::default();
            off.set(&mut patch, false);
            let (notifier, mut emits) =
                Notifier::capturing(NotificationSettings::default().merged_with(&patch));
            for category in NotificationCategory::ALL {
                notifier.notify(category, "summary", "", "icon");
                assert_eq!(emits.try_recv().is_ok(), category != off, "{category:?}");
            }
        }
    }

    /// With its switch off a standing notification isn't shown, and a
    /// withdrawal still goes out: it may be for one shown before.
    #[test]
    fn a_withdrawal_passes_a_switch_that_is_off() {
        let (notifier, mut emits) = Notifier::capturing(NotificationSettings {
            tv_automation: false,
            ..Default::default()
        });
        let slot = Uuid::from_u128(7);
        notifier.notify_in_slot(
            NotificationCategory::TvAutomation,
            slot,
            "summary",
            "",
            "icon",
        );
        notifier.withdraw(slot);
        assert_eq!(emits.try_recv(), Ok(Emit::Withdraw(slot)));
    }
}

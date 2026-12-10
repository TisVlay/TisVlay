//! The GUI's state reconciler. One loop drains each burst of
//! [`StateEvent`]s, then renders the whole view from the clients'
//! mirrors in one event-loop push: TVs, profiles, each service's presence
//! and release, the tray's settings and the version banner. Events only
//! say that something changed, and the render reads what is true now, so
//! a late or coalesced event can't leave a stale value on screen.
//!
//! The render asks no service: an rpc there would hold the loop, and
//! every change after it, behind that service's deadline. What only an
//! rpc tells, and a service fixes for its lifetime (the vendor catalog,
//! the profile floors), is fetched on a second task.

use std::collections::HashMap;
use std::sync::Arc;

use gettextrs::gettext;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use tisvlay::{
    DaemonClient, NotificationSettings, Service, SessionClient, StateEvent, StateWatcher,
    TrayClient,
};
use tokio::sync::{Notify, RwLock};
use tracing::debug;

use crate::about::{
    GUI_VERSION, PeerInfo, Presence, SupportedVendorsCache, make_about_components,
    probe_cli_version, service_health,
};
use crate::profiles::{self, ProfileEditor};
use crate::state::{ProfileRowRaw, StateSnapshot, fetch_state};
use crate::{
    AppWindow, EditPane, ErrorState, Errors, PairingWizard, ProfileKind, ProfileRow, ProfileTvRef,
    Profiles, Reconcilers, ServiceHealth, Tray, TrayNotificationSettings, TvViewModel,
    VendorInfoRow, VendorOption, on_ui,
};

/// A service as the render sees it: whether it runs, as far as its
/// client can tell, and what its release check learned.
#[derive(Default)]
struct Peer {
    presence: Presence,
    info: Option<PeerInfo>,
}

impl Peer {
    fn up(&self) -> bool {
        self.presence.is_up()
    }

    fn health(&self) -> ServiceHealth {
        service_health(self.presence, self.info.as_ref())
    }
}

/// Each live service on a release this GUI can't talk to, with (this
/// GUI's release, the service's), for the version banner. The rule is
/// the one that turns the service's About chip red, so the two always
/// agree.
fn mismatches(peers: &[(Service, &Peer)]) -> Vec<(Service, String, String)> {
    peers
        .iter()
        .filter(|(_, peer)| peer.health() == ServiceHealth::Incompatible)
        .filter_map(|(service, peer)| {
            let info = peer.info.as_ref()?;
            Some((*service, GUI_VERSION.to_owned(), info.version.clone()))
        })
        .collect()
}

/// The version banner for `mismatches`, or none when there are none.
fn version_banner(mismatches: &[(Service, String, String)]) -> ErrorState {
    if mismatches.is_empty() {
        return ErrorState::default();
    }
    let message = mismatches
        .iter()
        .map(|(service, ours, theirs)| {
            let service = service_name(*service);
            gettext("TisVlay {0} can't talk to the {1}, which runs {2}. Restart the {1} or upgrade so the two match.")
                .replace("{0}", ours)
                .replace("{1}", &service)
                .replace("{2}", theirs)
        })
        .collect::<Vec<_>>()
        .join("\n");
    ErrorState {
        kind: SharedString::default(),
        tone: SharedString::from("error"),
        title: SharedString::from(gettext("Version mismatch")),
        message: SharedString::from(message),
        action_label: SharedString::default(),
    }
}

fn service_name(service: Service) -> String {
    match service {
        Service::Daemon => gettext("daemon"),
        Service::Session => gettext("session service"),
        Service::Tray => gettext("tray"),
        _ => service.to_string(),
    }
}

/// Wakes for the lifetime fetches: the watch loop pokes one on each
/// appearance of its service.
#[derive(Default)]
struct Appeared {
    daemon: Notify,
    session: Notify,
}

/// Run the reconciler for the window's lifetime: render once, then once
/// per drained burst of events, once per level a slider let go and once
/// when each service's presence becomes known, beside the lifetime
/// fetches.
pub(crate) async fn watch(
    daemon: Arc<DaemonClient>,
    session: Arc<RwLock<Option<SessionClient>>>,
    tray: Arc<RwLock<Option<TrayClient>>>,
    reconcilers: Reconcilers,
    app_weak: slint::Weak<AppWindow>,
    supported_vendors_cache: SupportedVendorsCache,
    editor: ProfileEditor,
) {
    // Subscribe before the first read, so a change landing in between
    // still arrives as an event. Session/tray events ride the clients
    // built at startup (resilient links, never replaced), and the watcher
    // synthesizes `*Appeared` for services already up, which starts their
    // lifetime fetches.
    let mut watcher = StateWatcher::new(
        &daemon,
        session.read().await.as_ref(),
        tray.read().await.as_ref(),
        tisvlay::StateWatcherConfig::default(),
    );
    profiles::seed_layers(&daemon, session.read().await.as_ref(), &editor).await;
    let appeared = Appeared::default();
    let released = reconcilers.released.clone();
    let (session_client, tray_client) = (session.read().await.clone(), tray.read().await.clone());
    let mut view = View {
        daemon: daemon.clone(),
        session: session.clone(),
        tray,
        reconcilers,
        app_weak: app_weak.clone(),
        // Read once, since it spawns a process: after a package upgrade
        // the About row shows the new CLI once the GUI restarts.
        cli_version: probe_cli_version().await,
        tray_settings: None,
    };
    view.render().await;
    // The answer that a service isn't there comes with no event, and
    // the view shows that service as loading until it does.
    let answered = Notify::new();
    let answers = async {
        tokio::join!(
            async {
                daemon.presence_known().await;
                answered.notify_one();
            },
            async {
                if let Some(session) = session_client {
                    session.presence_known().await;
                    answered.notify_one();
                }
            },
            async {
                if let Some(tray) = tray_client {
                    tray.presence_known().await;
                    answered.notify_one();
                }
            },
        );
        std::future::pending::<()>().await;
    };
    let events = async {
        loop {
            tokio::select! {
                event = watcher.next() => {
                    let mut next = event;
                    if next.is_none() {
                        break;
                    }
                    while let Some(event) = next {
                        apply(event, &daemon, &session, &editor, &app_weak, &appeared).await;
                        next = watcher.try_next();
                    }
                }
                // A slider's write failed and its level was let go. No
                // event says so, and the row may hold that level still.
                () = released.notified() => {}
                () = answered.notified() => {}
            }
            view.render().await;
        }
    };
    let fetches = fetch_lifetime_facts(
        &daemon,
        &session,
        &app_weak,
        &supported_vendors_cache,
        &editor,
        &appeared,
    );
    // The fetches and the answers never end; the events end with the
    // runtime.
    tokio::select! {
        () = events => {}
        () = fetches => {}
        () = answers => {}
    }
}

/// What an event needs beyond the render: an appearance wakes its
/// service's lifetime fetch, and a profile event updates the editor's
/// body cache (mirror reads). Everything else is state the render reads.
async fn apply(
    event: StateEvent,
    daemon: &Arc<DaemonClient>,
    session: &Arc<RwLock<Option<SessionClient>>>,
    editor: &ProfileEditor,
    app_weak: &slint::Weak<AppWindow>,
    appeared: &Appeared,
) {
    match event {
        StateEvent::DaemonAppeared => appeared.daemon.notify_one(),
        StateEvent::SessionAppeared => appeared.session.notify_one(),
        StateEvent::SystemProfileChanged(uuid) => {
            profiles::handle_system_changed(editor.clone(), daemon.clone(), app_weak.clone(), uuid)
                .await;
        }
        StateEvent::SystemProfileAdded(uuid) => {
            profiles::handle_system_added(
                editor.clone(),
                daemon.clone(),
                session.clone(),
                app_weak.clone(),
                uuid,
            )
            .await;
        }
        StateEvent::SystemProfileRemoved(uuid) => {
            profiles::handle_system_removed(editor, app_weak.clone(), uuid);
        }
        StateEvent::UserProfileChanged(uuid) => {
            profiles::handle_user_changed(editor.clone(), session.clone(), app_weak.clone(), uuid)
                .await;
        }
        StateEvent::UserProfileAdded(uuid) => {
            profiles::handle_user_added(
                editor.clone(),
                daemon.clone(),
                session.clone(),
                app_weak.clone(),
                uuid,
            )
            .await;
        }
        StateEvent::UserProfileRemoved(uuid) => {
            profiles::handle_user_removed(editor, app_weak.clone(), uuid);
        }
        StateEvent::ReleaseChecked(Service::Daemon) => {
            let sleep = daemon.service_info().and_then(|info| info.sleep);
            profiles::set_sleep_support(editor, app_weak.clone(), sleep);
        }
        StateEvent::DaemonStateChanged(_)
        | StateEvent::DaemonDisappeared
        | StateEvent::SessionDisappeared
        | StateEvent::TrayAppeared
        | StateEvent::TrayDisappeared
        | StateEvent::TvUserProfileChanged
        | StateEvent::StreamChanged
        | StateEvent::TrayNotificationSettingsChanged
        | StateEvent::ReleaseChecked(_)
        | StateEvent::Hydrated(_)
        | StateEvent::VersionMismatch { .. }
        | StateEvent::FallbackPoll => {}
        // An event this build doesn't know changes nothing but what the
        // render re-reads from the mirrors after every burst.
        _ => {}
    }
}

/// What the render reads, and the one thing it remembers between renders.
struct View {
    daemon: Arc<DaemonClient>,
    session: Arc<RwLock<Option<SessionClient>>>,
    tray: Arc<RwLock<Option<TrayClient>>>,
    reconcilers: Reconcilers,
    app_weak: slint::Weak<AppWindow>,
    cli_version: Option<String>,
    /// The tray settings last written, so a render writes them only when
    /// they change.
    tray_settings: Option<NotificationSettings>,
}

impl View {
    /// Write the whole view from the clients' mirrors in one event-loop
    /// push. This is the single writer of every property it sets: the TV
    /// and profile lists, each service's presence and health (window
    /// props, the Tray/Profiles globals, the About rows), the version
    /// banner and the tray's switches. Writing them all from one read
    /// keeps the footer, the panes, the About rows and the banner from
    /// ever disagreeing. A config edit whose TV left the list ends here
    /// too, and the startup access warning comes down once the daemon
    /// answers. A service whose presence its client doesn't know yet is
    /// loading, never offline. Mirror reads only; see the module docs.
    async fn render(&mut self) {
        let session = self.session.read().await;
        let tray = self.tray.read().await;
        let mut snapshot = fetch_state(&self.daemon, session.as_ref()).await;
        self.reconcilers.reconcile(&mut snapshot);
        // Known first, so that the two reads agree.
        let known = self.daemon.is_presence_known();
        let daemon = Peer {
            presence: Presence::read(known, self.daemon.is_available()),
            info: self.daemon.service_info().map(PeerInfo::from),
        };
        // Not found yet, or up but still hydrating: an empty list means
        // not yet known.
        let daemon_loading = match daemon.presence {
            Presence::Unknown => true,
            Presence::Up => !self.daemon.is_hydrated(),
            Presence::Away => false,
        };
        // A window with no client for a service shows it as away.
        let (session_peer, session_loading) = match session.as_ref() {
            Some(client) => {
                let known = client.is_presence_known();
                let peer = Peer {
                    presence: Presence::read(known, client.is_available()),
                    info: client.service_info().map(PeerInfo::from),
                };
                let loading = match peer.presence {
                    Presence::Unknown => true,
                    Presence::Up => !client.is_hydrated(),
                    Presence::Away => false,
                };
                (peer, loading)
            }
            None => (Peer::default(), false),
        };
        let (tray_peer, tray_settings) = match tray.as_ref() {
            Some(client) => {
                let known = client.is_presence_known();
                (
                    Peer {
                        presence: Presence::read(known, client.is_available()),
                        info: client.service_info().map(PeerInfo::from),
                    },
                    client.notification_settings(),
                )
            }
            None => (Peer::default(), None),
        };
        let tray_loading = tray_peer.presence == Presence::Unknown;
        drop((session, tray));
        // The documented defaults until the tray publishes, and while it's
        // down: the mirror clears then, and the pane dims the switches.
        let tray_settings = tray_settings.unwrap_or_default();
        let changed_settings =
            (self.tray_settings != Some(tray_settings)).then(|| settings_to_slint(&tray_settings));
        self.tray_settings = Some(tray_settings);
        let banner = version_banner(&mismatches(&[
            (Service::Daemon, &daemon),
            (Service::Session, &session_peer),
            (Service::Tray, &tray_peer),
        ]));
        let rows = make_about_components(
            &crate::endpoints().site,
            (daemon.presence, daemon.info.as_ref()),
            (session_peer.presence, session_peer.info.as_ref()),
            (tray_peer.presence, tray_peer.info.as_ref()),
            self.cli_version.as_deref(),
        );
        let (daemon_up, session_up, tray_up) = (daemon.up(), session_peer.up(), tray_peer.up());
        let (daemon_health, session_health, tray_health) =
            (daemon.health(), session_peer.health(), tray_peer.health());
        on_ui(&self.app_weak, move |app| {
            push_snapshot(&app, snapshot);
            // Up and hydrated, the daemon's list is whole: a TV missing
            // from it is gone, where one missing from a list still
            // arriving is only not yet known.
            if daemon_up && !daemon_loading {
                end_edit_of_a_removed_tv(&app);
            }
            if daemon_up {
                crate::clear_access_warning(&app);
            }
            app.set_daemon_available(daemon_up);
            app.set_daemon_loading(daemon_loading);
            app.global::<Profiles>().set_system_loading(daemon_loading);
            app.global::<Profiles>().set_user_loading(session_loading);
            app.global::<Tray>().set_available(tray_up);
            app.global::<Tray>().set_loading(tray_loading);
            app.global::<Profiles>().set_session_available(session_up);
            app.set_daemon_health(daemon_health);
            app.set_session_health(session_health);
            app.set_tray_health(tray_health);
            sync_vec_model(&app.get_about_components(), rows, |m| {
                app.set_about_components(m);
            });
            app.global::<Errors>().set_version(banner);
            if let Some(settings) = changed_settings {
                app.global::<Tray>().set_notifications(settings);
            }
        });
    }
}

/// End a config edit whose TV has left the list, removed from this
/// window or by another client. The edit's Cancel and Save sit in that
/// TV's detail, which went with its row: left open, the edit would keep
/// Escape to itself with nothing on screen to end it.
fn end_edit_of_a_removed_tv(app: &AppWindow) {
    let edit = app.global::<EditPane>();
    let editing = edit.get_tv_uuid();
    if !editing.is_empty() && !app.get_tvs().iter().any(|row| row.uuid == editing) {
        edit.invoke_cancel();
    }
}

/// Fetch what a service fixes for its lifetime and only an rpc tells:
/// the daemon's vendor catalog and system-profile floor, the session's
/// user-profile floor. Runs beside the watch loop, so a service that
/// stops mid-fetch holds up only this. A wake during a fetch queues one
/// more (a [`Notify`] keeps one permit), so the last fetch always follows
/// the last appearance.
async fn fetch_lifetime_facts(
    daemon: &DaemonClient,
    session: &RwLock<Option<SessionClient>>,
    app_weak: &slint::Weak<AppWindow>,
    supported_vendors_cache: &SupportedVendorsCache,
    editor: &ProfileEditor,
    appeared: &Appeared,
) {
    loop {
        tokio::select! {
            () = appeared.daemon.notified() => {
                // Gone again already: its next appearance wakes this.
                if daemon.is_available() {
                    fetch_and_publish_vendors(daemon, app_weak, supported_vendors_cache).await;
                    profiles::fetch_system_floor(daemon, editor, app_weak).await;
                }
            }
            () = appeared.session.notified() => {
                let client = session.read().await.as_ref().cloned();
                if let Some(client) = client
                    && client.is_available()
                {
                    profiles::fetch_user_floor(&client, editor, app_weak).await;
                }
            }
        }
    }
}

/// Fetch the daemon's supported-vendor list (the `manager/vendors`
/// catalog) and publish it to the pairing-wizard global plus the
/// diagnostic-blob cache. Sorted by display name (case-insensitive) so
/// the wizard's ComboBox renders in stable, scannable order regardless of
/// registration order. Runs once per daemon lifetime, from
/// [`fetch_lifetime_facts`] alone, which makes it the only writer of
/// those properties.
async fn fetch_and_publish_vendors(
    daemon: &DaemonClient,
    app_weak: &slint::Weak<AppWindow>,
    supported_vendors_cache: &SupportedVendorsCache,
) {
    let mut vendors = match daemon.get_supported_vendors().await {
        Ok(vendors) => vendors,
        Err(e) => {
            debug!(error = %e, "vendor catalog unavailable");
            Vec::new()
        }
    };
    vendors.sort_by_key(|vendor| vendor.name.to_lowercase());
    debug!(
        count = vendors.len(),
        "Fetched supported vendors from daemon"
    );
    if let Ok(mut cache) = supported_vendors_cache.write() {
        *cache = vendors.iter().map(|vendor| vendor.id.clone()).collect();
    }

    // The catalog carries each vendor's capabilities; the pairing
    // schema is one rpc per vendor. Vendor counts are O(1) in practice
    // (one to a handful), so the round-trips are negligible against any
    // user-visible wizard step.
    let mut vendors_with_caps: Vec<(String, String, tisvlay_core::Capabilities, PrimaryField)> =
        Vec::with_capacity(vendors.len());
    for vendor in vendors {
        let id = vendor.id;
        let name = vendor.name;
        let names: Vec<&str> = vendor.capabilities.iter().map(String::as_str).collect();
        let caps = tisvlay_core::Capabilities::from_strings(&names);
        let schema = daemon.get_pairing_schema(&id).await;
        // The schema's first field is the vendor's primary descriptor
        // (schema-ordering convention) — it becomes the manual-entry
        // panel's identity input. Fetch failure falls back to a
        // generic "Address" so manual entry stays usable.
        let primary = schema
            .ok()
            .and_then(|schema| schema.into_iter().next())
            .map(|field| {
                let is_ip = field.field_type == tisvlay_core::PairingFieldType::Ip;
                let placeholder = if !field.placeholder.is_empty() {
                    field.placeholder
                } else if is_ip
                    && caps.contains(tisvlay_core::Capabilities::IPV6)
                    && !caps.contains(tisvlay_core::Capabilities::IPV4)
                {
                    // v6-only vendors get the RFC 3849 documentation
                    // prefix; everything else keeps the familiar v4.
                    "2001:db8::1".into()
                } else if is_ip {
                    "192.168.1.100".into()
                } else {
                    String::new()
                };
                PrimaryField {
                    label: field.label,
                    placeholder,
                    is_ip,
                }
            })
            .unwrap_or_default();
        vendors_with_caps.push((id, name, caps, primary));
    }

    on_ui(app_weak, move |app| {
        let wizard = app.global::<PairingWizard>();
        let names: Vec<SharedString> = vendors_with_caps
            .iter()
            .map(|(_, name, _, _)| SharedString::from(name.as_str()))
            .collect();
        let vendors: Vec<VendorOption> = vendors_with_caps
            .into_iter()
            .map(|(id, name, caps, primary)| VendorOption {
                id: SharedString::from(id),
                name: SharedString::from(name),
                supports_ipv4: caps.contains(tisvlay_core::Capabilities::IPV4),
                supports_ipv6: caps.contains(tisvlay_core::Capabilities::IPV6),
                primary_label: SharedString::from(if primary.label.is_empty() {
                    gettext("Address")
                } else {
                    primary.label
                }),
                primary_placeholder: SharedString::from(primary.placeholder),
                primary_is_ip: primary.is_ip,
            })
            .collect();
        wizard.set_supported_vendors(ModelRc::new(VecModel::from(vendors)));
        wizard.set_supported_vendor_names(ModelRc::new(VecModel::from(names)));
    });
}

/// Manual-entry identity-input shape derived from a vendor schema's
/// first field.
#[derive(Default)]
struct PrimaryField {
    label: String,
    placeholder: String,
    is_ip: bool,
}

/// Lower the tray's settings into the Slint `TrayNotificationSettings`
/// struct. (`TrayNotificationSettings` is Slint-generated, so the field
/// list can't route through `NotificationCategory::ALL`.)
fn settings_to_slint(settings: &NotificationSettings) -> TrayNotificationSettings {
    TrayNotificationSettings {
        tv_connection: settings.tv_connection,
        tv_pairing: settings.tv_pairing,
        tv_wake: settings.tv_wake,
        daemon_offline: settings.daemon_offline,
        tv_automation: settings.tv_automation,
    }
}

/// Wrap a fetched [`StateSnapshot`] into Slint models and push to the
/// AppWindow. Must run on the Slint event-loop thread (it builds
/// `ModelRc` instances which are `!Send`).
pub(crate) fn push_snapshot(app: &AppWindow, snapshot: StateSnapshot) {
    // A wake's phase is GUI-side state only the power-on task writes, and
    // the wake's own state changes render: each row takes its TV's phase
    // across the refresh. By id, since the list is sorted by name and a
    // rename, pair or removal moves the rows under a wake.
    let phases: HashMap<SharedString, SharedString> = app
        .get_tvs()
        .iter()
        .filter(|row| !row.power_cycle_phase.is_empty())
        .map(|row| (row.uuid, row.power_cycle_phase))
        .collect();
    let tvs: Vec<TvViewModel> = snapshot
        .tvs
        .into_iter()
        .map(|raw| TvViewModel {
            // Looked up before `uuid` takes the id.
            power_cycle_phase: phases.get(&raw.uuid).cloned().unwrap_or_default(),
            uuid: raw.uuid,
            name: raw.name,
            vendor: raw.vendor,
            brand: raw.brand,
            primary_descriptor: raw.primary_descriptor,
            connected: raw.connected,
            waiting_for: raw.waiting_for,
            power_state: raw.power_state,
            is_on: raw.is_on,
            supports_wake: raw.supports_wake,
            has_screen: raw.has_screen,
            has_volume: raw.has_volume,
            has_mute: raw.has_mute,
            has_input: raw.has_input,
            has_backlight: raw.has_backlight,
            has_remote_power: raw.has_remote_power,
            has_remote_keys: raw.has_remote_keys,
            wakes_pc: raw.wakes_pc,
            is_screen_on: raw.is_screen_on,
            volume: raw.volume,
            muted: raw.muted,
            backlight: raw.backlight,
            current_input: raw.current_input,
            available_input_ids: ModelRc::new(VecModel::from(raw.available_input_ids)),
            system_profile: raw.system_profile,
            system_profile_uuid: raw.system_profile_uuid,
            user_profile: raw.user_profile,
            user_profile_uuid: raw.user_profile_uuid,
            primary_input: raw.primary_input,
            display_connector: raw.display_connector,
            connector_name: raw.connector_name,
            managed: raw.managed,
            eligible: raw.eligible,
            automation: raw.automation,
            automation_why: raw.automation_why,
            hw_manufacturer: raw.hw_manufacturer,
            hw_model: raw.hw_model,
            hw_serial: raw.hw_serial,
            desktop_connector: raw.desktop_connector,
            vendor_config: ModelRc::new(VecModel::from(
                raw.vendor_config
                    .into_iter()
                    .map(|(label, value)| VendorInfoRow {
                        label: SharedString::from(label),
                        value: SharedString::from(value),
                    })
                    .collect::<Vec<_>>(),
            )),
            vendor_info: ModelRc::new(VecModel::from(
                raw.vendor_info
                    .into_iter()
                    .map(|(label, value)| VendorInfoRow {
                        label: SharedString::from(label),
                        value: SharedString::from(value),
                    })
                    .collect::<Vec<_>>(),
            )),
        })
        .collect();
    // Aggregate `tv.connected` here — Slint can't fold over a model
    // in a pure-binding context, so the GUI's master-list header
    // reads this precomputed value.
    let connected_count = tvs.iter().filter(|t| t.connected).count() as i32;
    // How many the automation is at work on, for the list's caption.
    let automated_count = tvs
        .iter()
        .filter(|t| t.automation == tisvlay::Automation::Automated.as_str())
        .count() as i32;
    // The sidebar's rows are one Tab stop among them: the first managed
    // TV's, while none has focus.
    let first_managed = tvs
        .iter()
        .position(|t| t.managed)
        .and_then(|at| i32::try_from(at).ok())
        .unwrap_or(-1);
    // The list is sorted by name, so a rename, pair or removal can move
    // the selected TV: the selection follows its id, not its index.
    let selected = usize::try_from(app.get_selected_tv_index())
        .ok()
        .and_then(|i| app.get_tvs().row_data(i))
        .map(|row| row.uuid);
    // A TV's nested lists keep their handles across refreshes: a new
    // handle would rebuild the rows they drive and destroy a focused
    // Copy button with them.
    sync_vec_model_merging(
        &app.get_tvs(),
        tvs,
        |old, mut new| {
            sync_nested(&old.available_input_ids, &mut new.available_input_ids);
            sync_nested(&old.vendor_config, &mut new.vendor_config);
            sync_nested(&old.vendor_info, &mut new.vendor_info);
            new
        },
        |m| app.set_tvs(m),
    );
    if let Some(uuid) = selected {
        app.set_selected_tv_index(crate::nav::resolve_tv_index(app, &uuid));
    }
    app.set_tvs_connected_count(connected_count);
    app.set_tvs_automated_count(automated_count);
    app.set_tvs_first_managed(first_managed);
    sync_vec_model(&app.get_system_profiles(), snapshot.system_profiles, |m| {
        app.set_system_profiles(m);
    });
    sync_vec_model(&app.get_user_profiles(), snapshot.user_profiles, |m| {
        app.set_user_profiles(m);
    });
    sync_vec_model(
        &app.get_system_profile_ids(),
        snapshot.system_profile_ids,
        |m| {
            app.set_system_profile_ids(m);
        },
    );
    sync_vec_model(
        &app.get_user_profile_ids(),
        snapshot.user_profile_ids,
        |m| {
            app.set_user_profile_ids(m);
        },
    );

    // Profiles pane master lists. ProfileRow is generated from
    // `ui/globals/profiles.slint` and exported through `main.slint`;
    // the `referenced_by` inner list is wrapped here on the event-
    // loop thread because Slint's `ModelRc` is `!Send`.
    let profiles = app.global::<Profiles>();
    let system_rows: Vec<ProfileRow> = snapshot
        .system_profile_rows
        .into_iter()
        .map(profile_row_into_slint)
        .collect();
    let user_rows: Vec<ProfileRow> = snapshot
        .user_profile_rows
        .into_iter()
        .map(profile_row_into_slint)
        .collect();

    // Re-resolve `Profiles.selected-row` from the freshly-built
    // master-list rows. The click handlers in `profiles_pane.slint`
    // write `selected-row` as a value-copy at click time (for
    // same-frame detail-pane materialization); without this re-
    // resolve any field the detail header binds — Used-by chips +
    // their per-TV eligible tint, `active` aggregate,
    // `referenced_by_summary`, `display-name` after rename — would
    // stale until the user picked the row again. By looking up
    // matching `selected-uuid` in the new rows here, every refresh
    // tick keeps the snapshot in sync. If the selection went away
    // (profile deleted by another client), the lookup misses and
    // we push a blank row so the detail-pane gate flips back to
    // the empty state — mirrors the per-removal handler in
    // `profiles::clear_selection_in_slint`.
    // The lists first, keeping each row's `referenced_by` handle, then
    // the selected row from the synced list, so the detail's "Used by"
    // links keep their model too.
    let keep_refs = |old: &ProfileRow, mut new: ProfileRow| {
        sync_nested(&old.referenced_by, &mut new.referenced_by);
        new
    };
    sync_vec_model_merging(&profiles.get_system(), system_rows, keep_refs, |m| {
        profiles.set_system(m);
    });
    sync_vec_model_merging(&profiles.get_user(), user_rows, keep_refs, |m| {
        profiles.set_user(m);
    });

    let selected_uuid = profiles.get_selected_uuid();
    if !selected_uuid.is_empty() {
        let lookup = match profiles.get_selected_kind() {
            ProfileKind::System => profiles
                .get_system()
                .iter()
                .find(|r| r.uuid == selected_uuid),
            ProfileKind::User => profiles.get_user().iter().find(|r| r.uuid == selected_uuid),
            ProfileKind::None => None,
        };
        profiles.set_selected_row(lookup.unwrap_or_else(blank_profile_row));
    }
}

/// Bring a row's nested list up to date in place and hand its existing
/// handle to the new row, so the repeater it drives updates rather than
/// rebuilds.
fn sync_nested<T: Clone + 'static>(old: &ModelRc<T>, new: &mut ModelRc<T>) {
    let rows: Vec<T> = new.iter().collect();
    let mut replacement = None;
    sync_vec_model(old, rows, |m| replacement = Some(m));
    *new = replacement.unwrap_or_else(|| old.clone());
}

/// Empty `ProfileRow` value used when the previously-selected
/// profile has been removed from the catalog. The detail-pane
/// gate in `ProfilesPane` reads `selected-row.uuid != ""`, so a
/// blank-uuid push flips the gate back to "Select a profile".
/// Mirrored from the inline literal in `profiles::clear_selection_in_slint`.
fn blank_profile_row() -> ProfileRow {
    ProfileRow {
        uuid: SharedString::default(),
        name: SharedString::default(),
        display_name: SharedString::default(),
        is_default: false,
        referenced_by: ModelRc::new(VecModel::<ProfileTvRef>::default()),
        referenced_by_summary: SharedString::default(),
        active: false,
    }
}

/// Wrap one Rust-side profile row into the Slint-generated `ProfileRow`
/// shape — `referenced_by` becomes a `ModelRc` here because Slint's
/// model handles are `!Send` and can only be built on the event-loop
/// thread.
fn profile_row_into_slint(raw: ProfileRowRaw) -> ProfileRow {
    let refs: Vec<ProfileTvRef> = raw
        .referenced_by
        .into_iter()
        .map(|r| ProfileTvRef {
            uuid: r.uuid,
            name: r.name,
            eligible: r.eligible,
            automation: r.automation,
        })
        .collect();
    ProfileRow {
        uuid: raw.uuid,
        name: raw.name,
        display_name: raw.display_name,
        is_default: raw.is_default,
        referenced_by: ModelRc::new(VecModel::from(refs)),
        referenced_by_summary: raw.referenced_by_summary,
        active: raw.active,
    }
}

/// Replace a `ModelRc` content **in place** when it's backed by a
/// `VecModel`, falling back to a full handle replacement otherwise
/// (typically only on first push, or after a model reset).
///
/// In-place mutation is essential for any model whose `for ... in
/// model` repeater hosts widgets with internal state — Slider drags,
/// ScrollView positions, focus, hover. Replacing the `ModelRc` handle
/// triggers Slint's repeater to treat it as a model reset and rebuild
/// every child from scratch, which detaches mouse capture mid-drag and
/// resets scroll offsets.
///
/// This helper diffs by index: `set_row_data` for matching rows, push
/// for new rows past the existing length, remove for trailing rows
/// that no longer exist. The repeater fires `row_changed` /
/// `row_added` / `row_removed` signals — never a model reset — so
/// child widgets survive across pushes.
pub(crate) fn sync_vec_model<T: Clone + 'static>(
    current: &ModelRc<T>,
    new_rows: Vec<T>,
    fallback: impl FnOnce(ModelRc<T>),
) {
    sync_vec_model_merging(current, new_rows, |_, new| new, fallback);
}

/// [`sync_vec_model`] with a say in each replaced row: `merge` sees the
/// row being replaced and the new one, and returns what to store, so a
/// row's nested model handles can be carried over.
fn sync_vec_model_merging<T: Clone + 'static>(
    current: &ModelRc<T>,
    new_rows: Vec<T>,
    merge: impl Fn(&T, T) -> T,
    fallback: impl FnOnce(ModelRc<T>),
) {
    let Some(vec_model) = current.as_any().downcast_ref::<VecModel<T>>() else {
        fallback(ModelRc::new(VecModel::from(new_rows)));
        return;
    };
    let cur_len = vec_model.row_count();
    let new_len = new_rows.len();
    for (i, row) in new_rows.into_iter().enumerate() {
        if i < cur_len {
            let merged = match vec_model.row_data(i) {
                Some(old) => merge(&old, row),
                None => row,
            };
            vec_model.set_row_data(i, merged);
        } else {
            vec_model.push(row);
        }
    }
    while vec_model.row_count() > new_len {
        vec_model.remove(vec_model.row_count() - 1);
    }
}

#[cfg(test)]
mod focus_tests {
    use std::time::Duration;

    use i_slint_backend_testing::{ElementHandle, ElementQuery};
    use slint::platform::{Key, WindowEvent};

    use super::version_banner_tests::raw_tv;
    use super::*;
    use crate::{Nav, Pane};

    fn snapshot() -> StateSnapshot {
        StateSnapshot {
            tvs: vec![raw_tv("tv-1", "Living room", true)],
            system_profiles: Vec::new(),
            system_profile_ids: Vec::new(),
            user_profiles: Vec::new(),
            user_profile_ids: Vec::new(),
            system_profile_rows: vec![],
            user_profile_rows: vec![],
        }
    }

    /// A refresh that re-sorts the list (another TV renamed to sort
    /// first) keeps the selection on the same TV, and a wake's phase,
    /// which only the power-on task writes, follows its TV to its new
    /// row through the refreshes the wake's own state changes cause.
    #[test]
    fn a_refresh_keeps_the_selected_tv_and_its_wake_phase() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        // Snapshots arrive sorted by name.
        let before = || StateSnapshot {
            tvs: vec![raw_tv("tv-1", "Den", true), raw_tv("tv-2", "Office", true)],
            ..snapshot()
        };
        let renamed = || StateSnapshot {
            tvs: vec![raw_tv("tv-2", "Attic", true), raw_tv("tv-1", "Den", true)],
            ..snapshot()
        };
        push_snapshot(&app, before());
        app.set_selected_tv_index(1);
        // The selected TV is waking when the rename moves it up a row.
        let tvs = app.get_tvs();
        let mut row = tvs.row_data(1).expect("the selected TV");
        row.power_cycle_phase = "connecting".into();
        tvs.set_row_data(1, row);

        push_snapshot(&app, renamed());
        assert_eq!(
            app.get_selected_tv_index(),
            0,
            "the selection follows the TV"
        );
        let phases = || {
            app.get_tvs()
                .iter()
                .map(|row| (row.uuid.to_string(), row.power_cycle_phase.to_string()))
                .collect::<Vec<_>>()
        };
        let waking = [
            ("tv-2".to_string(), "connecting".to_string()),
            ("tv-1".to_string(), String::new()),
        ];
        assert_eq!(phases(), waking, "the phase follows the TV");

        // A refresh that moves nothing keeps it too.
        push_snapshot(&app, renamed());
        assert_eq!(phases(), waking);
    }

    fn press(app: &AppWindow, key: Key) {
        let text: SharedString = key.into();
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
        slint::platform::update_timers_and_animations();
    }

    /// The INFO card's Copy button for the "transport" row, found by the
    /// label `CopyBtn` composes, and whether its ring shows.
    fn copy_button_focused(app: &AppWindow) -> Option<bool> {
        let button = ElementQuery::from_root(app)
            .match_descendants()
            .match_predicate(|e| e.accessible_label().as_deref() == Some("Copy transport"))
            .find_first()?;
        let ring: ElementHandle = button
            .query_descendants()
            .match_predicate(|e| e.id().as_deref() == Some("Focusable::ring"))
            .find_first()?;
        Some(ring.computed_opacity() > 0.5)
    }

    #[test]
    fn a_refresh_keeps_focus_on_a_copy_button() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        app.set_active_pane(Pane::Tvs);
        push_snapshot(&app, snapshot());
        app.set_selected_tv_index(0);
        // A tall window, so the INFO card is in view for the query.
        app.window()
            .set_size(slint::LogicalSize::new(1280.0, 3000.0));

        let mut reached = false;
        for _ in 0..60 {
            press(&app, Key::Tab);
            if copy_button_focused(&app) == Some(true) {
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab reaches the INFO card's Copy button");

        // The same facts again, as every reconcile pushes them: the
        // row's nested models update in place, so the button and its
        // focus survive.
        push_snapshot(&app, snapshot());
        assert_eq!(
            copy_button_focused(&app),
            Some(true),
            "focus survived the refresh"
        );
    }

    /// Run what a refresh queued: the deferred change handlers, and the
    /// list answering a column request a frame after it.
    fn settle() {
        for _ in 0..2 {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(16));
            slint::platform::update_timers_and_animations();
        }
    }

    /// Whether the control with this `accessible-id` draws its focus ring.
    fn ring_on(app: &AppWindow, id: &str) -> bool {
        let id = id.to_string();
        ElementQuery::from_root(app)
            .match_descendants()
            .match_predicate(move |e| e.accessible_id().as_deref() == Some(id.as_str()))
            .find_first()
            .and_then(|control| {
                control
                    .query_descendants()
                    .match_predicate(|e| e.id().as_deref().is_some_and(|id| id.ends_with("::ring")))
                    .find_first()
            })
            .is_some_and(|ring| ring.computed_opacity() > 0.5)
    }

    /// A snapshot of these TVs, uuid and name, in the order given
    /// (snapshots arrive sorted by name).
    fn tvs(rows: &[(&str, &str)]) -> StateSnapshot {
        StateSnapshot {
            tvs: rows
                .iter()
                .map(|(uuid, name)| raw_tv(uuid, name, true))
                .collect(),
            ..snapshot()
        }
    }

    /// Den and Office, Office selected, with focus on its detail's
    /// Remove button.
    fn boot_on_the_selected_tvs_remove_button() -> AppWindow {
        let app = AppWindow::new().expect("AppWindow::new");
        app.set_daemon_available(true);
        app.set_active_pane(Pane::Tvs);
        push_snapshot(&app, tvs(&[("tv-1", "Den"), ("tv-2", "Office")]));
        app.set_selected_tv_index(1);
        // A tall window, so the whole detail is in view for the query.
        app.window()
            .set_size(slint::LogicalSize::new(1280.0, 3000.0));
        let mut reached = false;
        for _ in 0..60 {
            press(&app, Key::Tab);
            if ring_on(&app, "tv-detail-tv-2-remove-button") {
                reached = true;
                break;
            }
        }
        assert!(reached, "Tab reaches the selected TV's Remove button");
        app
    }

    /// A refresh that moves the selected TV to another row moves the
    /// selection with it, and a detail exists per row: the one that had
    /// focus is hidden or gone. The list takes focus, on the TV still
    /// selected, so the next key isn't spent on finding focus again.
    #[test]
    fn a_refresh_that_moves_the_selected_tv_lands_focus_on_its_row() {
        i_slint_backend_testing::init_no_event_loop();
        let app = boot_on_the_selected_tvs_remove_button();
        let in_detail = || app.global::<Nav>().get_column() == 2;

        // Renamed, the selected TV sorts first.
        push_snapshot(&app, tvs(&[("tv-2", "Attic"), ("tv-1", "Den")]));
        settle();
        assert_eq!(app.get_selected_tv_index(), 0);
        assert!(ring_on(&app, "tvs-row-tv-2"), "a rename re-sorted the list");

        // Back in its detail when a TV that sorts before it is paired.
        press(&app, Key::RightArrow);
        assert!(in_detail());
        push_snapshot(
            &app,
            tvs(&[("tv-3", "Annex"), ("tv-2", "Attic"), ("tv-1", "Den")]),
        );
        settle();
        assert_eq!(app.get_selected_tv_index(), 1);
        assert!(ring_on(&app, "tvs-row-tv-2"), "a TV was paired before it");

        // And again when that TV is removed.
        press(&app, Key::RightArrow);
        assert!(in_detail());
        push_snapshot(&app, tvs(&[("tv-2", "Attic"), ("tv-1", "Den")]));
        settle();
        assert_eq!(app.get_selected_tv_index(), 0);
        assert!(ring_on(&app, "tvs-row-tv-2"), "a TV before it was removed");
    }

    /// The user's own Save is such a refresh when it renames the TV to
    /// another place in the list. The save's reply, which ends the edit,
    /// and the renamed TV's state arrive in either order, and both end on
    /// the TV's row: the Edit button that takes focus as an edit ends
    /// must not take it in the detail the TV has left.
    #[test]
    fn a_save_whose_rename_moves_the_tv_lands_focus_on_its_row() {
        i_slint_backend_testing::init_no_event_loop();
        for reply_first in [true, false] {
            let app = boot_on_the_selected_tvs_remove_button();
            let edit = app.global::<EditPane>();
            edit.set_name(SharedString::from("Attic"));
            edit.set_valid(true);
            edit.set_tv_uuid(SharedString::from("tv-2"));
            settle();
            let mut reached = false;
            for _ in 0..80 {
                press(&app, Key::Tab);
                if ring_on(&app, "tv-detail-tv-2-save-button") {
                    reached = true;
                    break;
                }
            }
            assert!(reached, "Tab reaches the edit's Save button");
            press(&app, Key::Return);

            let renamed = || tvs(&[("tv-2", "Attic"), ("tv-1", "Den")]);
            if reply_first {
                edit.set_tv_uuid(SharedString::default());
                settle();
                assert!(
                    ring_on(&app, "tv-detail-tv-2-edit-button"),
                    "the edit ended onto the Edit button"
                );
                push_snapshot(&app, renamed());
            } else {
                push_snapshot(&app, renamed());
                settle();
                edit.set_tv_uuid(SharedString::default());
            }
            settle();
            assert_eq!(app.get_selected_tv_index(), 0);
            assert!(
                ring_on(&app, "tvs-row-tv-2"),
                "focus is on the TV's row (the reply first: {reply_first})"
            );
        }
    }

    /// The pane's dialogs hold the focus themselves, their buttons
    /// reporting the detail's column: a refresh that moves the selected
    /// TV under an open one leaves the focus on it.
    #[test]
    fn a_refresh_that_moves_the_selected_tv_leaves_an_open_dialog_its_focus() {
        i_slint_backend_testing::init_no_event_loop();
        let app = boot_on_the_selected_tvs_remove_button();
        press(&app, Key::Return);
        assert!(ring_on(&app, "dialog-cancel"), "Remove asks first");

        push_snapshot(&app, tvs(&[("tv-2", "Attic"), ("tv-1", "Den")]));
        settle();
        assert_eq!(app.get_selected_tv_index(), 0);
        assert!(ring_on(&app, "dialog-cancel"), "the dialog kept the focus");
    }

    /// So does the wizard, which has the pane while it is open and
    /// answers a column request with its footer's first choice: a
    /// refresh that moves the selected TV behind it leaves the focus on
    /// the button it was on.
    #[test]
    fn a_refresh_that_moves_the_selected_tv_leaves_the_wizard_its_focus() {
        i_slint_backend_testing::init_no_event_loop();
        let app = boot_on_the_selected_tvs_remove_button();
        let wizard = app.global::<PairingWizard>();
        wizard.set_step(3);
        wizard.set_pair_phase(SharedString::from("awaiting_tv"));
        wizard.set_active(true);
        settle();
        // Mid-handshake Cancel is the footer's enabled button, and keeps
        // the focus when the handshake completes and enables Next.
        app.global::<Nav>().invoke_request_column(2);
        settle();
        assert!(ring_on(&app, "wizard-cancel-button"));
        wizard.set_pair_phase(SharedString::from("complete"));
        settle();
        assert!(ring_on(&app, "wizard-cancel-button"));

        push_snapshot(&app, tvs(&[("tv-2", "Attic"), ("tv-1", "Den")]));
        settle();
        assert_eq!(app.get_selected_tv_index(), 0);
        assert!(
            ring_on(&app, "wizard-cancel-button"),
            "the wizard kept the focus where it was"
        );
    }
}

#[cfg(test)]
mod version_banner_tests {
    use super::*;

    pub(super) fn raw_tv(uuid: &str, name: &str, connected: bool) -> crate::state::TvViewRaw {
        crate::state::TvViewRaw {
            uuid: SharedString::from(uuid),
            name: SharedString::from(name),
            vendor: SharedString::from("mock"),
            brand: SharedString::from("Mock"),
            primary_descriptor: SharedString::from("mock://tv"),
            connected,
            waiting_for: SharedString::default(),
            power_state: SharedString::from(if connected { "active" } else { "unknown" }),
            is_on: connected,
            supports_wake: true,
            has_screen: true,
            has_volume: true,
            has_mute: true,
            has_input: true,
            has_backlight: true,
            has_remote_power: true,
            has_remote_keys: true,
            wakes_pc: true,
            is_screen_on: connected,
            volume: 42,
            muted: false,
            backlight: 60,
            current_input: SharedString::from("HDMI_1"),
            available_input_ids: vec![SharedString::from("HDMI_1"), SharedString::from("HDMI_2")],
            system_profile: SharedString::from("Work"),
            system_profile_uuid: SharedString::from("system-profile"),
            user_profile: SharedString::from("Personal"),
            user_profile_uuid: SharedString::from("user-profile"),
            primary_input: SharedString::from("HDMI_1"),
            display_connector: SharedString::from("pci-0000:01:00.0/HDMI-A-2"),
            connector_name: SharedString::from("HDMI-A-2"),
            managed: true,
            eligible: connected,
            automation: SharedString::from(if connected { "automated" } else { "unmanaged" }),
            automation_why: SharedString::default(),
            hw_manufacturer: SharedString::from("Maker"),
            hw_model: SharedString::from("Model"),
            hw_serial: SharedString::from("Serial"),
            desktop_connector: SharedString::from("pci-0000:01:00.0/HDMI-A-1"),
            vendor_config: vec![("MAC".into(), "aa:bb:cc:dd:ee:ff".into())],
            vendor_info: vec![("transport".into(), "wss".into())],
        }
    }

    #[test]
    fn no_mismatch_no_banner() {
        assert_eq!(version_banner(&[]).title, "");
    }

    #[test]
    fn each_mismatched_service_gets_a_line() {
        let banner = version_banner(&[
            (Service::Daemon, "0.4.0".into(), "0.3.2".into()),
            (Service::Tray, "0.4.0".into(), "0.5.0".into()),
        ]);
        assert_eq!(banner.title, "Version mismatch");
        assert_eq!(
            banner.message,
            "TisVlay 0.4.0 can't talk to the daemon, which runs 0.3.2. Restart the daemon or upgrade so the two match.\nTisVlay 0.4.0 can't talk to the tray, which runs 0.5.0. Restart the tray or upgrade so the two match."
        );
    }

    #[test]
    fn only_a_live_service_on_another_release_line_is_a_mismatch() {
        let peer = |up, version: Option<&str>| Peer {
            presence: Presence::read(true, up),
            info: version.map(|version| PeerInfo {
                version: version.into(),
                config_path: String::new(),
            }),
        };
        let same = peer(true, Some(GUI_VERSION));
        let unread = peer(true, None);
        let stopped = peer(false, Some("99.0.0"));
        let other = peer(true, Some("99.0.0"));
        assert!(
            mismatches(&[
                (Service::Daemon, &same),
                (Service::Session, &unread),
                (Service::Tray, &stopped),
            ])
            .is_empty()
        );
        assert_eq!(
            mismatches(&[(Service::Daemon, &same), (Service::Tray, &other)]),
            [(Service::Tray, GUI_VERSION.to_owned(), "99.0.0".to_owned())]
        );
    }

    #[test]
    fn an_empty_snapshot_clears_stale_rows_and_the_connected_count() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        let stale = TvViewModel {
            name: SharedString::from("Stale TV"),
            connected: true,
            ..Default::default()
        };
        app.set_tvs(ModelRc::new(VecModel::from(vec![stale])));
        app.set_tvs_connected_count(1);

        push_snapshot(
            &app,
            StateSnapshot {
                tvs: Vec::new(),
                system_profiles: Vec::new(),
                system_profile_ids: Vec::new(),
                user_profiles: Vec::new(),
                user_profile_ids: Vec::new(),
                system_profile_rows: Vec::new(),
                user_profile_rows: Vec::new(),
            },
        );

        assert_eq!(app.get_tvs().row_count(), 0);
        assert_eq!(app.get_tvs_connected_count(), 0);
    }

    #[test]
    fn tray_notification_settings_project_each_category_without_swapping() {
        let projected = settings_to_slint(&NotificationSettings {
            tv_connection: true,
            tv_pairing: false,
            tv_wake: true,
            daemon_offline: false,
            tv_automation: true,
        });

        assert!(projected.tv_connection);
        assert!(!projected.tv_pairing);
        assert!(projected.tv_wake);
        assert!(!projected.daemon_offline);
        assert!(projected.tv_automation);
    }

    #[test]
    fn push_snapshot_refreshes_selected_profile_and_clears_deleted_selection() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");
        let profiles = app.global::<Profiles>();
        profiles.set_selected_kind(ProfileKind::System);
        profiles.set_selected_uuid(SharedString::from("system-profile"));

        push_snapshot(
            &app,
            StateSnapshot {
                tvs: Vec::new(),
                system_profiles: vec![SharedString::from("Default")],
                system_profile_ids: vec![SharedString::from(
                    tisvlay_core::DEFAULT_SYSTEM_PROFILE_UUID.to_string(),
                )],
                user_profiles: vec![SharedString::from("Personal")],
                user_profile_ids: vec![SharedString::from(
                    tisvlay_core::DEFAULT_USER_PROFILE_UUID.to_string(),
                )],
                system_profile_rows: vec![ProfileRowRaw {
                    uuid: SharedString::from("system-profile"),
                    name: SharedString::from("Work"),
                    display_name: SharedString::from("Work *"),
                    is_default: false,
                    referenced_by: vec![crate::state::ProfileTvRefRaw {
                        uuid: SharedString::from("tv-1"),
                        name: SharedString::from("Office"),
                        eligible: true,
                        automation: SharedString::from("automated"),
                    }],
                    referenced_by_summary: SharedString::from("Office"),
                    active: true,
                }],
                user_profile_rows: vec![ProfileRowRaw {
                    uuid: SharedString::from("user-profile"),
                    name: SharedString::from("Personal"),
                    display_name: SharedString::from("Personal"),
                    is_default: true,
                    referenced_by: Vec::new(),
                    referenced_by_summary: SharedString::default(),
                    active: false,
                }],
            },
        );

        let system_rows = profiles.get_system();
        let system_row = system_rows
            .row_data(0)
            .expect("the system profile row is projected");
        assert_eq!(system_row.display_name, "Work *");
        assert_eq!(system_row.referenced_by_summary, "Office");
        assert!(system_row.active);
        let references = system_row.referenced_by;
        let reference = references
            .row_data(0)
            .expect("the profile reference is projected");
        assert_eq!(reference.name, "Office");
        assert!(reference.eligible);
        assert_eq!(profiles.get_selected_row().display_name, "Work *");
        assert_eq!(
            app.get_system_profiles().row_data(0).as_deref(),
            Some("Default")
        );
        assert_eq!(profiles.get_user().row_count(), 1);
        assert_eq!(
            profiles.get_user().row_data(0).unwrap().display_name,
            "Personal"
        );

        profiles.set_selected_kind(ProfileKind::User);
        profiles.set_selected_uuid(SharedString::from("user-profile"));
        push_snapshot(
            &app,
            StateSnapshot {
                tvs: Vec::new(),
                system_profiles: Vec::new(),
                system_profile_ids: Vec::new(),
                user_profiles: Vec::new(),
                user_profile_ids: Vec::new(),
                system_profile_rows: Vec::new(),
                user_profile_rows: vec![ProfileRowRaw {
                    uuid: SharedString::from("user-profile"),
                    name: SharedString::from("Personal"),
                    display_name: SharedString::from("Personal (edited)"),
                    is_default: true,
                    referenced_by: Vec::new(),
                    referenced_by_summary: SharedString::default(),
                    active: true,
                }],
            },
        );
        assert_eq!(
            profiles.get_selected_row().display_name,
            "Personal (edited)"
        );

        push_snapshot(
            &app,
            StateSnapshot {
                tvs: Vec::new(),
                system_profiles: Vec::new(),
                system_profile_ids: Vec::new(),
                user_profiles: Vec::new(),
                user_profile_ids: Vec::new(),
                system_profile_rows: Vec::new(),
                user_profile_rows: Vec::new(),
            },
        );
        assert!(profiles.get_selected_row().uuid.is_empty());
        assert_eq!(profiles.get_system().row_count(), 0);
    }

    #[test]
    fn push_snapshot_projects_tv_rows_and_connected_count() {
        i_slint_backend_testing::init_no_event_loop();
        let app = AppWindow::new().expect("AppWindow::new");

        push_snapshot(
            &app,
            StateSnapshot {
                tvs: vec![
                    raw_tv("tv-1", "Office", true),
                    raw_tv("tv-2", "Bedroom", false),
                ],
                system_profiles: Vec::new(),
                system_profile_ids: Vec::new(),
                user_profiles: Vec::new(),
                user_profile_ids: Vec::new(),
                system_profile_rows: Vec::new(),
                user_profile_rows: Vec::new(),
            },
        );

        let tvs = app.get_tvs();
        assert_eq!(tvs.row_count(), 2);
        assert_eq!(app.get_tvs_connected_count(), 1);
        let office = tvs.row_data(0).expect("the first TV row is projected");
        assert_eq!(office.uuid, "tv-1");
        assert_eq!(office.name, "Office");
        assert_eq!(office.brand, "Mock");
        assert_eq!(office.current_input, "HDMI_1");
        assert_eq!(office.display_connector, "pci-0000:01:00.0/HDMI-A-2");
        assert_eq!(office.connector_name, "HDMI-A-2");
        assert_eq!(office.desktop_connector, "pci-0000:01:00.0/HDMI-A-1");
        assert!(office.has_volume);
        assert!(office.eligible);
        assert!(office.power_cycle_phase.is_empty());
        let inputs = office.available_input_ids;
        assert_eq!(inputs.row_count(), 2);
        assert_eq!(inputs.row_data(1).as_deref(), Some("HDMI_2"));
        let vendor_config = office.vendor_config;
        assert_eq!(vendor_config.row_data(0).unwrap().label, "MAC");
        let vendor_info = office.vendor_info;
        assert_eq!(vendor_info.row_data(0).unwrap().value, "wss");

        let bedroom = tvs.row_data(1).expect("the second TV row is projected");
        assert!(!bedroom.connected);
        assert!(!bedroom.is_on);
        assert!(!bedroom.eligible);
    }

    #[test]
    fn sync_vec_model_updates_existing_rows_and_tracks_length_changes() {
        let current = ModelRc::new(VecModel::from(vec![1, 2]));

        sync_vec_model(&current, vec![3, 4, 5], |_| {
            panic!("a VecModel should be updated in place")
        });

        let model = current
            .as_any()
            .downcast_ref::<VecModel<i32>>()
            .expect("the model remains a VecModel");
        assert_eq!(model.row_count(), 3);
        assert_eq!(model.row_data(0), Some(3));
        assert_eq!(model.row_data(2), Some(5));

        sync_vec_model(&current, vec![9], |_| {
            panic!("shrinking a VecModel should not replace it")
        });
        assert_eq!(model.row_count(), 1);
        assert_eq!(model.row_data(0), Some(9));
    }
}

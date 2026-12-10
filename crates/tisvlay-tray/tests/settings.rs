//! The tray settings service end to end: SDK TrayClient ↔ headless
//! `serve_settings` through the session service's user-socket peer.

use std::time::Duration;

use tisvlay::{NotificationSettingsPatch, TrayClient};
use tisvlay_tray::notify::{Emit, NotificationSettings, Notifier, load_settings, serve_settings};

/// A daemon, a session service and a headless stand-in for the tray's
/// settings service, on sockets of their own.
struct Rig {
    dir: tempfile::TempDir,
    config_path: std::path::PathBuf,
    client: TrayClient,
    toasts: tokio::sync::mpsc::UnboundedReceiver<Emit>,
    _daemon: tisvlay_daemon::Stack,
    _session: tisvlay_session::SessionStack,
}

/// Start the rig, with `file` as its `tray.toml` when given, and wait for
/// a client to see the tray.
async fn rig(file: Option<&str>) -> Rig {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let user_socket = dir.path().join("user.sock");
    let config_path = dir.path().join("tray.toml");
    if let Some(file) = file {
        std::fs::write(&config_path, file).expect("the rig writes its tray.toml");
    }
    // The session service owns the user-socket listener the tray's
    // client link and the SDK both route through.
    let (connector, discovery, _handle) = tisvlay_mock::new_test_parts();
    let daemon = tisvlay_daemon::serve(
        &system_socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", std::sync::Arc::new(connector))
                .with_discovery(std::sync::Arc::new(discovery)),
        ],
        None,
    )
    .await
    .expect("the rig's daemon starts");
    let session = tisvlay_session::serve(tisvlay_session::SessionOptions {
        system_socket: system_socket.clone(),
        user_socket: user_socket.clone(),
        site: "t".into(),
        store: None,
        sunshine: tisvlay_session::sunshine::StaticProbe::absent(),
    })
    .await
    .expect("the rig's session service starts");

    // Headless stand-in for the tray process: its client-mode serving link
    // into the user router + the settings service (no ksni needed).
    let tray_link = zenoh::open(
        tisvlay_protocol::bootstrap::client_config(&user_socket)
            .expect("a client config for the user socket"),
    )
    .await
    .expect("the tray's link opens");
    let (notifier, toasts) = Notifier::capturing(load_settings(&config_path).unwrap_or_default());
    let service = tokio::spawn(serve_settings(
        tray_link,
        "t".into(),
        config_path.clone(),
        notifier,
    ));

    let client = TrayClient::connect(&user_socket, "t")
        .await
        .expect("a tray client connects");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !client.is_available() {
        assert!(
            !service.is_finished(),
            "settings service died: {:?}",
            service.await
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "tray liveliness never appeared"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Rig {
        dir,
        config_path,
        client,
        toasts,
        _daemon: daemon,
        _session: session,
    }
}

/// The file holds every switch. One that leaves a switch out is refused:
/// the tray starts on the defaults, a reload says which switch is
/// missing, and the next change keeps the file aside before writing a
/// whole one.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_missing_a_switch_is_refused() {
    let partial =
        "tv_connection = true\ntv_pairing = true\ntv_wake = false\ndaemon_offline = true\n";
    let Rig {
        dir,
        config_path,
        client,
        ..
    } = &rig(Some(partial)).await;
    let err = load_settings(config_path).expect_err("a file missing a switch doesn't load");
    assert!(format!("{err:#}").contains("tv_automation"), "{err:#}");
    assert_eq!(
        client.notification_settings_status().await.unwrap(),
        NotificationSettings::default()
    );

    let err = client
        .reload_config()
        .await
        .expect_err("a file missing a switch is refused, not read over the defaults");
    assert!(
        matches!(
            &err,
            tisvlay::Error::Rpc {
                code: tisvlay_protocol::error::ErrorCode::StoreUnreadable,
                ..
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("tv_automation"), "{err}");
    assert_eq!(std::fs::read_to_string(config_path).unwrap(), partial);

    client
        .update_notification_settings(NotificationSettingsPatch {
            daemon_offline: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("tray.toml.edited")).unwrap(),
        partial
    );
    let on_disk = load_settings(config_path).unwrap();
    assert_eq!(
        on_disk,
        NotificationSettings {
            daemon_offline: false,
            ..NotificationSettings::default()
        }
    );
}

/// A key that isn't a switch, in a switch's place, is refused as the
/// switch it leaves missing.
#[test]
fn a_misspelled_switch_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tray.toml");
    let sample = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/configs/tray.toml");
    let text = std::fs::read_to_string(sample).unwrap();
    std::fs::write(&path, &text).unwrap();
    load_settings(&path).expect("the sample file loads");
    std::fs::write(&path, text.replace("tv_wake =", "tv_wakes =")).unwrap();
    let err = load_settings(&path).expect_err("a misspelled switch doesn't load");
    assert!(format!("{err:#}").contains("tv_wake"), "{err:#}");
}

/// The sample file in the docs is the defaults, switch for switch.
#[test]
fn the_sample_file_holds_the_defaults() {
    let sample = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/configs/tray.toml");
    let text = std::fs::read_to_string(sample).unwrap();
    let written: toml::Table = toml::from_str(&text).unwrap();
    let defaults = toml::Table::try_from(NotificationSettings::default()).unwrap();
    assert_eq!(written, defaults);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_round_trip_and_persistence() {
    let mut rig = rig(None).await;
    let Rig {
        dir,
        config_path,
        client,
        toasts,
        ..
    } = &mut rig;
    let config_path = config_path.as_path();
    let settings = client.notification_settings_status().await.unwrap();
    assert!(settings.tv_wake, "factory default on");
    // A fresh install has no file yet, and nothing to reload.
    assert!(!config_path.exists());
    assert!(!client.reload_config().await.unwrap().changed);

    // Partial update: only the touched switch changes, and it persists.
    client
        .update_notification_settings(NotificationSettingsPatch {
            tv_wake: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let settings = client.notification_settings_status().await.unwrap();
    assert!(!settings.tv_wake);
    assert!(settings.tv_pairing);
    // The mirror sees the change once the tray republishes it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !client
        .notification_settings()
        .is_some_and(|mirrored| mirrored == settings)
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the settings mirror never caught up"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let on_disk = load_settings(config_path).unwrap();
    assert!(!on_disk.tv_wake && on_disk.tv_pairing);

    // A hand edit of the file applies on reload; with nothing new, a
    // second reload changes nothing; a missing file is refused.
    let edited = std::fs::read_to_string(config_path)
        .unwrap()
        .replace("tv_pairing = true", "tv_pairing = false");
    std::fs::write(config_path, edited).unwrap();
    assert!(client.reload_config().await.unwrap().changed);
    assert!(
        !client
            .notification_settings_status()
            .await
            .unwrap()
            .tv_pairing
    );
    assert!(!client.reload_config().await.unwrap().changed);
    let kept = std::fs::read_to_string(config_path).unwrap();
    std::fs::remove_file(config_path).unwrap();
    let err = client
        .reload_config()
        .await
        .expect_err("a missing file is refused, not defaulted");
    assert!(
        matches!(
            err,
            tisvlay::Error::Rpc {
                code: tisvlay_protocol::error::ErrorCode::StoreUnreadable,
                ..
            }
        ),
        "{err}"
    );
    std::fs::write(config_path, kept).unwrap();

    // A hand edit nobody reloaded is kept aside, not overwritten, when
    // the next settings change is written.
    let unreloaded = std::fs::read_to_string(config_path)
        .unwrap()
        .replace("tv_connection = true", "tv_connection = false");
    std::fs::write(config_path, &unreloaded).unwrap();
    client
        .update_notification_settings(NotificationSettingsPatch {
            daemon_offline: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("tray.toml.edited")).unwrap(),
        unreloaded
    );
    let on_disk = load_settings(config_path).unwrap();
    assert!(on_disk.tv_connection && !on_disk.daemon_offline);

    // The test toast rpc acks and queues the toast (bypassing the category
    // gate); the info rpc reports the config location.
    client.send_test_notification().await.unwrap();
    let toast = tokio::time::timeout(Duration::from_secs(5), toasts.recv())
        .await
        .expect("test toast queued")
        .expect("notifier alive");
    assert!(
        matches!(&toast, Emit::Show(toast) if toast.summary == "Test notification"),
        "{toast:?}"
    );
    assert_eq!(
        client.config_path().await.unwrap(),
        config_path.display().to_string()
    );
}

/// The GUI's start-order QA scenario: SDK clients exist (and their
/// liveliness subscribers are declared) BEFORE the user-socket router
/// or any service exists. When the stack comes up afterward, both
/// availabilities must flip without recreating the clients.
#[tokio::test(flavor = "multi_thread")]
async fn clients_before_stack_see_liveliness_when_it_appears() {
    let dir = tisvlay_test::socket_tempdir();
    let system_socket = dir.path().join("sys.sock");
    let user_socket = dir.path().join("user.sock");
    let config_path = dir.path().join("tray.toml");

    // Clients first — nothing is listening on either socket yet.
    let session_client = tisvlay::SessionClient::connect(&user_socket, "t")
        .await
        .unwrap();
    let tray_client = TrayClient::connect(&user_socket, "t").await.unwrap();
    assert!(!session_client.is_available());
    assert!(!tray_client.is_available());
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Now the stack: daemon, session service (router hub), tray
    // settings stand-in.
    let (connector, discovery, _handle) = tisvlay_mock::new_test_parts();
    let _daemon = tisvlay_daemon::serve(
        &system_socket,
        "t",
        vec![
            tisvlay_daemon::VendorReg::new("mock", "Mock", std::sync::Arc::new(connector))
                .with_discovery(std::sync::Arc::new(discovery)),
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
    let tray_link = zenoh::open(tisvlay_protocol::bootstrap::client_config(&user_socket).unwrap())
        .await
        .unwrap();
    let (notifier, _toasts) = Notifier::capturing(load_settings(&config_path).unwrap());
    let service = tokio::spawn(serve_settings(
        tray_link,
        "t".into(),
        config_path.clone(),
        notifier,
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !(session_client.is_available() && tray_client.is_available()) {
        assert!(
            !service.is_finished(),
            "settings service died: {:?}",
            service.await
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "liveliness never reached the pre-existing clients: session={} tray={}",
            session_client.is_available(),
            tray_client.is_available(),
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A watcher constructed only NOW — after every liveliness edge
    // already fired into the clients' broadcasts — must still deliver
    // the Appeared events (the watcher synthesizes them from mirror
    // state after subscribing). This is the GUI's footer-indicator
    // path: edges lost to a receiver-less broadcast must not leave
    // event-driven consumers permanently stale.
    let daemon_client = tisvlay::DaemonClient::connect(&system_socket, "t")
        .await
        .unwrap();
    let mut watcher = tisvlay::StateWatcher::new(
        &daemon_client,
        Some(&session_client),
        Some(&tray_client),
        tisvlay::StateWatcherConfig::default(),
    );
    let (mut session_appeared, mut tray_appeared) = (false, false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !(session_appeared && tray_appeared) {
        let event = tokio::time::timeout_at(deadline, watcher.next())
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "late watcher missed Appeared events: session={session_appeared} tray={tray_appeared}"
                )
            })
            .expect("watcher closed");
        match event {
            tisvlay::StateEvent::SessionAppeared => session_appeared = true,
            tisvlay::StateEvent::TrayAppeared => tray_appeared = true,
            _ => {}
        }
    }
}

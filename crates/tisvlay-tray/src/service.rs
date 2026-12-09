//! `tisvlay service tray`: the tray's command line, run from the
//! `tisvlay` binary.

use std::path::PathBuf;

use anyhow::Context;

/// The tray's flags, under `tisvlay service tray`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// System daemon socket (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock,
    /// falling back to the packaged /run/tisvlay/zenoh.sock, the only
    /// default when XDG_RUNTIME_DIR is unset).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Session-service user socket (default: $XDG_RUNTIME_DIR/tisvlay/
    /// session.sock; required when XDG_RUNTIME_DIR is unset). While
    /// nothing answers there the menu has no user profiles.
    #[arg(long)]
    user_socket: Option<PathBuf>,

    /// Site chunk used in all key expressions.
    #[arg(long, default_value = "main")]
    site: String,

    /// The tray's own file — notification settings (default:
    /// $XDG_CONFIG_HOME/tisvlay/tray.toml).
    #[arg(long)]
    config: Option<PathBuf>,
}

/// The user socket the tray dials and serves its settings on: its flag,
/// else the per-user default. With neither there is no user socket, and
/// the tray says so instead of running without its user side.
fn user_socket(flag: Option<PathBuf>, default: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    flag.or(default).context(
        "XDG_RUNTIME_DIR isn't set, so the tray has no default session-service socket: \
         pass --user-socket",
    )
}

/// Run the tray until it exits, on a runtime of its own.
pub fn main(args: Args) -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_tray(args))
}

async fn run_tray(args: Args) -> anyhow::Result<()> {
    // journald when non-TTY (systemd service), stderr when interactive;
    // RUST_LOG overrides these defaults entirely (see the justfile).
    tisvlay_runtime::logging::init(
        "tisvlay-tray",
        &["tisvlay_tray=info", "zbus=warn", "ksni=warn"],
        &[],
    )?;
    crate::run(crate::TrayOptions {
        system_socket: args
            .socket
            .unwrap_or_else(tisvlay_protocol::bootstrap::default_connect_socket_path),
        user_socket: user_socket(args.user_socket, crate::default_user_socket())?,
        site: args.site,
        config: args
            .config
            .unwrap_or_else(crate::notify::default_config_path),
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tray_with_no_flag_and_no_runtime_directory_asks_for_its_user_socket() {
        let own = PathBuf::from("/run/user/1000/tisvlay/session.sock");
        let flag = PathBuf::from("/srv/session.sock");
        assert_eq!(user_socket(None, Some(own.clone())).unwrap(), own);
        assert_eq!(user_socket(Some(flag.clone()), Some(own)).unwrap(), flag);
        assert_eq!(user_socket(Some(flag.clone()), None).unwrap(), flag);
        let refusal = user_socket(None, None).unwrap_err().to_string();
        assert!(refusal.contains("XDG_RUNTIME_DIR"), "{refusal}");
        assert!(refusal.contains("--user-socket"), "{refusal}");
    }
}

//! `tisvlay service daemon`: the system daemon's command line, run from
//! the `tisvlay` binary.

use std::path::PathBuf;

use anyhow::Context;

/// The daemon's flags, under `tisvlay service daemon`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// Unix socket to listen on (default: $XDG_RUNTIME_DIR/tisvlay/zenoh.sock;
    /// required when XDG_RUNTIME_DIR is unset).
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Site chunk used in all key expressions.
    #[arg(long, default_value = "main")]
    site: String,

    /// The daemon's own file — persisted TV table with credentials
    /// (default: $XDG_CONFIG_HOME/tisvlay/daemon.toml); --ephemeral
    /// disables.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Run without persistence (state lives only in the world).
    #[arg(long)]
    ephemeral: bool,

    /// Seed config (TOML): declaratively provisioned TVs, re-applied
    /// each start; ids already in the daemon's own file win.
    #[arg(long)]
    seed: Option<PathBuf>,

    /// Watch this display connector's DPMS state in addition to the ones
    /// the daemon matches to TVs, spelled as `tisvlay displays` lists it
    /// (e.g. pci-0000:01:00.0/HDMI-A-1); its transitions dispatch to
    /// every eligible TV, matched or not. Prefer a TV's display
    /// connector setting (`tisvlay display-connector`), which scopes a
    /// connector to its TV and which this flag overrides.
    #[arg(long, value_parser = display_connector)]
    dpms_connector: Option<String>,

    /// SSDP source port for LG discovery — replies return to this port, so
    /// it must match your firewall rule (see the user guide's Firewall &
    /// Discovery page); 0 = ephemeral.
    #[arg(long, default_value_t = 1901)]
    ssdp_port: u16,

    /// Grant the login-screen greeter socket access by applying a POSIX
    /// ACL for each known display-manager greeter group present (`gdm`,
    /// `Debian-gdm`, `plasmalogin`). The modern GDM greeter is a
    /// dynamic-userdb account that `/etc/group` membership can't reach.
    #[arg(long)]
    greeter_access: bool,

    /// Explicit greeter group for the socket ACL, overriding
    /// --greeter-access — for a DM whose greeter group isn't in the known
    /// set.
    #[arg(long)]
    greeter_group: Option<String>,

    /// Grant each seat's active graphical user socket access via a POSIX
    /// ACL while their session is the seat foreground (uaccess-style
    /// presence grant; the tisvlay group remains the durable grant).
    /// `--seat-access=false` restricts the socket to the group + greeter.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    seat_access: bool,
}

/// `--dpms-connector`'s value: a connector in the spelling the setting
/// takes.
fn display_connector(value: &str) -> Result<String, String> {
    if tisvlay_world::is_display_connector(value) {
        Ok(value.to_string())
    } else {
        Err("not a display connector, like pci-0000:01:00.0/HDMI-A-1".to_string())
    }
}

fn default_config_path() -> PathBuf {
    directories::ProjectDirs::from("", "", "tisvlay")
        .map(|dirs| dirs.config_dir().join("daemon.toml"))
        .unwrap_or_else(|| PathBuf::from("tisvlay-daemon.toml"))
}

/// Where the daemon listens: its flag, else the per-user default. With
/// neither there is no private place for a socket, and the daemon says
/// so instead of binding somewhere shared.
fn listen_socket(flag: Option<PathBuf>, default: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    flag.or(default).context(
        "XDG_RUNTIME_DIR isn't set, so the daemon has no default socket to listen on: pass --socket",
    )
}

/// Run the daemon until it shuts down, on a runtime of its own.
pub fn main(args: Args) -> anyhow::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(run_daemon(args))
}

async fn run_daemon(args: Args) -> anyhow::Result<()> {
    // journald when non-TTY (systemd service), stderr when interactive;
    // RUST_LOG overrides these defaults entirely (see the justfile).
    tisvlay_runtime::logging::init(
        "tisvlay-daemon",
        &["tisvlay_daemon=info", "tisvlay_world=info", "zbus=warn"],
        &["netlink_packet_route"],
    )?;
    let store = if args.ephemeral {
        None
    } else {
        Some(args.config.unwrap_or_else(default_config_path))
    };
    crate::run(crate::DaemonOptions {
        socket: listen_socket(
            args.socket,
            tisvlay_protocol::bootstrap::default_socket_path(),
        )?,
        site: args.site,
        store,
        seed: args.seed,
        dpms_connector: args.dpms_connector,
        ssdp_port: args.ssdp_port,
        greeter: match (args.greeter_group, args.greeter_access) {
            (Some(name), _) => crate::GreeterAccess::Group(name),
            (None, true) => crate::GreeterAccess::Auto,
            (None, false) => crate::GreeterAccess::Disabled,
        },
        seat_access: args.seat_access,
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_with_no_flag_and_no_runtime_directory_asks_for_its_socket() {
        let dev = PathBuf::from("/run/user/1000/tisvlay/zenoh.sock");
        let flag = PathBuf::from("/srv/tv.sock");
        assert_eq!(listen_socket(None, Some(dev.clone())).unwrap(), dev);
        assert_eq!(listen_socket(Some(flag.clone()), Some(dev)).unwrap(), flag);
        assert_eq!(listen_socket(Some(flag.clone()), None).unwrap(), flag);
        let refusal = listen_socket(None, None).unwrap_err().to_string();
        assert!(refusal.contains("XDG_RUNTIME_DIR"), "{refusal}");
        assert!(refusal.contains("--socket"), "{refusal}");
    }
}

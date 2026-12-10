//! `status`: the daemon's liveliness and release.

use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::json;
use tisvlay_protocol::caller::Caller;
use tisvlay_protocol::endpoint::manager;
use tisvlay_protocol::keys;
use zenoh::Session;

use crate::OpenError;

/// Why the daemon isn't alive, as `--json` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// The caller may not use the daemon's socket.
    NoAccess,
    /// Nothing answered at the socket.
    Unreachable,
    /// The socket answered, without a daemon announcing itself for the
    /// site.
    NoToken,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Self::NoAccess => "no-access",
            Self::Unreachable => "unreachable",
            Self::NoToken => "no-token",
        }
    }
}

/// Report the daemon over `daemon`, the outcome of opening its socket. A
/// socket that didn't open is a daemon that isn't alive: `--json` prints
/// that like any other answer, with the open's reason as `reason`, and the
/// plain form fails with the open's own error, which says whether the
/// daemon is down or access is missing.
pub(crate) async fn status(
    daemon: Result<Session, OpenError>,
    site: &str,
    socket: &Path,
    json_out: bool,
) -> Result<()> {
    let alive = match &daemon {
        Ok(session) => {
            let replies = session
                .liveliness()
                .get(keys::daemon_alive(site).as_str())
                .timeout(Duration::from_secs(2))
                .await
                .map_err(|e| anyhow!("liveliness get: {e}"))?;
            matches!(replies.recv_async().await, Ok(reply) if reply.result().is_ok())
        }
        Err(_) => false,
    };
    let reason = match &daemon {
        _ if alive => None,
        Ok(_) => Some(Reason::NoToken),
        Err(OpenError::NoAccess) => Some(Reason::NoAccess),
        Err(OpenError::Config(_) | OpenError::Unreachable { .. }) => Some(Reason::Unreachable),
    };
    let release = match (&daemon, alive) {
        (Ok(session), true) => Caller::new(session.clone(), site)
            .call::<manager::Info>(&(), &())
            .await
            .ok()
            .map(|info| info.version),
        _ => None,
    };
    let compatible = release
        .as_deref()
        .map(|release| tisvlay_protocol::compatible(tisvlay_protocol::VERSION, release));
    if json_out {
        writeln!(
            io::stdout(),
            "{}",
            json!({
                "alive": alive,
                "reason": reason.map(Reason::as_str),
                "site": site,
                // A path that isn't UTF-8 has no JSON string of its own, so
                // what isn't is replaced.
                "socket": socket.to_string_lossy(),
                "release": release,
                "compatible": compatible,
            })
        )?;
    }
    let healthy = alive && compatible != Some(false);
    if json_out {
        if !healthy {
            #[expect(
                clippy::exit,
                reason = "`status --json` reports a missing or incompatible daemon as exit code 1 after printing its JSON, with no error text"
            )]
            std::process::exit(1);
        }
        return Ok(());
    }
    if alive {
        writeln!(
            io::stdout(),
            "daemon alive: site '{site}' at {}",
            socket.display()
        )?;
        if let Some(release) = &release {
            writeln!(
                io::stdout(),
                "daemon release: {release} (this CLI: {})",
                tisvlay_protocol::VERSION
            )?;
        }
        if compatible == Some(false) {
            bail!(
                "the daemon runs release {}, which this CLI ({}) can't talk to; restart it or upgrade so they match",
                release.as_deref().unwrap_or_default(),
                tisvlay_protocol::VERSION
            );
        }
        Ok(())
    } else {
        daemon?;
        bail!(
            "no daemon liveliness token for site '{site}' at {}",
            socket.display()
        );
    }
}

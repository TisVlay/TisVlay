//! `tisvlay-ir-probe`: send an LG remote code from a Flirc USB, or read
//! the dongle's firmware version.
//!
//! An experiment that goes with `docs/ideas/ir-remote-control.md`: enough
//! to send a TV's remote codes from a Flirc USB dongle without Flirc's own
//! tool, and to find out what a backend would need. Nothing in the
//! workspace depends on it, and it is no backend: it has no connection, no
//! state and no place in the daemon.
//!
//! - `nec` turns an address and a command into the pulse timings of a NEC
//!   frame.
//! - `lg` is the fixed list of LG codes the probe will send.
//! - `flirc` speaks the Flirc's command protocol over its hidraw node.

mod flirc;
mod lg;
mod nec;

use std::io::{self, Write as _};
use std::process::ExitCode;

use crate::flirc::{Error, Flirc};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Send an LG TV's remote codes from a Flirc USB (a bench probe)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print the dongle's firmware version.
    Version,
    /// List the keys `send` takes.
    Keys,
    /// Send one key at the TV.
    Send {
        /// The key, as `keys` lists them.
        key: lg::Key,
        /// How many times the frame is sent, in place of the key's own
        /// count (a discrete code is sent held, a step once).
        #[arg(long)]
        frames: Option<u8>,
        /// The gap between frames, in milliseconds.
        #[arg(long, default_value_t = 40)]
        gap_ms: u16,
    },
}

fn run(cli: Cli, out: &mut impl io::Write) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Command::Version => {
            let version = Flirc::open()?.version()?;
            writeln!(out, "{version}")?;
        }
        Command::Keys => {
            for key in lg::Key::ALL {
                writeln!(
                    out,
                    "{key:<12} NEC {:#04x} {:#04x}, {} frame(s)",
                    lg::ADDRESS,
                    key.command(),
                    key.frames()
                )?;
            }
        }
        Command::Send {
            key,
            frames,
            gap_ms,
        } => {
            let frames = frames.unwrap_or_else(|| key.frames());
            let timings = nec::frame(lg::ADDRESS, key.command());
            Flirc::open()?.transmit(&timings, gap_ms, frames)?;
            writeln!(out, "sent {key}, {frames} frame(s)")?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli, &mut io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // A closed pipe on either stream is no reason to panic.
            let _ = writeln!(io::stderr().lock(), "error: {error}");
            if error
                .downcast_ref::<Error>()
                .is_some_and(|e| matches!(e, Error::NotFound))
            {
                return ExitCode::from(2);
            }
            ExitCode::FAILURE
        }
    }
}

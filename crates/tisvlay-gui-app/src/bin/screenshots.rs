//! `tisvlay-screenshots`: makes the user guide's screenshots of the
//! settings window (`just docs-screenshots`). The work is the library's
//! `screenshots` module; this is its command.

use std::path::PathBuf;

use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "tisvlay-screenshots", about)]
struct Args {
    /// The directory the screenshots are written to.
    #[arg(default_value = "docs/screenshots")]
    out: PathBuf,
}

fn main() -> anyhow::Result<()> {
    tisvlay_gui::screenshots::run(&Args::parse().out)
}

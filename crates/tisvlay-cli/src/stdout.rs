//! Noticing that stdout's reader has gone, without writing to it.
#![expect(
    unsafe_code,
    reason = "handing a descriptor to the runtime's reactor is an unsafe call"
)]

use std::future::pending;
use std::io;
use std::os::fd::{AsFd, OwnedFd};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

/// Resolves once stdout's reader has gone. A command learns that from a
/// failed write, which one that prints only now and then may never make:
/// it would run on with nobody reading. The kernel marks a pipe's write
/// end with an error as soon as its last reader closes, and this waits
/// for that mark. It never resolves for a stdout the reactor can't watch
/// (a regular file, `/dev/null`), which has no reader to lose.
pub(crate) async fn reader_gone() {
    let Some(stdout) = watched_stdout() else {
        return pending().await;
    };
    match stdout.ready(Interest::ERROR).await {
        Ok(mut gone) => gone.retain_ready(),
        // The reactor is shutting down, and can't say.
        Err(_) => pending().await,
    }
}

/// Stdout, registered for its error condition alone: nothing reads or
/// writes through this handle, and stdout itself stays blocking.
fn watched_stdout() -> Option<AsyncFd<OwnedFd>> {
    let stdout = io::stdout().as_fd().try_clone_to_owned().ok()?;
    // SAFETY: the descriptor is a duplicate made for this `AsyncFd`, which
    // owns it: it stays open, and names the same file, until the
    // `AsyncFd` drops it.
    unsafe { AsyncFd::register_with_interest(stdout, Interest::ERROR) }.ok()
}

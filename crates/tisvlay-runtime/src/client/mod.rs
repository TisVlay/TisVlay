//! Client-side helpers the GUI and tray share: the window's app ID,
//! dispatch coalescing, optimistic-state reconciliation, and the
//! profile-reference projection.

/// The app ID: the window's name on the session bus and as a Wayland
/// client, and the name of its desktop entry, its metainfo and the service
/// file the bus starts it from. The tray asks for the window by it.
pub const APP_ID: &str = "io.github.tisvlay.TisVlay";

/// Where the window serves its interfaces on the session bus: the app ID
/// as an object path.
pub const APP_OBJECT_PATH: &str = "/io/github/tisvlay/TisVlay";

mod coalescer;
mod profile_refs;
mod reconciler;

pub use coalescer::Coalescer;
pub use profile_refs::{TvAssignment, references_of, user_references_of};
pub use reconciler::{Reconciler, ReconcilerMap};

#[cfg(test)]
mod tests {
    use super::{APP_ID, APP_OBJECT_PATH};

    #[test]
    fn the_object_path_is_the_app_id_as_a_path() {
        assert_eq!(APP_OBJECT_PATH, format!("/{}", APP_ID.replace('.', "/")));
    }
}

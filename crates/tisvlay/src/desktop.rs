//! Desktop-side identity for a single TV.
//!
//! The daemon's desktop probe matches each TV to a DRM connector: the one
//! its display connector setting names, or else the one whose display's
//! EDID best fits the TV's `HardwareId`. The match is held in memory
//! only; the setting is what persists.
//!
//! The mapping carries the matching outcome only — the connector —
//! not the underlying EDID detail. Tooling that needs richer EDID
//! data (capability tables, manufacture date, vendor blocks) reads the
//! connector's EDID from sysfs itself, using the connector name from
//! this mapping, rather than receiving structured detail over the
//! wire: the EDID is readable without privileges, so the daemon only
//! publishes the matching decision, the one thing that needs it.
//!
//! Empty string represents "no match".

/// Resolved desktop mapping for a TV.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopMapping {
    /// The connector, in its stable spelling (e.g.
    /// `pci-0000:01:00.0/HDMI-A-2`). Empty = no match.
    pub connector: String,
}

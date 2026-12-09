//! The ECS world: state machines for TVs, profiles, and pairing.
//!
//! Architecture: all async I/O lives in
//! tokio tasks; the bevy world mutates only at sync points inside
//! `Reactor::step`. Inbound facts arrive as [`InEvent`] messages, systems
//! react, and outbound work leaves as effects — wire effects
//! ([`WireEffect`], for the daemon's zenoh bridge) through the effects
//! channel,
//! connection dials as spawned backend tasks.

mod backend;
mod components;
mod events;
mod reactor;
mod systems;

pub use events::{
    AckReply, AnyReply, BackendCmd, BackendEvent, Command, DeviceRequest, DrainToken, Drained,
    InEvent, PairingUpdate, ProfileRecord, Reply, ReplyTo, RouteRequest, SleepMode, SleepRequest,
    StoreEdit, StoreMsg, StoreSnapshot, StoredMatch, SystemEvent, TvRecord, WakeList, WireEffect,
    WireError, is_display_connector,
};
pub use reactor::{Reactor, WorldClient};
pub use systems::{CONNECT_BACKOFF, CONNECT_MAX_ATTEMPTS};

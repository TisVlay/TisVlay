//! The LG codes the probe will send, and no others.
//!
//! LG's TVs take NEC frames at address `0x04`. Some of the codes their
//! service menus answer to can damage a TV, so the list is closed: a code
//! is sent by its name here or not at all.

use std::fmt;
use std::str::FromStr;

/// The NEC address of LG's TVs.
pub(crate) const ADDRESS: u8 = 0x04;

/// One of the LG remote codes the probe knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Key {
    /// Power on, whatever the TV's state: a discrete code.
    PowerOn,
    /// Power off, whatever the TV's state: a discrete code.
    PowerOff,
    /// The HDMI 1 input.
    Hdmi1,
    /// The HDMI 2 input.
    Hdmi2,
    /// The HDMI 3 input.
    Hdmi3,
    /// The HDMI 4 input.
    Hdmi4,
    /// One step of volume up.
    VolumeUp,
    /// One step of volume down.
    VolumeDown,
}

impl Key {
    /// Every key, in the order the help lists them.
    pub(crate) const ALL: [Self; 8] = [
        Self::PowerOn,
        Self::PowerOff,
        Self::Hdmi1,
        Self::Hdmi2,
        Self::Hdmi3,
        Self::Hdmi4,
        Self::VolumeUp,
        Self::VolumeDown,
    ];

    /// The NEC command byte.
    #[must_use]
    pub(crate) const fn command(self) -> u8 {
        match self {
            Self::PowerOn => 0xC4,
            Self::PowerOff => 0xC5,
            Self::Hdmi1 => 0xCE,
            Self::Hdmi2 => 0xCC,
            Self::Hdmi3 => 0xE9,
            Self::Hdmi4 => 0xDA,
            Self::VolumeUp => 0x02,
            Self::VolumeDown => 0x03,
        }
    }

    /// How many times the frame is sent. A step is one frame, and each
    /// further frame is a further step. A discrete code is honored only
    /// held: on a C3, one frame or two did nothing and four did.
    #[must_use]
    pub(crate) const fn frames(self) -> u8 {
        match self {
            Self::VolumeUp | Self::VolumeDown => 1,
            Self::PowerOn
            | Self::PowerOff
            | Self::Hdmi1
            | Self::Hdmi2
            | Self::Hdmi3
            | Self::Hdmi4 => 4,
        }
    }

    /// The name the probe takes on its command line.
    #[must_use]
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PowerOn => "power-on",
            Self::PowerOff => "power-off",
            Self::Hdmi1 => "hdmi1",
            Self::Hdmi2 => "hdmi2",
            Self::Hdmi3 => "hdmi3",
            Self::Hdmi4 => "hdmi4",
            Self::VolumeUp => "volume-up",
            Self::VolumeDown => "volume-down",
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.name())
    }
}

/// A name that is none of the keys'.
#[derive(Debug, thiserror::Error)]
#[error("no such key {0:?}")]
pub(crate) struct UnknownKey(String);

impl FromStr for Key {
    type Err = UnknownKey;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|key| key.name() == name)
            .ok_or_else(|| UnknownKey(name.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_is_found_by_its_name_and_has_a_command_of_its_own() {
        for key in Key::ALL {
            assert_eq!(key.name().parse::<Key>().unwrap(), key);
        }
        let mut commands: Vec<u8> = Key::ALL.into_iter().map(Key::command).collect();
        commands.sort_unstable();
        commands.dedup();
        assert_eq!(commands.len(), Key::ALL.len());
        assert!("factory-reset".parse::<Key>().is_err());
    }
}

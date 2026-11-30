//! A Flirc USB (second generation) as an IR transmitter, over hidraw.
//!
//! The dongle's first HID interface takes commands: a report of a fixed
//! length carrying a command's name and a payload, answered by a report
//! that echoes the name. The wire format is as `flirc-rs` (MIT,
//! github.com/EriksRemess/flirc-rs) describes it in its
//! `docs/protocol.md`, observed from a dongle and not taken from Flirc's
//! own library.
//!
//! Sending is three commands: `irtranset` with the count of timings, the
//! gap between frames and how many frames; `irtransraw` with the timings,
//! as many reports as they fill; and `irtranskil` to stop one under way.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// The dongle's USB vendor and product, as sysfs spells them.
const USB_ID: (&str, &str) = ("20a0", "0006");
/// The HID interface that takes commands.
const COMMAND_INTERFACE: &str = "00";

/// The report every request carries.
const REQUEST_REPORT: u8 = 0x02;
/// The report that answers a short command.
const SHORT_RESPONSE_REPORT: u8 = 0x01;
/// The report that answers a long command.
const LONG_RESPONSE_REPORT: u8 = 0x05;
/// The length of a command's name on the wire, padded with zeros.
const NAME_LEN: usize = 12;
/// A short command's payload.
const SHORT_PAYLOAD: usize = 20;
/// A long command's payload.
const LONG_PAYLOAD: usize = 52;

/// The most timings one transmission holds. The dongle keeps a hundred
/// entries and the first is a zero the host adds.
pub(crate) const MAX_TIMINGS: usize = 99;
/// The gap between frames the dongle takes, in milliseconds.
pub(crate) const GAP_MS: std::ops::RangeInclusive<u16> = 16..=64;
/// How many frames one transmission may send.
pub(crate) const FRAMES: std::ops::RangeInclusive<u8> = 1..=10;

/// How long the dongle is given to answer a command. It answers within
/// milliseconds: a transmission's last report is answered once the dongle
/// holds it, before the frames have left the LED.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// Reports that aren't the answer (a remote seen meanwhile) passed over
/// before giving up on one.
const STRAY_REPORTS: usize = 8;

/// What can go wrong talking to the dongle.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// No Flirc's command interface among the hidraw nodes.
    #[error("no Flirc USB found (USB {}:{})", USB_ID.0, USB_ID.1)]
    NotFound,
    /// The node is there and this user may not open it.
    #[error("{path}: permission denied; a udev rule must give the node to this user's group")]
    PermissionDenied {
        /// The hidraw node.
        path: PathBuf,
    },
    /// Reading or writing the node failed.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// The dongle didn't answer in time.
    #[error("no answer to {command:?}")]
    Timeout {
        /// The command sent.
        command: &'static str,
    },
    /// The dongle answered something else.
    #[error("unexpected answer to {command:?}: {what}")]
    Protocol {
        /// The command sent.
        command: &'static str,
        /// What was wrong with the answer.
        what: String,
    },
    /// The transmission asked for is outside what the dongle takes.
    #[error("{0}")]
    Invalid(String),
    /// A firmware too old to transmit.
    #[error("firmware {0} can't transmit: 4.7 or newer does")]
    Firmware(Version),
}

/// The firmware's version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    /// Major.
    pub(crate) major: u16,
    /// Minor.
    pub(crate) minor: u16,
    /// Patch.
    pub(crate) patch: u16,
    /// The build's branch.
    pub(crate) branch: String,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.branch.is_empty() {
            write!(f, " ({})", self.branch)?;
        }
        Ok(())
    }
}

/// Where reports go and come from: the hidraw node, or a script in a test.
pub(crate) trait Port {
    /// Write one report.
    ///
    /// # Errors
    /// The write's.
    fn write(&mut self, report: &[u8]) -> io::Result<()>;

    /// Read one report, or `None` once `timeout` has passed without one.
    ///
    /// # Errors
    /// The read's.
    fn read(&mut self, timeout: Duration) -> io::Result<Option<Vec<u8>>>;
}

/// The dongle's hidraw node. A thread reads it, since a read of a hidraw
/// node blocks until a report arrives.
#[derive(Debug)]
pub(crate) struct Hidraw {
    file: File,
    reports: mpsc::Receiver<io::Result<Vec<u8>>>,
}

impl Hidraw {
    fn open(path: &Path) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| match e.kind() {
                io::ErrorKind::PermissionDenied => Error::PermissionDenied {
                    path: path.to_owned(),
                },
                _ => Error::Io(e),
            })?;
        let mut reader = file.try_clone()?;
        let (tx, reports) = mpsc::channel();
        thread::spawn(move || {
            loop {
                let mut report = vec![0; 1 + NAME_LEN + LONG_PAYLOAD];
                let read = reader.read(&mut report).map(|len| {
                    report.truncate(len);
                    report
                });
                let failed = read.is_err();
                if tx.send(read).is_err() || failed {
                    break;
                }
            }
        });
        Ok(Self { file, reports })
    }
}

impl Port for Hidraw {
    fn write(&mut self, report: &[u8]) -> io::Result<()> {
        self.file.write_all(report)
    }

    fn read(&mut self, timeout: Duration) -> io::Result<Option<Vec<u8>>> {
        match self.reports.recv_timeout(timeout) {
            Ok(report) => report.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the hidraw node closed",
            )),
        }
    }
}

/// The hidraw node of a Flirc's command interface, found through sysfs.
///
/// # Errors
/// [`Error::NotFound`] when no node is one.
pub(crate) fn find() -> Result<PathBuf, Error> {
    let mut nodes: Vec<_> = fs::read_dir("/sys/class/hidraw")?
        .filter_map(Result::ok)
        .collect();
    nodes.sort_by_key(fs::DirEntry::file_name);
    for node in nodes {
        // A hidraw node's device is the HID device; above it is the USB
        // interface, and above that the USB device.
        let Ok(hid) = fs::canonicalize(node.path().join("device")) else {
            continue;
        };
        let Some(interface) = hid.parent() else {
            continue;
        };
        let Some(usb) = interface.parent() else {
            continue;
        };
        let attr = |dir: &Path, name: &str| fs::read_to_string(dir.join(name)).ok();
        if attr(usb, "idVendor").as_deref().map(str::trim) == Some(USB_ID.0)
            && attr(usb, "idProduct").as_deref().map(str::trim) == Some(USB_ID.1)
            && attr(interface, "bInterfaceNumber")
                .as_deref()
                .map(str::trim)
                == Some(COMMAND_INTERFACE)
        {
            return Ok(Path::new("/dev").join(node.file_name()));
        }
    }
    Err(Error::NotFound)
}

/// A Flirc, by its command interface.
#[derive(Debug)]
pub(crate) struct Flirc<P = Hidraw> {
    port: P,
}

impl Flirc {
    /// The Flirc attached to this machine.
    ///
    /// # Errors
    /// None attached, or its node may not be opened.
    pub(crate) fn open() -> Result<Self, Error> {
        Ok(Self {
            port: Hidraw::open(&find()?)?,
        })
    }
}

impl<P: Port> Flirc<P> {
    /// A Flirc reached through `port`.
    #[cfg(test)]
    pub(crate) const fn on(port: P) -> Self {
        Self { port }
    }

    /// The firmware's version.
    ///
    /// # Errors
    /// The exchange's.
    pub(crate) fn version(&mut self) -> Result<Version, Error> {
        let payload = self.command("getversion", &[], SHORT_PAYLOAD, SHORT_RESPONSE_REPORT)?;
        let word = |at: usize| u16::from_le_bytes([payload[at], payload[at + 1]]);
        let branch = payload[10..]
            .iter()
            .take_while(|&&byte| byte != 0)
            .map(|&byte| char::from(byte))
            .collect();
        Ok(Version {
            major: word(0),
            minor: word(2),
            patch: word(4),
            branch,
        })
    }

    /// Send `timings` (alternating mark and space durations in
    /// microseconds, a mark first and last) as `frames` frames `gap_ms`
    /// apart, at the dongle's 38 kHz carrier. Returns once the dongle has
    /// taken the whole of it, which is before it has finished sending: a
    /// second transmission right behind the first would cut into it.
    ///
    /// # Errors
    /// A transmission outside the dongle's limits, a firmware too old, or
    /// the exchange's.
    pub(crate) fn transmit(
        &mut self,
        timings: &[u16],
        gap_ms: u16,
        frames: u8,
    ) -> Result<(), Error> {
        if timings.len().is_multiple_of(2) || timings.len() < 3 || timings.len() > MAX_TIMINGS {
            return Err(Error::Invalid(format!(
                "{} timings: an odd count from 3 to {MAX_TIMINGS} begins and ends with a mark",
                timings.len()
            )));
        }
        if !GAP_MS.contains(&gap_ms) {
            return Err(Error::Invalid(format!(
                "a gap of {gap_ms} ms: the dongle takes {} to {}",
                GAP_MS.start(),
                GAP_MS.end()
            )));
        }
        if !FRAMES.contains(&frames) {
            return Err(Error::Invalid(format!(
                "{frames} frames: the dongle takes {} to {}",
                FRAMES.start(),
                FRAMES.end()
            )));
        }
        let version = self.version()?;
        if (version.major, version.minor) < (4, 7) {
            return Err(Error::Firmware(version));
        }
        // The gap's unit changed with firmware 4.10: milliseconds from
        // there on, microseconds before.
        let gap = if (version.major, version.minor) >= (4, 10) {
            gap_ms
        } else {
            gap_ms * 1000
        };

        // The dongle's entries begin with a zero of the host's adding.
        let entries = u16::try_from(timings.len() + 1).expect("at most a hundred entries");
        let mut header = Vec::with_capacity(5);
        header.extend(entries.to_le_bytes());
        header.extend(gap.to_le_bytes());
        header.push(frames);
        let answer = self.command("irtranset", &header, LONG_PAYLOAD, LONG_RESPONSE_REPORT)?;
        if answer[..2] == [0, 0] {
            return Err(Error::Protocol {
                command: "irtranset",
                what: "the dongle refused the transmission".into(),
            });
        }

        let bytes: Vec<u8> = std::iter::once(0)
            .chain(timings.iter().copied())
            .flat_map(u16::to_le_bytes)
            .collect();
        for chunk in bytes.chunks(LONG_PAYLOAD) {
            if let Err(error) =
                self.command("irtransraw", chunk, LONG_PAYLOAD, LONG_RESPONSE_REPORT)
            {
                // Best effort: leave nothing half sent on the dongle.
                let _ = self.stop();
                return Err(error);
            }
        }
        Ok(())
    }

    /// Stop a transmission under way.
    ///
    /// # Errors
    /// The exchange's.
    pub(crate) fn stop(&mut self) -> Result<(), Error> {
        self.command("irtranskil", &[], LONG_PAYLOAD, LONG_RESPONSE_REPORT)
            .map(drop)
    }

    /// One command and its answer's payload.
    fn command(
        &mut self,
        command: &'static str,
        payload: &[u8],
        payload_len: usize,
        answer_report: u8,
    ) -> Result<Vec<u8>, Error> {
        debug_assert!(command.len() <= NAME_LEN && payload.len() <= payload_len);
        let mut request = vec![0; 1 + NAME_LEN + payload_len];
        request[0] = REQUEST_REPORT;
        request[1..=command.len()].copy_from_slice(command.as_bytes());
        request[1 + NAME_LEN..1 + NAME_LEN + payload.len()].copy_from_slice(payload);
        self.port.write(&request)?;

        // The answer echoes the command. A report that doesn't is one the
        // dongle sent of its own accord, and is passed over.
        for _ in 0..STRAY_REPORTS {
            let Some(report) = self.port.read(ANSWER_TIMEOUT)? else {
                return Err(Error::Timeout { command });
            };
            let echoes = report.len() > NAME_LEN
                && report[1..=NAME_LEN]
                    .iter()
                    .take_while(|&&byte| byte != 0)
                    .eq(command.as_bytes());
            if !echoes {
                continue;
            }
            if report[0] != answer_report || report.len() != request.len() {
                return Err(Error::Protocol {
                    command,
                    what: format!("report {:#04x} of {} bytes", report[0], report.len()),
                });
            }
            return Ok(report[1 + NAME_LEN..].to_vec());
        }
        Err(Error::Protocol {
            command,
            what: format!("{STRAY_REPORTS} reports, none of them its answer"),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// A port that records what is written and answers each command as a
    /// dongle would: an echo, with the payload a script gives it.
    #[derive(Default)]
    struct Script {
        written: Vec<Vec<u8>>,
        answers: VecDeque<Vec<u8>>,
        /// Reports the dongle sends of its own accord before each answer.
        strays: usize,
        silent: bool,
    }

    fn name_of(report: &[u8]) -> String {
        report[1..=NAME_LEN]
            .iter()
            .take_while(|&&b| b != 0)
            .map(|&b| char::from(b))
            .collect()
    }

    impl Port for Script {
        fn write(&mut self, report: &[u8]) -> io::Result<()> {
            let long = report.len() == 1 + NAME_LEN + LONG_PAYLOAD;
            let mut answer = report.to_vec();
            answer[0] = if long {
                LONG_RESPONSE_REPORT
            } else {
                SHORT_RESPONSE_REPORT
            };
            answer[1 + NAME_LEN..].fill(0);
            match name_of(report).as_str() {
                // Firmware 4.10.7, branch "release".
                "getversion" => {
                    answer[13..19].copy_from_slice(&[4, 0, 10, 0, 7, 0]);
                    answer[23..30].copy_from_slice(b"release");
                }
                // Accepted: anything but zero.
                "irtranset" => answer[13] = 1,
                _ => {}
            }
            for _ in 0..self.strays {
                let mut stray = vec![0; 33];
                stray[0] = 0x07;
                self.answers.push_back(stray);
            }
            self.answers.push_back(answer);
            self.written.push(report.to_vec());
            Ok(())
        }

        fn read(&mut self, _timeout: Duration) -> io::Result<Option<Vec<u8>>> {
            if self.silent {
                return Ok(None);
            }
            Ok(self.answers.pop_front())
        }
    }

    #[test]
    fn the_version_is_read_from_the_answer() {
        let mut flirc = Flirc::on(Script::default());
        let version = flirc.version().unwrap();
        assert_eq!(version.to_string(), "4.10.7 (release)");
        let request = &flirc.port.written[0];
        assert_eq!(request.len(), 33);
        assert_eq!(request[0], REQUEST_REPORT);
        assert_eq!(name_of(request), "getversion");
    }

    /// A NEC frame is 67 timings: with the leading zero, 68 entries of two
    /// bytes, which fill two full reports and part of a third.
    #[test]
    fn a_transmission_is_a_header_and_the_timings_in_reports() {
        let timings = crate::nec::frame(0x04, 0xC4);
        let mut flirc = Flirc::on(Script::default());
        flirc.transmit(&timings, 40, 4).unwrap();

        let written = &flirc.port.written;
        let names: Vec<String> = written.iter().map(|r| name_of(r)).collect();
        assert_eq!(
            names,
            [
                "getversion",
                "irtranset",
                "irtransraw",
                "irtransraw",
                "irtransraw"
            ]
        );
        // The header: 68 entries, a gap of 40 in the firmware's
        // milliseconds, four frames.
        assert_eq!(written[1].len(), 65);
        assert_eq!(written[1][13..18], [68, 0, 40, 0, 4]);
        // The timings, after the zero the host adds, little-endian.
        assert_eq!(written[2][13..19], [0, 0, 0x28, 0x23, 0x94, 0x11]);
        let sent: Vec<u8> = written[2..]
            .iter()
            .flat_map(|r| r[13..].to_vec())
            .take(68 * 2)
            .collect();
        let expected: Vec<u8> = std::iter::once(0)
            .chain(timings)
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(sent, expected);
    }

    #[test]
    fn a_report_that_isnt_the_answer_is_passed_over() {
        let mut flirc = Flirc::on(Script {
            strays: 2,
            ..Script::default()
        });
        assert_eq!(flirc.version().unwrap().minor, 10);
    }

    #[test]
    fn a_silent_dongle_is_a_timeout() {
        let mut flirc = Flirc::on(Script {
            silent: true,
            ..Script::default()
        });
        assert!(matches!(
            flirc.version(),
            Err(Error::Timeout {
                command: "getversion"
            })
        ));
    }

    #[test]
    fn a_transmission_outside_the_dongles_limits_is_refused_before_anything_is_sent() {
        let frame = crate::nec::frame(0x04, 0x02);
        let mut flirc = Flirc::on(Script::default());
        for (timings, gap, frames) in [
            (&frame[..66], 40, 1),        // ends with a space
            (&frame[..], 15, 1),          // the gap too short
            (&frame[..], 40, 0),          // no frames
            (&frame[..], 40, 11),         // too many
            (&[560_u16; 101][..], 40, 1), // too long
        ] {
            assert!(matches!(
                flirc.transmit(timings, gap, frames),
                Err(Error::Invalid(_))
            ));
        }
        assert!(flirc.port.written.is_empty());
    }
}

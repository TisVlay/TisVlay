# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.0](https://github.com/TisVlay/TisVlay/compare/tisvlay-core-v0.7.0...tisvlay-core-v0.8.0) - 2026-11-30

### Changed

- [**breaking**] a TV's `automated` flag is `eligible`: managed, and its `automate_when` holds

## [0.7.0](https://github.com/TisVlay/TisVlay/compare/tisvlay-core-v0.6.0...tisvlay-core-v0.7.0) - 2026-11-17

### Added

- *(core)* publish the in-place wake grace once
- *(protocol)* [**breaking**] decode stream_armed and discovered-TV fields strictly

### Fixed

- *(core)* don't wait after the last failed Wake-on-LAN send

### Other

- *(core)* [**breaking**] give AutomateWhen's parse a typed error
- *(core)* [**breaking**] drop PairingSession's client-side helpers
- *(core)* [**breaking**] drop the error variants nothing constructs
- *(core,protocol,sdk)* correct the published crates' docs
- Rust 1.100.0

## [0.6.0](https://github.com/TisVlay/TisVlay/compare/tisvlay-core-v0.5.1...tisvlay-core-v0.6.0) - 2026-11-07

### Other

- No changes to this crate. It moves to 0.6.0 with the rest of the workspace, whose changes are in the unpublished crates (the settings GUI driven from a TV remote or gamepad): clients and services check each other's release on `major.minor`, so the published crates move with the binaries.

## [0.5.1](https://github.com/TisVlay/TisVlay/compare/tisvlay-core-v0.5.0...tisvlay-core-v0.5.1) - 2026-11-01

### Other

- trim CLAUDE.md to what every session needs
- correct the smaller developer docs against the code

## [0.5.0](https://github.com/TisVlay/TisVlay/compare/tisvlay-core-v0.4.0...tisvlay-core-v0.5.0) - 2026-11-01

### Added

- *(cec)* count a power toggle only while the TV shows the PC
- make managed a kill switch for a TV's profile actions
- *(wakeup)* keep the PC asleep by blocking the adapter's port
- let the TV wake the PC from sleep
- let the TV remote's keys reach the desktop
- act on the PC when the TV's remote powers it off
- put the PC to sleep when the TV powers off by itself
- lock the session when the TV powers off by itself
- [**breaking**] rename remote sessions to streams
- keep retrying a local device that can't be opened
- wait for a local device node, and redial when it returns

### Other

- finish the stream rename in screencast_arms' doc

## [0.4.0](https://github.com/TisVlay/TisVlay/compare/tisvlay-core-v0.3.0...tisvlay-core-v0.4.0) - 2026-10-24

### Fixed

- *(gui,tray)* read a remote-off LG in activestandby as off ([#189](https://github.com/TisVlay/TisVlay/pull/189))

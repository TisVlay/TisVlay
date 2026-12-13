//! `tisvlay-gui-app` integration tests: one test binary, one module per suite
//! (docs/testing.md, "One integration-test binary per crate").

mod about_pane;
mod contextual_help;
mod navigation;
mod one_column;
mod profile_editor;
mod reload_banner;
#[cfg(feature = "screenshots")]
mod screenshots;
mod support;

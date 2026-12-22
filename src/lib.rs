//! fastui library: everything the binary (headless commands and the TUI) uses.

pub mod config;
pub mod connect;
pub mod controller;
pub mod covers;
pub mod logging;
pub mod logupload;
pub mod models;
pub mod mpris;
pub mod paths;
pub mod player;
pub mod remote;
pub mod resume;
pub mod spotify;
pub mod state;
pub mod tui;
pub mod update;

/// Shared with the Android app; changes go to the core.
pub use fastify_core::playback::{history, queue, rules, store};

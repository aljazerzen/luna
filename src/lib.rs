//! luna: stream a screen or window of a Wayland desktop to Moonlight.
//!
//! The GameStream protocol implementation (pairing, RTSP, control and video
//! streams) is derived from moonshine, BSD-2-Clause, Copyright (c) 2024 Hans
//! Gaiser; see LICENSE.moonshine.

// Moonshine's functions return `Result<(), ()>` after logging the error.
#![allow(clippy::result_unit_err)]

pub mod capture;
pub mod clients;
pub mod config;
pub(crate) mod crypto;
pub mod discovery;
pub mod gpu;
pub mod pair_prompt;
pub mod rtsp;
pub mod session;
pub(crate) mod state;
pub mod tls;
pub mod webserver;

/// Reasons for initiating a global shutdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
	/// Ctrl+C or SIGTERM.
	AppQuit = 1,
	/// HTTP webserver is shutting down.
	HttpShutdown = 2,
	/// HTTPS webserver is shutting down.
	HttpsShutdown = 3,
	/// RTSP server is shutting down.
	RtspShutdown = 4,
	/// Session manager guard token.
	SessionManagerShutdown = 5,
	/// The shared screen or window went away.
	CaptureEnded = 6,
}

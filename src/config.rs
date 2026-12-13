//! luna has no configuration file: everything has a default, and the few
//! things worth changing are command line flags.

use std::path::PathBuf;

use crate::session::stream::StreamConfig;
use crate::webserver::WebserverConfig;

#[derive(Clone, Debug)]
pub struct Config {
	/// Name of the host, as Moonlight shows it.
	pub name: String,

	/// Address to bind to. `0.0.0.0` for IPv4 only, `::` for dual-stack.
	pub address: String,

	pub webserver: WebserverConfig,

	pub stream: StreamConfig,
}

/// Where luna keeps its state: certificate, paired clients, restore token.
pub fn state_dir() -> PathBuf {
	dirs::state_dir()
		.or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
		.unwrap_or_else(|| PathBuf::from("."))
		.join("luna")
}

impl Default for Config {
	fn default() -> Self {
		Self {
			name: gethostname::gethostname().to_string_lossy().into_owned(),
			address: "0.0.0.0".to_string(),
			webserver: Default::default(),
			stream: Default::default(),
		}
	}
}

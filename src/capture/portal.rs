//! The xdg-desktop-portal ScreenCast session: lets the user pick a monitor or
//! a window, and hands out the PipeWire node and remote fd for it.

use std::os::fd::OwnedFd;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::Session;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};

/// What the user picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
	Monitor,
	Window,
	Virtual,
	Unknown,
}

impl From<Option<SourceType>> for SourceKind {
	fn from(t: Option<SourceType>) -> Self {
		match t {
			Some(t) if t.contains(SourceType::MONITOR) => Self::Monitor,
			Some(t) if t.contains(SourceType::WINDOW) => Self::Window,
			Some(t) if t.contains(SourceType::VIRTUAL) => Self::Virtual,
			_ => Self::Unknown,
		}
	}
}

/// A started ScreenCast session. Dropping it closes the session, which stops
/// the PipeWire stream on the compositor side.
pub struct PortalCapture {
	pub node_id: u32,
	/// Logical size as the portal reports it. The PipeWire format has the
	/// actual pixel size.
	pub size: Option<(i32, i32)>,
	pub kind: SourceKind,
	/// PipeWire remote that can see `node_id`. Taken by the capture thread.
	pub fd: Option<OwnedFd>,
	_session: Session<Screencast>,
	_proxy: Screencast,
}

/// Where the restore token lives, so later starts skip the picker.
pub fn restore_token_path() -> PathBuf {
	crate::config::state_dir().join("restore_token")
}

impl PortalCapture {
	/// Open a session. Shows the picker unless `restore_token` is accepted by
	/// the portal. Returns the session and the new restore token, if any.
	pub async fn open(restore_token: Option<&str>) -> Result<(Self, Option<String>)> {
		let proxy = Screencast::new().await.context("ScreenCast portal is not available")?;
		tracing::debug!(
			"ScreenCast portal v{}, sources {:?}, cursor modes {:?}",
			proxy.version(),
			proxy.available_source_types().await.ok(),
			proxy.available_cursor_modes().await.ok()
		);

		let session = proxy
			.create_session(Default::default())
			.await
			.context("CreateSession")?;
		tracing::debug!("Session created; selecting sources.");
		proxy
			.select_sources(
				&session,
				SelectSourcesOptions::default()
					.set_cursor_mode(CursorMode::EMBEDDED)
					.set_sources(SourceType::MONITOR | SourceType::WINDOW)
					.set_multiple(false)
					.set_restore_token(restore_token)
					.set_persist_mode(PersistMode::ExplicitlyRevoked),
			)
			.await
			.context("SelectSources")?
			.response()
			.context("SelectSources was rejected")?;

		tracing::info!("Waiting for the screen-sharing dialog…");
		let streams = proxy
			.start(&session, None, Default::default())
			.await
			.context("Start")?
			.response()
			.context("screen sharing was cancelled")?;

		let token = streams.restore_token().map(str::to_owned);
		let Some(stream) = streams.streams().first() else {
			bail!("the portal returned no stream");
		};
		if streams.streams().len() > 1 {
			tracing::warn!("Portal returned {} streams, using the first.", streams.streams().len());
		}

		let fd = proxy
			.open_pipe_wire_remote(&session, Default::default())
			.await
			.context("OpenPipeWireRemote")?;

		let capture = Self {
			node_id: stream.pipe_wire_node_id(),
			size: stream.size(),
			kind: stream.source_type().into(),
			fd: Some(fd),
			_session: session,
			_proxy: proxy,
		};
		Ok((capture, token))
	}

	/// Open a session, using and refreshing the stored restore token.
	pub async fn open_persistent(reselect: bool) -> Result<Self> {
		let path = restore_token_path();
		let saved = if reselect {
			None
		} else {
			std::fs::read_to_string(&path)
				.ok()
				.map(|s| s.trim().to_owned())
				.filter(|s| !s.is_empty())
		};
		tracing::debug!("Restore token: {}", if saved.is_some() { "found" } else { "none" });

		let (capture, token) = Self::open(saved.as_deref()).await?;
		match token {
			Some(token) => {
				if let Some(dir) = path.parent() {
					std::fs::create_dir_all(dir).ok();
				}
				if let Err(e) = std::fs::write(&path, token) {
					tracing::warn!("Couldn't save the restore token to {}: {e}", path.display());
				}
			},
			None => {
				let _ = std::fs::remove_file(&path);
			},
		}
		Ok(capture)
	}
}

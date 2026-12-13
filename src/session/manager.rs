//! Owns the (at most one) session and drives it through its lifecycle.
//!
//! Derived from moonshine (BSD-2-Clause, Copyright (c) 2024 Hans Gaiser).

use std::sync::Arc;

use async_shutdown::ShutdownManager;
use tokio::sync::{Mutex, watch};

use crate::ShutdownReason;
use crate::capture::FrameReceiver;
use crate::gpu::GpuContext;
use crate::session::InitializedSession;
use crate::session::SessionContext;
use crate::session::SessionKeyData;
use crate::session::SessionKeys;
use crate::session::SessionKeysSender;
use crate::session::SessionState;
use crate::session::stream::StartSignal;
use crate::session::stream::audio::AudioStreamConfig;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::ControlStreamConfig;
use crate::session::stream::video::StatsSender;
use crate::session::stream::video::VideoStreamConfig;
use crate::session::stream::video::VideoStreamContext;

const SESSION_SHUTDOWN_TIMEOUT_SECS: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionShutdownReason {
	/// Session manager is shutting down.
	ManagerShutdown,
	/// The session was stopped by the user.
	UserStopped,
	/// Video packet handler stopped unexpectedly.
	VideoPacketHandlerStopped,
	/// Video encoder stopped unexpectedly.
	VideoEncoderStopped,
	/// Control stream stopped (client gone or timed out).
	ControlStreamStopped,
	/// The screen capture ended (window closed, sharing revoked).
	CaptureStopped,
}

struct SessionManagerInner {
	gpu: GpuContext,
	/// The screen capture every session encodes.
	frames: FrameReceiver,
	video_config: VideoStreamConfig,
	audio_config: AudioStreamConfig,
	control_config: ControlStreamConfig,
	/// Address to bind streams to.
	address: String,
	/// Time in seconds since last ping after which the stream closes.
	stream_timeout: u64,

	session: Option<SessionState>,
	/// Shutdown manager for the current session.
	stop: ShutdownManager<SessionShutdownReason>,
	/// Updates the keys of a running session (`/resume`).
	keys_tx: Option<SessionKeysSender>,
	/// Stream contexts received via RTSP ANNOUNCE, consumed by `start_session`.
	video_stream_context: Option<VideoStreamContext>,
	audio_stream_context: Option<AudioStreamContext>,
	stats_tx: StatsSender,
	stop_watcher: Option<tokio::task::JoinHandle<()>>,
	video_start: Option<StartSignal>,
	audio_start: Option<StartSignal>,

	shutdown: ShutdownManager<ShutdownReason>,
	_trigger_token: async_shutdown::TriggerShutdownToken<ShutdownReason>,
	_delay_token: async_shutdown::DelayShutdownToken<ShutdownReason>,
}

impl SessionManagerInner {
	fn reset_session(&mut self) {
		if let Some(handle) = self.stop_watcher.take() {
			handle.abort();
		}
		self.session = None;
		self.keys_tx = None;
		self.video_stream_context = None;
		self.audio_stream_context = None;
		self.video_start = None;
		self.audio_start = None;
		self.stop = ShutdownManager::new();
	}
}

impl Drop for SessionManagerInner {
	fn drop(&mut self) {
		if let Some(handle) = self.stop_watcher.take() {
			handle.abort();
		}
		if self.session.is_some() {
			let _ = self.stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
		}
	}
}

#[derive(Clone)]
pub struct SessionManager {
	inner: Arc<Mutex<SessionManagerInner>>,
}

impl SessionManager {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frames: FrameReceiver,
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		address: String,
		stream_timeout: u64,
		gpu: GpuContext,
		shutdown: ShutdownManager<ShutdownReason>,
	) -> Result<Self, ()> {
		let trigger_token = shutdown.trigger_shutdown_token(ShutdownReason::SessionManagerShutdown);
		let delay_token = shutdown.delay_shutdown_token().map_err(|e| {
			tracing::error!("Failed to create delay shutdown token: {e:?}");
		})?;

		let inner = SessionManagerInner {
			gpu,
			frames,
			video_config,
			audio_config,
			control_config,
			address,
			stream_timeout,
			session: None,
			stop: ShutdownManager::new(),
			keys_tx: None,
			video_stream_context: None,
			audio_stream_context: None,
			stats_tx: StatsSender::new(256),
			stop_watcher: None,
			video_start: None,
			audio_start: None,
			shutdown,
			_trigger_token: trigger_token,
			_delay_token: delay_token,
		};

		Ok(Self {
			inner: Arc::new(Mutex::new(inner)),
		})
	}

	/// Set the video and audio stream contexts after receiving RTSP ANNOUNCE.
	pub async fn set_stream_context(
		&self,
		video_stream_context: VideoStreamContext,
		audio_stream_context: AudioStreamContext,
	) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;
		match guard.session.as_ref() {
			Some(SessionState::Launched(_)) => {
				tracing::debug!("Stream contexts received via RTSP ANNOUNCE.");
				guard.video_stream_context = Some(video_stream_context);
				guard.audio_stream_context = Some(audio_stream_context);
				Ok(())
			},
			Some(SessionState::Initialized(_)) => {
				tracing::warn!("SetStreamContext rejected: session not yet launched");
				Err(())
			},
			Some(SessionState::Active(active)) => {
				// A client resuming the running session.
				if let Some(mismatch) = active.resume_mismatch(&video_stream_context) {
					tracing::warn!(
						"A client cannot resume the session: the running stream differs from what it asks for: {mismatch}."
					);
					return Err(());
				}
				tracing::info!("Resuming the active session.");
				Ok(())
			},
			None => {
				tracing::warn!("SetStreamContext rejected: no active session");
				Err(())
			},
		}
	}

	/// The current session's context, if there is a session.
	pub async fn get_session_context(&self) -> Result<Option<SessionContext>, ()> {
		let guard = self.inner.lock().await;
		Ok(guard.session.as_ref().map(|s| s.context().clone()))
	}

	/// Initialize a new session; it is launched by `launch_session`.
	pub async fn initialize_session(&self, mut context: SessionContext) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;

		if guard.session.is_some() || guard.keys_tx.is_some() {
			tracing::warn!("A session is already running; rejecting the launch.");
			return Err(());
		}

		let session_keys = match context.keys {
			SessionKeys::Keys(data) => data,
			SessionKeys::Rx(_) => {
				tracing::error!("Session keys already initialized as a watch receiver");
				return Err(());
			},
		};
		let (tx, rx) = watch::channel(session_keys);
		context.keys = SessionKeys::Rx(rx);

		let session = InitializedSession::new(
			guard.video_config.clone(),
			guard.audio_config.clone(),
			guard.control_config.clone(),
			guard.address.clone(),
			context,
			// A new session starts from the current frame, even on a static screen.
			guard.frames.fresh(),
			guard.gpu.clone(),
			guard.stop.clone(),
			guard.stats_tx.clone(),
		)
		.await?;
		guard.session = Some(SessionState::Initialized(session));

		spawn_session_watchdog(&self.inner, &mut guard);
		guard.keys_tx = Some(tx);
		Ok(())
	}

	/// Launch the session. Streams start on RTSP PLAY.
	pub async fn launch_session(&self) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;
		match guard.session.take() {
			Some(SessionState::Initialized(session)) => {
				guard.session = Some(SessionState::Launched(session.launch()));
				tracing::debug!("Session launched, waiting for RTSP ANNOUNCE.");
				Ok(())
			},
			other => {
				guard.session = other;
				tracing::warn!("LaunchSession rejected: no initialized session");
				Err(())
			},
		}
	}

	/// Start the streams (RTSP PLAY).
	pub async fn start_session(&self) -> Result<(), ()> {
		let mut guard = self.inner.lock().await;
		let video_stream_context = guard.video_stream_context.take();
		let audio_stream_context = guard.audio_stream_context.take();
		let launched = match guard.session.take() {
			Some(SessionState::Launched(launched)) => launched,
			Some(SessionState::Active(active)) => {
				// Resume: the streams run already. Reset the frame counters and
				// force an IDR once the client's first video PING arrives.
				active.reset_video_stream();
				guard.session = Some(SessionState::Active(active));
				tracing::info!("Resuming active session.");
				return Ok(());
			},
			other => {
				guard.session = other;
				tracing::warn!("StartSession rejected: session not launched");
				return Err(());
			},
		};

		let (Some(video_stream_context), Some(audio_stream_context)) = (video_stream_context, audio_stream_context)
		else {
			tracing::error!("Stream contexts not set (no RTSP ANNOUNCE)");
			guard.reset_session();
			return Err(());
		};

		println!(
			"Streaming: {} {}x{} at {} fps, {:.1} Mb/s.",
			match video_stream_context.video_format {
				crate::session::stream::video::VideoFormat::H264 => "H.264",
				crate::session::stream::video::VideoFormat::Hevc => "HEVC",
				crate::session::stream::video::VideoFormat::Av1 => "AV1",
			},
			video_stream_context.width,
			video_stream_context.height,
			video_stream_context.fps,
			video_stream_context.bitrate as f64 / 1e6
		);
		let video_config = guard.video_config.clone();
		let stream_timeout = guard.stream_timeout;
		let stop = guard.stop.clone();
		match launched.start(
			video_config,
			stream_timeout,
			video_stream_context,
			audio_stream_context,
			stop,
		) {
			Ok((active, video_start, audio_start)) => {
				guard.session = Some(SessionState::Active(active));
				guard.video_start = Some(video_start);
				guard.audio_start = Some(audio_start);
				Ok(())
			},
			Err(()) => {
				guard.reset_session();
				tracing::error!("Failed to start session streams.");
				Err(())
			},
		}
	}

	/// Stop the session.
	pub async fn stop_session(&self) -> Result<(), ()> {
		let (stop, shutdown) = {
			let mut guard = self.inner.lock().await;
			if guard.session.is_none() {
				return Ok(());
			}
			let stop = guard.stop.clone();
			let shutdown = guard.shutdown.clone();
			guard.reset_session();
			(stop, shutdown)
		};

		let _ = stop.trigger_shutdown(SessionShutdownReason::UserStopped);
		wait_for_session_shutdown(&stop, &shutdown, SESSION_SHUTDOWN_TIMEOUT_SECS).await?;
		println!("Stream stopped.");
		Ok(())
	}

	/// Update the session keys for the active session.
	pub(crate) async fn update_keys(&self, keys: SessionKeyData) -> Result<(), ()> {
		let guard = self.inner.lock().await;

		if guard.stop.is_shutdown_triggered() {
			tracing::warn!("Session is shutting down; rejecting resume key update.");
			return Err(());
		}
		if !matches!(guard.session.as_ref(), Some(SessionState::Active(_))) {
			tracing::warn!("No active streaming session to update keys for.");
			return Err(());
		}
		match &guard.keys_tx {
			Some(keys_tx) => {
				keys_tx.send_replace(keys);
				Ok(())
			},
			None => Err(()),
		}
	}
}

/// Watch the session for unexpected shutdowns, and clean up after any.
fn spawn_session_watchdog(inner: &Arc<Mutex<SessionManagerInner>>, guard: &mut SessionManagerInner) {
	if guard.stop_watcher.is_some() {
		tracing::error!("Session watchdog already running, not spawning another.");
		return;
	}

	let inner = inner.clone();
	let stop = guard.stop.clone();
	let shutdown = guard.shutdown.clone();
	let delay = shutdown.delay_shutdown_token().ok();
	let handle = tokio::spawn(async move {
		tokio::select! {
			reason = stop.wait_shutdown_triggered() => {
				match reason {
					SessionShutdownReason::UserStopped => {},
					SessionShutdownReason::ControlStreamStopped => println!("Stream ended: the client disconnected."),
					SessionShutdownReason::CaptureStopped => {
						tracing::warn!("The shared screen or window is gone.");
						let _ = shutdown.trigger_shutdown(ShutdownReason::CaptureEnded);
					},
					reason => tracing::warn!("Session stopped unexpectedly ({reason:?})."),
				}
			},
			_ = shutdown.wait_shutdown_triggered() => {
				let _ = stop.trigger_shutdown(SessionShutdownReason::ManagerShutdown);
			},
		}

		{
			let mut guard = inner.lock().await;
			drop(guard.stop_watcher.take());
			guard.reset_session();
		}

		let timeout = std::time::Duration::from_secs(SESSION_SHUTDOWN_TIMEOUT_SECS);
		if tokio::time::timeout(timeout, stop.wait_shutdown_complete())
			.await
			.is_err()
		{
			tracing::error!("Session shutdown timed out after {SESSION_SHUTDOWN_TIMEOUT_SECS}s.");
		}
		drop(delay);
	});
	guard.stop_watcher = Some(handle);
}

/// Wait for the session to shut down; trigger a global shutdown if it doesn't.
async fn wait_for_session_shutdown(
	stop: &ShutdownManager<SessionShutdownReason>,
	shutdown: &ShutdownManager<ShutdownReason>,
	timeout_secs: u64,
) -> Result<(), ()> {
	match tokio::time::timeout(
		std::time::Duration::from_secs(timeout_secs),
		stop.wait_shutdown_complete(),
	)
	.await
	{
		Ok(_) => Ok(()),
		Err(_) => {
			tracing::error!("Session shutdown timed out after {timeout_secs}s — shutting down.");
			let _ = shutdown.trigger_shutdown(ShutdownReason::SessionManagerShutdown);
			Err(())
		},
	}
}

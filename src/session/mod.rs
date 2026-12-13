//! A streaming session: one client watching the shared screen.
//!
//! Derived from moonshine (BSD-2-Clause, Copyright (c) 2024 Hans Gaiser).
//! There is no compositor and no application: the frames come from the portal
//! capture that luna opened at startup.

use async_shutdown::ShutdownManager;
use manager::SessionShutdownReason;
use tokio::sync::watch;

use crate::capture::FrameReceiver;
use crate::gpu::GpuContext;
use crate::session::stream::StartSignal;
use crate::session::stream::audio::AudioChannels;
use crate::session::stream::audio::AudioStream;
use crate::session::stream::audio::AudioStreamContext;
use crate::session::stream::control::ControlStream;
use crate::session::stream::control::ControlStreamContext;
use crate::session::stream::control::KeepAlive;
use crate::session::stream::video::StatsSender;
use crate::session::stream::video::VideoStream;
use crate::session::stream::video::VideoStreamContext;
use crate::session::stream::video::VideoStreamHandle;

use self::stream::audio::AudioStreamConfig;
use self::stream::control::ControlStreamConfig;
use self::stream::video::VideoStreamConfig;

pub mod manager;
pub mod stream;

/// Timeout in seconds for the HTTP launch endpoint to wait for the session to launch.
pub(crate) const APP_LAUNCH_HTTP_TIMEOUT_SECS: u64 = 10;

/// Raw session encryption key data.
#[derive(Clone, Debug)]
pub struct SessionKeyData {
	/// AES GCM key used for encoding video / audio / control messages.
	pub remote_input_key: Vec<u8>,

	/// AES GCM initialization vector for video / audio / control messages.
	pub remote_input_key_id: i64,
}

pub(crate) type SessionKeysReceiver = watch::Receiver<SessionKeyData>;
pub(crate) type SessionKeysSender = watch::Sender<SessionKeyData>;

/// Session keys — either raw keys or a watch receiver.
#[derive(Clone, Debug)]
pub enum SessionKeys {
	Keys(SessionKeyData),
	Rx(SessionKeysReceiver),
}

impl SessionKeys {
	pub(crate) fn new(remote_input_key: Vec<u8>, remote_input_key_id: i64) -> Self {
		Self::Keys(SessionKeyData {
			remote_input_key,
			remote_input_key_id,
		})
	}

	pub(crate) fn clone_rx(&self) -> Option<SessionKeysReceiver> {
		match self {
			Self::Rx(rx) => Some(rx.clone()),
			_ => None,
		}
	}
}

/// What the client asked for at launch.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SessionContext {
	/// ID of the application as reported to the client.
	pub application_id: i32,

	/// Resolution the client asked for (width, height).
	pub resolution: (u32, u32),

	/// Refresh rate the client asked for (in Hz).
	pub refresh_rate: u32,

	/// Encryption keys for encoding traffic.
	pub keys: SessionKeys,

	/// Audio channel count (2, 6, or 8).
	pub audio_channels: AudioChannels,

	/// Audio channel mask.
	pub audio_channel_mask: u32,

	/// The client wants the sound to keep playing on the host (Moonlight's
	/// "Play audio on host").
	pub host_audio: bool,

	/// Whether the client asked for HDR (not supported; streamed as SDR).
	pub hdr: bool,
}

/// The session lifecycle:
///
/// 1. `Initialized` — the sockets are bound.
/// 2. `Launched` — the client's `/launch` succeeded; waiting for RTSP.
/// 3. `Active` — streams are running.
enum SessionState {
	Initialized(InitializedSession),
	Launched(LaunchedSession),
	Active(ActiveSession),
}

impl SessionState {
	fn context(&self) -> &SessionContext {
		match self {
			Self::Initialized(session) => &session.context,
			Self::Launched(launched) => &launched.context,
			Self::Active(active) => &active.context,
		}
	}
}

/// Session with its sockets bound, not started.
pub(crate) struct InitializedSession {
	context: SessionContext,
	audio_stream: AudioStream,
	video_stream: VideoStream,
	control_stream: ControlStream,
}

impl InitializedSession {
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn new(
		video_config: VideoStreamConfig,
		audio_config: AudioStreamConfig,
		control_config: ControlStreamConfig,
		address: String,
		context: SessionContext,
		frames: FrameReceiver,
		gpu: GpuContext,
		stop: ShutdownManager<SessionShutdownReason>,
		stats_tx: StatsSender,
	) -> Result<Self, ()> {
		let audio_stream = AudioStream::new(audio_config, address.clone(), stop.clone()).await?;
		let video_stream = VideoStream::new(video_config, address.clone(), frames, gpu, stats_tx).await?;
		let control_stream = ControlStream::new(control_config, address, stop)?;

		Ok(Self {
			context,
			audio_stream,
			video_stream,
			control_stream,
		})
	}

	/// The screen is already being captured, so launching is only a state change.
	pub(crate) fn launch(self) -> LaunchedSession {
		LaunchedSession {
			context: self.context,
			audio_stream: self.audio_stream,
			video_stream: self.video_stream,
			control_stream: self.control_stream,
		}
	}
}

/// Launched; waiting for RTSP negotiation.
pub(crate) struct LaunchedSession {
	context: SessionContext,
	audio_stream: AudioStream,
	video_stream: VideoStream,
	control_stream: ControlStream,
}

impl LaunchedSession {
	pub(crate) fn start(
		self,
		video_config: VideoStreamConfig,
		stream_timeout: u64,
		video_ctx: VideoStreamContext,
		audio_ctx: AudioStreamContext,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<(ActiveSession, StartSignal, StartSignal), ()> {
		let Self {
			context,
			audio_stream,
			video_stream,
			control_stream,
		} = self;

		let keys_rx = context.keys.clone_rx().ok_or_else(|| {
			tracing::error!("Session keys not initialized");
		})?;

		let started_with = (video_ctx.clone(), audio_ctx.clone());

		let audio_start = audio_stream.start(audio_ctx, keys_rx.clone(), context.host_audio);
		let video_handle = video_stream
			.start(video_config, video_ctx, keys_rx, stop)
			.map_err(|()| tracing::error!("Failed to start video stream"))?;
		let video_start = video_handle.start_signal();

		let control_ctx = ControlStreamContext::new(&context);
		control_stream.start(
			stream_timeout,
			control_ctx,
			video_handle.clone(),
			audio_start.clone(),
			KeepAlive::new(),
		);

		Ok((
			ActiveSession {
				context,
				video_handle,
				started_with,
			},
			video_start,
			audio_start,
		))
	}
}

/// Streams are running.
pub(crate) struct ActiveSession {
	context: SessionContext,
	video_handle: VideoStreamHandle,
	/// The stream settings that the running encoder and packetizer use.
	started_with: (VideoStreamContext, AudioStreamContext),
}

impl ActiveSession {
	/// Why a resuming client cannot use the running streams, if it cannot.
	pub(crate) fn resume_mismatch(&self, video: &VideoStreamContext) -> Option<String> {
		let (running, _) = &self.started_with;
		let differences = [
			(running.video_format != video.video_format)
				.then(|| format!("codec {:?} (asked: {:?})", running.video_format, video.video_format)),
			(running.packet_size != video.packet_size)
				.then(|| format!("packet size {} (asked: {})", running.packet_size, video.packet_size)),
			(running.encrypt_video != video.encrypt_video).then(|| {
				format!(
					"video encryption {} (asked: {})",
					running.encrypt_video, video.encrypt_video
				)
			}),
		];
		let differences: Vec<String> = differences.into_iter().flatten().collect();
		(!differences.is_empty()).then(|| differences.join(", "))
	}

	/// Arm a video stream reset (frame counters + forced IDR) for a resuming client.
	pub(crate) fn reset_video_stream(&self) {
		self.video_handle.request_reset();
	}
}

//! The audio stream: the desktop's sound, Opus-encoded, to the client.
//!
//! A session captures the default output through PipeWire ([`capture`]),
//! encodes it with Opus and sends it as RTP with Reed-Solomon parity and
//! optional AES ([`encoder`], from moonshine). When the client asked not to
//! play the sound on the host, the capture first routes the desktop to a
//! virtual sink.
//!
//! When a window is shared, there is no audio: Moonlight still negotiates the
//! stream and pings the port, so the socket is bound and the pings absorbed.
//!
//! Derived from moonshine (BSD-2-Clause, Copyright (c) 2024 Hans Gaiser).

use std::fmt;

use async_shutdown::ShutdownManager;
use serde::{Deserialize, Serialize};
use strum_macros::Display;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::{StartSignal, StartWaiter};

mod capture;
mod encoder;

/// The rate the capture runs at and the encoder expects.
pub(crate) const SAMPLE_RATE: u32 = 48_000;

/// Configuration for the audio stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioStreamConfig {
	/// Port to use for streaming audio data.
	pub port: u16,
	/// Stream the desktop's sound. Off when a window is shared.
	pub enabled: bool,
}

impl Default for AudioStreamConfig {
	fn default() -> Self {
		Self {
			port: 48000,
			enabled: true,
		}
	}
}

/// Number of audio channels requested by the client.
#[derive(Clone, Copy, Debug, Default, Display, PartialEq, Eq, PartialOrd)]
pub enum AudioChannels {
	#[default]
	Stereo = 2,
	Surround51 = 6,
	Surround71 = 8,
}

/// The client asked for a channel count that is not supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChannelError(pub u8);

impl fmt::Display for AudioChannelError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "Unsupported number of channels: {}", self.0)
	}
}

impl std::error::Error for AudioChannelError {}

impl TryFrom<u8> for AudioChannels {
	type Error = AudioChannelError;

	fn try_from(val: u8) -> Result<Self, Self::Error> {
		match val {
			2 => Ok(Self::Stereo),
			6 => Ok(Self::Surround51),
			8 => Ok(Self::Surround71),
			_ => Err(AudioChannelError(val)),
		}
	}
}

impl AudioChannels {
	/// The PipeWire channel positions, in the order the Opus mappings expect.
	pub fn positions(&self) -> &'static [u32] {
		use pipewire::spa::sys::*;
		match self {
			Self::Stereo => &[SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR],
			Self::Surround51 => &[
				SPA_AUDIO_CHANNEL_FL,
				SPA_AUDIO_CHANNEL_FR,
				SPA_AUDIO_CHANNEL_FC,
				SPA_AUDIO_CHANNEL_LFE,
				SPA_AUDIO_CHANNEL_RL,
				SPA_AUDIO_CHANNEL_RR,
			],
			Self::Surround71 => &[
				SPA_AUDIO_CHANNEL_FL,
				SPA_AUDIO_CHANNEL_FR,
				SPA_AUDIO_CHANNEL_FC,
				SPA_AUDIO_CHANNEL_LFE,
				SPA_AUDIO_CHANNEL_RL,
				SPA_AUDIO_CHANNEL_RR,
				SPA_AUDIO_CHANNEL_SL,
				SPA_AUDIO_CHANNEL_SR,
			],
		}
	}

	/// The same positions as PipeWire's `audio.position` property.
	pub fn position_names(&self) -> &'static str {
		match self {
			Self::Stereo => "FL,FR",
			Self::Surround51 => "FL,FR,FC,LFE,RL,RR",
			Self::Surround71 => "FL,FR,FC,LFE,RL,RR,SL,SR",
		}
	}

	/// Parse the channel count a client asked for, falling back to stereo.
	pub fn from_wire_or_stereo(count: u8) -> Self {
		Self::try_from(count).unwrap_or_else(|err| {
			tracing::debug!("{err}, falling back to stereo");
			Self::Stereo
		})
	}
}

/// Opus multistream configuration for a specific channel layout.
#[derive(Clone, Debug)]
pub struct OpusStreamConfig {
	pub channels: AudioChannels,
	pub streams: u8,
	pub coupled_streams: u8,
	pub mapping: [u8; 8],
	pub bitrate: u32,
}

pub(crate) const OPUS_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 96_000,
};

pub(crate) const OPUS_HIGH_STEREO: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Stereo,
	streams: 1,
	coupled_streams: 1,
	mapping: [0, 1, 0, 0, 0, 0, 0, 0],
	bitrate: 512_000,
};

pub(crate) const OPUS_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 4,
	coupled_streams: 2,
	mapping: [0, 1, 4, 5, 2, 3, 0, 0],
	bitrate: 256_000,
};

pub(crate) const OPUS_HIGH_SURROUND51: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround51,
	streams: 6,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 0, 0],
	bitrate: 1_536_000,
};

pub(crate) const OPUS_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 5,
	coupled_streams: 3,
	mapping: [0, 1, 4, 5, 6, 7, 2, 3],
	bitrate: 450_000,
};

pub(crate) const OPUS_HIGH_SURROUND71: OpusStreamConfig = OpusStreamConfig {
	channels: AudioChannels::Surround71,
	streams: 8,
	coupled_streams: 0,
	mapping: [0, 1, 2, 3, 4, 5, 6, 7],
	bitrate: 2_048_000,
};

/// All standard configurations, ordered for RTSP DESCRIBE emission.
pub(crate) const ALL_AUDIO_CONFIGS: [&OpusStreamConfig; 6] = [
	&OPUS_STEREO,
	&OPUS_HIGH_STEREO,
	&OPUS_SURROUND51,
	&OPUS_HIGH_SURROUND51,
	&OPUS_SURROUND71,
	&OPUS_HIGH_SURROUND71,
];

/// Audio configuration negotiated between client and server.
#[derive(Clone, Debug)]
pub struct AudioConfig {
	pub channels: AudioChannels,
	pub channel_mask: u32,
	pub high_quality: bool,
	pub stream_config: OpusStreamConfig,
}

impl Default for AudioConfig {
	fn default() -> Self {
		Self {
			channels: AudioChannels::default(),
			channel_mask: 0x3,
			high_quality: true,
			stream_config: OPUS_HIGH_STEREO,
		}
	}
}

impl AudioConfig {
	/// Select the appropriate OpusStreamConfig based on channel count and quality.
	pub fn from_channels(channels: AudioChannels, channel_mask: u32, high_quality: bool) -> Self {
		let stream_config = match (channels, high_quality) {
			(AudioChannels::Surround51, false) => OPUS_SURROUND51,
			(AudioChannels::Surround51, true) => OPUS_HIGH_SURROUND51,
			(AudioChannels::Surround71, false) => OPUS_SURROUND71,
			(AudioChannels::Surround71, true) => OPUS_HIGH_SURROUND71,
			(_, false) => OPUS_STEREO,
			(_, true) => OPUS_HIGH_STEREO,
		};
		Self {
			channels,
			channel_mask,
			high_quality,
			stream_config,
		}
	}
}

#[derive(Clone, Default)]
pub struct AudioStreamContext {
	/// Duration of each audio packet in milliseconds, typically 20ms for Opus.
	pub packet_duration_ms: u32,
	/// Whether to enable QoS on the audio socket.
	pub qos: bool,
	/// Negotiated audio configuration for the stream.
	pub audio_config: AudioConfig,
	/// Whether the client has enabled audio encryption.
	pub encrypt_audio: bool,
}

impl AudioStreamContext {
	/// The packet duration the encoder uses: Moonlight asks for 5 or 10 ms.
	pub fn frame_duration_ms(&self) -> u32 {
		match self.packet_duration_ms {
			5 | 10 => self.packet_duration_ms,
			other => {
				tracing::warn!("Unsupported audio packet duration of {other} ms; using 5 ms.");
				5
			},
		}
	}
}

/// The audio socket. Binding it early makes a port conflict fail the launch
/// instead of the stream.
pub(crate) struct AudioStream {
	udp_socket: UdpSocket,
	enabled: bool,
	stop: ShutdownManager<SessionShutdownReason>,
}

impl AudioStream {
	pub async fn new(
		config: AudioStreamConfig,
		address: String,
		stop: ShutdownManager<SessionShutdownReason>,
	) -> Result<Self, ()> {
		let udp_socket = UdpSocket::bind((address, config.port))
			.await
			.map_err(|e| tracing::error!("Failed to bind the audio UDP socket on port {}: {e}", config.port))?;
		Ok(Self {
			udp_socket,
			enabled: config.enabled,
			stop,
		})
	}

	/// Start capturing and encoding (or, without audio, absorbing pings).
	/// Packets flow once the returned gate opens; the control stream opens
	/// it. `host_audio`: the client wants the sound to keep playing on the
	/// host.
	pub fn start(self, context: AudioStreamContext, keys_rx: SessionKeysReceiver, host_audio: bool) -> StartSignal {
		let start = StartSignal::new();
		if !self.enabled {
			spawn_ping_sink(self.udp_socket, start.waiter(), self.stop);
			return start;
		}

		tracing::debug!(
			"Audio: {} channels, {} kb/s, {} ms packets, encrypted: {}, host audio: {host_audio}.",
			context.audio_config.channels as u8,
			context.audio_config.stream_config.bitrate / 1000,
			context.frame_duration_ms(),
			context.encrypt_audio,
		);
		if context.qos {
			// DSCP CS7, as moonshine and Sunshine use for audio.
			let _ = self.udp_socket.set_tos_v4(224);
		}

		let (packet_tx, packet_rx) = mpsc::channel::<Vec<u8>>(32);
		spawn_packet_sender(packet_rx, self.udp_socket, start.waiter(), self.stop.clone());
		encoder::spawn(context, host_audio, keys_rx, packet_tx, self.stop, start.waiter());
		start
	}
}

/// Send the encoder's packets to the address the client pings from.
fn spawn_packet_sender(
	mut packet_rx: mpsc::Receiver<Vec<u8>>,
	socket: UdpSocket,
	mut start: StartWaiter,
	stop: ShutdownManager<SessionShutdownReason>,
) {
	tokio::spawn(async move {
		if !start.wait(&stop).await {
			return;
		}
		let _delay_stop = stop.delay_shutdown_token();

		let mut buf = [0u8; 1024];
		let mut client_address = None;
		loop {
			tokio::select! {
				packet = stop.wrap_cancel(packet_rx.recv()) => {
					let Ok(Some(packet)) = packet else { break };
					if let Some(address) = client_address
						&& let Err(e) = socket.send_to(&packet, address).await
					{
						tracing::debug!("Failed to send an audio packet: {e}");
					}
				},
				message = stop.wrap_cancel(socket.recv_from(&mut buf)) => {
					match message {
						Ok(Ok((len, address))) => {
							// "PING", or a 20-byte ping with a payload in newer clients.
							if client_address != Some(address) {
								tracing::debug!("Audio ping from {address} ({len} bytes).");
								client_address = Some(address);
							}
						},
						Ok(Err(e)) => {
							tracing::warn!("Failed to receive on the audio socket: {e}");
							break;
						},
						Err(_) => break,
					}
				},
			}
		}
		tracing::debug!("Audio packet sender stopped.");
	});
}

fn spawn_ping_sink(socket: UdpSocket, mut start: StartWaiter, stop: ShutdownManager<SessionShutdownReason>) {
	tokio::spawn(async move {
		if !start.wait(&stop).await {
			return;
		}
		let mut buf = [0u8; 1024];
		let mut logged = false;
		while let Ok(Ok((_, address))) = stop.wrap_cancel(socket.recv_from(&mut buf)).await {
			if !logged {
				tracing::debug!("Audio ping from {address}; no audio is sent (a window is shared).");
				logged = true;
			}
		}
	});
}

/// Give back the default output if a luna that crashed left its sink as the
/// default. Blocks for at most a few seconds.
pub fn restore_saved_default() {
	capture::restore_saved_default();
}

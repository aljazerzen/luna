//! Opus encoding and the RTP/FEC/AES packets Moonlight expects.
//!
//! Derived from moonshine (BSD-2-Clause, Copyright (c) 2024 Hans Gaiser). The
//! wire format is moonshine's; the packets are built with byte writes instead
//! of struct casts, and the samples come from the PipeWire capture.

use std::time::{Duration, Instant};

use async_shutdown::ShutdownManager;
use fec_rs::ReedSolomon;
use tokio::sync::mpsc;

use super::capture::{AudioCapture, Pop};
use super::{AudioStreamContext, OpusStreamConfig, SAMPLE_RATE};
use crate::crypto::encrypt_cbc;
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartWaiter;

const DATA_SHARDS: usize = 4;
const PARITY_SHARDS: usize = 2;
const RTP_HEADER_SIZE: usize = 12;
const FEC_HEADER_SIZE: usize = 12;
/// RTP payload type of Opus packets.
const OPUS_PAYLOAD_TYPE: u8 = 97;
/// RTP payload type of parity packets.
const FEC_PAYLOAD_TYPE: u8 = 127;
/// moonlight-common-c recovers with OpenFEC's parity matrix for 4+2 shards
/// (`RtpAudioQueue.c`), which isn't what a plain Reed-Solomon builds.
const MOONLIGHT_PARITY_MATRIX: [u8; 8] = [0x77, 0x40, 0x38, 0x0e, 0xc7, 0xa7, 0x0d, 0x6c];

/// Turns Opus packets into RTP packets: encrypted if asked, and with two
/// parity packets after every four.
pub(crate) struct AudioPacketizer {
	fec: ReedSolomon,
	packet_duration_ms: u32,
	sequence_number: u16,
	/// RTP timestamps are in milliseconds: Moonlight's FEC recovery derives a
	/// block's base timestamp from it and the packet duration.
	timestamp_ms: u32,
	/// The payloads of the current FEC block.
	block: Vec<Vec<u8>>,
	block_base_sequence: u16,
	block_base_timestamp: u32,
}

impl AudioPacketizer {
	pub fn new(packet_duration_ms: u32) -> Self {
		let mut fec = ReedSolomon::new(DATA_SHARDS, PARITY_SHARDS).expect("4+2 Reed-Solomon");
		fec.set_parity_matrix(&MOONLIGHT_PARITY_MATRIX)
			.expect("Moonlight's parity matrix fits 4+2 shards");
		Self {
			fec,
			packet_duration_ms,
			sequence_number: 0,
			timestamp_ms: 0,
			block: Vec::with_capacity(DATA_SHARDS),
			block_base_sequence: 0,
			block_base_timestamp: 0,
		}
	}

	/// The packets for one Opus packet: its RTP packet, plus the block's
	/// parity packets when it completes a block. `key` is `(key, key id)` when
	/// the audio is encrypted.
	pub fn packetize(&mut self, opus: &[u8], key: Option<(&[u8], i64)>) -> Result<Vec<Vec<u8>>, String> {
		let sequence = self.sequence_number;
		let payload = match key {
			Some((key, key_id)) => {
				let mut iv = [0u8; 16];
				iv[..4].copy_from_slice(&(key_id as u32).wrapping_add(sequence as u32).to_be_bytes());
				encrypt_cbc(opus, key, &iv)?
			},
			None => opus.to_vec(),
		};

		let timestamp = self.timestamp_ms;
		self.timestamp_ms = timestamp.wrapping_add(self.packet_duration_ms);
		self.sequence_number = sequence.wrapping_add(1);
		if self.block.is_empty() {
			self.block_base_sequence = sequence;
			self.block_base_timestamp = timestamp;
		}

		let mut packet = Vec::with_capacity(RTP_HEADER_SIZE + payload.len());
		write_rtp_header(&mut packet, OPUS_PAYLOAD_TYPE, sequence, timestamp);
		packet.extend_from_slice(&payload);
		let mut packets = vec![packet];

		self.block.push(payload);
		if self.block.len() == DATA_SHARDS {
			packets.extend(self.parity_packets());
			self.block.clear();
		}
		Ok(packets)
	}

	fn parity_packets(&self) -> Vec<Vec<u8>> {
		// Constant bitrate keeps every payload of a block the same size. If
		// one differs anyway, the block goes without parity.
		let size = self.block[0].len();
		if self.block.iter().any(|p| p.len() != size) {
			tracing::debug!("Audio payload sizes differ within a block; sending it without parity.");
			return Vec::new();
		}
		let mut parity = vec![vec![0u8; size]; PARITY_SHARDS];
		if let Err(e) = self.fec.encode_sep(&self.block, &mut parity) {
			tracing::warn!("Audio FEC failed: {e:?}");
			return Vec::new();
		}

		parity
			.iter()
			.enumerate()
			.map(|(index, shard)| {
				let mut packet = Vec::with_capacity(RTP_HEADER_SIZE + FEC_HEADER_SIZE + size);
				// As moonshine: parity packets carry the sequence numbers after
				// the block, and timestamp 0.
				let sequence = self.block_base_sequence.wrapping_add((DATA_SHARDS + index) as u16);
				write_rtp_header(&mut packet, FEC_PAYLOAD_TYPE, sequence, 0);
				packet.push(index as u8);
				packet.push(OPUS_PAYLOAD_TYPE);
				packet.extend_from_slice(&self.block_base_sequence.to_be_bytes());
				packet.extend_from_slice(&self.block_base_timestamp.to_be_bytes());
				packet.extend_from_slice(&0u32.to_be_bytes()); // SSRC
				packet.extend_from_slice(shard);
				packet
			})
			.collect()
	}
}

fn write_rtp_header(out: &mut Vec<u8>, payload_type: u8, sequence: u16, timestamp: u32) {
	out.push(0x80); // Version 2.
	out.push(payload_type);
	out.extend_from_slice(&sequence.to_be_bytes());
	out.extend_from_slice(&timestamp.to_be_bytes());
	out.extend_from_slice(&0u32.to_be_bytes()); // SSRC
}

fn opus_encoder(config: &OpusStreamConfig) -> Result<opus::MSEncoder, opus::Error> {
	let mut encoder = opus::MSEncoder::new(
		SAMPLE_RATE,
		config.streams,
		config.coupled_streams,
		&config.mapping[..config.channels as usize],
		opus::Application::LowDelay,
	)?;
	// Moonlight expects a constant bitrate.
	encoder.set_vbr(false)?;
	encoder.set_bitrate(opus::Bitrate::Bits(config.bitrate as i32))?;
	Ok(encoder)
}

/// Capture, encode and packetize on a thread of its own until the session
/// stops. Audio trouble never stops the session: without a capture, silence
/// is sent.
pub(crate) fn spawn(
	context: AudioStreamContext,
	host_audio: bool,
	keys_rx: SessionKeysReceiver,
	packet_tx: mpsc::Sender<Vec<u8>>,
	stop: ShutdownManager<SessionShutdownReason>,
	start: StartWaiter,
) {
	let result = std::thread::Builder::new()
		.name("audio-encode".into())
		.spawn(move || run(context, host_audio, keys_rx, packet_tx, stop, start));
	if let Err(e) = result {
		tracing::error!("Failed to start the audio thread: {e}");
	}
}

fn run(
	context: AudioStreamContext,
	host_audio: bool,
	keys_rx: SessionKeysReceiver,
	packet_tx: mpsc::Sender<Vec<u8>>,
	stop: ShutdownManager<SessionShutdownReason>,
	mut start: StartWaiter,
) {
	// The session waits for the capture to restore the default output.
	let Ok(_delay_stop) = stop.delay_shutdown_token() else {
		return;
	};

	let config = &context.audio_config.stream_config;
	let channels = config.channels as usize;
	let duration_ms = context.frame_duration_ms();
	let frame_samples = (SAMPLE_RATE * duration_ms / 1000) as usize;
	let frame_duration = Duration::from_millis(duration_ms as u64);

	let mut encoder = match opus_encoder(config) {
		Ok(encoder) => encoder,
		Err(e) => {
			tracing::error!("Failed to create the Opus encoder: {e}; no audio.");
			return;
		},
	};

	// Start capturing right away, so the host is silent from the start and
	// the queue holds sound when the gate opens.
	let capture = match AudioCapture::start(config.channels, frame_samples as u32, host_audio) {
		Ok(capture) => Some(capture),
		Err(e) => {
			tracing::warn!("Couldn't capture the desktop's sound: {e:#}. Streaming silence.");
			None
		},
	};

	let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
		Ok(rt) => rt,
		Err(e) => {
			tracing::error!("Failed to build the audio thread's runtime: {e}");
			return;
		},
	};
	if !rt.block_on(start.wait(&stop)) {
		return;
	}
	if let Some(capture) = &capture {
		// Drop what queued up before the client was ready.
		capture.queue().clear();
	}

	let mut packetizer = AudioPacketizer::new(duration_ms);
	let mut opus = vec![0u8; 4000];
	let silence = vec![0f32; frame_samples * channels];
	let mut frame = vec![0f32; frame_samples * channels];
	// While no sound arrives, silence is sent on this clock.
	let mut silence_deadline: Option<Instant> = None;
	let mut logged_capture_end = false;

	while !stop.is_shutdown_triggered() {
		let pcm: &[f32] = match &capture {
			Some(capture) => {
				let timeout = match silence_deadline {
					Some(deadline) => deadline.saturating_duration_since(Instant::now()),
					// Real sound pauses for two frames before silence fills in.
					None => frame_duration * 2,
				};
				match capture.queue().pop_frame(&mut frame, timeout) {
					Pop::Frame => {
						silence_deadline = None;
						&frame
					},
					Pop::Timeout => {
						silence_deadline = Some(silence_deadline.unwrap_or_else(Instant::now) + frame_duration);
						&silence
					},
					Pop::Closed => {
						if !logged_capture_end {
							tracing::warn!("The audio capture stopped; streaming silence.");
							logged_capture_end = true;
						}
						silence_deadline = Some(pace(silence_deadline, frame_duration));
						&silence
					},
				}
			},
			None => {
				silence_deadline = Some(pace(silence_deadline, frame_duration));
				&silence
			},
		};

		let size = match encoder.encode_float(pcm, &mut opus) {
			Ok(size) => size,
			Err(e) => {
				tracing::warn!("Opus encoding failed: {e}");
				let _ = encoder.reset_state();
				continue;
			},
		};

		let packets = {
			let keys = keys_rx.borrow();
			let key = context
				.encrypt_audio
				.then(|| (keys.remote_input_key.as_slice(), keys.remote_input_key_id));
			packetizer.packetize(&opus[..size], key)
		};
		match packets {
			Ok(packets) => {
				for packet in packets {
					if packet_tx.blocking_send(packet).is_err() {
						tracing::debug!("Audio packet channel closed.");
						return;
					}
				}
			},
			Err(e) => tracing::warn!("Failed to encrypt audio: {e}"),
		}
	}
	tracing::debug!("Audio encoder stopped.");
	// The capture drops here, which restores the host's default output.
}

/// Sleep until the next frame is due on the silence clock; returns the
/// deadline after it.
fn pace(deadline: Option<Instant>, frame_duration: Duration) -> Instant {
	let now = Instant::now();
	let deadline = deadline.unwrap_or(now);
	if deadline > now {
		std::thread::sleep(deadline - now);
	}
	deadline + frame_duration
}

#[cfg(test)]
mod tests {
	use super::*;

	fn sequence(packet: &[u8]) -> u16 {
		u16::from_be_bytes([packet[2], packet[3]])
	}

	fn timestamp(packet: &[u8]) -> u32 {
		u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]])
	}

	#[test]
	fn every_fourth_packet_brings_two_parity_packets() {
		let mut packetizer = AudioPacketizer::new(5);
		let mut all = Vec::new();
		for i in 0..8u8 {
			let packets = packetizer.packetize(&[i; 40], None).unwrap();
			assert_eq!(packets.len(), if i % 4 == 3 { 3 } else { 1 });
			all.extend(packets);
		}
		let data: Vec<_> = all.iter().filter(|p| p[1] == OPUS_PAYLOAD_TYPE).collect();
		let parity: Vec<_> = all.iter().filter(|p| p[1] == FEC_PAYLOAD_TYPE).collect();
		assert_eq!(data.len(), 8);
		assert_eq!(parity.len(), 4);
		for (i, packet) in data.iter().enumerate() {
			assert_eq!(packet[0], 0x80);
			assert_eq!(sequence(packet), i as u16);
			assert_eq!(timestamp(packet), i as u32 * 5);
			assert_eq!(&packet[RTP_HEADER_SIZE..], &[i as u8; 40]);
		}
		// The second block's parity points at its base packet.
		let fec = &parity[2][RTP_HEADER_SIZE..];
		assert_eq!(fec[0], 0);
		assert_eq!(fec[1], OPUS_PAYLOAD_TYPE);
		assert_eq!(u16::from_be_bytes([fec[2], fec[3]]), 4);
		assert_eq!(u32::from_be_bytes([fec[4], fec[5], fec[6], fec[7]]), 20);
		assert_eq!(fec.len(), FEC_HEADER_SIZE + 40);
		assert_eq!(parity[3][RTP_HEADER_SIZE], 1);
	}

	#[test]
	fn parity_recovers_lost_packets() {
		let mut packetizer = AudioPacketizer::new(5);
		let payloads: Vec<Vec<u8>> = (0..4u8).map(|i| (0..64).map(|b| b ^ (i * 37)).collect()).collect();
		let mut packets = Vec::new();
		for payload in &payloads {
			packets.extend(packetizer.packetize(payload, None).unwrap());
		}
		let parity: Vec<Vec<u8>> = packets[4..]
			.iter()
			.map(|p| p[RTP_HEADER_SIZE + FEC_HEADER_SIZE..].to_vec())
			.collect();

		// Lose two data packets; rebuild them from the parity, the way
		// moonlight-common-c does with the same matrix.
		let mut shards: Vec<Option<Vec<u8>>> = vec![
			None,
			Some(payloads[1].clone()),
			None,
			Some(payloads[3].clone()),
			Some(parity[0].clone()),
			Some(parity[1].clone()),
		];
		let mut fec = ReedSolomon::new(DATA_SHARDS, PARITY_SHARDS).unwrap();
		fec.set_parity_matrix(&MOONLIGHT_PARITY_MATRIX).unwrap();
		fec.reconstruct(&mut shards).unwrap();
		assert_eq!(shards[0].as_ref().unwrap(), &payloads[0]);
		assert_eq!(shards[2].as_ref().unwrap(), &payloads[2]);
	}

	#[test]
	fn encryption_uses_the_key_id_plus_sequence_as_iv() {
		let key = [7u8; 16];
		let mut packetizer = AudioPacketizer::new(5);
		packetizer.packetize(&[1; 30], Some((&key, 100))).unwrap();
		let second = packetizer.packetize(&[1; 30], Some((&key, 100))).unwrap();
		let mut iv = [0u8; 16];
		iv[..4].copy_from_slice(&101u32.to_be_bytes());
		let expected = encrypt_cbc(&[1; 30], &key, &iv).unwrap();
		assert_eq!(&second[0][RTP_HEADER_SIZE..], expected.as_slice());
		assert_eq!(expected.len(), 32);
	}

	#[test]
	fn opus_frames_have_a_constant_size() {
		for config in super::super::ALL_AUDIO_CONFIGS {
			let mut encoder = opus_encoder(config).unwrap();
			let channels = config.channels as usize;
			let mut out = vec![0u8; 4000];
			let mut sizes = Vec::new();
			for n in 0..20 {
				let pcm: Vec<f32> = (0..240 * channels)
					.map(|i| ((i + n * 240 * channels) as f32 * 0.01).sin() * if n % 2 == 0 { 0.5 } else { 0.0 })
					.collect();
				sizes.push(encoder.encode_float(&pcm, &mut out).unwrap());
			}
			assert!(sizes.windows(2).all(|w| w[0] == w[1]), "{config:?}: {sizes:?}");
		}
	}
}

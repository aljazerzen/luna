//! Video encoding and streaming pipeline.
//!
//! An OS thread takes captured frames (PipeWire DMA-BUFs from the portal),
//! imports them into pixelforge's Vulkan Video encoder and submits them. A
//! task on the main runtime awaits each encoded frame, packetizes it (FEC,
//! encryption) and hands it to the network sender.
//!
//! Derived from moonshine's pipeline (BSD-2-Clause, Copyright (c) 2024 Hans
//! Gaiser); the compositor frame source is replaced by the portal capture.

mod encoder;
mod scale;
mod shm;

use std::collections::HashMap;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_shutdown::ShutdownManager;
use tokio::sync::{broadcast, mpsc};

use crate::capture::dmabuf_sync;
use crate::capture::pipewire::{FramePayload, Plane};
use crate::capture::{CapturedFrame, FrameReceiver, NegotiatedFormat, RecvError};
use crate::gpu::GpuContext;
use crate::session::SessionKeysReceiver;
use crate::session::manager::SessionShutdownReason;
use crate::session::stream::StartWaiter;

use crate::session::stream::video::packetizer::{FrameType, Packetizer};
use crate::session::stream::video::shard_batch::ShardBatch;
use crate::session::stream::video::{
	FrameStats, RateControlMode, StatsSender, StreamInfo, VideoChromaSampling, VideoDynamicRange, VideoFormat,
	VideoStreamConfig, VideoStreamContext,
};

use encoder::PendingPacket;
use scale::Scaler;
use shm::ShmUploader;

use pixelforge::{
	ChromaFormat, Codec, ColorRange, ColorSpec, DmaBuf, DmaBufImage, DmaBufPlane, EncodeConfig, Encoder,
	EncoderTuningMode, Frame, PixelForgeError, RateControl, RgbFormat, RgbSource, Source, StreamColor, VideoContext,
};

/// Maximum number of frames in flight (submitted to the encoder but not yet
/// taken by the network sender) before we start dropping new captures.
///
/// Dropping *before* encoding keeps the P-frame chain valid; it bounds the
/// latency the pipeline adds to about three frames.
pub(super) const MAX_FRAMES_IN_FLIGHT: usize = 3;

/// Whether an invalidation request for the lost display orders `first..=last`
/// repeats the last one answered, `answered = (its first lost display order,
/// the display order of the frame answering it)`.
fn covered_by(answered: Option<(u64, u64)>, first: u64, last: u64) -> bool {
	answered.is_some_and(|(answered_first, answer)| first >= answered_first && last < answer)
}

pub(crate) struct VideoPipeline {}

/// A single frame's latency breakdown for periodic summary reporting.
struct LatencySample {
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	submit: std::time::Duration,
	encode_wait: std::time::Duration,
	packetize: std::time::Duration,
	send: std::time::Duration,
	total: std::time::Duration,
	encoded_bytes: usize,
	is_key_frame: bool,
}

/// Log a summary of latency statistics over a batch of samples.
fn log_latency_summary(samples: &[LatencySample], elapsed: std::time::Duration) {
	let n = samples.len();
	if n == 0 {
		return;
	}
	let elapsed_s = elapsed.as_secs_f64().max(f64::EPSILON);
	let bytes_total: usize = samples.iter().map(|s| s.encoded_bytes).sum();
	let keyframes = samples.iter().filter(|s| s.is_key_frame).count();
	let sorted = |f: &dyn Fn(&LatencySample) -> std::time::Duration| {
		let mut v: Vec<u64> = samples.iter().map(|s| f(s).as_micros() as u64).collect();
		v.sort_unstable();
		v
	};
	let totals = sorted(&|s| s.total);
	let channel = sorted(&|s| s.channel_wait);
	let imports = sorted(&|s| s.import);
	let submits = sorted(&|s| s.submit);
	let encode_waits = sorted(&|s| s.encode_wait);
	let packetizes = sorted(&|s| s.packetize);
	let sends = sorted(&|s| s.send);
	let p50 = |v: &[u64]| v[v.len() / 2];
	let p95 = |v: &[u64]| v[(v.len() as f64 * 0.95) as usize];

	tracing::debug!(
		frames = n,
		fps = (n as f64 / elapsed_s).round() as u32,
		bitrate_kbps = ((bytes_total * 8) as f64 / elapsed_s / 1000.0).round() as u64,
		keyframes,
		total_p50_us = p50(&totals),
		total_p95_us = p95(&totals),
		channel_p50_us = p50(&channel),
		import_p50_us = p50(&imports),
		submit_p50_us = p50(&submits),
		encode_wait_p50_us = p50(&encode_waits),
		encode_wait_p95_us = p95(&encode_waits),
		packetize_p50_us = p50(&packetizes),
		send_p50_us = p50(&sends),
		"Frame latency summary (μs)"
	);
}

/// Per-submitted-frame context handed to the packet consumer, in submission
/// order, together with the frame's [`PendingPacket`].
struct FrameContext {
	/// When the source frame was captured.
	created_at: std::time::Instant,
	channel_wait: std::time::Duration,
	import: std::time::Duration,
	submit: std::time::Duration,
	/// When the submit call returned.
	submitted_at: std::time::Instant,
	/// The source frame, held until it is encoded when its buffer couldn't be
	/// handed back with a release fence.
	_hold: Option<Arc<CapturedFrame>>,
}

/// Message from the encoding thread to the packet consumer, in submission order.
enum ConsumerMessage {
	Frame(FrameContext, PendingPacket),
	/// Reset the RTP/frame counters (client reconnect/resume). Carries the
	/// reset's epoch, which tags later packet batches so stale ones are dropped.
	ResetCounters(u32),
}

/// Decrements the in-flight frame counter when dropped.
struct InFlightGuard(Arc<AtomicUsize>);

impl Drop for InFlightGuard {
	fn drop(&mut self) {
		self.0.fetch_sub(1, Ordering::Relaxed);
	}
}

/// A packetized frame on its way to the network sender. It holds its frame's
/// in-flight slot until the sender takes it.
pub(super) struct PacketBatch {
	epoch: u32,
	shards: ShardBatch,
	in_flight: InFlightGuard,
}

impl PacketBatch {
	/// Release the frame's in-flight slot and return the reset epoch the frame
	/// was packetized in and its shards.
	pub(super) fn into_parts(self) -> (u32, ShardBatch) {
		drop(self.in_flight);
		(self.epoch, self.shards)
	}

	#[cfg(test)]
	pub(super) fn holding_slot(in_flight: &Arc<AtomicUsize>) -> Self {
		in_flight.fetch_add(1, Ordering::Relaxed);
		Self {
			epoch: 0,
			shards: ShardBatch::empty(),
			in_flight: InFlightGuard(in_flight.clone()),
		}
	}
}

/// Packet consumer: awaits each submitted frame's packet, packetizes it and
/// sends it to the network sender.
#[allow(clippy::too_many_arguments)]
async fn run_packet_consumer(
	mut ctx_rx: mpsc::Receiver<ConsumerMessage>,
	packet_tx: mpsc::Sender<PacketBatch>,
	stats_tx: StatsSender,
	in_flight: Arc<AtomicUsize>,
	idr_tx: broadcast::Sender<()>,
	mut packetizer: Packetizer,
	ctx: VideoStreamContext,
	config: VideoStreamConfig,
) {
	let mut frame_number = 0u32;
	let mut sequence_number = 0u32;
	let mut reset_epoch = 0u32;
	let mut latency_samples: Vec<LatencySample> = Vec::with_capacity(512);
	let mut last_summary_time = std::time::Instant::now();
	let frame_interval_us = 1_000_000 / ctx.fps.max(1) as u128;
	let mut epoch = None;
	let mut next_rtp_ticks = 0u64;
	let shape = crate::session::stream::video::level::StreamShape {
		width: ctx.width & !1,
		height: ctx.height & !1,
		fps: ctx.fps,
		bitrate: ctx.bitrate as u64,
	};
	// Debugging: LUNA_DUMP=<file> writes the encoded stream there.
	let mut dump = std::env::var_os("LUNA_DUMP").and_then(|path| {
		std::fs::File::create(&path)
			.inspect_err(|e| tracing::warn!("LUNA_DUMP: {e}"))
			.ok()
	});

	while let Some(msg) = ctx_rx.recv().await {
		let (frame_context, future) = match msg {
			ConsumerMessage::ResetCounters(epoch) => {
				frame_number = 0;
				sequence_number = 0;
				reset_epoch = epoch;
				continue;
			},
			ConsumerMessage::Frame(frame_context, future) => (frame_context, future),
		};

		let in_flight_slot = InFlightGuard(in_flight.clone());

		let mut packet = match future.resolve().await {
			Ok(packet) => packet,
			Err(e) => {
				if let PixelForgeError::BufferOverflow { written, capacity } = &e {
					tracing::warn!(
						written,
						capacity,
						"Encoded frame overflowed bitstream buffer; requesting IDR"
					);
					let _ = idr_tx.send(());
				} else {
					tracing::warn!("Failed to read back encoded frame: {e}");
				}
				continue;
			},
		};
		let t_packet_ready = std::time::Instant::now();
		let encode_wait_dur = t_packet_ready.saturating_duration_since(frame_context.submitted_at);
		let gpu_encode = packet.gpu_time;
		let bitstream_ready = Some(packet.wall_latency);
		// Key frames carry the parameter sets; correct the level they claim.
		if packet.key_frame {
			crate::session::stream::video::level::fix_level(&mut packet.data, ctx.video_format, shape);
		}
		let encoded_bytes = packet.data.len();
		let is_key_frame = packet.key_frame;
		if let Some(file) = &mut dump {
			use std::io::Write;
			let _ = file.write_all(&packet.data);
		}

		// Clients take the RTP timestamp (90 kHz) as the frame's presentation time.
		let epoch = *epoch.get_or_insert(frame_context.created_at);
		let since_epoch = frame_context.created_at.saturating_duration_since(epoch);
		let rtp_ticks = ((since_epoch.as_micros() * 90_000 / 1_000_000) as u64).max(next_rtp_ticks);
		next_rtp_ticks = rtp_ticks + 1;
		let rtp_timestamp = rtp_ticks as u32;
		frame_number += 1;

		let t_start = std::time::Instant::now();
		let processing_latency = t_start.saturating_duration_since(frame_context.created_at);
		let latency_100us = (processing_latency.as_micros() / 100).min(u16::MAX as u128) as u16;

		let frame_type = if is_key_frame {
			FrameType::Key
		} else if packet.recovery_frame {
			FrameType::Recovery
		} else {
			FrameType::Predicted
		};
		let shards = match packetizer.packetize(
			&packet.data,
			frame_type,
			ctx.packet_size,
			ctx.minimum_fec_packets,
			config.fec_percentage,
			frame_number,
			&mut sequence_number,
			rtp_timestamp,
			latency_100us,
		) {
			Ok(shards) => shards,
			Err(()) => {
				tracing::warn!("Failed to packetize encoded frame");
				continue;
			},
		};

		let t_packetized = std::time::Instant::now();
		let batch = PacketBatch {
			epoch: reset_epoch,
			shards,
			in_flight: in_flight_slot,
		};
		if packet_tx.send(batch).await.is_err() {
			tracing::debug!("Couldn't send packet batch, video packet channel closed.");
			break;
		}
		let t_sent = std::time::Instant::now();

		let packetize_dur = t_packetized - t_start;
		let send_dur = t_sent - t_packetized;
		let total = t_sent.saturating_duration_since(frame_context.created_at);

		if config.log_frame_spikes && total.as_micros() > frame_interval_us {
			tracing::warn!(
				total_us = total.as_micros() as u64,
				encode_wait_us = encode_wait_dur.as_micros() as u64,
				encoded_bytes,
				is_key_frame,
				"SPIKE: frame latency exceeds {}us",
				frame_interval_us
			);
		}

		latency_samples.push(LatencySample {
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			submit: frame_context.submit,
			encode_wait: encode_wait_dur,
			packetize: packetize_dur,
			send: send_dur,
			total,
			encoded_bytes,
			is_key_frame,
		});

		stats_tx.frame(FrameStats {
			frame_number,
			captured_at: std::time::SystemTime::now() - frame_context.created_at.elapsed(),
			channel_wait: frame_context.channel_wait,
			import: frame_context.import,
			submit: frame_context.submit,
			encode_wait: encode_wait_dur,
			gpu_encode,
			bitstream_ready,
			packetize: packetize_dur,
			send: send_dur,
			total,
			encoded_bytes,
			is_key_frame,
		});

		if last_summary_time.elapsed() >= std::time::Duration::from_secs(5) && !latency_samples.is_empty() {
			log_latency_summary(&latency_samples, last_summary_time.elapsed());
			latency_samples.clear();
			last_summary_time = std::time::Instant::now();
		}
	}
}

impl VideoPipeline {
	#[allow(clippy::too_many_arguments)]
	pub fn new(
		frames: FrameReceiver,
		gpu: GpuContext,
		config: VideoStreamConfig,
		context: VideoStreamContext,
		keys_rx: SessionKeysReceiver,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		reset_request_rx: broadcast::Receiver<u32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		start: StartWaiter,
		stats_tx: StatsSender,
	) -> Result<Self, ()> {
		tracing::debug!("Initializing video pipeline.");

		let inner = VideoPipelineInner {
			gpu,
			config,
			context,
			keys_rx,
		};
		let runtime = tokio::runtime::Handle::current();

		std::thread::Builder::new()
			.name("video-pipeline".to_string())
			.spawn(move || {
				inner.run(
					runtime,
					frames,
					packet_tx,
					idr_tx,
					idr_frame_request_rx,
					invalidate_request_rx,
					reset_request_rx,
					stop_session_manager,
					start,
					stats_tx,
				);
			})
			.map_err(|e| tracing::error!("Failed to start video pipeline thread: {e}"))?;

		Ok(Self {})
	}
}

/// Tells statistics readers the stream ended when dropped.
struct StreamStoppedOnDrop(StatsSender);

impl Drop for StreamStoppedOnDrop {
	fn drop(&mut self) {
		self.0.stopped();
	}
}

/// The encoder for the captured frames, at the size the client asked for.
///
/// A frame of that size is encoded straight from its DMA-BUF (zero-copy);
/// any other size goes through the [`Scaler`] first. Shared-memory frames are
/// uploaded, then encoded or scaled the same way.
struct CaptureEncoder {
	video: VideoContext,
	codec: Codec,
	config: VideoStreamConfig,
	ctx: VideoStreamContext,
	encoder: Option<Encoder>,
	/// The encoder's size: the client's, made even for 4:2:0.
	width: u32,
	height: u32,
	/// The capture format the cached imports belong to.
	format: Option<NegotiatedFormat>,
	/// Direct imports of the current format's PipeWire buffers, by buffer.
	imports: HashMap<usize, DmaBufImage>,
	/// Whether the release fence can go back on the DMA-BUF. If not, frames
	/// are held until the encoder has read them.
	import_fences: bool,
	logged_mode: Option<&'static str>,
	/// Staging for shared-memory frames, at the source's size.
	shm: Option<(ShmUploader, (u32, u32))>,
	scaler: Option<Scaler>,
}

/// The encoder's source format. Captures come as BGRx/BGRA (the formats
/// luna offers); the scaler writes the same.
const ENCODER_RGB: RgbFormat = RgbFormat::BGRx;

fn encode_error(e: PixelForgeError) -> String {
	match e {
		PixelForgeError::DeviceLost => "the GPU was lost".to_string(),
		e => format!("Failed to encode frame: {e}"),
	}
}

/// What submitting a frame did.
struct Submitted {
	future: pixelforge::EncodeFuture,
	import: std::time::Duration,
	/// The encoder was made for this frame, so it is a key frame and the
	/// encoder's display order starts here.
	new_encoder: bool,
	/// The buffer has no release fence: keep the frame until it is encoded.
	hold: bool,
}

impl CaptureEncoder {
	fn new(video: VideoContext, codec: Codec, config: VideoStreamConfig, ctx: VideoStreamContext) -> Self {
		// 4:2:0 needs even dimensions.
		let (width, height) = ((ctx.width & !1).max(2), (ctx.height & !1).max(2));
		Self {
			video,
			codec,
			config,
			ctx,
			encoder: None,
			width,
			height,
			format: None,
			imports: HashMap::new(),
			import_fences: true,
			logged_mode: None,
			shm: None,
			scaler: None,
		}
	}

	fn encoder_config(&self) -> EncodeConfig {
		let ctx = &self.ctx;
		let range = if ctx.full_range {
			ColorRange::Full
		} else {
			ColorRange::Limited
		};
		let (width, height) = (self.width, self.height);
		match self.codec {
			Codec::H264 => EncodeConfig::h264(width, height),
			Codec::H265 => EncodeConfig::h265(width, height),
			Codec::AV1 => EncodeConfig::av1(width, height),
		}
		.with_encoder_tuning_mode(EncoderTuningMode::LowLatency)
		.with_chroma_format(ChromaFormat::Yuv420)
		.with_bit_depth(pixelforge::BitDepth::Eight)
		.with_source(Source::Rgb(RgbSource::new(ENCODER_RGB, ColorSpec::Srgb)))
		.with_color(StreamColor::Sdr { range })
		.with_rate_control(match self.config.rate_control {
			RateControlMode::Cbr => RateControl::Cbr {
				bitrate: ctx.bitrate as u32,
			},
			RateControlMode::Vbr => RateControl::Vbr {
				target: ctx.bitrate as u32,
				max: ctx.bitrate as u32,
			},
		})
		.with_frame_rate(ctx.fps, 1)
		.with_gop_size(0) // Infinite GOP; IDR frames are requested.
		.with_max_reference_frames(ctx.max_reference_frames)
		.with_active_reference_frames(1)
		.with_virtual_buffer_size_ms(1000 / ctx.fps.max(1))
		.with_initial_virtual_buffer_size_ms(0)
	}

	/// Make the encoder on the first frame.
	fn ensure_encoder(&mut self, stats_tx: &StatsSender) -> Result<bool, String> {
		if self.encoder.is_some() {
			return Ok(false);
		}
		let encoder = Encoder::new(self.video.clone(), self.encoder_config()).map_err(|e| {
			format!(
				"Failed to create {:?} encoder {}x{}: {e}",
				self.codec, self.width, self.height
			)
		})?;
		tracing::info!(
			"Created {:?} encoder {}x{} at {} kb/s (conversion {:?}).",
			self.codec,
			self.width,
			self.height,
			self.ctx.bitrate / 1000,
			encoder.conversion()
		);
		stats_tx.started(StreamInfo {
			width: self.width,
			height: self.height,
			..StreamInfo::from(&self.ctx)
		});
		self.encoder = Some(encoder);
		Ok(true)
	}

	/// Whether a source of this size is encoded as it is (pixelforge takes a
	/// source up to a pixel larger, for the even rounding).
	fn fits(&self, width: u32, height: u32) -> bool {
		(self.width..=self.width + 1).contains(&width) && (self.height..=self.height + 1).contains(&height)
	}

	fn log_mode(&mut self, mode: &'static str, format: &NegotiatedFormat) {
		if self.logged_mode != Some(mode) {
			self.logged_mode = Some(mode);
			tracing::info!(
				"Encoding the {}x{} capture into {}x{}: {mode}.",
				format.width,
				format.height,
				self.width,
				self.height
			);
		}
	}

	fn submit(&mut self, frame: &CapturedFrame, stats_tx: &StatsSender) -> Result<Submitted, String> {
		let new_encoder = self.ensure_encoder(stats_tx)?;
		let format = frame.format;
		if self.format.is_some_and(|f| f.generation != format.generation) {
			tracing::info!("The capture is now {}x{}.", format.width, format.height);
		}
		if self.format.map(|f| f.generation) != Some(format.generation) {
			// The PipeWire buffers were renegotiated.
			self.imports.clear();
			if let Some(scaler) = &mut self.scaler {
				scaler.forget_inputs();
			}
			self.format = Some(format);
		}

		let t0 = std::time::Instant::now();
		let (future, hold) = match &frame.payload {
			FramePayload::DmaBuf { buffer_key, fd, planes } if self.fits(format.width, format.height) => {
				self.log_mode("zero-copy", &format);
				self.submit_dmabuf(format, *buffer_key, fd, planes)?
			},
			FramePayload::DmaBuf { buffer_key, fd, planes } => {
				self.log_mode("scaled", &format);
				(self.submit_scaled_dmabuf(format, *buffer_key, fd, planes)?, false)
			},
			FramePayload::Shm { data, stride } => {
				self.log_mode("shared memory", &format);
				(self.submit_shm(format, data, *stride)?, false)
			},
		};
		Ok(Submitted {
			future,
			import: t0.elapsed(),
			new_encoder,
			hold,
		})
	}

	fn submit_dmabuf(
		&mut self,
		format: NegotiatedFormat,
		buffer_key: usize,
		fd: &OwnedFd,
		planes: &[Plane],
	) -> Result<(pixelforge::EncodeFuture, bool), String> {
		let encoder = self.encoder.as_mut().expect("made by ensure_encoder");

		if !self.imports.contains_key(&buffer_key) {
			if std::env::var_os("LUNA_TEST_IMPORT_FAILURE").is_some() {
				return Err("LUNA_TEST_IMPORT_FAILURE: import failed".into());
			}
			let buffer = DmaBuf {
				fd: fd.try_clone().map_err(|e| format!("dup: {e}"))?,
				width: format.width,
				height: format.height,
				format: format.drm_fourcc,
				modifier: format.modifier,
				planes: planes
					.iter()
					.map(|p| DmaBufPlane {
						offset: p.offset,
						stride: p.stride,
					})
					.collect(),
			};
			let image = encoder.import(&buffer).map_err(|e| {
				format!(
					"Failed to import a {}x{} DMA-BUF (modifier {:#x}): {e}",
					format.width, format.height, format.modifier
				)
			})?;
			if self.imports.is_empty() {
				tracing::debug!("Capture import: zero-copy = {}", image.is_zero_copy());
			}
			self.imports.insert(buffer_key, image);
		}
		let image = &self.imports[&buffer_key];

		let mut submit = Frame::external(image);
		if self.import_fences {
			submit = submit.signal_sync_file();
		}
		if let Ok(fence) = dmabuf_sync::export_read_fence(fd.as_fd()) {
			submit = submit.wait_sync_file(fence);
		}
		let mut future = encoder.submit(submit).map_err(encode_error)?;

		// Let the producer's next write into this buffer wait for our read on
		// the GPU. Without that, hold the frame (and its buffer) until the
		// frame is encoded.
		let fenced = self.import_fences
			&& match future.take_release_sync_file() {
				Some(fence) => match dmabuf_sync::import_read_fence(fd.as_fd(), fence) {
					Ok(()) => true,
					Err(e) => {
						tracing::warn!("DMA_BUF_IOCTL_IMPORT_SYNC_FILE failed ({e}); holding buffers until encoded.");
						self.import_fences = false;
						false
					},
				},
				None => true, // Already signalled.
			};
		Ok((future, !fenced))
	}

	fn submit_scaled_dmabuf(
		&mut self,
		format: NegotiatedFormat,
		buffer_key: usize,
		fd: &OwnedFd,
		planes: &[Plane],
	) -> Result<pixelforge::EncodeFuture, String> {
		// The scaler reads the buffer right away: wait for the producer's write.
		if let Ok(fence) = dmabuf_sync::export_read_fence(fd.as_fd()) {
			dmabuf_sync::wait(fence.as_fd(), std::time::Duration::from_millis(100))?;
		}
		let vk_format = pixelforge::encoder::external::vk_format_of(format.drm_fourcc)
			.ok_or_else(|| format!("unsupported capture format {:#x}", format.drm_fourcc))?;
		let swap_rb = ENCODER_RGB.vk_format() == ash::vk::Format::B8G8R8A8_UNORM;
		let scaler = match &mut self.scaler {
			Some(scaler) => scaler,
			scaler @ None => scaler.insert(Scaler::new(
				&self.video,
				self.width,
				self.height,
				ENCODER_RGB.vk_format(),
			)?),
		};
		let (source, scaled) = scaler.scale(
			scale::Input::DmaBuf {
				key: buffer_key,
				fd: fd.as_fd(),
				planes,
				modifier: format.modifier,
				format: vk_format,
				width: format.width,
				height: format.height,
			},
			swap_rb,
		)?;
		let waits = [scaled];
		let encoder = self.encoder.as_mut().expect("made by ensure_encoder");
		encoder.submit(Frame::image(source).wait(&waits)).map_err(encode_error)
	}

	fn submit_shm(
		&mut self,
		format: NegotiatedFormat,
		data: &[u8],
		stride: usize,
	) -> Result<pixelforge::EncodeFuture, String> {
		let size = (format.width, format.height);
		if self.shm.as_ref().is_none_or(|(_, s)| *s != size) {
			// The scaler may hold views of the old upload images.
			if let Some(scaler) = &mut self.scaler {
				scaler.forget_inputs();
			}
			self.shm = None;
			self.shm = Some((ShmUploader::new(&self.video, size.0, size.1, ENCODER_RGB)?, size));
		}
		let fits = self.fits(size.0, size.1);
		let swap_rb = ENCODER_RGB.vk_format() == ash::vk::Format::B8G8R8A8_UNORM;
		let (uploader, _) = self.shm.as_mut().expect("made above");
		let (uploaded, copied) = uploader.upload(data, stride)?;
		if fits {
			let waits = [copied];
			let encoder = self.encoder.as_mut().expect("made by ensure_encoder");
			return encoder
				.submit(Frame::image(uploaded).wait(&waits))
				.map_err(encode_error);
		}
		let image = uploaded.image();
		let scaler = match &mut self.scaler {
			Some(scaler) => scaler,
			scaler @ None => scaler.insert(Scaler::new(
				&self.video,
				self.width,
				self.height,
				ENCODER_RGB.vk_format(),
			)?),
		};
		let (source, scaled) = scaler.scale(
			scale::Input::Device {
				image,
				format: ENCODER_RGB.vk_format(),
				width: size.0,
				height: size.1,
				ready: copied,
			},
			swap_rb,
		)?;
		let waits = [scaled];
		let encoder = self.encoder.as_mut().expect("made by ensure_encoder");
		encoder.submit(Frame::image(source).wait(&waits)).map_err(encode_error)
	}

	fn request_idr(&mut self) {
		if let Some(encoder) = self.encoder.as_mut() {
			encoder.request_idr();
		}
	}

	fn invalidate_reference_frames(&mut self, first_lost_display_order: u64) -> bool {
		match self.encoder.as_mut() {
			Some(encoder) => encoder.invalidate_reference_frames(first_lost_display_order),
			None => false,
		}
	}

	fn flush(&mut self) {
		if let Some(encoder) = self.encoder.as_mut()
			&& let Err(e) = encoder.flush()
		{
			tracing::warn!("Failed to flush encoder: {e}");
		}
	}
}

impl Drop for CaptureEncoder {
	fn drop(&mut self) {
		// Everything the encoder reads goes before the encoder.
		self.imports.clear();
		self.scaler = None;
		self.shm = None;
	}
}

struct VideoPipelineInner {
	gpu: GpuContext,
	config: VideoStreamConfig,
	context: VideoStreamContext,
	keys_rx: SessionKeysReceiver,
}

impl VideoPipelineInner {
	#[allow(clippy::too_many_arguments)]
	fn run(
		self,
		runtime: tokio::runtime::Handle,
		frames: FrameReceiver,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		idr_frame_request_rx: broadcast::Receiver<()>,
		invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		reset_request_rx: broadcast::Receiver<u32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		mut start: StartWaiter,
		stats_tx: StatsSender,
	) {
		tracing::debug!("Starting video pipeline.");

		let _session_stop_token =
			stop_session_manager.trigger_shutdown_token(SessionShutdownReason::VideoEncoderStopped);
		let _delay_stop = stop_session_manager.delay_shutdown_token();

		let rt = tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.build()
			.expect("Failed to build tokio runtime for video pipeline");
		if !rt.block_on(start.wait(&stop_session_manager)) {
			tracing::debug!("Video pipeline stopped before start signal.");
			return;
		}

		let codec = match self.context.video_format {
			VideoFormat::H264 => Codec::H264,
			VideoFormat::Hevc => Codec::H265,
			VideoFormat::Av1 => Codec::AV1,
		};
		if self.context.dynamic_range == VideoDynamicRange::Hdr
			|| self.context.chroma_sampling_type == VideoChromaSampling::Yuv444
		{
			tracing::warn!("The client asked for HDR or YUV 4:4:4; luna streams 8-bit 4:2:0 SDR.");
		}
		let video = match self.gpu.video_context() {
			Ok(video) => video,
			Err(e) => {
				tracing::error!("Failed to create video context: {e}");
				return;
			},
		};
		let encoder = CaptureEncoder::new(video, codec, self.config.clone(), self.context.clone());

		let _stopped = StreamStoppedOnDrop(stats_tx.clone());

		if let Err(e) = self.run_encoding_loop(
			runtime,
			frames,
			encoder,
			packet_tx,
			idr_tx,
			idr_frame_request_rx,
			invalidate_request_rx,
			reset_request_rx,
			stop_session_manager,
			stats_tx,
		) {
			tracing::error!("Video encoding loop failed: {e}");
		}

		tracing::debug!("Video pipeline stopped.");
	}

	#[allow(clippy::too_many_arguments)]
	fn run_encoding_loop(
		&self,
		runtime: tokio::runtime::Handle,
		mut frames: FrameReceiver,
		mut encoder: CaptureEncoder,
		packet_tx: mpsc::Sender<PacketBatch>,
		idr_tx: broadcast::Sender<()>,
		mut idr_frame_request_rx: broadcast::Receiver<()>,
		mut invalidate_request_rx: broadcast::Receiver<(u32, u32)>,
		mut reset_request_rx: broadcast::Receiver<u32>,
		stop_session_manager: ShutdownManager<SessionShutdownReason>,
		stats_tx: StatsSender,
	) -> Result<(), String> {
		let ctx = &self.context;

		let mut packetizer = Packetizer::new(ctx.encrypt_video, self.keys_rx.clone());
		packetizer.warm_up(self.config.fec_percentage, ctx.minimum_fec_packets);

		let in_flight = Arc::new(AtomicUsize::new(0));
		let (frame_ctx_tx, frame_ctx_rx) = mpsc::channel::<ConsumerMessage>(MAX_FRAMES_IN_FLIGHT + 2);
		let send_queue = packet_tx.downgrade();
		let consumer = runtime.spawn(run_packet_consumer(
			frame_ctx_rx,
			packet_tx,
			stats_tx.clone(),
			in_flight.clone(),
			idr_tx.clone(),
			packetizer,
			self.context.clone(),
			self.config.clone(),
		));

		let mut last_drop_warn: Option<std::time::Instant> = None;
		// The first frame may have been captured long before the stream (a
		// static screen); count its latency from the stream's start.
		let stream_start = std::time::Instant::now();
		let frame_interval = std::time::Duration::from_secs_f64(1.0 / ctx.fps.max(1) as f64);
		let mut last_frame_time = std::time::Instant::now();

		// The last frame submitted. Its buffer stays ours, so a key frame or a
		// recovery frame can be encoded again from it on a static screen (the
		// encoder reads DMA-BUFs directly, so it keeps no copy to repeat).
		let mut last_frame: Option<Arc<CapturedFrame>> = None;

		// Reference frame invalidation maps the client's frame indices to the
		// encoder's display order. The consumer numbers sent frames from 1 per
		// epoch; the encoder's display order counts frames submitted to it.
		//     display_order = frame_number_base + (client_frame_index - 1) - encoder_base
		let mut submitted_count: u64 = 0;
		let mut frame_number_base: u64 = 0;
		// `submitted_count` when the current encoder was made.
		let mut encoder_base: u64 = 0;
		let mut last_invalidation: Option<(u64, u64)> = None;
		let mut pending_recovery = false;
		// DMA-BUF frames that failed in a row. A few mean the buffers can't be
		// imported here (another GPU), so the capture falls back to shared
		// memory.
		let mut dmabuf_failures = 0u32;
		let mut fell_back = false;

		while !stop_session_manager.is_shutdown_triggered() {
			let mut pending_idr = false;

			// Stream-reset requests (client reconnect/resume).
			let mut pending_reset = None;
			loop {
				match reset_request_rx.try_recv() {
					Ok(epoch) => pending_reset = Some(epoch),
					Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
					Err(broadcast::error::TryRecvError::Closed | broadcast::error::TryRecvError::Empty) => break,
				}
			}
			if let Some(epoch) = pending_reset {
				tracing::info!("Resetting video frame counter for resumed client and forcing IDR.");
				let _ = frame_ctx_tx.blocking_send(ConsumerMessage::ResetCounters(epoch));
				frame_number_base = submitted_count;
				last_invalidation = None;
				pending_recovery = false;
				encoder.request_idr();
				pending_idr = true;
			}

			// IDR requests.
			while let Ok(()) | Err(broadcast::error::TryRecvError::Lagged(_)) = idr_frame_request_rx.try_recv() {
				tracing::debug!("IDR frame requested");
				encoder.request_idr();
				pending_idr = true;
			}

			// Reference frame invalidation requests.
			loop {
				match invalidate_request_rx.try_recv() {
					Ok((first, last)) => {
						let first_index = frame_number_base + (first.max(1) as u64 - 1);
						let last_index = frame_number_base + (last.max(1) as u64 - 1);
						if covered_by(last_invalidation, first_index, last_index) {
							continue;
						}
						// Frames from before the current encoder can't be invalidated
						// in it: send a key frame.
						let recovered = first_index >= encoder_base
							&& encoder.invalidate_reference_frames(first_index - encoder_base);
						tracing::debug!(
							"Reference frame invalidation from client frame {first}: {}",
							if recovered { "recovering" } else { "IDR" }
						);
						if recovered {
							pending_recovery = true;
						} else {
							encoder.request_idr();
							pending_idr = true;
						}
						last_invalidation = Some((first_index, submitted_count));
					},
					Err(broadcast::error::TryRecvError::Lagged(_)) => {
						encoder.request_idr();
						pending_idr = true;
					},
					Err(broadcast::error::TryRecvError::Closed | broadcast::error::TryRecvError::Empty) => break,
				}
			}

			let (frame, repeated) = match frames.recv_timeout(frame_interval) {
				Ok(frame) => (frame, false),
				Err(RecvError::Timeout) => {
					// A static screen: if the client waits for a key frame or a
					// recovery frame, encode the last frame again.
					match (&last_frame, pending_idr || pending_recovery) {
						(Some(last), true) => {
							tracing::debug!("Re-encoding the last frame for an IDR or recovery.");
							(last.clone(), true)
						},
						_ => {
							if last_frame_time.elapsed() > std::time::Duration::from_secs(10) {
								tracing::debug!("No new frames for 10 seconds (static screen).");
								last_frame_time = std::time::Instant::now();
							}
							continue;
						},
					}
				},
				Err(RecvError::Closed(e)) => {
					tracing::warn!(
						"Screen capture ended{}; stopping the stream.",
						e.map(|e| format!(": {e}")).unwrap_or_default()
					);
					let _ = stop_session_manager.trigger_shutdown(SessionShutdownReason::CaptureStopped);
					break;
				},
			};

			// Drop-to-catch-up, except for frames the client waits for.
			if !repeated && in_flight.load(Ordering::Relaxed) >= MAX_FRAMES_IN_FLIGHT {
				if last_drop_warn.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1)) {
					let queued = send_queue.upgrade().map_or(0, |tx| tx.max_capacity() - tx.capacity());
					if queued > 0 {
						tracing::warn!(
							queued,
							"Video send backpressure: dropping captured frames before encode."
						);
					} else {
						tracing::warn!("Video encode backpressure: dropping captured frames before encode.");
					}
					last_drop_warn = Some(std::time::Instant::now());
				}
				continue;
			}

			let t1_received = std::time::Instant::now();
			let created_at = if repeated {
				t1_received
			} else {
				frame.captured_at.max(stream_start)
			};

			let is_dmabuf = matches!(frame.payload, FramePayload::DmaBuf { .. });
			match encoder.submit(&frame, &stats_tx) {
				Ok(submitted) => {
					if is_dmabuf {
						dmabuf_failures = 0;
					}
					if submitted.new_encoder {
						encoder_base = submitted_count;
						last_invalidation = None;
					}
					let t_submitted = std::time::Instant::now();
					let frame_context = FrameContext {
						created_at,
						channel_wait: t1_received.saturating_duration_since(created_at),
						import: submitted.import,
						submit: t_submitted.saturating_duration_since(t1_received) - submitted.import,
						submitted_at: t_submitted,
						_hold: submitted.hold.then(|| frame.clone()),
					};
					in_flight.fetch_add(1, Ordering::Relaxed);
					submitted_count += 1;
					pending_recovery = false;
					if frame_ctx_tx
						.blocking_send(ConsumerMessage::Frame(frame_context, PendingPacket(submitted.future)))
						.is_err()
					{
						tracing::debug!("Packet consumer gone; stopping encoding loop.");
						break;
					}
					last_frame = Some(frame);
					if !repeated {
						last_frame_time = std::time::Instant::now();
					}
				},
				Err(e) if e.contains("GPU was lost") => return Err(e),
				Err(e) => {
					tracing::warn!("Frame skipped: {e}");
					if is_dmabuf {
						dmabuf_failures += 1;
						if dmabuf_failures >= 3 && !fell_back {
							fell_back = true;
							frames.fall_back_to_shm();
						}
					}
				},
			}
		}

		encoder.flush();
		drop(last_frame);
		drop(frame_ctx_tx);
		if let Err(e) = runtime.block_on(consumer) {
			tracing::warn!("Packet consumer task panicked: {e:?}");
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::covered_by;

	#[test]
	fn covered_by_skips_only_repeats_of_the_answered_loss() {
		let answered = Some((10, 20));
		assert!(covered_by(answered, 10, 10));
		assert!(covered_by(answered, 12, 19));
		assert!(!covered_by(answered, 12, 20));
		assert!(!covered_by(answered, 8, 9));
		assert!(!covered_by(None, 1, 2));
	}
}

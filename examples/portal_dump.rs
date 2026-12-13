//! M0 spike: portal picker → PipeWire DMA-BUF → pixelforge (Vulkan Video) →
//! raw Annex-B file.
//!
//!   cargo run --release --example portal_dump -- --codec h265 --frames 300 --out out.h265
//!   ffprobe out.h265
//!
//! KWin only sends frames when something changes on screen, so move a window
//! or play a video while it records.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use clap::Parser;
use luna::capture::dmabuf_sync;
use luna::capture::pipewire::{FramePayload, OfferedModifier, drm_to_spa, spa_to_drm};
use luna::capture::{CapturedFrame, FormatOffer, NegotiatedFormat, PipeWireCapture, PortalCapture, RecvError};
use pixelforge::encoder::external::drm_format;
use pixelforge::{
	Codec, ColorSpec, DmaBuf, DmaBufImage, DmaBufPlane, EncodeConfig, EncodeFuture, Encoder, Frame, RateControl,
	RgbFormat, RgbSource, Source, VideoContext, VideoContextBuilder,
};
use std::os::fd::AsFd;

#[derive(Parser)]
struct Args {
	/// h264 or h265.
	#[arg(long, default_value = "h265")]
	codec: String,
	/// Frames to encode.
	#[arg(long, default_value_t = 300)]
	frames: u64,
	/// Give up after this many seconds.
	#[arg(long, default_value_t = 30)]
	seconds: u64,
	#[arg(long, default_value_t = 60)]
	fps: u32,
	/// Bitrate in Mb/s.
	#[arg(long, default_value_t = 20)]
	mbps: u32,
	#[arg(long, default_value = "out.h265")]
	out: String,
	/// Ignore the saved restore token and show the picker.
	#[arg(long)]
	reselect: bool,
	/// Don't attach the release fence to the DMA-BUF; hold the buffer until
	/// the encode is done instead.
	#[arg(long)]
	no_fence_import: bool,
}

fn main() -> Result<()> {
	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_default_env()
				.unwrap_or_else(|_| "info,luna=debug,portal_dump=debug".into()),
		)
		.init();
	let args = Args::parse();
	let codec = match args.codec.as_str() {
		"h264" => Codec::H264,
		"h265" | "hevc" => Codec::H265,
		"av1" => Codec::AV1,
		c => bail!("unknown codec {c}"),
	};

	// 1. Vulkan video context, and a probe encoder to learn which DMA-BUFs it
	//    takes. The modifier set doesn't depend on the size.
	let context = VideoContextBuilder::new()
		.app_name("luna")
		.require_encode(codec)
		.build()
		.context("creating the Vulkan video context (is Vulkan Video encode supported?)")?;
	log_device(&context);

	let probe = Encoder::new(
		context.clone(),
		encode_config(codec, 1920, 1080, args.fps, args.mbps, RgbFormat::BGRx),
	)?;
	let dmabuf_format = probe.dmabuf_format()?;
	drop(probe);
	let mut modifiers: Vec<_> = dmabuf_format.modifiers.iter().filter(|m| m.importable).collect();
	modifiers.sort_by_key(|m| !m.zero_copy); // zero-copy first, stable otherwise
	tracing::info!(
		"Encoder takes {} ({:?}) with {} modifiers ({} zero-copy): {}",
		fourcc_str(dmabuf_format.format),
		dmabuf_format.vk_format,
		modifiers.len(),
		modifiers.iter().filter(|m| m.zero_copy).count(),
		modifiers
			.iter()
			.map(|m| format!("{:#x}{}", m.modifier, if m.zero_copy { "*" } else { "" }))
			.collect::<Vec<_>>()
			.join(" ")
	);

	// 2. Portal.
	let runtime = tokio::runtime::Runtime::new()?;
	let mut portal = runtime.block_on(PortalCapture::open_persistent(args.reselect))?;
	tracing::info!(
		"Sharing node {} ({:?}), portal size {:?}",
		portal.node_id,
		portal.kind,
		portal.size
	);

	// 3. PipeWire.
	let size_hint = portal.size.map(|(w, h)| (w as u32, h as u32)).unwrap_or((1920, 1080));
	let offer = FormatOffer {
		formats: drm_to_spa(dmabuf_format.format),
		modifiers: modifiers
			.iter()
			.map(|m| OfferedModifier {
				modifier: m.modifier,
				plane_count: m.plane_count,
				zero_copy: m.zero_copy,
			})
			.collect(),
		max_fps: args.fps,
		size_hint,
		allow_shm: false,
		only_shm: false,
	};
	let (capture, mut frames) = PipeWireCapture::start(portal.fd.take().unwrap(), portal.node_id, offer)?;

	// 4. Encode.
	let mut out = File::create(&args.out).with_context(|| format!("creating {}", args.out))?;
	let mut state = EncodeState {
		context,
		codec,
		fps: args.fps,
		mbps: args.mbps,
		encoder: None,
		imports: HashMap::new(),
		import_fences: !args.no_fence_import,
		zero_copy_logged: false,
	};
	let mut pending: VecDeque<(EncodeFuture, Option<Arc<CapturedFrame>>, Instant)> = VecDeque::new();
	let mut stats = Stats::default();
	let start = Instant::now();
	let deadline = start + Duration::from_secs(args.seconds);

	while stats.encoded < args.frames && Instant::now() < deadline {
		let frame = match frames.recv_timeout(Duration::from_millis(500)) {
			Ok(f) => f,
			Err(RecvError::Timeout) => {
				tracing::debug!("No new frame in 500 ms (static screen?)");
				continue;
			},
			Err(RecvError::Closed(e)) => bail!("capture ended: {}", e.unwrap_or_else(|| "stream closed".into())),
		};
		stats.received += 1;
		let latency_start = frame.captured_at;
		match state.encode(frame) {
			Ok(Some(entry)) => pending.push_back((entry.0, entry.1, latency_start)),
			Ok(None) => continue,
			Err(e) => {
				tracing::warn!("Frame skipped: {e:#}");
				stats.failed += 1;
				continue;
			},
		}
		// pixelforge pipelines two frames; collect the older ones.
		while pending.len() > 1 {
			let (future, frame, t0) = pending.pop_front().unwrap();
			stats.write(&mut out, pollster::block_on(future)?, t0)?;
			drop(frame);
		}
	}
	if let Some((encoder, _)) = state.encoder.as_mut() {
		encoder.flush()?;
	}
	for (future, frame, t0) in pending {
		stats.write(&mut out, pollster::block_on(future)?, t0)?;
		drop(frame);
	}
	drop(capture);

	let elapsed = start.elapsed().as_secs_f64();
	tracing::info!(
		"Wrote {} frames ({} key) / {:.1} MB to {} in {:.1}s: {:.1} fps encoded, {} received, {} failed",
		stats.encoded,
		stats.key_frames,
		stats.bytes as f64 / 1e6,
		args.out,
		elapsed,
		stats.encoded as f64 / elapsed,
		stats.received,
		stats.failed,
	);
	if !stats.latencies.is_empty() {
		stats.latencies.sort();
		let p = |q: f64| stats.latencies[((stats.latencies.len() - 1) as f64 * q) as usize];
		tracing::info!(
			"Capture→bitstream latency: p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms",
			p(0.5).as_secs_f64() * 1e3,
			p(0.95).as_secs_f64() * 1e3,
			p(1.0).as_secs_f64() * 1e3
		);
	}
	if stats.encoded == 0 {
		bail!("no frames encoded");
	}
	Ok(())
}

fn encode_config(codec: Codec, width: u32, height: u32, fps: u32, mbps: u32, rgb: RgbFormat) -> EncodeConfig {
	EncodeConfig::new(codec, width, height)
		.with_frame_rate(fps, 1)
		.with_rate_control(RateControl::Cbr {
			bitrate: mbps * 1_000_000,
		})
		.with_source(Source::Rgb(RgbSource::new(rgb, ColorSpec::Srgb)))
}

struct EncodeState {
	context: VideoContext,
	codec: Codec,
	fps: u32,
	mbps: u32,
	/// The encoder and the format it was made for.
	encoder: Option<(Encoder, NegotiatedFormat)>,
	/// Imported buffers of the current format generation, by PipeWire buffer.
	imports: HashMap<usize, DmaBufImage>,
	import_fences: bool,
	zero_copy_logged: bool,
}

impl EncodeState {
	/// Submit one frame. Returns the future, and the frame if its buffer has
	/// to stay ours until the encode is done.
	fn encode(&mut self, frame: Arc<CapturedFrame>) -> Result<Option<(EncodeFuture, Option<Arc<CapturedFrame>>)>> {
		let fmt = frame.format;
		if self.encoder.as_ref().map(|(_, f)| *f) != Some(fmt) {
			// Format changed (or first frame): drop imports first, they wait
			// on the old encoder's frames.
			self.imports.clear();
			if let Some((mut old, _)) = self.encoder.take() {
				old.flush().ok();
			}
			let rgb = match fmt.drm_fourcc {
				drm_format::XRGB8888 | drm_format::ARGB8888 => RgbFormat::BGRx,
				drm_format::XBGR8888 | drm_format::ABGR8888 => RgbFormat::RGBx,
				f => bail!("unsupported fourcc {}", fourcc_str(f)),
			};
			// Even dimensions for 4:2:0; the source may be one pixel larger.
			let (w, h) = (fmt.width & !1, fmt.height & !1);
			tracing::info!("Creating {:?} encoder {w}x{h} for {:?}", self.codec, fmt.format);
			let encoder = Encoder::new(
				self.context.clone(),
				encode_config(self.codec, w, h, self.fps, self.mbps, rgb),
			)?;
			tracing::info!("Encoder conversion: {:?}", encoder.conversion());
			self.encoder = Some((encoder, fmt));
		}
		let (encoder, _) = self.encoder.as_mut().unwrap();
		let FramePayload::DmaBuf { buffer_key, fd, planes } = &frame.payload else {
			bail!("shared-memory frames are not supported by this tool");
		};
		let buffer_key = *buffer_key;

		if !self.imports.contains_key(&buffer_key) {
			let buffer = DmaBuf {
				fd: fd.try_clone()?,
				width: fmt.width,
				height: fmt.height,
				format: spa_to_drm(fmt.format).ok_or_else(|| anyhow!("no fourcc"))?,
				modifier: fmt.modifier,
				planes: planes
					.iter()
					.map(|p| DmaBufPlane {
						offset: p.offset,
						stride: p.stride,
					})
					.collect(),
			};
			let image = encoder.import(&buffer).with_context(|| {
				format!(
					"importing {}x{} {} modifier {:#x}",
					fmt.width,
					fmt.height,
					fourcc_str(buffer.format),
					fmt.modifier
				)
			})?;
			if !self.zero_copy_logged {
				self.zero_copy_logged = true;
				tracing::info!("First import: zero-copy = {}", image.is_zero_copy());
			}
			tracing::debug!("Imported buffer {:#x} ({} cached)", buffer_key, self.imports.len() + 1);
			self.imports.insert(buffer_key, image);
		}
		let image = &self.imports[&buffer_key];

		let mut submit = Frame::external(image).signal_sync_file();
		match dmabuf_sync::export_read_fence(fd.as_fd()) {
			Ok(fence) => submit = submit.wait_sync_file(fence),
			Err(e) => tracing::trace!("EXPORT_SYNC_FILE failed ({e}); relying on the producer having finished"),
		}
		let mut future = encoder.submit(submit)?;

		// Give the buffer back right away if the producer's next write can wait
		// for our read on the GPU; otherwise hold it until the encode is done.
		if self.import_fences {
			match future.take_release_sync_file() {
				Some(fence) => match dmabuf_sync::import_read_fence(fd.as_fd(), fence) {
					Ok(()) => return Ok(Some((future, None))),
					Err(e) => {
						tracing::warn!("IMPORT_SYNC_FILE failed ({e}); holding buffers until encoded");
						self.import_fences = false;
					},
				},
				// Already signalled: the source is free.
				None => return Ok(Some((future, None))),
			}
		}
		Ok(Some((future, Some(frame))))
	}
}

#[derive(Default)]
struct Stats {
	received: u64,
	encoded: u64,
	key_frames: u64,
	failed: u64,
	bytes: u64,
	latencies: Vec<Duration>,
}

impl Stats {
	fn write(&mut self, out: &mut File, packet: pixelforge::EncodedPacket, t0: Instant) -> Result<()> {
		self.latencies.push(t0.elapsed());
		self.encoded += 1;
		self.bytes += packet.data.len() as u64;
		if packet.is_key_frame() {
			self.key_frames += 1;
		}
		out.write_all(&packet.data)?;
		Ok(())
	}
}

fn fourcc_str(f: u32) -> String {
	f.to_le_bytes().iter().map(|&b| b as char).collect()
}

fn log_device(context: &VideoContext) {
	let props = unsafe {
		context
			.instance()
			.get_physical_device_properties(context.physical_device())
	};
	let name = unsafe { std::ffi::CStr::from_ptr(props.device_name.as_ptr()) };
	tracing::info!("Encoding on {}", name.to_string_lossy());
}

//! Screen capture: xdg-desktop-portal ScreenCast + PipeWire DMA-BUF frames.

pub mod dmabuf_sync;
pub mod pipewire;
pub mod portal;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use pixelforge::{ColorSpec, EncodeConfig, Encoder, RgbFormat, RgbSource, Source, VideoContext};

pub use self::pipewire::{
	CapturedFrame, FormatOffer, FrameReceiver, NegotiatedFormat, OfferedModifier, PipeWireCapture, RecvError,
};
pub use self::portal::{PortalCapture, SourceKind};

/// The highest frame rate luna asks the compositor for. Clients that want
/// less get the frames as they come; the encoder is told the client's rate.
pub const MAX_CAPTURE_FPS: u32 = 120;

/// A running screen capture: the portal session and the PipeWire stream.
pub struct ScreenCapture {
	pub kind: SourceKind,
	frames: FrameReceiver,
	// Dropped in this order: the stream before the portal session.
	_pipewire: PipeWireCapture,
	_portal: PortalCapture,
}

impl ScreenCapture {
	/// Ask the user what to share (unless a saved selection is restored) and
	/// start capturing it, in a format `video` can import without copies.
	pub async fn open(video: &VideoContext, reselect: bool) -> Result<Self> {
		let offer_modifiers = importable_modifiers(video)?;
		tracing::debug!(
			"Offering {} DMA-BUF modifiers ({} zero-copy).",
			offer_modifiers.len(),
			offer_modifiers.iter().filter(|m| m.zero_copy).count()
		);

		let mut portal = PortalCapture::open_persistent(reselect).await?;
		let size_hint = portal
			.size
			.map(|(w, h)| (w.max(1) as u32, h.max(1) as u32))
			.unwrap_or((1920, 1080));
		let offer = FormatOffer {
			formats: pipewire::drm_to_spa(pixelforge::encoder::external::drm_format::ARGB8888),
			modifiers: offer_modifiers,
			max_fps: MAX_CAPTURE_FPS,
			size_hint,
			allow_shm: true,
			only_shm: std::env::var_os("LUNA_FORCE_SHM").is_some_and(|v| v == "1"),
		};
		let fd = portal.fd.take().context("the portal gave no PipeWire remote")?;
		let (pipewire, frames) = PipeWireCapture::start(fd, portal.node_id, offer)?;
		Ok(Self {
			kind: portal.kind,
			frames,
			_pipewire: pipewire,
			_portal: portal,
		})
	}

	/// Wait for the first frame, which says what was negotiated.
	pub fn wait_first_frame(&self, timeout: Duration) -> Result<NegotiatedFormat> {
		let mut frames = self.frames.fresh();
		match frames.recv_timeout(timeout) {
			Ok(frame) => Ok(frame.format),
			Err(RecvError::Timeout) => bail!("no frame from the compositor within {timeout:?}"),
			Err(RecvError::Closed(e)) => bail!("the capture stopped: {}", e.unwrap_or_else(|| "stream closed".into())),
		}
	}

	/// A receiver for the captured frames.
	pub fn frames(&self) -> FrameReceiver {
		self.frames.fresh()
	}
}

/// The DMA-BUF modifiers an encoder on `video` can import BGRx frames with.
/// The set doesn't depend on the size or codec, so a small H.264 probe
/// encoder answers for all.
fn importable_modifiers(video: &VideoContext) -> Result<Vec<OfferedModifier>> {
	let codec = [pixelforge::Codec::H264, pixelforge::Codec::H265, pixelforge::Codec::AV1]
		.into_iter()
		.find(|&c| video.supports_encode(c))
		.context("this GPU has no Vulkan Video encoder")?;
	let probe = Encoder::new(
		video.clone(),
		EncodeConfig::new(codec, 1920, 1080).with_source(Source::Rgb(RgbSource::new(RgbFormat::BGRx, ColorSpec::Srgb))),
	)
	.context("creating a probe encoder")?;
	let format = probe.dmabuf_format().context("querying DMA-BUF import support")?;
	let modifiers: Vec<OfferedModifier> = format
		.modifiers
		.iter()
		.filter(|m| m.importable)
		.map(|m| OfferedModifier {
			modifier: m.modifier,
			plane_count: m.plane_count,
			zero_copy: m.zero_copy,
		})
		.collect();
	if modifiers.is_empty() {
		bail!("the encoder can't import any DMA-BUF layout");
	}
	Ok(modifiers)
}

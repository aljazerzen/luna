//! The encoded side of the pipeline: a frame on its way out of pixelforge.

use std::time::Duration;

use pixelforge::{EncodeFuture, PixelForgeError};

/// A frame on its way out of the encoder.
pub(super) struct PendingPacket(pub EncodeFuture);

impl PendingPacket {
	/// The encoded frame, once it is.
	pub async fn resolve(self) -> Result<EncodedPacket, PixelForgeError> {
		let packet = self.0.await?;
		Ok(EncodedPacket {
			key_frame: packet.is_key_frame(),
			recovery_frame: packet.is_recovery_frame,
			gpu_time: packet.stats.gpu_time_ns.map(Duration::from_nanos),
			wall_latency: Duration::from_nanos(packet.stats.wall_latency_ns),
			data: packet.data,
		})
	}
}

/// An encoded frame.
pub(super) struct EncodedPacket {
	pub data: Vec<u8>,
	pub key_frame: bool,
	pub recovery_frame: bool,
	/// The encode's time on the GPU, where the encoder measures it.
	pub gpu_time: Option<Duration>,
	/// From the submit to the encoded frame.
	pub wall_latency: Duration,
}

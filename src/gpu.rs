//! The Vulkan instance luna keeps for the whole process.
//!
//! Each stream gets a video context (its own device) on one shared instance:
//! creating instances per stream makes the loader reload the driver each time,
//! which some drivers do not survive (see moonshine #265).

use std::sync::{Arc, Mutex, PoisonError};

use pixelforge::{VideoContext, VideoContextBuilder, VideoInstance};

/// The process-wide Vulkan instance. Cloning is cheap; clones share it.
#[derive(Clone, Default)]
pub struct GpuContext {
	video_instance: Arc<Mutex<Option<VideoInstance>>>,
}

fn video_builder() -> VideoContextBuilder {
	VideoContextBuilder::new().app_name("luna")
}

impl GpuContext {
	pub fn new() -> Self {
		Self::default()
	}

	/// A new video context, with a device of its own, on the shared instance.
	pub fn video_context(&self) -> Result<VideoContext, String> {
		let instance = {
			let mut instance = self.video_instance.lock().unwrap_or_else(PoisonError::into_inner);
			match instance.as_ref() {
				Some(instance) => instance.clone(),
				None => {
					let created = video_builder().build_instance().map_err(|e| e.to_string())?;
					instance.insert(created).clone()
				},
			}
		};
		video_builder().build_on(&instance).map_err(|e| e.to_string())
	}
}

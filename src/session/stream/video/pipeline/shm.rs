//! Shared-memory frames: the fallback when the compositor can't share a
//! DMA-BUF the encoder imports (another GPU, or no DMA-BUF support).
//!
//! Each frame is copied into a host-visible staging buffer, then on the GPU
//! into an image of our own, which the encoder reads as a [`SourceImage`].
//! A ring of slots keeps copies and encodes overlapping. Modelled on
//! pixelforge's `encode_gpu` example.

use ash::vk;
use ash::vk::TaggedStructure as _;
use pixelforge::{Handoff, RgbFormat, SourceImage, TimelinePoint, VideoContext};

/// Frames in flight through the ring.
const SLOTS: usize = 3;

struct Slot {
	image: vk::Image,
	memory: vk::DeviceMemory,
	staging: vk::Buffer,
	staging_memory: vk::DeviceMemory,
	staging_map: *mut u8,
	command_buffer: vk::CommandBuffer,
	/// Signalled when the slot's last copy is done, so its command buffer and
	/// staging buffer can be used again.
	fence: vk::Fence,
	/// Whether the image was written before (and is in GENERAL).
	written: bool,
	/// The encoder's view of `image`. Dropped before the image.
	source: Option<SourceImage>,
}

pub(super) struct ShmUploader {
	context: VideoContext,
	slots: Vec<Slot>,
	pool: vk::CommandPool,
	/// Reaches `copied` when copy `copied` is done.
	timeline: vk::Semaphore,
	copied: u64,
	next: usize,
	width: u32,
	height: u32,
}

impl ShmUploader {
	/// Slots of `width`x`height` (the encoder's size) in `rgb`, the encoder's
	/// source format.
	pub fn new(context: &VideoContext, width: u32, height: u32, rgb: RgbFormat) -> Result<Self, String> {
		let vk_err = |what: &'static str| move |e: vk::Result| format!("{what} failed: {e}");
		let device = context.device();

		// The encoder reads the image with its converter (compute queue), its
		// copy (transfer queue) or the encode, so those families share it.
		let mut families = vec![context.compute_queue_family(), context.transfer_queue_family()];
		families.dedup();
		let sharing = if families.len() > 1 {
			vk::SharingMode::CONCURRENT
		} else {
			vk::SharingMode::EXCLUSIVE
		};

		let pool = unsafe {
			device.create_command_pool(
				&vk::CommandPoolCreateInfo::default()
					.queue_family_index(context.compute_queue_family())
					.flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
				None,
			)
		}
		.map_err(vk_err("vkCreateCommandPool"))?;
		let mut timeline_info = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
		let timeline =
			unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default().push(&mut timeline_info), None) }
				.map_err(vk_err("vkCreateSemaphore"))?;

		let mut uploader = Self {
			context: context.clone(),
			slots: Vec::with_capacity(SLOTS),
			pool,
			timeline,
			copied: 0,
			next: 0,
			width,
			height,
		};

		let staging_size = width as u64 * height as u64 * 4;
		for _ in 0..SLOTS {
			let image = unsafe {
				device.create_image(
					&vk::ImageCreateInfo::default()
						.image_type(vk::ImageType::TYPE_2D)
						.format(rgb.vk_format())
						.extent(vk::Extent3D {
							width,
							height,
							depth: 1,
						})
						.mip_levels(1)
						.array_layers(1)
						.samples(vk::SampleCountFlags::TYPE_1)
						.tiling(vk::ImageTiling::OPTIMAL)
						.usage(
							vk::ImageUsageFlags::TRANSFER_DST
								| vk::ImageUsageFlags::SAMPLED
								| vk::ImageUsageFlags::TRANSFER_SRC,
						)
						.sharing_mode(sharing)
						.queue_family_indices(&families),
					None,
				)
			}
			.map_err(vk_err("vkCreateImage"))?;
			let memory = allocate(
				context,
				unsafe { device.get_image_memory_requirements(image) },
				vk::MemoryPropertyFlags::DEVICE_LOCAL,
			)
			.inspect_err(|_| unsafe { device.destroy_image(image, None) })?;
			unsafe { device.bind_image_memory(image, memory, 0) }.map_err(vk_err("vkBindImageMemory"))?;

			let staging = unsafe {
				device.create_buffer(
					&vk::BufferCreateInfo::default()
						.size(staging_size)
						.usage(vk::BufferUsageFlags::TRANSFER_SRC),
					None,
				)
			}
			.map_err(vk_err("vkCreateBuffer"))?;
			let staging_memory = allocate(
				context,
				unsafe { device.get_buffer_memory_requirements(staging) },
				vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
			)?;
			unsafe { device.bind_buffer_memory(staging, staging_memory, 0) }.map_err(vk_err("vkBindBufferMemory"))?;
			let staging_map = unsafe { device.map_memory(staging_memory, 0, staging_size, vk::MemoryMapFlags::empty()) }
				.map_err(vk_err("vkMapMemory"))? as *mut u8;

			let command_buffer = unsafe {
				device.allocate_command_buffers(
					&vk::CommandBufferAllocateInfo::default()
						.command_pool(pool)
						.command_buffer_count(1),
				)
			}
			.map_err(vk_err("vkAllocateCommandBuffers"))?[0];
			let fence = unsafe {
				device.create_fence(
					&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
					None,
				)
			}
			.map_err(vk_err("vkCreateFence"))?;

			let source = SourceImage::new(
				context,
				image,
				Handoff::Device {
					layout: vk::ImageLayout::GENERAL,
				},
			)
			.map_err(|e| format!("Failed to wrap a source image: {e}"))?;

			uploader.slots.push(Slot {
				image,
				memory,
				staging,
				staging_memory,
				staging_map,
				command_buffer,
				fence,
				written: false,
				source: Some(source),
			});
		}
		tracing::info!("Shared-memory frames: copying through {SLOTS} staging buffers.");
		Ok(uploader)
	}

	/// Copy a frame (rows of 4-byte pixels, `src_stride` apart) to the GPU.
	/// Returns the image to encode and the point where the copy is done.
	pub fn upload(&mut self, data: &[u8], src_stride: usize) -> Result<(&SourceImage, TimelinePoint), String> {
		let index = self.next;
		self.next = (self.next + 1) % self.slots.len();
		let device = self.context.device();
		let (width, height) = (self.width as usize, self.height as usize);
		let slot = &mut self.slots[index];
		let source = slot.source.as_ref().expect("set until drop");

		// The slot's last copy must be done before its staging buffer and
		// command buffer are reused.
		unsafe {
			device
				.wait_for_fences(&[slot.fence], true, 1_000_000_000)
				.map_err(|e| format!("Waiting for a copy failed: {e}"))?;
			device
				.reset_fences(&[slot.fence])
				.map_err(|e| format!("vkResetFences failed: {e}"))?;
		}

		// Into the staging buffer, tightly packed.
		let row_bytes = (width * 4).min(src_stride);
		for row in 0..height {
			let start = row * src_stride;
			let Some(src) = data.get(start..(start + row_bytes).min(data.len())) else {
				break;
			};
			unsafe {
				std::ptr::copy_nonoverlapping(src.as_ptr(), slot.staging_map.add(row * width * 4), src.len());
			}
		}

		let range = vk::ImageSubresourceRange {
			aspect_mask: vk::ImageAspectFlags::COLOR,
			base_mip_level: 0,
			level_count: 1,
			base_array_layer: 0,
			layer_count: 1,
		};
		let to_general = vk::ImageMemoryBarrier::default()
			.old_layout(if slot.written {
				vk::ImageLayout::GENERAL
			} else {
				vk::ImageLayout::UNDEFINED
			})
			.new_layout(vk::ImageLayout::GENERAL)
			.dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
			.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.image(slot.image)
			.subresource_range(range);
		let region = vk::BufferImageCopy::default()
			.image_subresource(vk::ImageSubresourceLayers {
				aspect_mask: vk::ImageAspectFlags::COLOR,
				mip_level: 0,
				base_array_layer: 0,
				layer_count: 1,
			})
			.image_extent(vk::Extent3D {
				width: self.width,
				height: self.height,
				depth: 1,
			});

		let cb = slot.command_buffer;
		// The encoder's reads of the slot's last frame come before the copy.
		let released = source.released();
		self.copied += 1;
		unsafe {
			device
				.begin_command_buffer(
					cb,
					&vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
				)
				.map_err(|e| format!("vkBeginCommandBuffer failed: {e}"))?;
			device.cmd_pipeline_barrier(
				cb,
				vk::PipelineStageFlags::TOP_OF_PIPE,
				vk::PipelineStageFlags::TRANSFER,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&[to_general],
			);
			device.cmd_copy_buffer_to_image(cb, slot.staging, slot.image, vk::ImageLayout::GENERAL, &[region]);
			device
				.end_command_buffer(cb)
				.map_err(|e| format!("vkEndCommandBuffer failed: {e}"))?;

			let wait_semaphores: Vec<vk::Semaphore> = released.iter().map(|p| p.semaphore).collect();
			let wait_values: Vec<u64> = released.iter().map(|p| p.value).collect();
			let wait_stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; released.len()];
			let signal_values = [self.copied];
			let mut timeline_info = vk::TimelineSemaphoreSubmitInfo::default()
				.wait_semaphore_values(&wait_values)
				.signal_semaphore_values(&signal_values);
			let submit = vk::SubmitInfo::default()
				.wait_semaphores(&wait_semaphores)
				.wait_dst_stage_mask(&wait_stages)
				.command_buffers(std::slice::from_ref(&cb))
				.signal_semaphores(std::slice::from_ref(&self.timeline))
				.push(&mut timeline_info);
			self.context
				.submit(self.context.compute_queue(), &[submit], slot.fence)
				.map_err(|e| format!("Submitting a copy failed: {e}"))?;
		}
		slot.written = true;
		Ok((source, TimelinePoint::new(self.timeline, self.copied)))
	}
}

impl Drop for ShmUploader {
	fn drop(&mut self) {
		let device = self.context.device();
		unsafe {
			for slot in &mut self.slots {
				let _ = device.wait_for_fences(&[slot.fence], true, u64::MAX);
				// Waits for the encoder's reads of the image.
				drop(slot.source.take());
				device.destroy_fence(slot.fence, None);
				device.unmap_memory(slot.staging_memory);
				device.destroy_buffer(slot.staging, None);
				device.free_memory(slot.staging_memory, None);
				device.destroy_image(slot.image, None);
				device.free_memory(slot.memory, None);
			}
			device.destroy_semaphore(self.timeline, None);
			device.destroy_command_pool(self.pool, None);
		}
	}
}

fn allocate(
	context: &VideoContext,
	requirements: vk::MemoryRequirements,
	flags: vk::MemoryPropertyFlags,
) -> Result<vk::DeviceMemory, String> {
	let memory_type = context
		.find_memory_type(requirements.memory_type_bits, flags)
		.ok_or_else(|| format!("no {flags:?} memory type"))?;
	unsafe {
		context.device().allocate_memory(
			&vk::MemoryAllocateInfo::default()
				.allocation_size(requirements.size)
				.memory_type_index(memory_type),
			None,
		)
	}
	.map_err(|e| format!("vkAllocateMemory failed: {e}"))
}

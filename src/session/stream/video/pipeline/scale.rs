//! Scaling the captured frame to the size the client asked for.
//!
//! A compute shader (`shaders/scale.comp`) samples the captured image and
//! writes it, letterboxed, into one of a few output images at the encoder's
//! size, which the encoder reads as [`SourceImage`]s. The stream keeps the
//! client's size however the shared window is resized.
//!
//! Captured DMA-BUFs are imported here with `SAMPLED` usage (pixelforge's own
//! imports are made for its encoder). Each pass acquires the buffer from the
//! foreign queue family and releases it back, and the pass is waited for
//! before the frame goes back to the compositor.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd, IntoRawFd};

use ash::vk;
use ash::vk::TaggedStructure as _;
use pixelforge::{Handoff, SourceImage, TimelinePoint, VideoContext};

use crate::capture::pipewire::Plane;

const SHADER: &[u8] = include_bytes!("../../../../../shaders/scale.spv");
const LOCAL_SIZE: u32 = 16;
/// Output images in flight.
const SLOTS: usize = 3;

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
	content_min: [i32; 2],
	content_max: [i32; 2],
	taps: i32,
	swap_rb: i32,
}

/// An input the shader samples.
pub(super) enum Input<'a> {
	/// A captured DMA-BUF, written by the compositor.
	DmaBuf {
		key: usize,
		fd: BorrowedFd<'a>,
		planes: &'a [Plane],
		modifier: u64,
		format: vk::Format,
		width: u32,
		height: u32,
	},
	/// An image of this device in `GENERAL`, ready once `ready` is reached.
	Device {
		image: vk::Image,
		format: vk::Format,
		width: u32,
		height: u32,
		ready: TimelinePoint,
	},
}

struct Imported {
	image: vk::Image,
	memory: Option<vk::DeviceMemory>,
	view: vk::ImageView,
}

struct Output {
	image: vk::Image,
	memory: vk::DeviceMemory,
	storage_view: vk::ImageView,
	set: vk::DescriptorSet,
	command_buffer: vk::CommandBuffer,
	fence: vk::Fence,
	written: bool,
	/// The encoder's view of `image`. Dropped before the image.
	source: Option<SourceImage>,
}

pub(super) struct Scaler {
	context: VideoContext,
	width: u32,
	height: u32,
	family: u32,
	foreign_family: u32,
	external_memory_fd: ash::khr::external_memory_fd::Device,
	shader: vk::ShaderModule,
	sampler: vk::Sampler,
	set_layout: vk::DescriptorSetLayout,
	pipeline_layout: vk::PipelineLayout,
	pipeline: vk::Pipeline,
	descriptor_pool: vk::DescriptorPool,
	command_pool: vk::CommandPool,
	timeline: vk::Semaphore,
	passes: u64,
	outputs: Vec<Output>,
	next: usize,
	/// Imported DMA-BUFs and views of device images, by key.
	inputs: HashMap<usize, Imported>,
}

fn vk_err(what: &'static str) -> impl Fn(vk::Result) -> String {
	move |e| format!("{what} failed: {e}")
}

impl Scaler {
	/// Output images of `width`x`height` in `format` (the encoder's source
	/// format: B8G8R8A8 or R8G8B8A8).
	pub fn new(context: &VideoContext, width: u32, height: u32, format: vk::Format) -> Result<Self, String> {
		let device = context.device();
		let family = context.compute_queue_family();
		let has_foreign = unsafe {
			context
				.instance()
				.enumerate_device_extension_properties(context.physical_device())
		}
		.unwrap_or_default()
		.iter()
		.any(
			|e| unsafe { std::ffi::CStr::from_ptr(e.extension_name.as_ptr()) } == ash::ext::queue_family_foreign::NAME,
		);
		let foreign_family = if has_foreign {
			vk::QUEUE_FAMILY_FOREIGN_EXT
		} else {
			vk::QUEUE_FAMILY_EXTERNAL
		};

		let code: Vec<u32> = SHADER
			.as_chunks::<4>()
			.0
			.iter()
			.map(|b| u32::from_le_bytes(*b))
			.collect();
		let shader = unsafe { device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None) }
			.map_err(vk_err("vkCreateShaderModule"))?;
		let sampler = unsafe {
			device.create_sampler(
				&vk::SamplerCreateInfo::default()
					.mag_filter(vk::Filter::LINEAR)
					.min_filter(vk::Filter::LINEAR)
					.address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
					.address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
					.address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
				None,
			)
		}
		.map_err(vk_err("vkCreateSampler"))?;
		let bindings = [
			vk::DescriptorSetLayoutBinding::default()
				.binding(0)
				.descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE),
			vk::DescriptorSetLayoutBinding::default()
				.binding(1)
				.descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
				.descriptor_count(1)
				.stage_flags(vk::ShaderStageFlags::COMPUTE),
		];
		let set_layout = unsafe {
			device.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)
		}
		.map_err(vk_err("vkCreateDescriptorSetLayout"))?;
		let push_range = vk::PushConstantRange::default()
			.stage_flags(vk::ShaderStageFlags::COMPUTE)
			.size(std::mem::size_of::<Params>() as u32);
		let pipeline_layout = unsafe {
			device.create_pipeline_layout(
				&vk::PipelineLayoutCreateInfo::default()
					.set_layouts(std::slice::from_ref(&set_layout))
					.push_constant_ranges(std::slice::from_ref(&push_range)),
				None,
			)
		}
		.map_err(vk_err("vkCreatePipelineLayout"))?;
		let stage = vk::PipelineShaderStageCreateInfo::default()
			.stage(vk::ShaderStageFlags::COMPUTE)
			.module(shader)
			.name(c"main");
		let pipeline = unsafe {
			device.create_compute_pipelines(
				vk::PipelineCache::null(),
				&[vk::ComputePipelineCreateInfo::default()
					.stage(stage)
					.layout(pipeline_layout)],
				None,
			)
		}
		.map_err(|(_, e)| format!("vkCreateComputePipelines failed: {e}"))?[0];
		let pool_sizes = [
			vk::DescriptorPoolSize::default()
				.ty(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
				.descriptor_count(SLOTS as u32),
			vk::DescriptorPoolSize::default()
				.ty(vk::DescriptorType::STORAGE_IMAGE)
				.descriptor_count(SLOTS as u32),
		];
		let descriptor_pool = unsafe {
			device.create_descriptor_pool(
				&vk::DescriptorPoolCreateInfo::default()
					.max_sets(SLOTS as u32)
					.pool_sizes(&pool_sizes),
				None,
			)
		}
		.map_err(vk_err("vkCreateDescriptorPool"))?;
		let command_pool = unsafe {
			device.create_command_pool(
				&vk::CommandPoolCreateInfo::default()
					.queue_family_index(family)
					.flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
				None,
			)
		}
		.map_err(vk_err("vkCreateCommandPool"))?;
		let mut timeline_info = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE);
		let timeline =
			unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default().push(&mut timeline_info), None) }
				.map_err(vk_err("vkCreateSemaphore"))?;

		let mut scaler = Self {
			context: context.clone(),
			width,
			height,
			family,
			foreign_family,
			external_memory_fd: ash::khr::external_memory_fd::Device::load(context.instance(), device),
			shader,
			sampler,
			set_layout,
			pipeline_layout,
			pipeline,
			descriptor_pool,
			command_pool,
			timeline,
			passes: 0,
			outputs: Vec::with_capacity(SLOTS),
			next: 0,
			inputs: HashMap::new(),
		};
		for _ in 0..SLOTS {
			let output = scaler.create_output(format)?;
			scaler.outputs.push(output);
		}
		Ok(scaler)
	}

	fn create_output(&self, format: vk::Format) -> Result<Output, String> {
		let device = self.context.device();
		// The encoder reads it on the compute or the transfer queue.
		let mut families = vec![self.family, self.context.transfer_queue_family()];
		families.dedup();
		let sharing = if families.len() > 1 {
			vk::SharingMode::CONCURRENT
		} else {
			vk::SharingMode::EXCLUSIVE
		};
		// Stored through an RGBA view (storage support for BGRA is optional).
		let view_formats = [format, vk::Format::R8G8B8A8_UNORM];
		let mut format_list = vk::ImageFormatListCreateInfo::default().view_formats(&view_formats);
		let image = unsafe {
			device.create_image(
				&vk::ImageCreateInfo::default()
					.flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
					.image_type(vk::ImageType::TYPE_2D)
					.format(format)
					.extent(vk::Extent3D {
						width: self.width,
						height: self.height,
						depth: 1,
					})
					.mip_levels(1)
					.array_layers(1)
					.samples(vk::SampleCountFlags::TYPE_1)
					.tiling(vk::ImageTiling::OPTIMAL)
					.usage(
						vk::ImageUsageFlags::STORAGE
							| vk::ImageUsageFlags::SAMPLED
							| vk::ImageUsageFlags::TRANSFER_SRC
							| vk::ImageUsageFlags::TRANSFER_DST,
					)
					.sharing_mode(sharing)
					.queue_family_indices(&families)
					.push(&mut format_list),
				None,
			)
		}
		.map_err(vk_err("vkCreateImage"))?;
		let requirements = unsafe { device.get_image_memory_requirements(image) };
		let memory_type = self
			.context
			.find_memory_type(requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
			.ok_or("no device-local memory type")?;
		let memory = unsafe {
			device.allocate_memory(
				&vk::MemoryAllocateInfo::default()
					.allocation_size(requirements.size)
					.memory_type_index(memory_type),
				None,
			)
		}
		.map_err(vk_err("vkAllocateMemory"))?;
		unsafe { device.bind_image_memory(image, memory, 0) }.map_err(vk_err("vkBindImageMemory"))?;
		let storage_view = unsafe {
			device.create_image_view(
				&vk::ImageViewCreateInfo::default()
					.image(image)
					.view_type(vk::ImageViewType::TYPE_2D)
					.format(vk::Format::R8G8B8A8_UNORM)
					.subresource_range(color_range()),
				None,
			)
		}
		.map_err(vk_err("vkCreateImageView"))?;
		let set = unsafe {
			device.allocate_descriptor_sets(
				&vk::DescriptorSetAllocateInfo::default()
					.descriptor_pool(self.descriptor_pool)
					.set_layouts(std::slice::from_ref(&self.set_layout)),
			)
		}
		.map_err(vk_err("vkAllocateDescriptorSets"))?[0];
		let command_buffer = unsafe {
			device.allocate_command_buffers(
				&vk::CommandBufferAllocateInfo::default()
					.command_pool(self.command_pool)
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
			&self.context,
			image,
			Handoff::Device {
				layout: vk::ImageLayout::GENERAL,
			},
		)
		.map_err(|e| format!("Failed to wrap the scaler's output: {e}"))?;
		Ok(Output {
			image,
			memory,
			storage_view,
			set,
			command_buffer,
			fence,
			written: false,
			source: Some(source),
		})
	}

	/// Forget the imported DMA-BUFs (the capture's buffers were renegotiated).
	pub fn forget_inputs(&mut self) {
		let device = self.context.device();
		// Passes that read them are done: each pass is waited for.
		for (_, input) in self.inputs.drain() {
			unsafe {
				device.destroy_image_view(input.view, None);
				if let Some(memory) = input.memory {
					device.destroy_image(input.image, None);
					device.free_memory(memory, None);
				}
			}
		}
	}

	fn input_view(&mut self, input: &Input<'_>) -> Result<vk::ImageView, String> {
		let key = match input {
			Input::DmaBuf { key, .. } => *key,
			Input::Device { image, .. } => vk::Handle::as_raw(*image) as usize,
		};
		if let Some(imported) = self.inputs.get(&key) {
			return Ok(imported.view);
		}
		let device = self.context.device();
		let (image, memory, format) = match input {
			Input::DmaBuf {
				fd,
				planes,
				modifier,
				format,
				width,
				height,
				..
			} => {
				let (image, memory) = self.import_dmabuf(*fd, planes, *modifier, *format, *width, *height)?;
				(image, Some(memory), *format)
			},
			Input::Device { image, format, .. } => (*image, None, *format),
		};
		let view = unsafe {
			device.create_image_view(
				&vk::ImageViewCreateInfo::default()
					.image(image)
					.view_type(vk::ImageViewType::TYPE_2D)
					.format(format)
					.subresource_range(color_range()),
				None,
			)
		}
		.map_err(vk_err("vkCreateImageView"))?;
		self.inputs.insert(key, Imported { image, memory, view });
		Ok(view)
	}

	fn import_dmabuf(
		&self,
		fd: BorrowedFd<'_>,
		planes: &[Plane],
		modifier: u64,
		format: vk::Format,
		width: u32,
		height: u32,
	) -> Result<(vk::Image, vk::DeviceMemory), String> {
		let device = self.context.device();
		let layouts: Vec<vk::SubresourceLayout> = planes
			.iter()
			.map(|p| vk::SubresourceLayout::default().offset(p.offset).row_pitch(p.stride))
			.collect();
		let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
			.drm_format_modifier(modifier)
			.plane_layouts(&layouts);
		let mut external =
			vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
		let image = unsafe {
			device.create_image(
				&vk::ImageCreateInfo::default()
					.image_type(vk::ImageType::TYPE_2D)
					.format(format)
					.extent(vk::Extent3D {
						width,
						height,
						depth: 1,
					})
					.mip_levels(1)
					.array_layers(1)
					.samples(vk::SampleCountFlags::TYPE_1)
					.tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
					.usage(vk::ImageUsageFlags::SAMPLED)
					.sharing_mode(vk::SharingMode::EXCLUSIVE)
					.initial_layout(vk::ImageLayout::UNDEFINED)
					.push(&mut external)
					.push(&mut modifier_info),
				None,
			)
		}
		.map_err(|e| {
			format!("Creating an image for a {width}x{height} DMA-BUF (modifier {modifier:#x}) failed: {e}")
		})?;

		let requirements = unsafe { device.get_image_memory_requirements(image) };
		let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
		let result = unsafe {
			self.external_memory_fd.get_memory_fd_properties(
				vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
				fd.as_raw_fd(),
				&mut fd_properties,
			)
		};
		let memory_type = result.ok().and_then(|()| {
			self.context.find_memory_type(
				requirements.memory_type_bits & fd_properties.memory_type_bits,
				vk::MemoryPropertyFlags::empty(),
			)
		});
		let Some(memory_type) = memory_type else {
			unsafe { device.destroy_image(image, None) };
			return Err("no memory type can import the DMA-BUF".into());
		};
		// vkAllocateMemory takes ownership of the fd.
		let owned = match fd.try_clone_to_owned() {
			Ok(owned) => owned,
			Err(e) => {
				unsafe { device.destroy_image(image, None) };
				return Err(format!("dup: {e}"));
			},
		};
		let mut import = vk::ImportMemoryFdInfoKHR::default()
			.handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
			.fd(owned.into_raw_fd());
		let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
		let memory = unsafe {
			device.allocate_memory(
				&vk::MemoryAllocateInfo::default()
					.allocation_size(requirements.size)
					.memory_type_index(memory_type)
					.push(&mut import)
					.push(&mut dedicated),
				None,
			)
		};
		let memory = match memory {
			Ok(memory) => memory,
			Err(e) => {
				unsafe { device.destroy_image(image, None) };
				return Err(format!("Importing the DMA-BUF failed: {e}"));
			},
		};
		if let Err(e) = unsafe { device.bind_image_memory(image, memory, 0) } {
			unsafe {
				device.destroy_image(image, None);
				device.free_memory(memory, None);
			}
			return Err(format!("Binding the DMA-BUF failed: {e}"));
		}
		Ok((image, memory))
	}

	/// Scale `input` into the next output image. Returns the image to encode
	/// and the point where it is written. The input has been read when this
	/// returns, so a captured buffer can go back to the compositor.
	pub fn scale(&mut self, input: Input<'_>, swap_rb: bool) -> Result<(&SourceImage, TimelinePoint), String> {
		let view = self.input_view(&input)?;
		let (input_image, input_width, input_height, foreign) = match &input {
			Input::DmaBuf { key, width, height, .. } => (self.inputs[key].image, *width, *height, true),
			Input::Device {
				image, width, height, ..
			} => (*image, *width, *height, false),
		};
		let index = self.next;
		self.next = (self.next + 1) % self.outputs.len();
		let device = self.context.device();
		let output = &mut self.outputs[index];
		let source = output.source.as_ref().expect("set until drop");

		unsafe {
			device
				.wait_for_fences(&[output.fence], true, 1_000_000_000)
				.map_err(vk_err("Waiting for a scaling pass"))?;
			device.reset_fences(&[output.fence]).map_err(vk_err("vkResetFences"))?;
			let image_info = vk::DescriptorImageInfo::default()
				.sampler(self.sampler)
				.image_view(view)
				.image_layout(if foreign {
					vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
				} else {
					vk::ImageLayout::GENERAL
				});
			let storage_info = vk::DescriptorImageInfo::default()
				.image_view(output.storage_view)
				.image_layout(vk::ImageLayout::GENERAL);
			device.update_descriptor_sets(
				&[
					vk::WriteDescriptorSet::default()
						.dst_set(output.set)
						.dst_binding(0)
						.descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
						.image_info(std::slice::from_ref(&image_info)),
					vk::WriteDescriptorSet::default()
						.dst_set(output.set)
						.dst_binding(1)
						.descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
						.image_info(std::slice::from_ref(&storage_info)),
				],
				&[],
			);
		}

		// Fit the input into the output, keeping its aspect ratio.
		let scale = (self.width as f64 / input_width as f64).min(self.height as f64 / input_height as f64);
		let content_width = ((input_width as f64 * scale).round() as i32).clamp(1, self.width as i32);
		let content_height = ((input_height as f64 * scale).round() as i32).clamp(1, self.height as i32);
		let left = (self.width as i32 - content_width) / 2;
		let top = (self.height as i32 - content_height) / 2;
		let params = Params {
			content_min: [left, top],
			content_max: [left + content_width, top + content_height],
			taps: (1.0 / scale).ceil().clamp(1.0, 4.0) as i32,
			swap_rb: i32::from(swap_rb),
		};

		let input_acquire = vk::ImageMemoryBarrier::default()
			.old_layout(vk::ImageLayout::GENERAL)
			.new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
			.dst_access_mask(vk::AccessFlags::SHADER_READ)
			.src_queue_family_index(self.foreign_family)
			.dst_queue_family_index(self.family)
			.image(input_image)
			.subresource_range(color_range());
		let input_release = vk::ImageMemoryBarrier::default()
			.old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
			.new_layout(vk::ImageLayout::GENERAL)
			.src_access_mask(vk::AccessFlags::SHADER_READ)
			.src_queue_family_index(self.family)
			.dst_queue_family_index(self.foreign_family)
			.image(input_image)
			.subresource_range(color_range());
		let device_input = vk::MemoryBarrier::default()
			.src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
			.dst_access_mask(vk::AccessFlags::SHADER_READ);
		let output_barrier = vk::ImageMemoryBarrier::default()
			.old_layout(if output.written {
				vk::ImageLayout::GENERAL
			} else {
				vk::ImageLayout::UNDEFINED
			})
			.new_layout(vk::ImageLayout::GENERAL)
			.dst_access_mask(vk::AccessFlags::SHADER_WRITE)
			.src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
			.image(output.image)
			.subresource_range(color_range());

		// Wait for the encoder's reads of the output's last frame, and for a
		// device input to be written.
		let mut waits = source.released();
		if let Input::Device { ready, .. } = &input {
			waits.push(*ready);
		}
		self.passes += 1;
		let cb = output.command_buffer;
		unsafe {
			device
				.begin_command_buffer(
					cb,
					&vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
				)
				.map_err(vk_err("vkBeginCommandBuffer"))?;
			if foreign {
				device.cmd_pipeline_barrier(
					cb,
					vk::PipelineStageFlags::TOP_OF_PIPE,
					vk::PipelineStageFlags::COMPUTE_SHADER,
					vk::DependencyFlags::empty(),
					&[],
					&[],
					&[input_acquire, output_barrier],
				);
			} else {
				device.cmd_pipeline_barrier(
					cb,
					vk::PipelineStageFlags::TRANSFER,
					vk::PipelineStageFlags::COMPUTE_SHADER,
					vk::DependencyFlags::empty(),
					&[device_input],
					&[],
					&[output_barrier],
				);
			}
			device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, self.pipeline);
			device.cmd_bind_descriptor_sets(
				cb,
				vk::PipelineBindPoint::COMPUTE,
				self.pipeline_layout,
				0,
				&[output.set],
				&[],
			);
			device.cmd_push_constants(
				cb,
				self.pipeline_layout,
				vk::ShaderStageFlags::COMPUTE,
				0,
				std::slice::from_raw_parts((&params as *const Params).cast::<u8>(), std::mem::size_of::<Params>()),
			);
			device.cmd_dispatch(cb, self.width.div_ceil(LOCAL_SIZE), self.height.div_ceil(LOCAL_SIZE), 1);
			if foreign {
				device.cmd_pipeline_barrier(
					cb,
					vk::PipelineStageFlags::COMPUTE_SHADER,
					vk::PipelineStageFlags::BOTTOM_OF_PIPE,
					vk::DependencyFlags::empty(),
					&[],
					&[],
					&[input_release],
				);
			}
			device.end_command_buffer(cb).map_err(vk_err("vkEndCommandBuffer"))?;

			let wait_semaphores: Vec<vk::Semaphore> = waits.iter().map(|p| p.semaphore).collect();
			let wait_values: Vec<u64> = waits.iter().map(|p| p.value).collect();
			let wait_stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
			let signal_values = [self.passes];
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
				.submit(self.context.compute_queue(), &[submit], output.fence)
				.map_err(|e| format!("Submitting a scaling pass failed: {e}"))?;
			// The input goes back to its producer once this returns.
			device
				.wait_for_fences(&[output.fence], true, 1_000_000_000)
				.map_err(vk_err("Waiting for a scaling pass"))?;
		}
		output.written = true;
		Ok((source, TimelinePoint::new(self.timeline, self.passes)))
	}
}

impl Drop for Scaler {
	fn drop(&mut self) {
		let device = self.context.device().clone();
		unsafe {
			for output in &mut self.outputs {
				let _ = device.wait_for_fences(&[output.fence], true, u64::MAX);
			}
		}
		self.forget_inputs();
		unsafe {
			for output in &mut self.outputs {
				// Waits for the encoder's reads.
				drop(output.source.take());
				device.destroy_fence(output.fence, None);
				device.destroy_image_view(output.storage_view, None);
				device.destroy_image(output.image, None);
				device.free_memory(output.memory, None);
			}
			device.destroy_semaphore(self.timeline, None);
			device.destroy_command_pool(self.command_pool, None);
			device.destroy_descriptor_pool(self.descriptor_pool, None);
			device.destroy_pipeline(self.pipeline, None);
			device.destroy_pipeline_layout(self.pipeline_layout, None);
			device.destroy_descriptor_set_layout(self.set_layout, None);
			device.destroy_sampler(self.sampler, None);
			device.destroy_shader_module(self.shader, None);
		}
	}
}

fn color_range() -> vk::ImageSubresourceRange {
	vk::ImageSubresourceRange {
		aspect_mask: vk::ImageAspectFlags::COLOR,
		base_mip_level: 0,
		level_count: 1,
		base_array_layer: 0,
		layer_count: 1,
	}
}

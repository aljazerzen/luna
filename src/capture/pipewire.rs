//! PipeWire consumer for a portal ScreenCast node.
//!
//! A dedicated thread runs the PipeWire main loop. It negotiates a DMA-BUF
//! format with the modifiers the encoder can import, and hands the newest
//! buffer to the consumer through a single-slot mailbox. The buffer stays
//! dequeued until the consumer drops the [`CapturedFrame`]. Its
//! [`ReturnGuard`] then sends the buffer back to the loop thread, which
//! requeues it. All PipeWire calls stay on that thread.

use std::cell::Cell;
use std::collections::HashSet;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::spa;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle, SpaTypes};

/// What we ask the producer for.
#[derive(Debug, Clone)]
pub struct FormatOffer {
	/// SPA formats to accept, in order of preference. All must map to a DRM
	/// fourcc the encoder takes.
	pub formats: Vec<VideoFormat>,
	/// DRM modifiers the encoder can import. Zero-copy ones are offered
	/// first, the rest only as a fallback.
	pub modifiers: Vec<OfferedModifier>,
	/// The highest frame rate worth delivering.
	pub max_fps: u32,
	/// Size hint (the portal's stream size); the producer decides.
	pub size_hint: (u32, u32),
	/// Also take frames in shared memory, as the last resort (the producer
	/// can't share a DMA-BUF the encoder imports).
	pub allow_shm: bool,
	/// Offer only shared memory (testing the fallback).
	pub only_shm: bool,
}

/// One DRM modifier the consumer can take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfferedModifier {
	pub modifier: u64,
	/// Memory planes a buffer with this modifier has (e.g. 2 or 3 for AMD
	/// DCC). The Buffers param must ask for exactly this many blocks.
	pub plane_count: u32,
	/// The encoder reads it without a copy.
	pub zero_copy: bool,
}

/// The format the producer settled on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedFormat {
	pub format: VideoFormat,
	pub drm_fourcc: u32,
	pub width: u32,
	pub height: u32,
	/// The DMA-BUF modifier; meaningless for `shm`.
	pub modifier: u64,
	/// The frames come in shared memory, not as DMA-BUFs.
	pub shm: bool,
	/// Bumped on every renegotiation; buffers from an older generation are
	/// gone.
	pub generation: u64,
}

/// One memory plane of a captured DMA-BUF.
#[derive(Debug, Clone, Copy)]
pub struct Plane {
	pub offset: u64,
	pub stride: u64,
}

/// A captured frame. A DMA-BUF's PipeWire buffer stays ours until this is
/// dropped.
pub struct CapturedFrame {
	pub format: NegotiatedFormat,
	pub payload: FramePayload,
	pub sequence: u64,
	pub captured_at: Instant,
	_guard: Option<ReturnGuard>,
}

/// Where a frame's pixels are.
pub enum FramePayload {
	DmaBuf {
		/// Identifies the PipeWire buffer within its generation, for caching
		/// imports.
		buffer_key: usize,
		/// A dup of the buffer's DMA-BUF fd.
		fd: OwnedFd,
		planes: Vec<Plane>,
	},
	/// A copy of a shared-memory frame (the PipeWire buffer went back at once).
	Shm {
		data: Vec<u8>,
		/// Bytes from one row to the next.
		stride: usize,
	},
}

enum Command {
	Return(usize),
	SetActive(bool),
	/// Renegotiate with shared memory only (the consumer can't import the
	/// producer's DMA-BUFs).
	UseShm,
	Quit,
}

struct ReturnGuard {
	tx: pw::channel::Sender<Command>,
	buffer: usize,
}

impl Drop for ReturnGuard {
	fn drop(&mut self) {
		let _ = self.tx.send(Command::Return(self.buffer));
	}
}

#[derive(Default)]
struct Mailbox {
	/// The newest frame. It stays here (holding its buffer) until a newer one
	/// replaces it, so a consumer that starts on a static screen still gets a
	/// frame at once.
	latest: Option<Arc<CapturedFrame>>,
	error: Option<String>,
	closed: bool,
}

struct Shared {
	mailbox: Mutex<Mailbox>,
	ready: Condvar,
}

/// Why `recv_timeout` returned without a frame.
#[derive(Debug)]
pub enum RecvError {
	Timeout,
	Closed(Option<String>),
}

/// A consumer end. Each receiver tracks which frames it has seen and yields
/// only the newest unseen one.
pub struct FrameReceiver {
	shared: Arc<Shared>,
	seen: u64,
	tx: pw::channel::Sender<Command>,
}

impl FrameReceiver {
	/// Ask the capture to renegotiate with shared memory only, because the
	/// producer's DMA-BUFs can't be imported (another GPU, say).
	pub fn fall_back_to_shm(&self) {
		let _ = self.tx.send(Command::UseShm);
	}

	/// The newest frame this receiver hasn't seen yet.
	pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Arc<CapturedFrame>, RecvError> {
		let deadline = Instant::now() + timeout;
		let mut mailbox = self.shared.mailbox.lock().unwrap();
		loop {
			if let Some(frame) = &mailbox.latest
				&& frame.sequence > self.seen
			{
				self.seen = frame.sequence;
				return Ok(frame.clone());
			}
			if mailbox.closed {
				return Err(RecvError::Closed(mailbox.error.clone()));
			}
			let now = Instant::now();
			if now >= deadline {
				return Err(RecvError::Timeout);
			}
			mailbox = self.shared.ready.wait_timeout(mailbox, deadline - now).unwrap().0;
		}
	}

	/// A new receiver that yields the current frame too, even if another
	/// receiver saw it (for a new session on a static screen).
	pub fn fresh(&self) -> Self {
		Self {
			shared: self.shared.clone(),
			seen: 0,
			tx: self.tx.clone(),
		}
	}

	/// The format of the newest frame, if any arrived yet.
	pub fn current_format(&self) -> Option<NegotiatedFormat> {
		self.shared.mailbox.lock().unwrap().latest.as_ref().map(|f| f.format)
	}
}

/// The capture thread. Dropping it stops the stream.
pub struct PipeWireCapture {
	tx: pw::channel::Sender<Command>,
	thread: Option<JoinHandle<()>>,
}

impl PipeWireCapture {
	pub fn start(fd: OwnedFd, node_id: u32, offer: FormatOffer) -> Result<(Self, FrameReceiver)> {
		let shared = Arc::new(Shared {
			mailbox: Mutex::new(Mailbox::default()),
			ready: Condvar::new(),
		});
		let (tx, rx) = pw::channel::channel::<Command>();
		let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<(), String>>();

		let thread_shared = shared.clone();
		let thread_tx = tx.clone();
		let thread = std::thread::Builder::new()
			.name("pipewire-capture".into())
			.spawn(move || {
				let result = run(fd, node_id, offer, thread_shared.clone(), thread_tx, rx, &started_tx);
				let mut mailbox = thread_shared.mailbox.lock().unwrap();
				if let Err(e) = result {
					tracing::error!("PipeWire capture failed: {e:#}");
					let _ = started_tx.send(Err(format!("{e:#}")));
					mailbox.error = Some(format!("{e:#}"));
				}
				mailbox.closed = true;
				thread_shared.ready.notify_all();
			})
			.context("spawning the PipeWire thread")?;

		match started_rx.recv() {
			Ok(Ok(())) => {},
			Ok(Err(e)) => return Err(anyhow!(e)),
			Err(_) => return Err(anyhow!("PipeWire thread exited during startup")),
		}

		let receiver = FrameReceiver {
			shared,
			seen: 0,
			tx: tx.clone(),
		};
		Ok((
			Self {
				tx,
				thread: Some(thread),
			},
			receiver,
		))
	}

	/// Pause or resume the stream. A paused stream delivers no frames.
	pub fn set_active(&self, active: bool) {
		let _ = self.tx.send(Command::SetActive(active));
	}
}

impl Drop for PipeWireCapture {
	fn drop(&mut self) {
		let _ = self.tx.send(Command::Quit);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// State the stream callbacks share.
struct StreamState {
	format: Option<NegotiatedFormat>,
	generation: u64,
	sequence: u64,
	shared: Arc<Shared>,
	tx: pw::channel::Sender<Command>,
	/// Buffers the stream currently owns (`add_buffer` / `remove_buffer`).
	/// A returned buffer is only requeued if it is still among them.
	live: Arc<Mutex<HashSet<usize>>>,
	logged_first: bool,
	offer: FormatOffer,
}

fn run(
	fd: OwnedFd,
	node_id: u32,
	offer: FormatOffer,
	shared: Arc<Shared>,
	tx: pw::channel::Sender<Command>,
	rx: pw::channel::Receiver<Command>,
	started: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<()> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).context("pw_main_loop_new")?;
	let context = pw::context::ContextRc::new(&mainloop, None).context("pw_context_new")?;
	let core = context
		.connect_fd_rc(fd, None)
		.context("connecting to the portal's PipeWire remote")?;

	let stream = pw::stream::StreamRc::new(
		core.clone(),
		"luna-capture",
		pw::properties::properties! {
			*pw::keys::MEDIA_TYPE => "Video",
			*pw::keys::MEDIA_CATEGORY => "Capture",
			*pw::keys::MEDIA_ROLE => "Screen",
		},
	)
	.context("pw_stream_new")?;

	let live: Arc<Mutex<HashSet<usize>>> = Arc::default();
	let state = StreamState {
		format: None,
		generation: 0,
		sequence: 0,
		shared: shared.clone(),
		tx: tx.clone(),
		live: live.clone(),
		logged_first: false,
		offer: offer.clone(),
	};

	let core_shared = shared.clone();
	let _core_listener = core
		.add_listener_local()
		.error(move |id, seq, res, message| {
			tracing::error!("PipeWire error: id {id} seq {seq} res {res}: {message}");
			let mut mailbox = core_shared.mailbox.lock().unwrap();
			mailbox.error = Some(format!("PipeWire error {res}: {message}"));
		})
		.register();

	let quit_loop = mainloop.downgrade();
	// Set while the stream reconnects, when its Unconnected state is expected.
	let reconnecting = Rc::new(Cell::new(false));
	let state_reconnecting = reconnecting.clone();
	let _listener = stream
		.add_local_listener_with_user_data(state)
		.state_changed(move |_, state, old, new| {
			tracing::debug!("PipeWire stream state: {old:?} -> {new:?}");
			match new {
				pw::stream::StreamState::Error(e) => {
					state.shared.mailbox.lock().unwrap().error = Some(format!("stream error: {e}"));
					if let Some(l) = quit_loop.upgrade() {
						l.quit();
					}
				},
				pw::stream::StreamState::Unconnected if state_reconnecting.replace(false) => {},
				pw::stream::StreamState::Unconnected => {
					if let Some(l) = quit_loop.upgrade() {
						l.quit();
					}
				},
				_ => {},
			}
		})
		.param_changed(|stream, state, id, param| {
			let Some(param) = param else { return };
			if id != spa::param::ParamType::Format.as_raw() {
				return;
			}
			match on_format(stream, state, param) {
				Ok(()) => {},
				Err(e) => tracing::error!("Rejecting format: {e:#}"),
			}
		})
		.add_buffer(move |_, state, buffer| {
			state.live.lock().unwrap().insert(buffer as usize);
		})
		.remove_buffer(move |_, state, buffer| {
			state.live.lock().unwrap().remove(&(buffer as usize));
		})
		.process(on_process)
		.register()
		.context("registering stream listener")?;

	let enum_formats = build_enum_formats(&offer)?;
	let mut params: Vec<&Pod> = enum_formats.iter().map(|b| Pod::from_bytes(b).unwrap()).collect();
	stream
		.connect(
			spa::utils::Direction::Input,
			Some(node_id),
			// MAP_BUFFERS maps shared-memory buffers; DMA-BUFs stay unmapped.
			pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
			&mut params,
		)
		.context("pw_stream_connect")?;

	let raw_stream = stream.as_raw_ptr() as usize;
	let cmd_loop = mainloop.downgrade();
	let cmd_stream = stream.clone();
	let _attached = rx.attach(mainloop.loop_(), move |cmd| match cmd {
		Command::Return(buffer) => {
			if live.lock().unwrap().contains(&buffer) {
				unsafe {
					pw::sys::pw_stream_queue_buffer(raw_stream as *mut _, buffer as *mut pw::sys::pw_buffer);
				}
			}
		},
		Command::SetActive(active) => {
			if let Err(e) = cmd_stream.set_active(active) {
				tracing::warn!("pw_stream_set_active({active}): {e}");
			}
		},
		Command::UseShm => {
			tracing::warn!("Can't use the compositor's GPU buffers; capturing through shared memory instead.");
			let shm_offer = FormatOffer {
				only_shm: true,
				..offer.clone()
			};
			let result = build_enum_formats(&shm_offer)
				.map_err(|e| e.to_string())
				.and_then(|formats| {
					let mut params: Vec<&Pod> = formats.iter().map(|b| Pod::from_bytes(b).unwrap()).collect();
					reconnecting.set(true);
					cmd_stream.disconnect().map_err(|e| e.to_string())?;
					cmd_stream
						.connect(
							spa::utils::Direction::Input,
							Some(node_id),
							pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
							&mut params,
						)
						.map_err(|e| e.to_string())
				});
			if let Err(e) = result {
				tracing::error!("Reconnecting the capture with shared memory failed: {e}");
				if let Some(l) = cmd_loop.upgrade() {
					l.quit();
				}
			}
		},
		Command::Quit => {
			if let Some(l) = cmd_loop.upgrade() {
				l.quit();
			}
		},
	});

	let _ = started.send(Ok(()));
	mainloop.run();
	tracing::debug!("PipeWire loop exited.");

	// Frames still out there hold buffers of this stream; make sure their
	// return finds nothing to requeue.
	drop(shared.mailbox.lock().unwrap().latest.take());
	let _ = stream.disconnect();
	Ok(())
}

fn on_format(stream: &pw::stream::Stream, state: &mut StreamState, param: &Pod) -> Result<()> {
	let (media_type, media_subtype) = spa::param::format_utils::parse_format(param).map_err(|e| anyhow!("{e:?}"))?;
	if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
		return Err(anyhow!("not raw video"));
	}
	let mut info = VideoInfoRaw::default();
	info.parse(param).map_err(|e| anyhow!("parsing VideoInfoRaw: {e:?}"))?;

	let modifier = match modifier_state(param) {
		ModifierState::Absent if state.offer.allow_shm || state.offer.only_shm => None,
		ModifierState::Absent => {
			state.format = None;
			return Err(anyhow!("producer chose a format without DMA-BUF modifier"));
		},
		ModifierState::Unfixed(n) => {
			// Two-step DMA-BUF negotiation: the producer picks the modifier
			// and sends the format again. Allocating now would fail.
			tracing::debug!("Format with {n} candidate modifiers; waiting for the producer to fixate one.");
			state.format = None;
			return Ok(());
		},
		ModifierState::Fixed(m) => Some(m),
	};
	let offered = modifier.and_then(|modifier| state.offer.modifiers.iter().find(|m| m.modifier == modifier).copied());
	let size = info.size();
	let drm_fourcc = spa_to_drm(info.format()).ok_or_else(|| anyhow!("unsupported format {:?}", info.format()))?;
	state.generation += 1;
	let negotiated = NegotiatedFormat {
		format: info.format(),
		drm_fourcc,
		width: size.width,
		height: size.height,
		modifier: modifier.unwrap_or(0),
		shm: modifier.is_none(),
		generation: state.generation,
	};
	tracing::info!(
		"Negotiated {:?} {}x{}, {}, framerate {}/{} (max {}/{})",
		negotiated.format,
		negotiated.width,
		negotiated.height,
		match (modifier, offered) {
			(None, _) => "shared memory (frames are copied)".to_string(),
			(Some(modifier), Some(m)) => format!(
				"DMA-BUF modifier {modifier:#x} ({} plane(s), zero-copy: {})",
				m.plane_count, m.zero_copy
			),
			(Some(modifier), None) => format!("DMA-BUF modifier {modifier:#x} (not one we offered)"),
		},
		info.framerate().num,
		info.framerate().denom,
		info.max_framerate().num,
		info.max_framerate().denom,
	);
	state.format = Some(negotiated);

	// blocks must equal the modifier's plane count, or the producer's
	// allocation fails with EINVAL. Leave it out when unknown.
	let blocks = match (modifier, offered) {
		(None, _) => Some(1),
		(Some(_), Some(m)) => Some(m.plane_count as i32),
		(Some(_), None) => None,
	}
	.map(|n| Property::new(spa::sys::SPA_PARAM_BUFFERS_blocks, Value::Int(n)));
	let data_types = if modifier.is_some() {
		1 << spa::sys::SPA_DATA_DmaBuf
	} else {
		(1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr)
	};
	let buffers = serialize(Value::Object(Object {
		type_: SpaTypes::ObjectParamBuffers.as_raw(),
		id: spa::param::ParamType::Buffers.as_raw(),
		properties: blocks
			.into_iter()
			.chain([
				// The mailbox, the pipeline's last frame and the frames in flight
				// each hold one; the producer needs the rest to render into.
				Property::new(
					spa::sys::SPA_PARAM_BUFFERS_buffers,
					Value::Choice(ChoiceValue::Int(Choice(
						ChoiceFlags::empty(),
						ChoiceEnum::Range {
							default: 6,
							min: 3,
							max: 16,
						},
					))),
				),
				Property::new(
					spa::sys::SPA_PARAM_BUFFERS_dataType,
					Value::Choice(ChoiceValue::Int(Choice(
						ChoiceFlags::empty(),
						ChoiceEnum::Flags {
							default: data_types,
							flags: vec![data_types],
						},
					))),
				),
			])
			.collect(),
	}))?;
	let header_meta = serialize(Value::Object(Object {
		type_: SpaTypes::ObjectParamMeta.as_raw(),
		id: spa::param::ParamType::Meta.as_raw(),
		properties: vec![
			Property::new(spa::sys::SPA_PARAM_META_type, Value::Id(Id(spa::sys::SPA_META_Header))),
			Property::new(
				spa::sys::SPA_PARAM_META_size,
				Value::Int(std::mem::size_of::<spa::sys::spa_meta_header>() as i32),
			),
		],
	}))?;
	let mut params = [
		Pod::from_bytes(&buffers).unwrap(),
		Pod::from_bytes(&header_meta).unwrap(),
	];
	stream.update_params(&mut params).context("pw_stream_update_params")?;
	Ok(())
}

fn on_process(stream: &pw::stream::Stream, state: &mut StreamState) {
	// Take the newest buffer and give older ones straight back.
	let mut newest: *mut pw::sys::pw_buffer = std::ptr::null_mut();
	loop {
		let b = unsafe { stream.dequeue_raw_buffer() };
		if b.is_null() {
			break;
		}
		if !newest.is_null() {
			unsafe { stream.queue_raw_buffer(newest) };
		}
		newest = b;
	}
	if newest.is_null() {
		return;
	}

	let requeue = |b| unsafe { stream.queue_raw_buffer(b) };
	let Some(format) = state.format else {
		requeue(newest);
		return;
	};

	let spa_buffer = unsafe { &*(*newest).buffer };
	if header_corrupted(spa_buffer) {
		tracing::trace!("Skipping a corrupted buffer.");
		requeue(newest);
		return;
	}
	let datas = unsafe { std::slice::from_raw_parts(spa_buffer.datas, spa_buffer.n_datas as usize) };
	let Some(first) = datas.first() else {
		requeue(newest);
		return;
	};
	let chunk = unsafe { &*first.chunk };
	if chunk.size == 0 || chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
		// The producer had nothing new (e.g. a cursor-only update without
		// embedded cursor), or the data is bad.
		requeue(newest);
		return;
	}

	let (payload, guard) = match first.type_ {
		spa::sys::SPA_DATA_DmaBuf => {
			let planes: Vec<Plane> = datas
				.iter()
				.map(|d| {
					let c = unsafe { &*d.chunk };
					Plane {
						offset: c.offset as u64,
						stride: c.stride.max(0) as u64,
					}
				})
				.collect();
			// Distinct fds per plane would need a multi-fd import; KWin puts
			// all planes in one buffer object.
			let fd = match unsafe { BorrowedFd::borrow_raw(first.fd as i32) }.try_clone_to_owned() {
				Ok(fd) => fd,
				Err(e) => {
					tracing::warn!("dup of DMA-BUF fd failed: {e}");
					requeue(newest);
					return;
				},
			};
			let guard = ReturnGuard {
				tx: state.tx.clone(),
				buffer: newest as usize,
			};
			(
				FramePayload::DmaBuf {
					buffer_key: newest as usize,
					fd,
					planes,
				},
				Some(guard),
			)
		},
		spa::sys::SPA_DATA_MemFd | spa::sys::SPA_DATA_MemPtr if !first.data.is_null() => {
			// Copy the frame out, so the producer gets its buffer back at once.
			let stride = chunk.stride.max(0) as usize;
			let offset = (chunk.offset as usize).min(first.maxsize as usize);
			let size = (chunk.size as usize).min(first.maxsize as usize - offset);
			if stride < format.width as usize * 4 || size < stride * (format.height as usize - 1) {
				tracing::warn!("Shared-memory frame too small ({size} bytes, stride {stride}); skipping.");
				requeue(newest);
				return;
			}
			let data = unsafe { std::slice::from_raw_parts((first.data as *const u8).add(offset), size) }.to_vec();
			requeue(newest);
			(FramePayload::Shm { data, stride }, None)
		},
		other => {
			tracing::warn!("Unsupported buffer type {other}; skipping.");
			requeue(newest);
			return;
		},
	};

	if !state.logged_first {
		state.logged_first = true;
		match &payload {
			FramePayload::DmaBuf { planes, .. } => tracing::info!(
				"First frame: DMA-BUF, {} plane(s), stride {}, offset {}",
				planes.len(),
				planes[0].stride,
				planes[0].offset
			),
			FramePayload::Shm { stride, data } => {
				tracing::info!("First frame: shared memory, stride {stride}, {} bytes", data.len())
			},
		}
	}

	state.sequence += 1;
	let frame = CapturedFrame {
		format,
		payload,
		sequence: state.sequence,
		captured_at: Instant::now(),
		_guard: guard,
	};

	let replaced = {
		let mut mailbox = state.shared.mailbox.lock().unwrap();
		mailbox.latest.replace(Arc::new(frame))
	};
	state.shared.ready.notify_all();
	// Dropping the replaced frame sends its buffer back through the channel;
	// it is requeued on the next loop iteration.
	drop(replaced);
}

fn header_corrupted(buffer: &spa::sys::spa_buffer) -> bool {
	let metas = unsafe { std::slice::from_raw_parts(buffer.metas, buffer.n_metas as usize) };
	metas.iter().any(|m| {
		m.type_ == spa::sys::SPA_META_Header
			&& m.size as usize >= std::mem::size_of::<spa::sys::spa_meta_header>()
			&& unsafe { (*(m.data as *const spa::sys::spa_meta_header)).flags }
				& spa::sys::SPA_META_HEADER_FLAG_CORRUPTED
				!= 0
	})
}

enum ModifierState {
	/// No modifier: not a DMA-BUF format.
	Absent,
	/// Still a choice of this many modifiers; the producer will fixate it.
	Unfixed(usize),
	Fixed(u64),
}

fn modifier_state(param: &Pod) -> ModifierState {
	use pw::spa::pod::deserialize::PodDeserializer;
	let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_any_from(param.as_bytes()) else {
		return ModifierState::Absent;
	};
	let Some(prop) = obj
		.properties
		.iter()
		.find(|p| p.key == FormatProperties::VideoModifier.as_raw())
	else {
		return ModifierState::Absent;
	};
	match &prop.value {
		Value::Long(m) => ModifierState::Fixed(*m as u64),
		Value::Choice(ChoiceValue::Long(Choice(_, choice))) => match choice {
			ChoiceEnum::None(m) => ModifierState::Fixed(*m as u64),
			ChoiceEnum::Enum { alternatives, .. } if alternatives.len() == 1 => {
				ModifierState::Fixed(alternatives[0] as u64)
			},
			ChoiceEnum::Enum { alternatives, .. } => ModifierState::Unfixed(alternatives.len()),
			_ => ModifierState::Unfixed(0),
		},
		_ => ModifierState::Absent,
	}
}

/// SPA video format → DRM fourcc (little endian naming flip).
pub fn spa_to_drm(format: VideoFormat) -> Option<u32> {
	use pixelforge::encoder::external::drm_format::*;
	Some(match format {
		VideoFormat::BGRx => XRGB8888,
		VideoFormat::BGRA => ARGB8888,
		VideoFormat::RGBx => XBGR8888,
		VideoFormat::RGBA => ABGR8888,
		_ => return None,
	})
}

/// DRM fourcc → the SPA formats that carry it (with and without alpha).
pub fn drm_to_spa(fourcc: u32) -> Vec<VideoFormat> {
	use pixelforge::encoder::external::drm_format::*;
	match fourcc {
		XRGB8888 | ARGB8888 => vec![VideoFormat::BGRx, VideoFormat::BGRA],
		XBGR8888 | ABGR8888 => vec![VideoFormat::RGBx, VideoFormat::RGBA],
		_ => vec![],
	}
}

fn serialize(value: Value) -> Result<Vec<u8>> {
	Ok(
		spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &value)
			.map_err(|e| anyhow!("serializing pod: {e:?}"))?
			.0
			.into_inner(),
	)
}

/// EnumFormats in preference order: every SPA format with only the zero-copy
/// modifiers, then every format with all importable ones. The producer takes
/// the first it can allocate. Within one list it lets the driver pick, and
/// the driver prefers DCC layouts the encoder can only copy from.
fn build_enum_formats(offer: &FormatOffer) -> Result<Vec<Vec<u8>>> {
	if offer.only_shm {
		return offer
			.formats
			.iter()
			.map(|&format| enum_format(offer, format, None))
			.collect();
	}
	if offer.modifiers.is_empty() && !offer.allow_shm {
		return Err(anyhow!("no importable DMA-BUF modifiers"));
	}
	let zero_copy: Vec<i64> = offer
		.modifiers
		.iter()
		.filter(|m| m.zero_copy)
		.map(|m| m.modifier as i64)
		.collect();
	let all: Vec<i64> = offer.modifiers.iter().map(|m| m.modifier as i64).collect();
	let mut tiers = Vec::new();
	if !zero_copy.is_empty() {
		tiers.push(zero_copy);
	}
	if tiers.first() != Some(&all) {
		tiers.push(all);
	}

	let mut out = Vec::new();
	for modifiers in tiers.iter().filter(|m| !m.is_empty()) {
		for &format in &offer.formats {
			out.push(enum_format(offer, format, Some(modifiers))?);
		}
	}
	// Last resort: shared memory, copied on the CPU.
	if offer.allow_shm {
		for &format in &offer.formats {
			out.push(enum_format(offer, format, None)?);
		}
	}
	Ok(out)
}

fn enum_format(offer: &FormatOffer, format: VideoFormat, modifiers: Option<&[i64]>) -> Result<Vec<u8>> {
	let (w, h) = offer.size_hint;
	{
		let modifier = modifiers.map(|modifiers| Property {
			key: FormatProperties::VideoModifier.as_raw(),
			flags: PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE,
			value: Value::Choice(ChoiceValue::Long(Choice(
				ChoiceFlags::empty(),
				ChoiceEnum::Enum {
					default: modifiers[0],
					alternatives: modifiers.to_vec(),
				},
			))),
		});
		let properties: Vec<Property> = vec![
			Property::new(
				FormatProperties::MediaType.as_raw(),
				Value::Id(Id(MediaType::Video.as_raw())),
			),
			Property::new(
				FormatProperties::MediaSubtype.as_raw(),
				Value::Id(Id(MediaSubtype::Raw.as_raw())),
			),
			Property::new(FormatProperties::VideoFormat.as_raw(), Value::Id(Id(format.as_raw()))),
			Property::new(
				FormatProperties::VideoSize.as_raw(),
				Value::Choice(ChoiceValue::Rectangle(Choice(
					ChoiceFlags::empty(),
					ChoiceEnum::Range {
						default: Rectangle {
							width: w.max(1),
							height: h.max(1),
						},
						min: Rectangle { width: 1, height: 1 },
						max: Rectangle {
							width: 8192,
							height: 8192,
						},
					},
				))),
			),
			Property::new(
				FormatProperties::VideoFramerate.as_raw(),
				Value::Fraction(Fraction { num: 0, denom: 1 }),
			),
			Property::new(
				FormatProperties::VideoMaxFramerate.as_raw(),
				Value::Choice(ChoiceValue::Fraction(Choice(
					ChoiceFlags::empty(),
					ChoiceEnum::Range {
						default: Fraction {
							num: offer.max_fps,
							denom: 1,
						},
						min: Fraction { num: 1, denom: 1 },
						max: Fraction {
							num: offer.max_fps,
							denom: 1,
						},
					},
				))),
			),
		]
		.into_iter()
		.chain(modifier)
		.collect();
		serialize(Value::Object(Object {
			type_: SpaTypes::ObjectParamFormat.as_raw(),
			id: spa::param::ParamType::EnumFormat.as_raw(),
			properties,
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use pw::spa::pod::deserialize::PodDeserializer;

	fn modifiers_of(pod: &[u8]) -> Vec<i64> {
		let (_, Value::Object(obj)) = PodDeserializer::deserialize_any_from(pod).unwrap() else {
			panic!("not an object")
		};
		let prop = obj
			.properties
			.iter()
			.find(|p| p.key == FormatProperties::VideoModifier.as_raw())
			.unwrap();
		assert!(
			prop.flags
				.contains(PropertyFlags::MANDATORY | PropertyFlags::DONT_FIXATE)
		);
		match &prop.value {
			Value::Choice(ChoiceValue::Long(Choice(_, ChoiceEnum::Enum { alternatives, .. }))) => alternatives.clone(),
			v => panic!("unexpected {v:?}"),
		}
	}

	#[test]
	fn zero_copy_tier_comes_first() {
		let m = |modifier, plane_count, zero_copy| OfferedModifier {
			modifier,
			plane_count,
			zero_copy,
		};
		let offer = FormatOffer {
			formats: vec![VideoFormat::BGRx, VideoFormat::BGRA],
			modifiers: vec![
				m(0x200000018801b03, 1, true),
				m(0, 1, true),
				m(0x20000001896bb03, 2, false),
			],
			max_fps: 60,
			size_hint: (1920, 1080),
			allow_shm: true,
			only_shm: false,
		};
		let pods = build_enum_formats(&offer).unwrap();
		// Two DMA-BUF tiers, then shared memory, each for both formats.
		assert_eq!(pods.len(), 6);
		assert!(!has_modifier(&pods[4]) && !has_modifier(&pods[5]));
		assert_eq!(modifiers_of(&pods[0]), vec![0x200000018801b03, 0]);
		assert_eq!(modifiers_of(&pods[1]), vec![0x200000018801b03, 0]);
		assert_eq!(modifiers_of(&pods[2]), vec![0x200000018801b03, 0, 0x20000001896bb03]);
	}

	#[test]
	fn single_tier_when_all_zero_copy() {
		let offer = FormatOffer {
			formats: vec![VideoFormat::BGRx],
			modifiers: vec![OfferedModifier {
				modifier: 0,
				plane_count: 1,
				zero_copy: true,
			}],
			max_fps: 60,
			size_hint: (1, 1),
			allow_shm: false,
			only_shm: false,
		};
		assert_eq!(build_enum_formats(&offer).unwrap().len(), 1);
		let only_shm = FormatOffer {
			only_shm: true,
			..offer
		};
		let pods = build_enum_formats(&only_shm).unwrap();
		assert_eq!(pods.len(), 1);
		assert!(!has_modifier(&pods[0]));
	}

	fn has_modifier(pod: &[u8]) -> bool {
		let (_, Value::Object(obj)) = PodDeserializer::deserialize_any_from(pod).unwrap() else {
			panic!("not an object")
		};
		obj.properties
			.iter()
			.any(|p| p.key == FormatProperties::VideoModifier.as_raw())
	}
}

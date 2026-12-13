//! Captures the desktop's sound through PipeWire.
//!
//! A thread of its own connects to the PipeWire daemon (the portal's remote
//! only sees the screen) and records the monitor of an output into a sample
//! queue:
//! - with host audio, the monitor of the current default output, so the host
//!   keeps playing;
//! - without, a virtual sink `luna` that luna makes the default output for the
//!   session, so the host goes silent. WirePlumber moves the playing apps to
//!   it. The previous default comes back when the capture stops, and is kept
//!   in `$XDG_STATE_HOME/luna/audio_default` until then, so a crash doesn't
//!   lose it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::spa;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::pod::Pod;
use pw::types::ObjectType;

use super::{AudioChannels, SAMPLE_RATE};

/// Node name of the virtual sink.
const SINK_NAME: &str = "luna";
/// The metadata key WirePlumber keeps the user's default output in.
const DEFAULT_SINK_KEY: &str = "default.configured.audio.sink";
/// The most sound the queue holds; older samples are dropped. Keeps latency
/// bounded when the encoder falls behind the capture's clock.
const MAX_QUEUE: Duration = Duration::from_millis(60);
/// How long restoring the default output may take when stopping.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(1);

/// What [`SampleQueue::pop_frame`] got.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Pop {
	Frame,
	Timeout,
	/// The capture stopped.
	Closed,
}

/// Interleaved f32 samples from the capture thread to the encoder.
pub(crate) struct SampleQueue {
	state: Mutex<QueueState>,
	ready: Condvar,
	capacity: usize,
}

#[derive(Default)]
struct QueueState {
	samples: VecDeque<f32>,
	closed: bool,
	dropped: u64,
}

impl SampleQueue {
	fn new(capacity: usize) -> Self {
		Self {
			state: Mutex::default(),
			ready: Condvar::new(),
			capacity,
		}
	}

	fn push(&self, samples: impl IntoIterator<Item = f32>) {
		let mut state = self.state.lock().unwrap();
		state.samples.extend(samples);
		let excess = state.samples.len().saturating_sub(self.capacity);
		if excess > 0 {
			state.samples.drain(..excess);
			state.dropped += excess as u64;
			if state.dropped == excess as u64 {
				tracing::debug!("The audio encoder fell behind; dropping the oldest samples.");
			}
		}
		self.ready.notify_one();
	}

	fn close(&self) {
		self.state.lock().unwrap().closed = true;
		self.ready.notify_all();
	}

	pub fn clear(&self) {
		self.state.lock().unwrap().samples.clear();
	}

	/// Fill `frame` with the oldest samples, waiting up to `timeout` for
	/// enough of them.
	pub fn pop_frame(&self, frame: &mut [f32], timeout: Duration) -> Pop {
		let deadline = Instant::now() + timeout;
		let mut state = self.state.lock().unwrap();
		loop {
			if state.samples.len() >= frame.len() {
				let len = frame.len();
				for (out, sample) in frame.iter_mut().zip(state.samples.drain(..len)) {
					*out = sample;
				}
				return Pop::Frame;
			}
			if state.closed {
				return Pop::Closed;
			}
			let now = Instant::now();
			if now >= deadline {
				return Pop::Timeout;
			}
			state = self.ready.wait_timeout(state, deadline - now).unwrap().0;
		}
	}
}

enum Command {
	Quit,
}

/// What the PipeWire thread does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
	/// Record the default output's monitor; the host keeps playing.
	HostAudio,
	/// Make luna's sink the default output and record it.
	VirtualSink,
	/// Only give back a default output a crashed luna left switched.
	RestoreOnly,
}

/// A running capture. Dropping it stops the capture and gives the host its
/// default output back.
pub(crate) struct AudioCapture {
	queue: Arc<SampleQueue>,
	tx: pw::channel::Sender<Command>,
	thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
	/// Start capturing `channels` at 48 kHz, in quanta of `frame_samples`
	/// (per channel). Without `host_audio`, the host goes silent.
	pub fn start(channels: AudioChannels, frame_samples: u32, host_audio: bool) -> Result<Self> {
		let mode = if host_audio { Mode::HostAudio } else { Mode::VirtualSink };
		Self::spawn(channels, frame_samples, mode)
	}

	fn spawn(channels: AudioChannels, frame_samples: u32, mode: Mode) -> Result<Self> {
		let capacity = channels as usize * (SAMPLE_RATE as usize * MAX_QUEUE.as_millis() as usize / 1000);
		let queue = Arc::new(SampleQueue::new(capacity));
		let (tx, rx) = pw::channel::channel::<Command>();
		let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<(), String>>();

		let thread_queue = queue.clone();
		let thread = std::thread::Builder::new()
			.name("pipewire-audio".into())
			.spawn(move || {
				let options = Options {
					channels,
					frame_samples,
					mode,
				};
				if let Err(e) = run(options, thread_queue.clone(), rx, &started_tx) {
					tracing::warn!("Audio capture failed: {e:#}");
					let _ = started_tx.send(Err(format!("{e:#}")));
				}
				thread_queue.close();
			})
			.context("spawning the PipeWire audio thread")?;

		match started_rx.recv() {
			Ok(Ok(())) => {},
			Ok(Err(e)) => return Err(anyhow!(e)),
			Err(_) => return Err(anyhow!("the PipeWire audio thread exited during startup")),
		}
		Ok(Self {
			queue,
			tx,
			thread: Some(thread),
		})
	}

	pub fn queue(&self) -> &SampleQueue {
		&self.queue
	}
}

impl Drop for AudioCapture {
	fn drop(&mut self) {
		let _ = self.tx.send(Command::Quit);
		if let Some(thread) = self.thread.take() {
			let _ = thread.join();
		}
	}
}

/// If a luna that crashed left its sink as the default output, give the
/// previous one back. Waits for PipeWire (at most a few seconds).
pub fn restore_saved_default() {
	if !saved_default_path().exists() {
		return;
	}
	tracing::debug!("Restoring the default output a previous luna left switched.");
	match AudioCapture::spawn(AudioChannels::Stereo, 240, Mode::RestoreOnly) {
		Ok(mut capture) => {
			// The thread quits by itself once restored; don't ask it to.
			if let Some(thread) = capture.thread.take() {
				let _ = thread.join();
			}
		},
		Err(e) => tracing::warn!("Couldn't restore the default output: {e:#}"),
	}
}

struct Options {
	channels: AudioChannels,
	frame_samples: u32,
	mode: Mode,
}

/// Where the previous default output is kept while luna's sink is the
/// default.
fn saved_default_path() -> PathBuf {
	crate::config::state_dir().join("audio_default")
}

/// `(type, value)` of a metadata property.
type MetadataValue = (Option<String>, String);

fn names_luna_sink(value: &MetadataValue) -> bool {
	value.1.contains(&format!("\"{SINK_NAME}\""))
}

type Seq = pw::spa::utils::result::AsyncSeq;

/// The thread's progress towards luna's sink being the default output, and
/// back.
struct DefaultSwitch {
	mode: Mode,
	metadata: Option<pw::metadata::Metadata>,
	metadata_listener: Option<pw::metadata::MetadataListener>,
	/// The roundtrip after which all globals were seen.
	enumerated: Option<Seq>,
	/// The roundtrip after which the metadata's properties were seen.
	read: Option<Seq>,
	/// The current default output is known.
	ready: bool,
	/// The default output key as first seen.
	observed: Option<MetadataValue>,
	sink_seen: bool,
	/// The value to restore (`None`: the key was unset), once switched.
	previous: Option<Option<MetadataValue>>,
	stream_connected: bool,
	/// The roundtrip after which the thread quits.
	quit: Option<Seq>,
}

fn run(
	options: Options,
	queue: Arc<SampleQueue>,
	rx: pw::channel::Receiver<Command>,
	started: &std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<()> {
	pw::init();
	let mainloop = pw::main_loop::MainLoopRc::new(None).context("pw_main_loop_new")?;
	let context = pw::context::ContextRc::new(&mainloop, None).context("pw_context_new")?;
	let core = context.connect_rc(None).context("connecting to PipeWire")?;
	let registry = core.get_registry_rc().context("pw_core_get_registry")?;
	let mode = options.mode;

	let mut props = pw::properties::properties! {
		*pw::keys::MEDIA_TYPE => "Audio",
		*pw::keys::MEDIA_CATEGORY => "Capture",
		*pw::keys::MEDIA_ROLE => "Music",
		*pw::keys::NODE_NAME => "luna-audio-capture",
		*pw::keys::APP_NAME => "luna",
		*pw::keys::STREAM_CAPTURE_SINK => "true",
		*pw::keys::NODE_LATENCY => format!("{}/{SAMPLE_RATE}", options.frame_samples),
	};
	if mode == Mode::VirtualSink {
		props.insert(*pw::keys::TARGET_OBJECT, SINK_NAME);
	}
	let stream = pw::stream::StreamRc::new(core.clone(), "luna-audio", props).context("pw_stream_new")?;

	let stream_queue = queue.clone();
	let _stream_listener = stream
		.add_local_listener_with_user_data(())
		.state_changed(|_, _, old, new| tracing::debug!("Audio capture state: {old:?} -> {new:?}"))
		.param_changed(move |_, _, id, param| {
			if id != spa::param::ParamType::Format.as_raw() {
				return;
			}
			let Some(param) = param else { return };
			let mut info = AudioInfoRaw::new();
			if info.parse(param).is_ok() {
				tracing::debug!(
					"Audio capture format: {:?}, {} Hz, {} channels.",
					info.format(),
					info.rate(),
					info.channels()
				);
			}
		})
		.process(move |stream, _| {
			let Some(mut buffer) = stream.dequeue_buffer() else {
				return;
			};
			let Some(data) = buffer.datas_mut().first_mut() else {
				return;
			};
			let offset = data.chunk().offset() as usize;
			let size = data.chunk().size() as usize;
			if let Some(bytes) = data.data()
				&& let Some(bytes) = bytes.get(offset..offset + size)
			{
				stream_queue.push(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
			}
		})
		.register()
		.context("registering the audio stream listener")?;

	let format = audio_format(options.channels)?;
	let connect_stream: Rc<dyn Fn()> = {
		let stream = stream.clone();
		Rc::new(move || {
			let result = Pod::from_bytes(&format).context("format pod").and_then(|pod| {
				stream
					.connect(
						spa::utils::Direction::Input,
						None,
						pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
						&mut [pod],
					)
					.context("pw_stream_connect")
			});
			if let Err(e) = result {
				tracing::warn!("Couldn't start the audio capture: {e:#}");
			}
		})
	};

	let _sink = match mode {
		Mode::HostAudio => {
			connect_stream();
			None
		},
		Mode::VirtualSink => Some(
			core.create_object::<pw::node::Node>(
				"adapter",
				&pw::properties::properties! {
					"factory.name" => "support.null-audio-sink",
					*pw::keys::NODE_NAME => SINK_NAME,
					*pw::keys::NODE_DESCRIPTION => "Moonlight (luna)",
					*pw::keys::MEDIA_CLASS => "Audio/Sink",
					"audio.rate" => SAMPLE_RATE.to_string(),
					"audio.channels" => (options.channels as u32).to_string(),
					"audio.position" => options.channels.position_names(),
					"object.linger" => "false",
				},
			)
			.context("creating the virtual sink")?,
		),
		Mode::RestoreOnly => None,
	};

	let switch = Rc::new(RefCell::new(DefaultSwitch {
		mode,
		metadata: None,
		metadata_listener: None,
		enumerated: None,
		read: None,
		ready: false,
		observed: None,
		sink_seen: false,
		previous: None,
		stream_connected: mode == Mode::HostAudio,
		quit: None,
	}));

	let _registry_listener = {
		let switch = switch.clone();
		let registry_weak = registry.downgrade();
		let core = core.clone();
		let connect_stream = connect_stream.clone();
		registry
			.add_listener_local()
			.global(move |global| {
				if mode == Mode::HostAudio {
					return;
				}
				let prop = |key: &str| global.props.and_then(|p| p.get(key));
				match global.type_ {
					ObjectType::Metadata if prop("metadata.name") == Some("default") => {
						let Some(registry) = registry_weak.upgrade() else {
							return;
						};
						let metadata: pw::metadata::Metadata = match registry.bind(global) {
							Ok(metadata) => metadata,
							Err(e) => {
								tracing::warn!("Couldn't bind PipeWire's default metadata: {e}");
								return;
							},
						};
						let listener_switch = switch.clone();
						let listener = metadata
							.add_listener_local()
							.property(move |subject, key, type_, value| {
								let mut switch = listener_switch.borrow_mut();
								if subject == 0 && key == Some(DEFAULT_SINK_KEY) && !switch.ready {
									switch.observed = value.map(|v| (type_.map(str::to_owned), v.to_owned()));
								}
								0
							})
							.register();
						let mut switch = switch.borrow_mut();
						switch.metadata = Some(metadata);
						switch.metadata_listener = Some(listener);
					},
					ObjectType::Node if mode == Mode::VirtualSink && prop(*pw::keys::NODE_NAME) == Some(SINK_NAME) => {
						switch.borrow_mut().sink_seen = true;
						advance(&switch, &core, &*connect_stream);
					},
					_ => {},
				}
			})
			.register()
	};

	let _core_listener = {
		let switch = switch.clone();
		let core_weak = core.downgrade();
		let connect_stream = connect_stream.clone();
		let mainloop_weak = mainloop.downgrade();
		core.add_listener_local()
			.done(move |id, seq| {
				if id != pw::core::PW_ID_CORE {
					return;
				}
				let Some(core) = core_weak.upgrade() else { return };
				{
					let mut state = switch.borrow_mut();
					if state.quit == Some(seq) {
						if let Some(mainloop) = mainloop_weak.upgrade() {
							mainloop.quit();
						}
						return;
					}
					if state.enumerated == Some(seq) {
						// The metadata (if any) is bound now; one more roundtrip
						// brings its properties.
						state.read = core.sync(0).ok();
						return;
					}
					if state.read != Some(seq) {
						return;
					}
					state.ready = true;
				}
				advance(&switch, &core, &*connect_stream);
			})
			.error(|id, seq, res, message| {
				tracing::warn!("PipeWire error (audio): id {id} seq {seq} res {res}: {message}");
			})
			.register()
	};
	if mode != Mode::HostAudio {
		switch.borrow_mut().enumerated = Some(core.sync(0).context("pw_core_sync")?);
	}

	let _attached = {
		let mainloop_weak = mainloop.downgrade();
		let switch = switch.clone();
		let core = core.clone();
		rx.attach(mainloop.loop_(), move |Command::Quit| {
			let Some(mainloop) = mainloop_weak.upgrade() else {
				return;
			};
			let mut state = switch.borrow_mut();
			match (state.previous.take(), &state.metadata) {
				(Some(previous), Some(metadata)) => {
					restore_default(metadata, previous);
					// Quit once the server has the restore.
					match core.sync(0) {
						Ok(seq) => state.quit = Some(seq),
						Err(_) => mainloop.quit(),
					}
				},
				_ => mainloop.quit(),
			}
		})
	};
	// Don't wait forever for a server that doesn't answer.
	let watchdog = {
		let mainloop_weak = mainloop.downgrade();
		let switch = switch.clone();
		let started = Instant::now();
		mainloop.loop_().add_timer(move |_| {
			let state = switch.borrow();
			let stuck = state.quit.is_some() || (mode == Mode::RestoreOnly && started.elapsed() > RESTORE_TIMEOUT * 3);
			if stuck && let Some(mainloop) = mainloop_weak.upgrade() {
				tracing::warn!("PipeWire didn't answer in time while restoring the default output.");
				mainloop.quit();
			}
		})
	};
	let _ = watchdog.update_timer(Some(RESTORE_TIMEOUT), Some(RESTORE_TIMEOUT));

	let _ = started.send(Ok(()));
	mainloop.run();
	tracing::debug!("Audio capture loop exited.");
	let _ = stream.disconnect();
	Ok(())
}

/// Called when the current default output is known and when luna's sink
/// appears: switch the default output to the sink and start recording (or,
/// for [`Mode::RestoreOnly`], restore and quit).
fn advance(switch: &Rc<RefCell<DefaultSwitch>>, core: &pw::core::CoreRc, connect_stream: &dyn Fn()) {
	let mut state = switch.borrow_mut();
	if !state.ready || state.stream_connected || state.quit.is_some() {
		return;
	}
	let path = saved_default_path();
	let observed = state.observed.clone();
	// After a crash, luna's sink is still the configured default and the
	// file has the one before.
	let previous = match observed {
		Some(value) if names_luna_sink(&value) => read_saved_default(&path),
		observed => observed,
	};

	if state.mode == Mode::RestoreOnly {
		if let Some(metadata) = &state.metadata
			&& state.observed.as_ref().is_some_and(names_luna_sink)
		{
			restore_default(metadata, previous);
		} else {
			let _ = std::fs::remove_file(&path);
		}
		state.quit = core.sync(0).ok();
		return;
	}

	let Some(metadata) = &state.metadata else {
		tracing::warn!(
			"PipeWire has no default-output metadata (is WirePlumber running?); the host keeps playing and the stream may be silent."
		);
		state.stream_connected = true;
		drop(state);
		connect_stream();
		return;
	};
	if !state.sink_seen {
		return;
	}

	if let Err(e) = write_saved_default(&path, previous.as_ref()) {
		tracing::warn!("Couldn't save the default output to {}: {e}", path.display());
	}
	let value = format!("{{\"name\":\"{SINK_NAME}\"}}");
	metadata.set_property(0, DEFAULT_SINK_KEY, Some("Spa:String:JSON"), Some(&value));
	tracing::debug!(
		"Default output switched to luna's sink (was {}).",
		previous.as_ref().map_or("unset", |(_, v)| v.as_str())
	);
	state.previous = Some(previous);
	state.stream_connected = true;
	drop(state);
	connect_stream();
}

fn restore_default(metadata: &pw::metadata::Metadata, previous: Option<MetadataValue>) {
	match &previous {
		Some((type_, value)) => metadata.set_property(0, DEFAULT_SINK_KEY, type_.as_deref(), Some(value)),
		None => metadata.set_property(0, DEFAULT_SINK_KEY, None, None),
	}
	tracing::debug!(
		"Default output restored to {}.",
		previous.as_ref().map_or("unset", |(_, v)| v.as_str())
	);
	let _ = std::fs::remove_file(saved_default_path());
}

/// The saved default: one line with the type, one with the value; an empty
/// file for "unset".
fn read_saved_default(path: &Path) -> Option<MetadataValue> {
	let text = std::fs::read_to_string(path).ok()?;
	let (type_, value) = text.split_once('\n')?;
	let value = value.trim_end_matches('\n');
	(!value.is_empty()).then(|| ((!type_.is_empty()).then(|| type_.to_owned()), value.to_owned()))
}

fn write_saved_default(path: &Path, previous: Option<&MetadataValue>) -> std::io::Result<()> {
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir)?;
	}
	let text = match previous {
		Some((type_, value)) => format!("{}\n{value}\n", type_.as_deref().unwrap_or("")),
		None => String::new(),
	};
	std::fs::write(path, text)
}

/// The EnumFormat pod: F32LE at 48 kHz in the client's channel layout.
fn audio_format(channels: AudioChannels) -> Result<Vec<u8>> {
	let mut info = AudioInfoRaw::new();
	info.set_format(AudioFormat::F32LE);
	info.set_rate(SAMPLE_RATE);
	info.set_channels(channels as u32);
	let mut position = [0u32; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
	position[..channels.positions().len()].copy_from_slice(channels.positions());
	info.set_position(position);
	let object = spa::pod::Object {
		type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
		id: spa::param::ParamType::EnumFormat.as_raw(),
		properties: info.into(),
	};
	Ok(spa::pod::serialize::PodSerializer::serialize(
		std::io::Cursor::new(Vec::new()),
		&spa::pod::Value::Object(object),
	)
	.map_err(|e| anyhow!("serializing the audio format: {e:?}"))?
	.0
	.into_inner())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn queue_pops_whole_frames_and_drops_the_oldest() {
		let queue = SampleQueue::new(8);
		let mut frame = [0f32; 4];
		assert_eq!(queue.pop_frame(&mut frame, Duration::ZERO), Pop::Timeout);
		queue.push((0..10).map(|i| i as f32));
		assert_eq!(queue.pop_frame(&mut frame, Duration::ZERO), Pop::Frame);
		assert_eq!(frame, [2.0, 3.0, 4.0, 5.0]);
		assert_eq!(queue.pop_frame(&mut frame, Duration::ZERO), Pop::Frame);
		assert_eq!(frame, [6.0, 7.0, 8.0, 9.0]);
		queue.push([1.0]);
		queue.close();
		assert_eq!(queue.pop_frame(&mut frame, Duration::from_secs(1)), Pop::Closed);
	}

	#[test]
	fn saved_default_round_trips() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("audio_default");
		let value = (
			Some("Spa:String:JSON".to_owned()),
			"{\"name\":\"alsa_output.x\"}".to_owned(),
		);
		write_saved_default(&path, Some(&value)).unwrap();
		assert_eq!(read_saved_default(&path), Some(value));
		write_saved_default(&path, None).unwrap();
		assert_eq!(read_saved_default(&path), None);
	}

	fn configured_default() -> String {
		let out = std::process::Command::new("pw-metadata")
			.args(["0", DEFAULT_SINK_KEY])
			.output()
			.unwrap();
		String::from_utf8_lossy(&out.stdout)
			.lines()
			.find(|l| l.contains("update:"))
			.unwrap_or("")
			.to_owned()
	}

	/// Plays a quiet tone into the virtual sink and checks that it is
	/// captured and that the default output comes back. Needs a running
	/// PipeWire + WirePlumber and `pw-play`:
	/// `cargo test --lib live_capture -- --ignored --nocapture`.
	#[test]
	#[ignore]
	fn live_capture() {
		let before = configured_default();
		let capture = AudioCapture::start(AudioChannels::Stereo, 240, false).unwrap();
		std::thread::sleep(Duration::from_millis(700));
		let during = configured_default();
		assert!(during.contains("\"luna\""), "default output not switched: {during}");

		// A 1 s, 440 Hz tone at -26 dB.
		let dir = tempfile::tempdir().unwrap();
		let wav = dir.path().join("tone.wav");
		let samples: Vec<i16> = (0..48_000)
			.map(|i| ((i as f32 / 48_000.0 * 440.0 * std::f32::consts::TAU).sin() * 0.05 * 32767.0) as i16)
			.collect();
		let mut bytes = Vec::new();
		let data_len = (samples.len() * 2) as u32;
		bytes.extend(b"RIFF");
		bytes.extend((36 + data_len).to_le_bytes());
		bytes.extend(b"WAVEfmt ");
		bytes.extend(16u32.to_le_bytes());
		bytes.extend(1u16.to_le_bytes()); // PCM
		bytes.extend(1u16.to_le_bytes()); // mono
		bytes.extend(48_000u32.to_le_bytes());
		bytes.extend(96_000u32.to_le_bytes());
		bytes.extend(2u16.to_le_bytes());
		bytes.extend(16u16.to_le_bytes());
		bytes.extend(b"data");
		bytes.extend(data_len.to_le_bytes());
		for s in samples {
			bytes.extend(s.to_le_bytes());
		}
		std::fs::write(&wav, bytes).unwrap();
		let mut player = std::process::Command::new("pw-play").arg(&wav).spawn().unwrap();

		capture.queue().clear();
		let mut frame = vec![0f32; 480];
		let (mut frames, mut timeouts, mut peak) = (0, 0, 0f32);
		let start = Instant::now();
		while start.elapsed() < Duration::from_millis(1200) {
			match capture.queue().pop_frame(&mut frame, Duration::from_millis(10)) {
				Pop::Frame => {
					frames += 1;
					peak = frame.iter().fold(peak, |p, s| p.max(s.abs()));
				},
				Pop::Timeout => timeouts += 1,
				Pop::Closed => panic!("capture closed"),
			}
		}
		let _ = player.wait();
		println!("frames {frames}, timeouts {timeouts}, peak {peak}");
		drop(capture);
		std::thread::sleep(Duration::from_millis(300));
		let after = configured_default();
		assert_eq!(after, before, "default output not restored");
		assert!(!saved_default_path().exists());
		assert!(frames > 150, "too few frames: {frames}");
		// WirePlumber may restore a lower volume for pw-play's stream.
		assert!(peak > 0.005, "no tone captured (peak {peak})");
	}

	/// Simulates a crash that left luna's sink as the default output, and
	/// checks that the startup restore brings the previous one back:
	/// `cargo test --lib live_restore -- --ignored --nocapture`.
	#[test]
	#[ignore]
	fn live_restore_after_crash() {
		let before = configured_default();
		let value = before
			.split("value:'")
			.nth(1)
			.and_then(|v| v.split('\'').next())
			.expect("a configured default output")
			.to_owned();
		write_saved_default(&saved_default_path(), Some(&(Some("Spa:String:JSON".into()), value))).unwrap();
		let status = std::process::Command::new("pw-metadata")
			.args(["0", DEFAULT_SINK_KEY, "{\"name\":\"luna\"}", "Spa:String:JSON"])
			.output()
			.unwrap();
		assert!(status.status.success());
		assert!(configured_default().contains("\"luna\""));

		let start = Instant::now();
		restore_saved_default();
		println!("restored in {:?}", start.elapsed());
		std::thread::sleep(Duration::from_millis(200));
		assert_eq!(configured_default(), before);
		assert!(!saved_default_path().exists());
	}
}

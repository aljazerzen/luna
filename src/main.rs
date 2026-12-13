//! luna: stream a screen or window to Moonlight.
//!
//!   luna             share what you pick in the portal dialog
//!   luna --reselect  forget the saved selection and pick again

use std::io::IsTerminal;
use std::time::Duration;

use anyhow::{Context, Result};
use async_shutdown::ShutdownManager;
use clap::Parser;
use pixelforge::{BitDepth, ChromaFormat, Codec};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;

use luna::ShutdownReason;
use luna::capture::ScreenCapture;
use luna::clients::ClientManager;
use luna::config::Config;
use luna::discovery::MdnsDiscovery;
use luna::gpu::GpuContext;
use luna::rtsp::RtspServer;
use luna::session::manager::SessionManager;
use luna::webserver::Webserver;

#[derive(Parser, Debug)]
#[command(version, about = "Stream a screen or window to Moonlight.")]
struct Args {
	/// Forget the saved screen/window selection and show the picker again.
	#[arg(long)]
	reselect: bool,

	/// Forget all paired clients.
	#[arg(long)]
	unpair_all: bool,

	/// Host name shown in Moonlight (default: this computer's name).
	#[arg(long)]
	name: Option<String>,

	/// Address to listen on. `::` listens on IPv4 and IPv6.
	#[arg(long, default_value = "0.0.0.0")]
	address: String,
}

// Moonlight's `ServerCodecModeSupport` bits.
const CODEC_H264: u32 = 0x0000_0001;
const CODEC_HEVC: u32 = 0x0000_0100;
const CODEC_AV1_MAIN8: u32 = 0x0001_0000;

fn main() -> Result<()> {
	// What a user needs to know is printed; logging is for when things go
	// wrong (RUST_LOG=luna=debug for details).
	tracing_subscriber::fmt()
		.with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,pixelforge=error".into()))
		.with_ansi(std::io::stderr().is_terminal())
		.with_writer(std::io::stderr)
		.init();
	let args = Args::parse();

	tokio::runtime::Builder::new_multi_thread()
		.enable_all()
		.build()
		.context("starting the async runtime")?
		.block_on(run(args))
}

async fn run(args: Args) -> Result<()> {
	let defaults = Config::default();
	let mut config = Config {
		address: args.address,
		name: args.name.unwrap_or(defaults.name.clone()),
		..defaults
	};
	check_ports_free(&config)?;
	// If a previous luna crashed while streaming, the desktop's sound still
	// goes to its (now gone) virtual output.
	std::thread::Builder::new()
		.name("audio-restore".into())
		.spawn(luna::session::stream::audio::restore_saved_default)?;

	// The encoder's GPU decides which buffers to ask the compositor for.
	let gpu = GpuContext::new();
	let video = gpu
		.video_context()
		.map_err(anyhow::Error::msg)
		.context("creating a Vulkan Video context (luna needs a GPU with Vulkan Video encoding)")?;
	let supported_codecs = [
		(Codec::H264, CODEC_H264),
		(Codec::H265, CODEC_HEVC),
		(Codec::AV1, CODEC_AV1_MAIN8),
	]
	.into_iter()
	.filter(|&(codec, _)| video.supports_encode_format(codec, ChromaFormat::Yuv420, BitDepth::Eight))
	.fold(0, |mask, (_, bit)| mask | bit);

	if args.reselect || !luna::capture::portal::restore_token_path().exists() {
		println!("Choose a screen or window to share…");
	}
	let capture = ScreenCapture::open(&video, args.reselect).await?;
	drop(video);
	let format = capture
		.wait_first_frame(Duration::from_secs(5))
		.context("waiting for the first frame")?;
	println!(
		"Sharing a {} ({}x{}).",
		match capture.kind {
			luna::capture::SourceKind::Window => "window",
			_ => "screen",
		},
		format.width,
		format.height
	);
	// A shared window streams without sound: the desktop's sound would not
	// be the window's.
	config.stream.audio.enabled = capture.kind != luna::capture::SourceKind::Window;

	pair_prompt_and_serve(config, gpu, capture, supported_codecs, args.unpair_all).await
}

async fn pair_prompt_and_serve(
	config: Config,
	gpu: GpuContext,
	capture: ScreenCapture,
	supported_codecs: u32,
	unpair_all: bool,
) -> Result<()> {
	luna::pair_prompt::spawn();

	// Moonlight always asks for at least 2 FEC packets per frame.
	let fec_percentage = config.stream.video.fec_percentage;
	std::thread::Builder::new()
		.name("fec-prewarm".into())
		.spawn(move || luna::session::stream::video::prewarm_fec_encoders(fec_percentage, 2))?;

	let shutdown = ShutdownManager::new();
	tokio::spawn({
		let shutdown = shutdown.clone();
		async move {
			let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
			tokio::select! {
				_ = tokio::signal::ctrl_c() => {},
				_ = terminate.recv() => {},
			}
			println!();
			shutdown.trigger_shutdown(ShutdownReason::AppQuit).ok();
		}
	});

	// End luna when the shared screen or window goes away.
	std::thread::Builder::new().name("capture-watch".into()).spawn({
		let shutdown = shutdown.clone();
		let mut frames = capture.frames();
		move || {
			loop {
				match frames.recv_timeout(Duration::from_millis(500)) {
					Err(luna::capture::RecvError::Closed(_)) if shutdown.is_shutdown_triggered() => return,
					Err(luna::capture::RecvError::Closed(e)) => {
						println!(
							"Screen sharing ended{}.",
							e.map(|e| format!(" ({e})")).unwrap_or_default()
						);
						shutdown.trigger_shutdown(ShutdownReason::CaptureEnded).ok();
						return;
					},
					_ if shutdown.is_shutdown_triggered() => return,
					_ => {},
				}
			}
		}
	})?;

	let (cert, pkey) = luna::tls::load_or_create_certificate(&config)
		.map_err(|()| anyhow::anyhow!("couldn't load or create the TLS certificate"))?;

	let session_manager = SessionManager::new(
		capture.frames(),
		config.stream.video.clone(),
		config.stream.audio.clone(),
		config.stream.control.clone(),
		config.address.clone(),
		config.stream.timeout,
		gpu,
		shutdown.clone(),
	)
	.map_err(|()| anyhow::anyhow!("couldn't create the session manager"))?;
	let client_manager =
		ClientManager::new(cert.clone(), pkey).map_err(|()| anyhow::anyhow!("couldn't load the paired clients"))?;
	if unpair_all {
		// Keeps the host's identity, so clients still recognise it.
		let devices = client_manager
			.paired_devices()
			.map_err(|()| anyhow::anyhow!("couldn't read the paired clients"))?;
		for device in &devices {
			let _ = client_manager.unpair_device(&device.fingerprint);
		}
		println!("Forgot {} paired client(s).", devices.len());
	}
	let unique_id = client_manager
		.persistent_state()
		.get_uuid()
		.map_err(|()| anyhow::anyhow!("couldn't read the host id"))?;
	let webserver = Webserver::new(
		config.name.clone(),
		config.address.clone(),
		config.stream.port,
		config.webserver.clone(),
		supported_codecs,
		unique_id,
		cert,
		client_manager,
		session_manager.clone(),
		shutdown.clone(),
	)
	.map_err(|()| anyhow::anyhow!("couldn't start the web server"))?;
	let rtsp = RtspServer::new(
		config.address.clone(),
		config.stream.port,
		config.stream.video.clone(),
		config.stream.audio.clone(),
		config.stream.control.clone(),
		session_manager.clone(),
		shutdown.clone(),
	);
	let discovery = MdnsDiscovery::spawn(&config.address, config.webserver.port, &config.name);

	print_ready(&config);

	let reason = shutdown.wait_shutdown_triggered().await;
	tracing::debug!("Shutting down: {reason:?}");
	let _ = session_manager.stop_session().await;
	// The servers hold the session manager, whose delay token keeps the
	// shutdown from completing until all of them are gone.
	drop((webserver, rtsp, discovery, session_manager));
	if tokio::time::timeout(Duration::from_secs(5), shutdown.wait_shutdown_complete())
		.await
		.is_err()
	{
		tracing::warn!("Shutdown took too long; exiting anyway.");
	}
	drop(capture);
	Ok(())
}

/// Fail early, with a clear message, if another GameStream host (another
/// luna, Sunshine, Moonshine) holds the ports. The servers bind them in tasks
/// of their own, where a failure would only be logged.
fn check_ports_free(config: &Config) -> Result<()> {
	for port in [config.webserver.port, config.webserver.port_https, config.stream.port] {
		if let Err(e) = std::net::TcpListener::bind((config.address.as_str(), port)) {
			anyhow::bail!("TCP port {port} is not available ({e}). Is another luna, Sunshine or Moonshine running?");
		}
	}
	Ok(())
}

fn print_ready(config: &Config) {
	let addresses: Vec<String> = if_addrs::get_if_addrs()
		.unwrap_or_default()
		.into_iter()
		.filter(|i| !i.is_loopback())
		.filter_map(|i| match i.ip() {
			std::net::IpAddr::V4(ip) => Some(ip.to_string()),
			_ => None,
		})
		.collect();
	println!(
		"Ready. In Moonlight, pick \"{}\" or add {}.",
		config.name,
		if addresses.is_empty() {
			"this computer's address".to_string()
		} else {
			addresses.join(" or ")
		}
	);
	let mut udp = [
		config.stream.video.port,
		config.stream.control.port,
		config.stream.audio.port,
	];
	udp.sort_unstable();
	let udp = if udp[2] - udp[0] == 2 {
		format!("{}-{}", udp[0], udp[2])
	} else {
		format!("{}, {}, {}", udp[0], udp[1], udp[2])
	};
	println!(
		"(If Moonlight can't connect, allow TCP {}, {}, {} and UDP {udp} in the firewall.)",
		config.webserver.port_https, config.webserver.port, config.stream.port,
	);
}

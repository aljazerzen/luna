//! Asking the user for the PIN that Moonlight shows.
//!
//! Pairing requests park in [`ClientManager`] until a PIN is registered for
//! them. The PIN can be typed in the terminal, or into the notification luna
//! shows (KDE Plasma's inline reply); the first one wins.

use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::sync::OnceLock;

use futures_util::StreamExt;
use tokio::sync::mpsc;
use zbus::Variant as Value;

use crate::clients::ClientManager;

struct Request {
	unique_id: String,
	client_manager: ClientManager,
}

static PROMPT: OnceLock<mpsc::UnboundedSender<Request>> = OnceLock::new();

#[zbus::proxy(
	interface = "org.freedesktop.Notifications",
	default_service = "org.freedesktop.Notifications",
	default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
	#[allow(clippy::too_many_arguments)]
	fn notify(
		&self,
		app_name: &str,
		replaces_id: u32,
		app_icon: &str,
		summary: &str,
		body: &str,
		actions: &[&str],
		hints: HashMap<&str, Value<'_>>,
		expire_timeout: i32,
	) -> zbus::Result<u32>;

	fn close_notification(&self, id: u32) -> zbus::Result<()>;

	fn get_capabilities(&self) -> zbus::Result<Vec<String>>;

	#[zbus(signal)]
	fn notification_replied(&self, id: u32, text: String) -> zbus::Result<()>;
}

/// A PIN as typed, and where.
enum Input {
	Terminal(String),
	Notification { id: u32, text: String },
}

/// The notification side: shows the request, and forwards inline replies.
struct Notifier {
	proxy: NotificationsProxy<'static>,
	inline_reply: bool,
}

impl Notifier {
	async fn connect(input: mpsc::UnboundedSender<Input>) -> Option<Self> {
		let connection = zbus::Connection::session()
			.await
			.inspect_err(|e| tracing::debug!("No session bus for notifications: {e}"))
			.ok()?;
		let proxy = NotificationsProxy::new(&connection)
			.await
			.inspect_err(|e| tracing::debug!("No notification server: {e}"))
			.ok()?;
		let inline_reply = proxy
			.get_capabilities()
			.await
			.map(|caps| caps.iter().any(|c| c == "inline-reply"))
			.unwrap_or(false);
		if inline_reply && let Ok(mut replies) = proxy.receive_notification_replied().await {
			tokio::spawn(async move {
				while let Some(signal) = replies.next().await {
					if let Ok(args) = signal.args()
						&& input
							.send(Input::Notification {
								id: args.id,
								text: args.text,
							})
							.is_err()
					{
						break;
					}
				}
			});
		}
		Some(Self { proxy, inline_reply })
	}

	/// Show (or update) the pairing notification. Returns its id.
	async fn show(&self, replaces: u32, body: &str) -> Option<u32> {
		let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
		hints.insert("urgency", Value::U8(2));
		let actions: &[&str] = if self.inline_reply {
			hints.insert("x-kde-reply-placeholder-text", Value::from("PIN shown in Moonlight"));
			hints.insert("x-kde-reply-submit-button-text", Value::from("Pair"));
			&["inline-reply", "Enter PIN"]
		} else {
			&[]
		};
		self.proxy
			.notify(
				"luna",
				replaces,
				"video-display",
				"Moonlight pairing request",
				body,
				actions,
				hints,
				0, // Stays until answered.
			)
			.await
			.inspect_err(|e| tracing::debug!("Failed to show a notification: {e}"))
			.ok()
	}

	async fn close(&self, id: u32) {
		let _ = self.proxy.close_notification(id).await;
	}
}

/// Start the prompt task. Call once, from within the runtime.
pub fn spawn() {
	let (tx, mut rx) = mpsc::unbounded_channel::<Request>();
	if PROMPT.set(tx).is_err() {
		return;
	}

	let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Input>();
	let interactive = std::io::stdin().is_terminal();
	if interactive {
		let input_tx = input_tx.clone();
		std::thread::Builder::new()
			.name("stdin".into())
			.spawn(move || {
				for line in std::io::stdin().lock().lines() {
					let Ok(line) = line else { break };
					if input_tx.send(Input::Terminal(line)).is_err() {
						break;
					}
				}
			})
			.ok();
	}

	tokio::spawn(async move {
		let notifier = Notifier::connect(input_tx).await;
		let typed_where = match (&notifier, interactive) {
			(Some(n), true) if n.inline_reply => "here or in the notification",
			(Some(n), false) if n.inline_reply => "in the notification",
			(_, true) => "here",
			(_, false) => "",
		};
		if typed_where.is_empty() {
			tracing::warn!(
				"luna has neither a terminal nor a notification with a reply field to ask for pairing PINs. Run it in a terminal to pair."
			);
		}

		while let Some(mut request) = rx.recv().await {
			// Input from before the request is not for it.
			while input_rx.try_recv().is_ok() {}
			let mut notification = 0;
			let mut message = "A Moonlight client wants to pair. Enter the 4-digit PIN it shows.".to_string();
			loop {
				if let Some(notifier) = &notifier
					&& let Some(id) = notifier.show(notification, &message).await
				{
					notification = id;
				}
				if interactive {
					print!("\n{message} PIN: ");
					let _ = std::io::stdout().flush();
				} else {
					tracing::info!("{message}");
				}
				let text = tokio::select! {
					input = input_rx.recv() => match input {
						Some(Input::Terminal(text)) => text,
						Some(Input::Notification { id, text }) if id == notification => {
							if interactive {
								println!("{}", text.trim());
							}
							text
						},
						Some(Input::Notification { .. }) => continue,
						None => return,
					},
					// A newer request replaces this one (the client retried).
					newer = rx.recv() => match newer {
						Some(newer) => { request = newer; continue; },
						None => return,
					},
				};
				let pin = text.trim();
				if !crate::clients::is_valid_pin(pin) {
					message = format!("\"{pin}\" is not a PIN: enter the 4 digits Moonlight shows.");
					continue;
				}
				match request.client_manager.register_pin(&request.unique_id, pin) {
					Ok(()) => println!("Checking the PIN…"),
					Err(()) => println!("That pairing request is gone; start pairing again in Moonlight."),
				}
				break;
			}
			if let Some(notifier) = &notifier
				&& notification != 0
			{
				notifier.close(notification).await;
			}
		}
	});
}

/// Ask the user for the PIN of a pairing request.
pub(crate) fn request_pin(unique_id: String, client_manager: ClientManager) {
	match PROMPT.get() {
		Some(tx) => {
			let _ = tx.send(Request {
				unique_id,
				client_manager,
			});
		},
		None => tracing::warn!("Pairing request received, but the PIN prompt is not running."),
	}
}

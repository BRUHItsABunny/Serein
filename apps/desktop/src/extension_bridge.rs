//! Maps the bounded extension worker to native UI requests; no plugin runs here.
use client_core::State;
use eframe::egui;
use extension_host::store::{
	Event, ExtensionHost, InstallSource, InstalledExtension, Job, Starter,
};
use extensions::{
	ActionResult, AppEventKind, Capability, CatalogEntry, ExtensionKind, Invocation, Manifest,
	MessageEvent, Surface,
};
use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	path::PathBuf,
	sync::{Arc, mpsc},
	time::{Duration, Instant},
};
use ui::{ExtensionContext, ExtensionEntry, ExtensionRequest};

/// Plugin secrets in the OS credential store.
struct OsSecrets;
impl extension_host::secrets::SecretStore for OsSecrets {
	fn load(&self, key: &str) -> Result<Option<zeroize::Zeroizing<String>>, String> {
		platform::plugin_secrets::load(key).map_err(secret_error)
	}
	fn save(&self, key: &str, value: &str) -> Result<(), String> {
		platform::plugin_secrets::save(key, value).map_err(secret_error)
	}
	fn forget(&self, key: &str) -> Result<(), String> {
		platform::plugin_secrets::forget(key).map_err(secret_error)
	}
}
fn secret_error(error: platform::CredentialError) -> String {
	match error {
		platform::CredentialError::NoStore => {
			"No system credential store is available for plugin secrets".into()
		}
		platform::CredentialError::Invalid => "The secret is not valid".into(),
		_ => "The system credential store is unavailable".into(),
	}
}

/// Wakes the UI thread to poll a finished extension job.
fn repaint(ctx: &egui::Context) -> extension_host::store::Wake {
	let ctx = ctx.clone();
	std::sync::Arc::new(move || ctx.request_repaint())
}

struct Pending {
	catalog: bool,
	theme_save: bool,
	generation: u64,
	cleanup: bool,
	reconcile: bool,
	preview: Option<(String, String)>,
	invocation: Option<(String, Invocation, ExtensionContext)>,
	tick: Option<String>,
	/// The plugin a background `journal` or `topic` delivery runs for.
	delivery: Option<String>,
}
impl Pending {
	fn reactive(&self) -> bool {
		self.invocation.as_ref().is_some_and(|(_, input, _)| {
			input.message_event.is_some() || input.app_event.is_some() || input.hook.is_some()
		})
	}
}

struct TickSchedule {
	enabled_at: Instant,
	next_due: Instant,
	paused: bool,
}

struct Transition {
	from: extensions::Theme,
	to: extensions::Theme,
	start: Instant,
	duration: Duration,
}

const TRANSITION_REPAINT_MS: u64 = 33;

fn blend_theme(from: &extensions::Theme, to: &extensions::Theme, t: f64) -> extensions::Theme {
	extensions::Theme {
		light: blend_palette(&from.light, &to.light, t),
		dark: blend_palette(&from.dark, &to.dark, t),
		style: to.style,
	}
}

fn blend_palette(
	from: &extensions::ThemePalette,
	to: &extensions::ThemePalette,
	t: f64,
) -> extensions::ThemePalette {
	let mut colors = to.colors.clone();
	for (key, to_value) in &to.colors {
		if let Some(from_value) = from.colors.get(key)
			&& let Some(blended) = lerp_hex(from_value, to_value, t)
		{
			colors.insert(key.clone(), blended);
		}
	}
	let backdrop = match (&from.backdrop, &to.backdrop) {
		(Some(from_stops), Some(to_stops)) => Some([
			lerp_hex(&from_stops[0], &to_stops[0], t).unwrap_or_else(|| to_stops[0].clone()),
			lerp_hex(&from_stops[1], &to_stops[1], t).unwrap_or_else(|| to_stops[1].clone()),
		]),
		_ => to.backdrop.clone(),
	};
	extensions::ThemePalette {
		background: to.background,
		colors,
		backdrop,
	}
}

fn lerp_hex(from: &str, to: &str, t: f64) -> Option<String> {
	let from = parse_rgb_hex(from)?;
	let to = parse_rgb_hex(to)?;
	let channel = |a: u8, b: u8| {
		(f64::from(a) + (f64::from(b) - f64::from(a)) * t)
			.round()
			.clamp(0.0, 255.0) as u8
	};
	Some(format!(
		"#{:02x}{:02x}{:02x}",
		channel(from[0], to[0]),
		channel(from[1], to[1]),
		channel(from[2], to[2]),
	))
}

fn parse_rgb_hex(text: &str) -> Option<[u8; 3]> {
	let text = text.strip_prefix('#')?;
	if text.len() != 6 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
		return None;
	}
	let byte = |i: usize| u8::from_str_radix(&text[i..i + 2], 16).ok();
	Some([byte(0)?, byte(2)?, byte(4)?])
}

const MAX_MESSAGE_EVENTS: usize = 32;
const MAX_MESSAGE_EVENT_BYTES: usize = 64 * 1024;
const MESSAGE_EVENT_INTERVAL: Duration = Duration::from_millis(100);
/// Shortest pause between two message journal deliveries.
const JOURNAL_INTERVAL: Duration = Duration::from_millis(100);
/// Pause before a subscriber whose topic delivery failed receives messages again.
const TOPIC_RETRY: Duration = Duration::from_secs(10);
/// Minimum delay between `annotate` deliveries.
const ANNOTATE_INTERVAL: Duration = Duration::from_millis(500);
const DRAFT_STATUS_DELAY: Duration = Duration::from_millis(250);

/// `interface` is the plugin's last restated interface; with the invocation it picks the
/// channel directory's focus server.
fn attach_app_data(
	invocation: &mut Invocation,
	state: &State,
	messaging: &ui::MessagingUi,
	manifest: &Manifest,
	interface: Option<&extensions::InterfaceUi>,
) {
	let focus = extension_host::snapshot::focus_guild(state, invocation, interface);
	invocation.app = extension_host::snapshot::snapshot(state, messaging, manifest, focus);
	invocation.queries = extension_host::snapshot::query_snapshot(state, manifest);
	invocation.messaging_settings =
		extension_host::snapshot::messaging_settings_snapshot(state, manifest);
	invocation.guild_folders = extension_host::snapshot::guild_folders_snapshot(state, manifest);
	extension_host::store::trim_extended_input(invocation, extensions::MAX_IO_BYTES - 8 * 1024);
}

enum ReactiveEvent {
	Message(MessageEvent),
	App(AppEventKind),
	ActionResult(ActionResult),
	Draft,
}
impl ReactiveEvent {
	fn available(&self, state: &State) -> bool {
		match self {
			Self::Message(_) => extension_host::message_events::available(state),
			Self::App(_) | Self::ActionResult(_) => extension_host::snapshot::available(state),
			Self::Draft => state
				.selected
				.is_some_and(|channel| state.can_send(channel)),
		}
	}
}
struct QueuedEvent {
	id: String,
	action: String,
	context: ExtensionContext,
	event: ReactiveEvent,
}
impl QueuedEvent {
	fn is_shown(&self) -> bool {
		let ReactiveEvent::Message(event) = &self.event else {
			return false;
		};
		event.kind == extensions::MessageEventKind::Shown
	}
	fn bytes(&self) -> usize {
		std::mem::size_of::<Self>()
			+ self.id.len()
			+ self.action.len()
			+ self.context.draft.as_ref().map_or(0, String::len)
			+ match &self.event {
				ReactiveEvent::App(_) | ReactiveEvent::Draft => 0,
				ReactiveEvent::ActionResult(result) => result.request_id.len(),
				ReactiveEvent::Message(event) => {
					event.channel_id.len()
						+ event.message_id.len()
						+ event.author_id.as_ref().map_or(0, String::len)
						+ event.content.as_ref().map_or(0, String::len)
				}
			}
	}
}
type PickedBackground = (Vec<u8>, Arc<egui::ColorImage>);

enum ThemePickerResult {
	Image(Result<Option<PickedBackground>, String>),
	Cover(Result<Option<PickedBackground>, String>),
	Export(Option<PathBuf>, Box<extensions::Package>),
}
#[derive(Default)]
pub struct Bridge {
	rich_presence_changed: bool,
	api_proxy_loaded: bool,
	api_proxy_saved: extensions::ApiProxyConfig,
	host: Option<ExtensionHost>,
	scope: Option<(u64, Option<String>)>,
	pending: BTreeMap<u64, Pending>,
	installed: Vec<InstalledExtension>,
	catalog_page: Option<ExtensionKind>,
	catalog_refresh_pending: bool,
	starters: BTreeMap<String, Starter>,
	disabled: BTreeSet<String>,
	catalog: BTreeMap<String, CatalogEntry>,
	imported: Option<InstallSource>,
	picker: Option<mpsc::Receiver<Option<PathBuf>>>,
	theme_picker: Option<mpsc::Receiver<ThemePickerResult>>,
	theme_preview: Option<(Box<extensions::Theme>, Option<Arc<egui::ColorImage>>)>,
	message_events: VecDeque<QueuedEvent>,
	message_event_at: Option<Instant>,
	message_events_dropped: bool,
	shown_channel: Option<model::Id>,
	shown_seen: BTreeMap<String, BTreeMap<model::Id, u64>>,
	draft_status_input: Option<ExtensionContext>,
	draft_status_due: Option<Instant>,
	draft_status_completed: BTreeSet<String>,
	app_key: Option<extension_host::snapshot::ChangeKey>,
	extended_key: Option<u64>,
	app_context_changed: bool,
	data_changes: extension_host::data_events::Changes,
	data_key: Option<extension_host::data_events::DataKey>,
	connection_observed: bool,
	connection_interrupted: bool,
	ticks: BTreeMap<String, TickSchedule>,
	transitions: BTreeMap<String, Transition>,
	start_screen: crate::extension_start_screen::DeviceStartScreen,
	/// Whether `installed` holds the current account scope's plugins yet.
	start_screen_loaded: bool,
	/// The interface last handed to the UI, so an unchanged tree is not re-published
	/// (deep-copied) every frame.
	published_interface: Option<ui::PluginInterface>,
	/// The account's message journal writer, open while an installed plugin consumes it.
	journal: Option<extension_host::journal::Recorder>,
	/// Installed journal consumers, each with a cursor in the journal.
	journal_consumers: Vec<String>,
	/// Consumers with entries to deliver.
	journal_due: BTreeSet<String>,
	/// Journal consumers annotating the open channel that are due fresh notes there once
	/// they have stored an edit or deletion in it.
	notes_after_journal: BTreeSet<String>,
	journal_at: Option<Instant>,
	/// Subscriptions the user approved in this account, as saved.
	subscriptions: Vec<extension_host::broker::Subscription>,
	/// The subscriptions last handed to the broker: approved ones whose plugins both run.
	live_subscriptions: BTreeSet<extension_host::broker::Subscription>,
	/// Subscribers whose last topic delivery failed, and when they may try again.
	topic_retry: BTreeMap<String, Instant>,
	/// Message hooks switched on in this account's channels, as saved.
	channel_hooks: Vec<extension_host::hooks::ChannelHooks>,
	/// Which messages each annotating plugin was given.
	annotated: extension_host::hooks::AnnotateTracker,
	annotate_at: Option<Instant>,
	/// Desktop alerts on their way to the OS through the enabled `notification` plugins, with
	/// each alert's avatar key and image.
	notify: extension_host::notify::Pipeline<(String, Option<String>)>,
	/// The plugin and message the running notification invocation is for.
	notify_running: Option<(String, String)>,
	/// A pick a plugin asked for, waiting for the picker to open.
	pick_request: Option<(String, extensions::FilePick)>,
	/// The open picker, for that plugin and pick.
	file_pick: Option<(
		String,
		extensions::FilePick,
		mpsc::Receiver<Option<PathBuf>>,
	)>,
	/// Media workers of the current call, by plugin.
	media: BTreeMap<String, MediaSession>,
	/// Plugins whose media worker failed, and when one may start again.
	media_retry: BTreeMap<String, Instant>,
	/// Why each plugin's media worker last failed, and in which call, for the worker that
	/// replaces it there.
	media_failures: BTreeMap<String, (model::Id, String)>,
	/// Hands tapped call media to the workers that may receive it.
	media_tap: crate::media_tap::Pump,
	/// What each plugin last told its media worker with `media_state`, until it is
	/// disabled or Serein closes.
	media_states: BTreeMap<String, serde_json::Value>,
}

/// A plugin's media worker for one call.
struct MediaSession {
	worker: extension_host::media::MediaWorker,
	channel: model::Id,
	participants: BTreeSet<model::Id>,
	started: Instant,
	/// Whether the worker wants media chunks or, for now, only events.
	chunks: bool,
}

/// How long a failed media worker waits before it starts again in the same call.
const MEDIA_RETRY: Duration = Duration::from_secs(10);
impl Bridge {
	fn tick_pending(&self, generation: u64, id: &str) -> bool {
		self.pending
			.values()
			.any(|pending| pending.generation == generation && pending.tick.as_deref() == Some(id))
	}
	pub fn take_rich_presence_change(&mut self) -> bool {
		std::mem::take(&mut self.rich_presence_changed)
	}

	/// Deterministic precedence for the bounded installed set. Disabled/failed plugins never publish.
	pub fn rich_presence(&self) -> Option<&extensions::CustomRichPresence> {
		self.installed
			.iter()
			.filter(|entry| entry.error.is_none() && !self.disabled.contains(&entry.manifest.id))
			.filter(|entry| {
				entry
					.manifest
					.capabilities
					.contains(&Capability::RichPresence)
			})
			.filter(|entry| entry.rich_presence.is_some())
			.min_by_key(|entry| &entry.manifest.id)
			.and_then(|entry| entry.rich_presence.as_deref())
	}

	/// Interface tweaks requested by enabled, working plugins that declare the capability.
	pub fn interface_tweaks(&self) -> BTreeSet<extensions::InterfaceTweak> {
		self.installed
			.iter()
			.filter(|entry| entry.error.is_none() && !self.disabled.contains(&entry.manifest.id))
			.filter(|entry| {
				entry
					.manifest
					.capabilities
					.contains(&Capability::InterfaceTweaks)
			})
			.flat_map(|entry| entry.interface_tweaks.iter().copied())
			.collect()
	}

	/// The interface the enabled granted plugin with the lowest id last returned, with its
	/// owning plugin id. Disabled, failed and ungranted plugins never publish.
	pub fn plugin_interface(&self) -> Option<ui::PluginInterface> {
		self.installed
			.iter()
			.filter(|entry| entry.error.is_none() && !self.disabled.contains(&entry.manifest.id))
			.filter(|entry| {
				entry
					.manifest
					.capabilities
					.contains(&Capability::InterfaceUi)
			})
			.filter_map(|entry| entry.interface_ui.as_ref().map(|tree| (entry, tree)))
			.min_by_key(|(entry, _)| &entry.manifest.id)
			.map(|(entry, tree)| ui::PluginInterface {
				plugin: entry.manifest.id.clone(),
				tree: tree.clone(),
			})
	}

	/// The start screen the enabled granted plugin with the lowest id last set, kept on this
	/// device so it shows before any account loads, with its frames decoded for playback.
	pub fn start_screen(&self) -> Option<Arc<ui::DecodedStartScreen>> {
		self.start_screen.current()
	}
	/// Reconciles the device start screen with the account's working, granted plugins once
	/// their installed list has loaded.
	fn refresh_start_screen(&mut self) {
		let Some((_, Some(account))) = &self.scope else {
			return;
		};
		if !self.start_screen_loaded {
			return;
		}
		let plugins = self
			.installed
			.iter()
			.filter(|entry| entry.error.is_none() && !self.disabled.contains(&entry.manifest.id))
			.filter(|entry| {
				entry
					.manifest
					.capabilities
					.contains(&Capability::StartScreen)
			})
			.map(|entry| (entry.manifest.id.as_str(), &entry.start_screen));
		self.start_screen.reconcile(account, plugins);
	}

	pub fn api_proxy_ready(&self) -> bool {
		self.api_proxy_loaded
	}
	pub fn api_proxy(&self) -> extensions::ApiProxyConfig {
		self.api_proxy_saved.clone()
	}
	fn refresh_api_proxy(&mut self) {
		if self.installed.iter().any(|entry| {
			entry.error.is_some() && entry.manifest.capabilities.contains(&Capability::ApiProxy)
		}) {
			self.api_proxy_loaded = false;
			return;
		}
		self.api_proxy_loaded = true;
		self.api_proxy_saved = self
			.installed
			.iter()
			.filter(|entry| entry.error.is_none() && !self.disabled.contains(&entry.manifest.id))
			.filter(|entry| entry.manifest.capabilities.contains(&Capability::ApiProxy))
			.filter(|entry| entry.api_proxy.is_some())
			.min_by_key(|entry| &entry.manifest.id)
			.and_then(|entry| entry.api_proxy.clone())
			.unwrap_or_default();
	}

	pub fn data_changed(&mut self, mut changes: extension_host::data_events::Changes) {
		if let Some(connected) = changes.connection() {
			self.observe_connection(connected, &mut changes);
		}
		self.data_changes.merge(changes);
	}
	fn observe_connection(
		&mut self,
		connected: bool,
		changes: &mut extension_host::data_events::Changes,
	) {
		if connected {
			if self.connection_interrupted {
				changes.recovered();
			}
			self.connection_observed = true;
			self.connection_interrupted = false;
		} else if self.connection_observed {
			self.connection_interrupted = true;
		}
	}
	/// Permission changes retire copied app data and proposals before any further delivery.
	pub fn access_changed(&mut self, messaging: &mut ui::MessagingUi) {
		self.app_context_changed = true;
		self.message_events.clear();
		let cancelling = self.pending.values().any(|pending| {
			pending
				.invocation
				.as_ref()
				.is_some_and(|(_, input, _)| input.app.is_some() || input.app_event.is_some())
		});
		if cancelling {
			if let Some(host) = &mut self.host {
				host.cancel();
			}
			self.pending.retain(|_, pending| pending.cleanup);
		}
		for entry in &self.installed {
			if extension_host::snapshot::uses_app(&entry.manifest.capabilities) {
				self.shown_seen.remove(&entry.manifest.id);
				messaging.extensions.remove_runtime(&entry.manifest.id);
				// The removed status must be requested again under the new access.
				self.draft_status_completed.remove(&entry.manifest.id);
			}
		}
	}
	fn scope_current(&self, state: &State) -> bool {
		self.scope.as_ref().is_some_and(|(generation, account)| {
			*generation == state.generation
				&& state.user.as_ref().is_some_and(|user| {
					account.as_deref().and_then(|id| id.parse::<u64>().ok()) == Some(user.id.0)
				})
		})
	}
	fn app_events(&mut self, state: &State, messaging: &ui::MessagingUi) {
		if self.scope_current(state) && extension_host::snapshot::available(state) {
			let mut changes = Default::default();
			self.observe_connection(state.gateway_connected, &mut changes);
			self.data_changes.merge(changes);
		}
		if !self.scope_current(state)
			|| !extension_host::snapshot::available(state)
			|| !self.installed.iter().any(|entry| {
				entry.error.is_none()
					&& !self.disabled.contains(&entry.manifest.id)
					&& entry.manifest.capabilities.contains(&Capability::AppEvents)
			}) {
			self.app_key = None;
			self.extended_key = None;
			self.data_changes = Default::default();
			self.data_key = None;
			return;
		}
		let data_key = extension_host::data_events::DataKey::capture(state);
		if let Some(old) = &self.data_key {
			self.data_changes.merge(data_key.changed(old));
		}
		self.data_key = Some(data_key);
		let changes = std::mem::take(&mut self.data_changes);
		let key = extension_host::snapshot::ChangeKey::capture(state, messaging);
		let invalidated = std::mem::take(&mut self.app_context_changed);
		let extended = self.installed.iter().any(|entry| {
			entry.error.is_none()
				&& !self.disabled.contains(&entry.manifest.id)
				&& entry.manifest.capabilities.iter().any(|capability| {
					matches!(
						capability,
						Capability::DataQueries
							| Capability::MessagingSettings
							| Capability::GuildFolders
					)
				})
		});
		let next_extended_key =
			extended.then(|| extension_host::snapshot::extended_change_key(state));
		let extended_changed = next_extended_key.is_some()
			&& self.extended_key.is_some()
			&& next_extended_key != self.extended_key;
		self.extended_key = next_extended_key;
		let event = self
			.app_key
			.as_ref()
			.map_or(Some(AppEventKind::Ready), |old| {
				key.changed(old)
					.or_else(|| (invalidated || extended_changed).then_some(AppEventKind::Context))
			});
		self.app_key = Some(key);
		for entry in &self.installed {
			if entry.error.is_some()
				|| self.disabled.contains(&entry.manifest.id)
				|| !entry.manifest.capabilities.contains(&Capability::AppEvents)
			{
				continue;
			}
			let Some(action) = entry
				.manifest
				.actions
				.iter()
				.find(|a| a.surface == Surface::AppEvent)
			else {
				continue;
			};
			let detailed = entry
				.manifest
				.capabilities
				.contains(&Capability::DataEvents);
			let mut kinds = [None; 16];
			kinds[0] = event;
			for (index, kind) in changes.kinds(&entry.manifest.capabilities).enumerate() {
				if detailed {
					kinds[index + 1] = Some(kind);
				} else {
					kinds[0] = kinds[0].or(Some(AppEventKind::Context));
					break;
				}
			}
			for kind in kinds.into_iter().flatten() {
				// Coalesce invalidation hints, never copied data. Old observers retain one latest event.
				self.message_events.retain(|event| {
					event.id != entry.manifest.id
						|| !matches!(event.event, ReactiveEvent::App(old) if !detailed || old == kind)
				});
				let queued = QueuedEvent {
					id: entry.manifest.id.clone(),
					action: action.id.clone(),
					context: ExtensionContext::capture(state, false),
					event: ReactiveEvent::App(kind),
				};
				if self.message_events.len() >= MAX_MESSAGE_EVENTS
					|| self
						.message_events
						.iter()
						.map(QueuedEvent::bytes)
						.sum::<usize>()
						+ queued.bytes()
						> MAX_MESSAGE_EVENT_BYTES
				{
					self.message_events_dropped = true;
				} else {
					self.message_events.push_back(queued);
				}
			}
		}
	}
	fn subscribes(&self, entry: &InstalledExtension) -> bool {
		entry.error.is_none()
			&& !self.disabled.contains(&entry.manifest.id)
			&& entry
				.manifest
				.capabilities
				.contains(&Capability::MessageEvents)
			&& entry
				.manifest
				.actions
				.iter()
				.any(|action| action.surface == Surface::MessageEvent)
	}
	pub fn has_message_events(&self, state: &State) -> bool {
		self.installed.iter().any(|entry| self.subscribes(entry))
			&& extension_host::message_events::available(state)
			&& self.scope_current(state)
	}
	pub fn message_event(&mut self, state: &State, event: MessageEvent) {
		if !self.has_message_events(state) || event.validate().is_err() {
			return;
		}
		let shown = shown_signature(&event);
		for entry in &self.installed {
			if !self.subscribes(entry) {
				continue;
			}
			if let Some((message, signature)) = shown
				&& (!entry
					.manifest
					.capabilities
					.contains(&Capability::MessageAlternatives)
					|| self
						.shown_seen
						.get(&entry.manifest.id)
						.and_then(|seen| seen.get(&message))
						== Some(&signature)
					|| self.message_events.iter().any(|queued| {
						queued.id == entry.manifest.id
							&& matches!(&queued.event, ReactiveEvent::Message(other) if other == &event)
					})
					|| self.pending.values().any(|pending| {
						pending
							.invocation
							.as_ref()
							.is_some_and(|(id, input, context)| {
								id == &entry.manifest.id
									&& context.is_current(state)
									&& input.message_event.as_deref() == Some(&event)
							})
					})) {
				continue;
			}
			let action = entry
				.manifest
				.actions
				.iter()
				.find(|action| action.surface == Surface::MessageEvent)
				.unwrap();
			let queued = QueuedEvent {
				id: entry.manifest.id.clone(),
				action: action.id.clone(),
				context: ExtensionContext::capture(state, false),
				event: ReactiveEvent::Message(event.clone()),
			};
			// Viewport events retry when seen again, so they may fill only half the queue and
			// leave room for live changes that cannot be replayed.
			let mut bytes = queued.bytes();
			let (mut shown_count, mut shown_bytes) = (0, queued.bytes());
			for event in &self.message_events {
				bytes += event.bytes();
				if event.is_shown() {
					shown_count += 1;
					shown_bytes += event.bytes();
				}
			}
			if self.message_events.len() >= MAX_MESSAGE_EVENTS
				|| bytes > MAX_MESSAGE_EVENT_BYTES
				|| shown.is_some()
					&& (shown_count >= MAX_MESSAGE_EVENTS / 2
						|| shown_bytes > MAX_MESSAGE_EVENT_BYTES / 2)
			{
				self.message_events_dropped |= shown.is_none();
				continue;
			}
			self.message_events.push_back(queued);
		}
	}

	/// Queues viewport events only for explicitly granted alternatives providers.
	fn shown_events(&mut self, state: &State, messaging: &mut ui::MessagingUi) {
		let shown = messaging.take_shown_messages();
		if self.shown_channel != state.selected {
			self.shown_seen.clear();
			self.shown_channel = state.selected;
		}
		if shown.is_empty() || !self.has_message_events(state) {
			return;
		}
		for id in shown {
			if let Some(event) = extension_host::message_events::shown(state, id) {
				self.message_event(state, event);
			}
		}
	}
	pub fn cancel_stale_message_events(&mut self, state: &State) {
		let available = self.scope_current(state);
		self.message_events.retain(|event| {
			available && event.event.available(state) && event.context.is_current(state)
		});
		if self.pending.values().any(|pending| {
			pending.reactive()
				&& pending
					.invocation
					.as_ref()
					.is_some_and(|(_, input, context)| {
						!available
							|| input.hook != Some(extensions::Hook::Draft)
								&& !context.is_current(state)
							|| input.message_event.is_some()
								&& !extension_host::message_events::available(state)
							|| input.app_event.is_some()
								&& !extension_host::snapshot::available(state)
					})
		}) && let Some(host) = &mut self.host
		{
			host.cancel();
		}
	}
	/// Journal records for `event`, captured before the reducer applies it so edits and
	/// deletes can carry the version the timeline holds. Empty unless a plugin consumes the
	/// journal in the current account.
	pub fn journal_capture(
		&self,
		state: &State,
		event: &client_core::Envelope,
	) -> Vec<extension_host::journal::Record> {
		if self.journal.is_none()
			|| event.generation != state.generation
			|| !self.scope_current(state)
		{
			return Vec::new();
		}
		extension_host::journal::capture(state, &event.event)
	}
	/// Marks the open channel's annotating journal consumers for fresh notes when `event`
	/// edits or deletes messages there: their notes come from what they store, so asking
	/// before they stored it, or never again for a deletion's neighbour, would miss it.
	pub fn journal_changes_notes(&mut self, state: &State, event: &client_core::Envelope) {
		let Some(channel) = state.selected.filter(|_| {
			self.journal.is_some()
				&& event.generation == state.generation
				&& self.scope_current(state)
		}) else {
			return;
		};
		if !extension_host::journal::changes_messages_in(&event.event, channel) {
			return;
		}
		for plugin in extension_host::hooks::annotators(&self.channel_hooks, channel) {
			if self.journal_consumers.contains(&plugin) {
				self.notes_after_journal.insert(plugin);
			}
		}
	}
	pub fn journal_active(&self) -> bool {
		self.journal.is_some()
	}
	/// Queues captured records, `access_lost` entries for channels the event made unreadable,
	/// and a new session's channel positions once the reducer applied it.
	pub fn journal_record(
		&mut self,
		state: &State,
		mut records: Vec<extension_host::journal::Record>,
		session_started: bool,
		lost: &[(model::Id, Option<model::Id>)],
	) {
		let Some(journal) = &self.journal else {
			return;
		};
		if self.scope_current(state) {
			records.extend(extension_host::journal::access_lost(lost));
		}
		if session_started && self.scope_current(state) {
			records.extend(extension_host::journal::capture_after(
				state,
				&client_core::Event::Resync,
			));
		}
		if !records.is_empty() {
			journal.record(records);
		}
	}
	fn journal_action(entry: &InstalledExtension) -> Option<&str> {
		if !entry
			.manifest
			.capabilities
			.contains(&Capability::MessageJournal)
		{
			return None;
		}
		entry
			.manifest
			.actions
			.iter()
			.find(|action| action.surface == Surface::Journal)
			.map(|action| action.id.as_str())
	}
	/// Keeps the journal writer and its consumer cursors in step with the installed plugins,
	/// and starts one delivery when entries are due.
	fn journal(
		&mut self,
		account: &Option<String>,
		state: &State,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		let generation = state.generation;
		let consumers: Vec<String> = if account.is_some() && self.start_screen_loaded {
			self.installed
				.iter()
				.filter(|entry| Self::journal_action(entry).is_some())
				.map(|entry| entry.manifest.id.clone())
				.collect()
		} else {
			Vec::new()
		};
		if consumers != self.journal_consumers {
			if consumers.is_empty() {
				self.journal = None;
			} else if let Some(account) = account {
				match &self.journal {
					Some(journal) => journal.set_consumers(consumers.clone()),
					None => match self.host.as_ref().unwrap().journal_path(account) {
						Ok(path) => {
							let recorder = extension_host::journal::Recorder::open(
								path,
								consumers.clone(),
								repaint(ctx),
							);
							// The session's Ready usually arrived before the plugins loaded.
							recorder.record(extension_host::journal::opened(state));
							self.journal = Some(recorder);
						}
						Err(error) => messaging.extensions.report_error(error),
					},
				}
			}
			self.journal_due = consumers.iter().cloned().collect();
			self.journal_consumers = consumers;
		}
		let Some(journal) = &self.journal else {
			self.journal_due.clear();
			return;
		};
		if journal.take_appended() {
			self.journal_due
				.extend(self.journal_consumers.iter().cloned());
		}
		let Some(account) = account else {
			return;
		};
		let wait = self.journal_at.map_or(Duration::ZERO, |at| {
			JOURNAL_INTERVAL.saturating_sub(at.elapsed())
		});
		if self.journal_due.is_empty()
			|| self.host.as_ref().unwrap().busy()
			|| !self.message_events.is_empty()
			|| self
				.pending
				.values()
				.any(|pending| pending.delivery.is_some())
		{
			return;
		}
		if !wait.is_zero() {
			ctx.request_repaint_after(wait);
			return;
		}
		let disabled = &self.disabled;
		let Some((id, action)) = self.journal_due.iter().find_map(|id| {
			self.installed
				.iter()
				.find(|entry| {
					entry.manifest.id == *id && entry.error.is_none() && !disabled.contains(id)
				})
				.and_then(|entry| Some((id.clone(), Self::journal_action(entry)?.to_owned())))
		}) else {
			// Due consumers that cannot run now keep their cursor and wait for new entries.
			self.journal_due.clear();
			return;
		};
		self.journal_due.remove(&id);
		self.journal_at = Some(Instant::now());
		let job = Job::Invoke {
			id: id.clone(),
			account: account.clone(),
			invocation: Invocation {
				action,
				..Default::default()
			},
		};
		match self.host.as_mut().unwrap().submit(job, &repaint(ctx)) {
			Ok(token) => {
				self.pending.insert(
					token,
					Pending {
						catalog: false,
						theme_save: false,
						generation,
						cleanup: false,
						reconcile: false,
						preview: None,
						invocation: None,
						tick: None,
						delivery: Some(id),
					},
				);
			}
			Err(error) => messaging.extensions.report_error(error),
		}
	}
	/// Re-reads plugin data sizes after something added or removed a plugin.
	fn refresh_data_usage(
		&mut self,
		account: &Option<String>,
		generation: u64,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		self.submit(
			Job::DataUsage {
				account: account.clone(),
			},
			None,
			generation,
			ctx,
			messaging,
		);
	}
	pub fn cleanup_pending(&self) -> bool {
		// Start-screen writes are waited out too, so closing cannot cut one short.
		self.pending.values().any(|pending| pending.cleanup) || self.start_screen.pending()
	}
	/// Stops the journal writer after it wrote what was queued; the next scope reopens it.
	fn close_journal(&mut self) {
		self.subscriptions.clear();
		self.topic_retry.clear();
		self.live_subscriptions.clear();
		if let Some(host) = &self.host {
			host.broker().set_subscriptions(BTreeSet::new());
		}
		self.journal = None;
		self.journal_consumers.clear();
		self.journal_due.clear();
		self.notes_after_journal.clear();
	}
	/// Drops account-scoped plugin state, including queued events, presence and interface tweaks,
	/// and logs the plugin host out of the account's data.
	pub fn logout(&mut self, ctx: &egui::Context) -> Result<(), String> {
		self.close_journal();
		self.message_events.clear();
		self.channel_hooks.clear();
		self.annotated.clear();
		self.app_key = None;
		self.app_context_changed = false;
		self.data_changes = Default::default();
		self.data_key = None;
		self.connection_observed = false;
		self.connection_interrupted = false;
		for entry in &mut self.installed {
			entry.preserve_deleted_messages = false;
			entry.image_sharing = false;
			entry.rich_presence = None;
			entry.interface_tweaks.clear();
			entry.interface_ui = None;
			entry.start_screen = None;
		}
		// Ending the session removes the account's plugins, and with them their start screen.
		if let Some((_, Some(account))) = &self.scope {
			self.start_screen.release_account(account);
		}
		self.picker = None;
		self.theme_picker = None;
		self.theme_preview = None;
		self.ticks.clear();
		self.transitions.clear();
		self.pending.retain(|_, pending| pending.cleanup);
		if let Some(host) = &mut self.host {
			host.cancel();
			if let Some((generation, Some(account))) = &self.scope {
				let token = host.submit(
					Job::Logout {
						account: account.clone(),
					},
					&repaint(ctx),
				)?;
				self.pending.insert(
					token,
					Pending {
						catalog: false,
						theme_save: false,
						generation: *generation,
						cleanup: true,
						reconcile: false,
						preview: None,
						invocation: None,
						tick: None,
						delivery: None,
					},
				);
			}
		}
		Ok(())
	}
	/// Runs one frame of plugin coordination: handles worker results and UI requests, publishes
	/// host state such as interface tweaks, and schedules reactive events and ticks.
	pub fn tick(
		&mut self,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Runtime,
		window: &Arc<winit::window::Window>,
		demo: bool,
	) {
		let account = state
			.user
			.as_ref()
			.filter(|_| state.demo || state.auth == client_core::auth::AuthState::Authenticated)
			.map(|u| u.id.0.to_string());
		if self.host.is_none() {
			let root = if demo {
				Some(std::env::temp_dir().join("serein-extension-demo"))
			} else {
				local_store::data_dir()
					.ok()
					.map(|root| root.join("extensions"))
			};
			let Some(root) = root else {
				messaging.extensions.notify(
					ui::design::Level::Error,
					"Application data directory is unavailable.",
				);
				return;
			};
			self.start_screen = crate::extension_start_screen::DeviceStartScreen::load(&root, ctx);
			// The demo never touches the OS credential store.
			extension_host::secrets::install(if demo {
				Arc::new(extension_host::secrets::MemoryStore::default())
			} else {
				Arc::new(OsSecrets)
			});
			self.host = Some(ExtensionHost::new(root));
		}
		let scope = (state.generation, account.clone());
		if self.scope.as_ref() != Some(&scope) {
			self.close_journal();
			self.message_events.clear();
			self.channel_hooks.clear();
			self.annotated.clear();
			messaging.call_captions.clear();
			self.notify.dismiss(true);
			self.notify_running = None;
			self.pick_request = None;
			self.file_pick = None;
			self.media.clear();
			self.media_retry.clear();
			self.media_failures.clear();
			self.media_states.clear();
			messaging.extensions.channel_hooks.clear();
			messaging.extensions.forget_annotations(None);
			self.draft_status_input = None;
			self.draft_status_due = None;
			self.draft_status_completed.clear();
			self.app_key = None;
			self.app_context_changed = false;
			self.data_changes = Default::default();
			self.data_key = None;
			self.connection_observed = false;
			self.connection_interrupted = false;
			self.message_events_dropped = false;
			self.shown_seen.clear();
			self.shown_channel = None;
			state.set_preserve_deleted_messages(false);
			self.cancel_previews(messaging);
			self.host.as_mut().unwrap().cancel();
			self.pending.retain(|_, pending| pending.cleanup);
			self.picker = None;
			self.theme_picker = None;
			self.theme_preview = None;
			self.ticks.clear();
			self.transitions.clear();
			self.imported = None;
			self.api_proxy_loaded = false;
			self.start_screen_loaded = false;
			self.installed.clear();
			self.disabled.clear();
			messaging.extensions.reset_runtime();
			self.scope = Some(scope);
			self.submit(
				Job::Load {
					account: account.clone(),
				},
				None,
				state.generation,
				ctx,
				messaging,
			);
			self.entries(messaging);
		}
		if self.pending.values().any(|pending| {
			pending
				.invocation
				.as_ref()
				.is_some_and(|(_, input, context)| {
					// Draft results are checked again on delivery. Let the bounded call
					// finish rather than canceling and reloading the whole plugin host.
					input.hook != Some(extensions::Hook::Draft)
						&& (!context.is_current(state)
							|| input.message_event.is_some()
								&& !extension_host::message_events::available(state))
				})
		}) {
			self.cancel_previews(messaging);
			self.host.as_mut().unwrap().cancel();
			self.pending.retain(|_, pending| pending.cleanup);
			self.message_events.clear();
			self.submit(
				Job::Load {
					account: account.clone(),
				},
				None,
				state.generation,
				ctx,
				messaging,
			);
			messaging.extensions.notify(
				ui::design::Level::Warning,
				"Result discarded because the conversation or draft changed.",
			);
		}
		while let Some((token, outcome)) = self.host.as_mut().unwrap().poll() {
			let pending = self.pending.remove(&token);
			if pending
				.as_ref()
				.is_none_or(|p| p.generation != state.generation)
			{
				if let Err(error) = outcome {
					messaging.extensions.notify(ui::design::Level::Error, error);
				}
				continue;
			}
			if let Some((id, sha256)) = pending.as_ref().and_then(|p| p.preview.as_ref()) {
				if self
					.catalog
					.get(id)
					.and_then(|e| e.preview.as_ref())
					.is_some_and(|p| p.sha256 == *sha256)
				{
					let image = match outcome {
						Ok(Event::Preview {
							id: returned,
							image,
						}) if returned == *id => image,
						_ => None,
					};
					messaging.extensions.receive_preview(id.clone(), image);
				} else if !self
					.pending
					.values()
					.any(|p| p.preview.as_ref().is_some_and(|(next, _)| next == id))
					&& !messaging.extensions.requests.iter().any(
						|request| matches!(request, ExtensionRequest::Preview { id: next } if next == id),
					) {
					messaging.extensions.retry_preview(id);
				}
				continue;
			}
			match outcome {
				Err(error) if pending.as_ref().is_some_and(|p| p.delivery.is_some()) => {
					// The cursor did not move; the entries are delivered again with the next ones.
					let id = pending.and_then(|p| p.delivery).unwrap_or_default();
					self.topic_retry
						.insert(id.clone(), Instant::now() + TOPIC_RETRY);
					messaging.extensions.notify(
						ui::design::Level::Error,
						format!("{id} could not process the message journal. {error}"),
					);
				}
				Ok(Event::JournalDelivered { id, more }) => {
					if more {
						self.journal_due.insert(id);
					} else if !self.journal_due.contains(&id)
						&& self.notes_after_journal.remove(&id)
					{
						// It has stored everything recorded so far: ask for the open
						// channel's notes again.
						self.annotated.forget(&id);
					}
				}
				Err(error)
					if pending
						.as_ref()
						.and_then(|p| p.invocation.as_ref())
						.is_some_and(|(_, input, _)| input.notification.is_some()) =>
				{
					// The alert shows without this plugin's say.
					let (id, invocation, _) = pending.and_then(|p| p.invocation).unwrap();
					let message = invocation.notification.map(|alert| alert.message_id);
					self.notify
						.failed(&id, message.as_deref().unwrap_or_default());
					self.notify_running = None;
					messaging
						.extensions
						.notify(ui::design::Level::Error, format!("{id}: {error}"));
				}
				Err(error)
					if pending
						.as_ref()
						.and_then(|p| p.invocation.as_ref())
						.is_some_and(|(_, input, _)| {
							input.send_target.is_some() || input.annotate.is_some()
						}) =>
				{
					// A hook failing on one message leaves the plugin running; its fallback
					// decides what happens to the draft.
					let (id, invocation, _) = pending.and_then(|p| p.invocation).unwrap();
					messaging.extensions.send_failed(&id, &invocation);
					messaging
						.extensions
						.notify(ui::design::Level::Error, format!("{id}: {error}"));
				}
				Err(error) => {
					if let Some((id, invocation, context)) = pending
						.as_ref()
						.and_then(|pending| pending.invocation.as_ref())
						&& invocation.hook == Some(extensions::Hook::Draft)
					{
						if context.is_current(state) && ReactiveEvent::Draft.available(state) {
							self.draft_status_completed.insert(id.clone());
							messaging.extensions.set_composer_status(id, None, context);
							messaging.extensions.notify(ui::design::Level::Error, error);
						}
						continue;
					}
					if let Some(id) = pending.as_ref().and_then(|pending| pending.tick.as_ref()) {
						if let Some(schedule) = self.ticks.get_mut(id) {
							schedule.paused = true;
						}
						// A failed plugin's interface changes end with it, like any other error.
						if let Some(entry) = self
							.installed
							.iter_mut()
							.find(|entry| entry.manifest.id == *id)
						{
							entry.interface_tweaks.clear();
						}
						messaging.extensions.notify(
							ui::design::Level::Warning,
							format!(
								"{id} animation paused after a failed tick; disable and re-enable it to retry. {error}"
							),
						);
						continue;
					}
					if let Some((id, input, _)) =
						pending.as_ref().and_then(|p| p.invocation.as_ref())
					{
						messaging.extensions.page_failed(id, input);
						if let Some(entry) = self.installed.iter_mut().find(|entry| {
							entry.manifest.id == *id
								&& entry.manifest.capabilities.contains(&Capability::ApiProxy)
						}) {
							entry.error = Some(error.clone());
							self.api_proxy_loaded = false;
						}
						self.disabled.insert(id.clone());
						self.refresh_api_proxy();
						self.refresh_start_screen();
						self.apply_theme(ctx);
						self.entries(messaging);
					}
					if pending.as_ref().is_some_and(|pending| pending.catalog) {
						messaging.extensions.notify(
							ui::design::Level::Warning,
							format!("Catalog refresh failed; keeping saved packages. {error}"),
						);
					} else {
						messaging.extensions.report_error(error);
					}
					if pending.is_some_and(|p| p.reconcile) {
						self.submit(
							Job::Load {
								account: account.clone(),
							},
							None,
							state.generation,
							ctx,
							messaging,
						);
					}
				}
				Ok(Event::DataUsage(data)) => messaging.extensions.plugin_data = data,
				Ok(Event::FileHandleAdded {
					id,
					root,
					action,
					usage,
				}) => {
					messaging.extensions.plugin_data = usage;
					Self::pick_answer(state, messaging, id, action, ("root", root));
				}
				Ok(Event::ChannelHooks(hooks)) => {
					messaging.extensions.channel_hooks.clone_from(&hooks);
					self.channel_hooks = hooks;
				}
				Ok(Event::Subscriptions(subscriptions)) => {
					messaging
						.extensions
						.subscriptions
						.clone_from(&subscriptions);
					self.subscriptions = subscriptions;
				}
				Ok(Event::TopicDelivered { id, captions, .. }) => {
					self.topic_retry.remove(&id);
					self.show_captions(state, messaging, &id, captions);
				}
				Ok(Event::Loaded {
					catalog,
					installed,
					starters,
					data,
					subscriptions,
					hooks,
					sources,
				}) => {
					messaging.extensions.catalog_sources = sources;
					messaging.extensions.channel_hooks.clone_from(&hooks);
					self.channel_hooks = hooks;
					messaging.extensions.plugin_data = data;
					messaging
						.extensions
						.subscriptions
						.clone_from(&subscriptions);
					self.subscriptions = subscriptions;
					if let Some(catalog) = catalog {
						self.catalog = catalog
							.entries
							.into_iter()
							.filter(|entry| entry.manifest.id != "emoji-sticker-images")
							.map(|entry| (entry.manifest.id.clone(), entry))
							.collect();
					}
					self.starters = starters
						.into_iter()
						.map(|entry| (source_id(&entry.source).to_owned(), entry))
						.collect();
					self.disabled = installed
						.iter()
						.filter(|e| e.error.is_some())
						.map(|e| e.manifest.id.clone())
						.collect();
					if let Some(error) = installed.iter().find_map(|e| e.error.as_ref()) {
						messaging
							.extensions
							.notify(ui::design::Level::Error, error.clone());
					}
					self.installed = installed;
					messaging.extensions.reset_composer_toggles();
					self.start_screen_loaded = true;
					self.refresh_api_proxy();
					self.refresh_start_screen();
					self.apply_theme(ctx);
					self.entries(messaging);
				}
				Ok(Event::Catalog { catalog, sources }) => {
					if let Some(catalog) = catalog {
						self.catalog = catalog
							.entries
							.into_iter()
							.filter(|entry| entry.manifest.id != "emoji-sticker-images")
							.map(|entry| (entry.manifest.id.clone(), entry))
							.collect();
					}
					messaging.extensions.catalog_sources = sources;
					self.entries(messaging);
				}
				Ok(Event::CatalogSources(sources)) => {
					messaging.extensions.catalog_sources = sources;
					// A new or edited source shows its packages after the next refresh.
					self.submit(Job::RefreshCatalog, None, state.generation, ctx, messaging);
				}
				Ok(Event::Imported {
					manifest,
					source,
					download_bytes,
				}) => {
					let sha256 = source_hash(&source).to_owned();
					self.imported = Some(source);
					messaging.extensions.offer_import(ExtensionEntry {
						cover_image: None,
						local_theme: false,
						manifest,
						description: String::new(),
						preview: None,
						theme_preview: None,
						sha256,
						reviewed: false,
						download_bytes,
						enabled: false,
						update_available: false,
						update_manifest: None,
						cleanup_pending: false,
					});
					messaging.extensions.notify(
						ui::design::Level::Info,
						"Package inspected. Review its source and capabilities before enabling.",
					);
				}
				Ok(Event::ThemeSelected {
					id,
					background_image,
				}) => {
					self.theme_preview = None;
					for entry in &mut self.installed {
						entry.active_theme = id.as_deref() == Some(entry.manifest.id.as_str());
						entry.background_image = if entry.active_theme {
							background_image.clone()
						} else {
							None
						};
					}
					self.apply_theme(ctx);
					self.entries(messaging);
				}
				Ok(Event::Enabled(installed)) => {
					self.app_key = None;
					self.ticks.remove(&installed.manifest.id);
					self.transitions.remove(&installed.manifest.id);
					self.shown_seen.remove(&installed.manifest.id);
					self.draft_status_completed.remove(&installed.manifest.id);
					self.message_events
						.retain(|event| event.id != installed.manifest.id);
					if pending.as_ref().is_some_and(|p| p.theme_save) {
						self.theme_preview = None;
						messaging.extensions.theme_saved(&installed.manifest.id);
					}
					messaging.extensions.remove_runtime(&installed.manifest.id);
					let theme = installed.active_theme;
					if theme {
						for old in &mut self.installed {
							old.active_theme = false;
							old.background_image = None;
						}
					}
					self.installed
						.retain(|old| old.manifest.id != installed.manifest.id);
					self.disabled.remove(&installed.manifest.id);
					self.installed.push(installed);
					self.refresh_api_proxy();
					self.refresh_start_screen();
					self.imported = None;
					self.apply_theme(ctx);
					self.entries(messaging);
					messaging
						.extensions
						.notify(ui::design::Level::Success, "Extension enabled.");
					self.refresh_data_usage(&account, state.generation, ctx, messaging);
				}
				Ok(Event::Disabled(id)) => {
					// The host switched its hooks off everywhere.
					for hooks in [
						&mut self.channel_hooks,
						&mut messaging.extensions.channel_hooks,
					] {
						for channel in hooks.iter_mut() {
							channel.remove(&id);
						}
						hooks.retain(|channel| !channel.is_empty());
					}
					self.annotated.forget(&id);
					messaging.extensions.forget_annotations(Some(&id));
					messaging.call_captions.remove_plugin(&id);
					self.ticks.remove(&id);
					self.transitions.remove(&id);
					self.draft_status_completed.remove(&id);
					let theme = self.installed.iter().any(|entry| {
						entry.manifest.id == id && entry.manifest.kind == ExtensionKind::Theme
					});
					self.installed.retain(|entry| entry.manifest.id != id);
					self.disabled.remove(&id);
					self.refresh_data_usage(&account, state.generation, ctx, messaging);
					self.refresh_api_proxy();
					self.refresh_start_screen();
					messaging.extensions.remove_runtime(&id);
					self.media_states.remove(&id);
					self.apply_theme(ctx);
					self.entries(messaging);
					// The gallery reports the outcome; an open theme editor is a different task.
					if !messaging.extensions.editing_theme() {
						messaging.extensions.notify(
							ui::design::Level::Success,
							if theme {
								"Theme removed."
							} else {
								"Disabled. Downloaded code and extension data were removed."
							},
						);
					}
				}
				Ok(Event::Invoked { id, mut output })
					if pending
						.as_ref()
						.is_some_and(|pending| pending.tick.as_deref() == Some(id.as_str())) =>
				{
					self.show_captions(state, messaging, &id, output.captions.take());
					self.set_media_state(&id, output.media_state.take());
					let now = Instant::now();
					if let Some(schedule) = self.ticks.get_mut(&id) {
						schedule.next_due =
							now + Duration::from_millis(extensions::TICK_MIN_INTERVAL_MS);
					}
					if !self.disabled.contains(&id)
						&& let Some(appearance) = &output.appearance
					{
						let displayed = self.blended_theme(&id);
						if let Some(installed) = self
							.installed
							.iter_mut()
							.find(|entry| entry.manifest.id == id)
						{
							let from = displayed
								.or_else(|| installed.theme.clone())
								.unwrap_or_else(|| appearance.clone());
							self.transitions.insert(
								id.clone(),
								Transition {
									from,
									to: appearance.clone(),
									start: now,
									duration: Duration::from_millis(
										extensions::TICK_MIN_INTERVAL_MS,
									),
								},
							);
							installed.theme = Some(appearance.clone());
							self.apply_theme(ctx);
						}
					}
				}
				Ok(Event::Invoked { id, output })
					if pending
						.as_ref()
						.and_then(|p| p.invocation.as_ref())
						.is_some_and(|(_, input, _)| input.notification.is_some()) =>
				{
					let (_, invocation, _) = pending.and_then(|p| p.invocation).unwrap();
					let message = invocation.notification.map(|alert| alert.message_id);
					let message = message.as_deref().unwrap_or_default();
					if self.disabled.contains(&id) {
						self.notify.failed(&id, message);
					} else {
						self.notify.answer(&id, message, output.notification);
					}
					self.notify_running = None;
				}
				Ok(Event::Invoked { id, mut output }) => {
					if let Some((requested, invocation, context)) =
						pending.and_then(|p| p.invocation)
						&& requested == id
						&& !self.disabled.contains(&id)
						&& self.installed.iter().any(|e| e.manifest.id == id)
					{
						if context.is_current(state)
							&& extension_host::message_events::available(state)
							&& alternative_origin_current(state, &invocation)
							&& let Some((message, signature)) = invocation
								.message_event
								.as_deref()
								.and_then(shown_signature)
						{
							let seen = self.shown_seen.entry(id.clone()).or_default();
							if seen.len() >= 4096 {
								seen.pop_first();
							}
							seen.insert(message, signature);
						}
						self.apply_invoked(
							ctx,
							state,
							messaging,
							&id,
							&mut output,
							(invocation, context.clone()),
						);
						if let Some(preview) = output.local_message.take() {
							apply_local_message_preview(state, &context, preview);
						}
					}
				}
				Ok(Event::EditTheme {
					package,
					image,
					cover,
					local_theme,
					preview,
				}) => messaging.extensions.receive_theme_edit(
					package,
					image,
					cover,
					local_theme,
					preview,
				),
				Ok(Event::ThemeExported) => messaging
					.extensions
					.notify(ui::design::Level::Success, "Theme exported."),
				Ok(Event::LoggedOut | Event::Preview { .. }) => {}
			}
		}
		if let Some(error) = self.start_screen.poll() {
			messaging.extensions.notify(ui::design::Level::Error, error);
		}
		if let Some(receiver) = &self.picker {
			match receiver.try_recv() {
				Ok(path) => {
					self.picker = None;
					if let Some(path) = path {
						self.submit(
							Job::InspectImport { path },
							None,
							state.generation,
							ctx,
							messaging,
						);
					}
				}
				Err(mpsc::TryRecvError::Disconnected) => {
					self.picker = None;
					messaging
						.extensions
						.notify(ui::design::Level::Info, "Extension file selection ended.");
				}
				Err(mpsc::TryRecvError::Empty) => {}
			}
		}
		self.file_picker(&account, state, ctx, runtime, window, messaging);
		if let Some(receiver) = &self.theme_picker {
			match receiver.try_recv() {
				Ok(result) => {
					self.theme_picker = None;
					match result {
						ThemePickerResult::Image(Ok(Some((bytes, image)))) => {
							messaging.extensions.receive_theme_image(bytes, image)
						}
						ThemePickerResult::Cover(Ok(Some((bytes, image)))) => {
							messaging.extensions.receive_theme_cover(bytes, image)
						}
						ThemePickerResult::Image(Err(error)) => {
							messaging.extensions.report_error(error)
						}
						ThemePickerResult::Cover(Err(error)) => {
							messaging.extensions.report_error(error)
						}
						ThemePickerResult::Export(Some(path), package) => self.submit(
							Job::ExportTheme { path, package },
							None,
							state.generation,
							ctx,
							messaging,
						),
						_ => {}
					}
				}
				Err(mpsc::TryRecvError::Disconnected) => {
					self.theme_picker = None;
					messaging
						.extensions
						.report_error("Theme file selection ended.".into());
				}
				Err(mpsc::TryRecvError::Empty) => {}
			}
		}
		for request in std::mem::take(&mut messaging.extensions.requests) {
			self.cancel_background_for_request(&request, messaging);
			match request {
				ExtensionRequest::PreviewTheme { theme, image } => {
					self.theme_preview = theme.map(|theme| (theme, image));
					self.apply_theme(ctx);
				}
				ExtensionRequest::EditTheme { id, preview } => self.submit(
					Job::EditTheme { id, preview },
					None,
					state.generation,
					ctx,
					messaging,
				),
				ExtensionRequest::SaveTheme { package } => self.submit(
					Job::SaveTheme { package },
					None,
					state.generation,
					ctx,
					messaging,
				),
				ExtensionRequest::PickThemeImage if self.theme_picker.is_none() => {
					let (send, receive) = mpsc::sync_channel(1);
					let future = platform::save::theme_background_source(window.clone());
					let ctx = ctx.clone();
					runtime.spawn(async move {
						let result = if let Some(path) = future.await {
							tokio::task::spawn_blocking(move || {
								extension_host::store::read_background(&path)
									.map(|(bytes, image)| Some((bytes, Arc::new(image))))
							})
							.await
							.unwrap_or_else(|_| Err("Background image worker failed.".into()))
						} else {
							Ok(None)
						};
						let _ = send.send(ThemePickerResult::Image(result));
						ctx.request_repaint();
					});
					self.theme_picker = Some(receive);
				}
				ExtensionRequest::PickThemeCover if self.theme_picker.is_none() => {
					let (send, receive) = mpsc::sync_channel(1);
					let future = platform::save::theme_cover_source(window.clone());
					let ctx = ctx.clone();
					runtime.spawn(async move {
						let result = if let Some(path) = future.await {
							tokio::task::spawn_blocking(move || {
								extension_host::store::read_cover(&path)
									.map(|(bytes, image)| Some((bytes, Arc::new(image))))
							})
							.await
							.unwrap_or_else(|_| Err("Cover image worker failed.".into()))
						} else {
							Ok(None)
						};
						let _ = send.send(ThemePickerResult::Cover(result));
						ctx.request_repaint();
					});
					self.theme_picker = Some(receive);
				}
				ExtensionRequest::ExportTheme { package } if self.theme_picker.is_none() => {
					let (send, receive) = mpsc::sync_channel(1);
					let future = platform::save::theme_destination(
						window.clone(),
						&format!("{}.serein-extension", package.manifest.id),
					);
					let ctx = ctx.clone();
					runtime.spawn(async move {
						let _ = send.send(ThemePickerResult::Export(future.await, package));
						ctx.request_repaint();
					});
					self.theme_picker = Some(receive);
				}
				ExtensionRequest::PickThemeImage
				| ExtensionRequest::PickThemeCover
				| ExtensionRequest::ExportTheme { .. } => {}
				ExtensionRequest::SelectTheme { id } => {
					self.submit(
						Job::SelectTheme { id },
						None,
						state.generation,
						ctx,
						messaging,
					);
				}
				ExtensionRequest::RefreshCatalog => {
					self.submit(Job::RefreshCatalog, None, state.generation, ctx, messaging);
				}
				ExtensionRequest::Preview { id } => {
					if self.picker.is_some()
						|| self
							.pending
							.values()
							.any(|pending| pending.preview.is_none())
					{
						messaging.extensions.retry_preview(&id);
						continue;
					}
					if let Some(preview) = self
						.catalog
						.get(&id)
						.and_then(|entry| entry.preview.clone())
					{
						self.submit(
							Job::Preview { id, preview },
							None,
							state.generation,
							ctx,
							messaging,
						);
					} else {
						messaging.extensions.receive_preview(id, None);
					}
				}
				ExtensionRequest::Import if self.picker.is_none() => {
					let (send, receive) = mpsc::sync_channel(1);
					let future = platform::save::extension_source(window.clone());
					let ctx = ctx.clone();
					runtime.spawn(async move {
						let _ = send.send(future.await);
						ctx.request_repaint();
					});
					self.picker = Some(receive);
				}
				ExtensionRequest::Import => {}
				ExtensionRequest::Enable {
					id,
					grants,
					sha256,
					reviewed,
				} => {
					self.message_events.retain(|event| event.id != id);
					let source = self.source_for(&id, &sha256, reviewed);
					if let Some(source) = source {
						self.submit(
							Job::Enable {
								source: Box::new(source),
								grants,
								account: account.clone(),
							},
							None,
							state.generation,
							ctx,
							messaging,
						);
					} else {
						messaging.extensions.notify(
							ui::design::Level::Warning,
							"Refresh the catalog or import this package again.",
						);
					}
				}
				ExtensionRequest::DeleteData { id, connection } => {
					self.submit(
						Job::DeleteData {
							id,
							account: account.clone(),
							connection,
						},
						None,
						state.generation,
						ctx,
						messaging,
					);
				}
				ExtensionRequest::SetSubscription {
					subscription,
					approved,
				} => {
					if let Some(account) = &account {
						self.submit(
							Job::SetSubscription {
								account: account.clone(),
								subscription,
								approved,
							},
							None,
							state.generation,
							ctx,
							messaging,
						);
					}
				}
				ExtensionRequest::SetChannelHooks { hooks } => {
					if let Some(account) = &account {
						self.submit(
							Job::SetChannelHooks {
								account: account.clone(),
								hooks,
							},
							None,
							state.generation,
							ctx,
							messaging,
						);
					}
				}
				ExtensionRequest::SetSecret {
					id,
					connection,
					secret,
					value,
				} => {
					self.submit(
						Job::SetSecret {
							id,
							account: account.clone(),
							connection,
							secret,
							value,
						},
						None,
						state.generation,
						ctx,
						messaging,
					);
				}
				ExtensionRequest::SetCatalogSource { source, token } => self.submit(
					Job::SetCatalogSource { source, token },
					None,
					state.generation,
					ctx,
					messaging,
				),
				ExtensionRequest::RemoveCatalogSource { id } => self.submit(
					Job::RemoveCatalogSource { id },
					None,
					state.generation,
					ctx,
					messaging,
				),
				ExtensionRequest::RefreshCatalogSource { id } => self.submit(
					Job::RefreshCatalogSource { id },
					None,
					state.generation,
					ctx,
					messaging,
				),
				ExtensionRequest::RemoveFileHandle {
					id,
					connection,
					root,
				} => {
					self.submit(
						Job::RemoveFileHandle {
							id,
							account: account.clone(),
							connection,
							root,
						},
						None,
						state.generation,
						ctx,
						messaging,
					);
				}
				ExtensionRequest::SetDatabaseQuota {
					id,
					connection,
					bytes,
				} => {
					self.submit(
						Job::SetDatabaseQuota {
							id,
							account: account.clone(),
							connection,
							bytes,
						},
						None,
						state.generation,
						ctx,
						messaging,
					);
				}
				ExtensionRequest::Disable { id, delete_data } => {
					self.message_events.retain(|event| event.id != id);
					if let Some(entry) = self.installed.iter().find(|e| e.manifest.id == id) {
						let kind = entry.manifest.kind;
						let connection_plugin =
							entry.manifest.capabilities.contains(&Capability::ApiProxy);
						self.cancel_previews(messaging);
						self.pending.retain(|_, pending| pending.cleanup);
						messaging.extensions.remove_runtime(&id);
						self.disabled.insert(id.clone());
						self.refresh_start_screen();
						self.apply_theme(ctx);
						self.entries(messaging);
						self.submit(
							Job::Disable {
								id,
								kind,
								account: if connection_plugin {
									None
								} else {
									account.clone()
								},
								delete_data,
							},
							None,
							state.generation,
							ctx,
							messaging,
						);
					}
				}
				ExtensionRequest::Invoke {
					id,
					mut invocation,
					mut context,
				} => {
					let connection_plugin = self.installed.iter().any(|entry| {
						entry.manifest.id == id
							&& entry.manifest.capabilities.contains(&Capability::ApiProxy)
					});
					if !context.is_current(state)
						|| self.disabled.contains(&id)
						|| !self.installed.iter().any(|e| e.manifest.id == id)
						|| invocation.send_target.is_some() && account.is_none()
						|| account.is_none() && !connection_plugin
					{
						// A draft waiting for its hook falls back instead of waiting forever.
						messaging.extensions.send_failed(&id, &invocation);
						messaging.extensions.page_failed(&id, &invocation);
						// The plugin never sees this click, so a toggle keeps its old state.
						messaging
							.extensions
							.revert_composer_toggle(&id, &invocation);
						continue;
					}
					// Hooks and page row fetches get only their own input.
					let hook =
						invocation.send_target.is_some() || invocation.page_request.is_some();
					let entry = self.installed.iter().find(|e| e.manifest.id == id).unwrap();
					let manifest = &entry.manifest;
					if !connection_plugin && !hook {
						attach_app_data(
							&mut invocation,
							state,
							messaging,
							manifest,
							entry.interface_ui.as_ref(),
						);
					}
					if extension_host::snapshot::uses_app(&manifest.capabilities)
						|| manifest.capabilities.contains(&Capability::LocalMessages)
					{
						// App snapshots and proposals belong to the conversation that produced them.
						context.app_wide = false;
						context.channel = state.selected;
					}
					let pending = Some((id.clone(), invocation.clone(), context));
					self.submit(
						Job::Invoke {
							id,
							account: if connection_plugin {
								String::new()
							} else {
								account.clone().unwrap()
							},
							invocation,
						},
						pending,
						state.generation,
						ctx,
						messaging,
					);
				}
				ExtensionRequest::ActionResult {
					id,
					result,
					mut context,
				} => {
					let Some(entry) = self.installed.iter().find(|entry| {
						entry.manifest.id == id
							&& entry.error.is_none()
							&& !self.disabled.contains(&id)
							&& entry
								.manifest
								.capabilities
								.contains(&Capability::ActionFeedback)
					}) else {
						continue;
					};
					let Some(action) = entry
						.manifest
						.actions
						.iter()
						.find(|action| action.surface == Surface::AppEvent)
					else {
						continue;
					};
					context.app_wide = true;
					context.channel = None;
					let queued = QueuedEvent {
						id,
						action: action.id.clone(),
						context,
						event: ReactiveEvent::ActionResult(result),
					};
					if self.message_events.len() >= MAX_MESSAGE_EVENTS
						|| self
							.message_events
							.iter()
							.map(QueuedEvent::bytes)
							.sum::<usize>()
							+ queued.bytes()
							> MAX_MESSAGE_EVENT_BYTES
					{
						self.message_events_dropped = true;
					} else {
						self.message_events.push_back(queued);
					}
				}
			}
		}
		state.set_preserve_deleted_messages(
			account.is_some()
				&& self.installed.iter().any(|entry| {
					entry.error.is_none()
						&& !self.disabled.contains(&entry.manifest.id)
						&& entry.preserve_deleted_messages
				}),
		);
		messaging.set_interface_tweaks(self.interface_tweaks());
		let interface = self.plugin_interface();
		if interface != self.published_interface {
			self.published_interface = interface.clone();
			messaging.set_plugin_interface(interface);
		}
		let max_texture = ctx.input(|input| input.max_texture_side);
		if self
			.installed
			.iter()
			.filter_map(|entry| entry.background_image.as_ref())
			.any(|image| image.resolution().iter().any(|side| *side > max_texture))
		{
			messaging.extensions.notify(ui::design::Level::Warning, format!(
				"This device supports background images up to {max_texture} pixels per edge. Choose a smaller image."
			));
		}
		messaging.extensions.busy = self.picker.is_some()
			|| self.theme_picker.is_some()
			|| self.pending.values().any(|pending| {
				pending.preview.is_none()
					&& !pending.catalog
					&& !pending.reactive()
					&& pending.tick.is_none()
			});
		messaging.extensions.catalog_refreshing =
			self.pending.values().any(|pending| pending.catalog);
		if self.refresh_catalog_on_open(
			messaging.extension_settings_page(),
			messaging.extensions.busy || messaging.extensions.catalog_refreshing,
		) {
			self.submit(Job::RefreshCatalog, None, state.generation, ctx, messaging);
			messaging.extensions.catalog_refreshing = true;
		}
		if !self.host.as_ref().unwrap().busy() {
			self.pending.retain(|_, pending| pending.cleanup);
		}
		self.app_events(state, messaging);
		self.shown_events(state, messaging);
		self.queue_draft_status(ctx, state, messaging, Instant::now());
		let available = self.scope_current(state);
		let installed = &self.installed;
		let disabled = &self.disabled;
		self.message_events.retain(|event| {
			available
				&& event.event.available(state)
				&& event.context.is_current(state)
				&& !disabled.contains(&event.id)
				&& installed
					.iter()
					.any(|entry| entry.manifest.id == event.id && entry.error.is_none())
		});
		if std::mem::take(&mut self.message_events_dropped) {
			messaging.extensions.notify(
				ui::design::Level::Warning,
				"Some plugin events were skipped because the event queue was full.",
			);
		}
		if !self.message_events.is_empty() {
			let wait = self.message_event_at.map_or(Duration::ZERO, |at| {
				MESSAGE_EVENT_INTERVAL.saturating_sub(at.elapsed())
			});
			if wait.is_zero() && !self.host.as_ref().unwrap().busy() {
				let queued = self.message_events.pop_front().unwrap();
				if let Some(account) = &account {
					let mut invocation = Invocation {
						action: queued.action,
						..Default::default()
					};
					let feedback = matches!(&queued.event, ReactiveEvent::ActionResult(_));
					match queued.event {
						ReactiveEvent::Message(event) => {
							invocation.message_event = Some(Box::new(event))
						}
						ReactiveEvent::Draft => {
							invocation.hook = Some(extensions::Hook::Draft);
							invocation.composer.clone_from(&queued.context.draft);
						}
						ReactiveEvent::App(kind) => {
							invocation.app_event = Some(kind);
							let entry = self
								.installed
								.iter()
								.find(|e| e.manifest.id == queued.id)
								.unwrap();
							attach_app_data(
								&mut invocation,
								state,
								messaging,
								&entry.manifest,
								entry.interface_ui.as_ref(),
							);
						}
						ReactiveEvent::ActionResult(result) => {
							invocation.app_event = Some(AppEventKind::Context);
							invocation.action_result = Some(result);
							let entry = self
								.installed
								.iter()
								.find(|e| e.manifest.id == queued.id)
								.unwrap();
							attach_app_data(
								&mut invocation,
								state,
								messaging,
								&entry.manifest,
								entry.interface_ui.as_ref(),
							);
						}
					}
					let pending = Some((
						queued.id.clone(),
						invocation.clone(),
						if feedback {
							ExtensionContext::capture(state, false)
						} else {
							queued.context
						},
					));
					self.submit(
						Job::Invoke {
							id: queued.id,
							account: account.clone(),
							invocation,
						},
						pending,
						state.generation,
						ctx,
						messaging,
					);
					self.message_event_at = Some(Instant::now());
				}
			} else if !wait.is_zero() {
				ctx.request_repaint_after(wait);
			}
		}
		self.schedule_ticks(&account, state.generation, ctx, messaging);
		// Captions belong to the call they were shown in.
		if state.voice.active.is_none() {
			messaging.call_captions.clear();
		}
		self.notifications(&account, state, ctx, messaging);
		self.media_workers(&account, state, ctx, messaging);
		self.journal(&account, state, ctx, messaging);
		self.topics(&account, state.generation, ctx, messaging);
		self.annotate(&account, state, ctx, messaging);
	}
	/// Hands the open channel's new and edited messages to the plugins annotating it, one
	/// batch at a time after everything else.
	fn annotate(
		&mut self,
		account: &Option<String>,
		state: &State,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		let (Some(account), Some(channel)) = (account, state.selected) else {
			return;
		};
		let annotators = extension_host::hooks::annotators(&self.channel_hooks, channel);
		if annotators.is_empty() {
			return;
		}
		if self.host.as_ref().unwrap().busy()
			|| !self.pending.is_empty()
			|| !self.message_events.is_empty()
			|| !self.start_screen_loaded
		{
			return;
		}
		let wait = self.annotate_at.map_or(Duration::ZERO, |at| {
			ANNOTATE_INTERVAL.saturating_sub(at.elapsed())
		});
		if !wait.is_zero() {
			ctx.request_repaint_after(wait);
			return;
		}
		let due = annotators.iter().find_map(|id| {
			let entry = self.installed.iter().find(|entry| {
				entry.manifest.id == *id && entry.error.is_none() && !self.disabled.contains(id)
			})?;
			let action = entry
				.manifest
				.actions
				.iter()
				.find(|action| action.surface == Surface::Annotate)?;
			let batch = self.annotated.due(state, id)?;
			Some((id.clone(), action.id.clone(), batch))
		});
		let Some((id, action, batch)) = due else {
			return;
		};
		self.annotated.given(state, &id, &batch);
		let invocation = Invocation {
			action,
			annotate: Some(Box::new(batch)),
			..Default::default()
		};
		self.submit(
			Job::Invoke {
				id: id.clone(),
				account: account.clone(),
				invocation: invocation.clone(),
			},
			Some((id, invocation, ExtensionContext::capture(state, false))),
			state.generation,
			ctx,
			messaging,
		);
		self.annotate_at = Some(Instant::now());
	}
	/// Hands the enabled `notification` plugins to the pipeline and runs the next one on a
	/// waiting alert, ahead of other background work.
	fn notifications(
		&mut self,
		account: &Option<String>,
		state: &State,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		let handlers = if account.is_some() && self.start_screen_loaded {
			self.installed
				.iter()
				.filter(|entry| {
					entry.error.is_none() && !self.disabled.contains(&entry.manifest.id)
				})
				.filter_map(|entry| {
					let action = entry
						.manifest
						.actions
						.iter()
						.find(|action| action.surface == Surface::Notification)?;
					Some((entry.manifest.id.clone(), action.id.clone()))
				})
				.collect()
		} else {
			Vec::new()
		};
		self.notify.set_handlers(handlers);
		// A run whose job was cancelled or belonged to an earlier session fails open.
		if let Some((plugin, message)) = &self.notify_running
			&& !self.pending.values().any(|pending| {
				pending
					.invocation
					.as_ref()
					.is_some_and(|(_, input, _)| input.notification.is_some())
			}) {
			self.notify.failed(plugin, message);
			self.notify_running = None;
		}
		let Some(account) = account else {
			return;
		};
		if self.notify_running.is_some() || self.host.as_ref().unwrap().busy() {
			return;
		}
		let Some(request) = self.notify.next_request() else {
			return;
		};
		self.notify_running = Some((request.plugin.clone(), request.input.message_id.clone()));
		let invocation = Invocation {
			action: request.action,
			notification: Some(Box::new(request.input)),
			..Default::default()
		};
		self.submit(
			Job::Invoke {
				id: request.plugin.clone(),
				account: account.clone(),
				invocation: invocation.clone(),
			},
			Some((
				request.plugin,
				invocation,
				ExtensionContext::capture(state, false),
			)),
			state.generation,
			ctx,
			messaging,
		);
	}
	/// Runs a media worker per enabled `media` plugin during a call: it hears the call start,
	/// who joins and leaves, and the end, and its captions show in the call.
	fn media_workers(
		&mut self,
		account: &Option<String>,
		state: &State,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		let call = state
			.voice
			.active
			.as_ref()
			.map(|call| call.channel)
			.filter(|_| account.is_some() && self.start_screen_loaded);
		let wanted: Vec<String> = match call {
			Some(_) => self
				.installed
				.iter()
				.filter(|entry| {
					entry.error.is_none()
						&& !self.disabled.contains(&entry.manifest.id)
						&& entry
							.manifest
							.capabilities
							.contains(&Capability::MediaWorker)
						&& entry
							.manifest
							.actions
							.iter()
							.any(|action| action.surface == Surface::Media)
				})
				.map(|entry| entry.manifest.id.clone())
				.collect(),
			None => Vec::new(),
		};
		self.media.retain(|id, session| {
			let keep = wanted.contains(id) && Some(session.channel) == call;
			if !keep {
				session.worker.push(
					vec![extensions::MediaItem::Event {
						time_us: session.started.elapsed().as_micros() as u64,
						event: extensions::CallEvent::Ended,
					}],
					Vec::new(),
				);
			}
			keep
		});
		if call.is_none() {
			self.media_retry.clear();
			self.media_failures.clear();
		}
		let (Some(channel), Some(account)) = (call, account) else {
			self.update_media_tap();
			return;
		};
		let present: BTreeSet<model::Id> = state
			.voice
			.roster
			.iter()
			.filter(|entry| entry.channel == channel)
			.map(|entry| entry.participant.user)
			.collect();
		let now = Instant::now();
		self.media_retry.retain(|_, at| *at > now);
		for id in &wanted {
			if self.media.contains_key(id) || self.media_retry.contains_key(id) {
				continue;
			}
			let repaint = ctx.clone();
			// A worker that writes files gets a longer queue, so a disk that stalls for a
			// moment does not cut holes into what it records.
			let backlog = if self.installed.iter().any(|entry| {
				entry.manifest.id == *id && entry.manifest.capabilities.contains(&Capability::Files)
			}) {
				extension_host::media::Backlog::FILES
			} else {
				extension_host::media::Backlog::LIVE
			};
			let worker = self.host.as_ref().unwrap().start_media(
				id,
				account,
				backlog,
				Arc::new(move || repaint.request_repaint()),
			);
			let guild = state.channel(channel).and_then(|channel| channel.guild);
			let mut first = vec![extensions::MediaItem::Event {
				time_us: 0,
				event: extensions::CallEvent::Started {
					channel_id: channel.0.to_string(),
					guild_id: guild.map(|guild| guild.0.to_string()),
					restarted_after: self
						.media_failures
						.remove(id)
						.filter(|(call, _)| *call == channel)
						.map(|(_, reason)| reason),
				},
			}];
			if let Some(state) = self.media_states.get(id) {
				first.push(extensions::MediaItem::State {
					time_us: 0,
					state: state.clone(),
				});
			}
			worker.push(first, Vec::new());
			self.media.insert(
				id.clone(),
				MediaSession {
					worker,
					channel,
					participants: BTreeSet::new(),
					started: now,
					chunks: true,
				},
			);
		}
		let mut failed = Vec::new();
		for (id, session) in &mut self.media {
			let time_us = session.started.elapsed().as_micros() as u64;
			let event = |event| extensions::MediaItem::Event { time_us, event };
			let mut items: Vec<_> = present
				.difference(&session.participants)
				.map(|user| {
					event(extensions::CallEvent::Joined {
						user_id: user.0.to_string(),
					})
				})
				.chain(session.participants.difference(&present).map(|user| {
					event(extensions::CallEvent::Left {
						user_id: user.0.to_string(),
					})
				}))
				.collect();
			items.truncate(extensions::media::MAX_MEDIA_ITEMS);
			if !items.is_empty() {
				session.worker.push(items, Vec::new());
				session.participants.clone_from(&present);
			}
			while let Some(event) = session.worker.try_event() {
				match event {
					extension_host::media::MediaEvent::Captions(captions) => {
						if let Some(entry) =
							self.installed.iter().find(|entry| entry.manifest.id == *id)
						{
							messaging.call_captions.set(
								id,
								&entry.manifest.name,
								captions,
								Instant::now(),
							);
						}
					}
					extension_host::media::MediaEvent::Keyframes(streams) => {
						for stream in streams {
							let Some((kind, user)) = stream.split_once(':') else {
								continue;
							};
							let source = match kind {
								"camera" => discord_voice::tap::Source::Camera,
								"screen" => discord_voice::tap::Source::Screen,
								_ => continue,
							};
							if let Ok(user) = user.parse() {
								discord_voice::tap::request_keyframe(source, user);
							}
						}
					}
					extension_host::media::MediaEvent::Chunks(chunks) => session.chunks = chunks,
					extension_host::media::MediaEvent::Failed(error) => {
						messaging.extensions.notify(
							ui::design::Level::Warning,
							format!("{id} stopped handling the call and restarts shortly. {error}"),
						);
						failed.push((id.clone(), session.channel, error));
					}
				}
			}
		}
		for (id, channel, mut error) in failed {
			self.media.remove(&id);
			self.media_retry.insert(id.clone(), now + MEDIA_RETRY);
			let mut end = error.len().min(extensions::media::MAX_MEDIA_RESTART_BYTES);
			while !error.is_char_boundary(end) {
				end -= 1;
			}
			error.truncate(end);
			self.media_failures.insert(id, (channel, error));
		}
		self.update_media_tap();
	}
	/// Keeps what a plugin tells its media worker, and hands it to the running one.
	fn set_media_state(&mut self, id: &str, state: Option<serde_json::Value>) {
		let Some(state) = state else {
			return;
		};
		if let Some(session) = self.media.get(id) {
			session.worker.push(
				vec![extensions::MediaItem::State {
					time_us: session.started.elapsed().as_micros() as u64,
					state: state.clone(),
				}],
				Vec::new(),
			);
		}
		self.media_states.insert(id.to_owned(), state);
	}
	/// Points the media tap at the running workers granted packets or audio that want them.
	fn update_media_tap(&mut self) {
		let targets = self
			.media
			.iter()
			.filter_map(|(id, session)| {
				let grants = &self
					.installed
					.iter()
					.find(|entry| entry.manifest.id == *id)?
					.manifest
					.capabilities;
				Some(crate::media_tap::Target {
					plugin: id.clone(),
					sender: session.worker.sender(),
					packets: session.chunks && grants.contains(&Capability::MediaPackets),
					audio: session.chunks && grants.contains(&Capability::MediaAudio),
					own: grants.contains(&Capability::MediaOwn),
					started: session.started,
				})
			})
			.collect();
		self.media_tap.set_targets(targets);
	}
	/// Opens the picker a plugin asked for, and saves what the user picked.
	fn file_picker(
		&mut self,
		account: &Option<String>,
		state: &State,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Runtime,
		window: &Arc<winit::window::Window>,
		messaging: &mut ui::MessagingUi,
	) {
		if self.file_pick.is_none()
			&& let Some((id, pick)) = self.pick_request.take()
		{
			let Some(name) = self
				.installed
				.iter()
				.find(|entry| entry.manifest.id == id && !self.disabled.contains(&id))
				.map(|entry| entry.manifest.name.clone())
			else {
				return;
			};
			let kind = match pick.kind {
				extensions::PickKind::Folder => platform::save::Pick::Folder,
				extensions::PickKind::File => platform::save::Pick::File,
				extensions::PickKind::SaveFile => {
					platform::save::Pick::Save(pick.name.clone().unwrap_or_default())
				}
			};
			let (send, receive) = mpsc::sync_channel(1);
			let future = platform::save::plugin_pick(
				window.clone(),
				kind,
				format!("{name}: {}", pick.purpose),
			);
			let repaint = ctx.clone();
			runtime.spawn(async move {
				let _ = send.send(future.await);
				repaint.request_repaint();
			});
			self.file_pick = Some((id, pick, receive));
		}
		let picked = match self
			.file_pick
			.as_ref()
			.map(|(_, _, receive)| receive.try_recv())
		{
			Some(Ok(picked)) => picked,
			Some(Err(mpsc::TryRecvError::Disconnected)) => None,
			_ => return,
		};
		let Some((id, pick, _)) = self.file_pick.take() else {
			return;
		};
		let connection = self.installed.iter().any(|entry| {
			entry.manifest.id == id && entry.manifest.capabilities.contains(&Capability::ApiProxy)
		});
		match picked {
			Some(path) => self.submit(
				Job::AddFileHandle {
					id,
					account: account.clone(),
					connection,
					pick,
					path,
				},
				None,
				state.generation,
				ctx,
				messaging,
			),
			None => Self::pick_answer(
				state,
				messaging,
				id,
				pick.action,
				("cancelled", "true".into()),
			),
		}
	}
	/// Runs the plugin's pick action with what became of its pick.
	fn pick_answer(
		state: &State,
		messaging: &mut ui::MessagingUi,
		id: String,
		action: String,
		value: (&str, String),
	) {
		messaging
			.extensions
			.requests
			.push(ExtensionRequest::Invoke {
				id,
				invocation: Invocation {
					action,
					values: [(value.0.to_owned(), value.1)].into(),
					..Default::default()
				},
				context: ExtensionContext::panel(state),
			});
	}
	/// Shows a running plugin's caption lines while the user is in a call.
	fn show_captions(
		&self,
		state: &State,
		messaging: &mut ui::MessagingUi,
		id: &str,
		captions: Option<Vec<extensions::Caption>>,
	) {
		let Some(captions) = captions else {
			return;
		};
		let Some(entry) = self.installed.iter().find(|entry| {
			entry.manifest.id == id && entry.error.is_none() && !self.disabled.contains(id)
		}) else {
			return;
		};
		if state.voice.active.is_some() {
			messaging
				.call_captions
				.set(id, &entry.manifest.name, captions, Instant::now());
		}
	}
	/// Takes in a desktop alert for the enabled `notification` plugins.
	pub fn offer_notification(&mut self, state: &State, alert: crate::notification_runtime::Alert) {
		let crate::notification_runtime::Alert::Message {
			channel,
			message,
			author,
			direct,
			title,
			body,
			avatar_key,
			image_path,
		} = alert;
		self.notify.offer(
			extension_host::notify::Alert {
				source: extensions::NotificationSource::Gateway,
				message,
				channel,
				guild: state.channel(channel).and_then(|channel| channel.guild),
				author: Some(author),
				direct,
				title,
				body,
				extra: (avatar_key, image_path),
			},
			Instant::now(),
		);
	}
	/// The next alert to show: shaped by its plugins, or as it stands once they were too slow.
	pub fn take_notification(
		&mut self,
		ctx: &egui::Context,
	) -> Option<extension_host::notify::Ready<(String, Option<String>)>> {
		if let Some(wait) = self.notify.expire(Instant::now()) {
			ctx.request_repaint_after(wait);
		}
		self.notify.take_ready()
	}
	/// Drops alerts still waiting for plugins after a read, mute or connection change.
	pub fn dismiss_notifications(&mut self) {
		self.notify.dismiss(false);
	}
	fn topic_action(entry: &InstalledExtension) -> Option<&str> {
		entry
			.manifest
			.actions
			.iter()
			.find(|action| action.surface == Surface::Topic)
			.map(|action| action.id.as_str())
	}
	/// Hands the broker the approved subscriptions whose plugins both run, and starts one
	/// topic delivery when a subscriber has messages waiting.
	fn topics(
		&mut self,
		account: &Option<String>,
		generation: u64,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		let running = |id: &str| {
			self.installed.iter().any(|entry| {
				entry.manifest.id == id && entry.error.is_none() && !self.disabled.contains(id)
			})
		};
		let live: BTreeSet<_> = if account.is_some() && self.start_screen_loaded {
			self.subscriptions
				.iter()
				.filter(|subscription| {
					running(&subscription.subscriber) && running(&subscription.provider)
				})
				.cloned()
				.collect()
		} else {
			BTreeSet::new()
		};
		let broker = self.host.as_ref().unwrap().broker();
		if live != self.live_subscriptions {
			broker.set_subscriptions(live.clone());
			self.live_subscriptions = live;
		}
		let Some(account) = account else {
			return;
		};
		if self.host.as_ref().unwrap().busy()
			|| !self.message_events.is_empty()
			|| self
				.pending
				.values()
				.any(|pending| pending.delivery.is_some())
		{
			return;
		}
		let now = Instant::now();
		self.topic_retry.retain(|_, at| *at > now);
		let Some((id, action)) = broker.pending().into_iter().find_map(|id| {
			if self.topic_retry.contains_key(&id) {
				return None;
			}
			let entry = self
				.installed
				.iter()
				.find(|entry| entry.manifest.id == id)?;
			Some((id.clone(), Self::topic_action(entry)?.to_owned()))
		}) else {
			if let Some(next) = self.topic_retry.values().min() {
				ctx.request_repaint_after(next.saturating_duration_since(now));
			}
			return;
		};
		let job = Job::Invoke {
			id: id.clone(),
			account: account.clone(),
			invocation: Invocation {
				action,
				..Default::default()
			},
		};
		match self.host.as_mut().unwrap().submit(job, &repaint(ctx)) {
			Ok(token) => {
				self.pending.insert(
					token,
					Pending {
						catalog: false,
						theme_save: false,
						generation,
						cleanup: false,
						reconcile: false,
						preview: None,
						invocation: None,
						tick: None,
						delivery: Some(id),
					},
				);
			}
			Err(error) => messaging.extensions.report_error(error),
		}
	}

	/// Debounces draft work, shares the reactive queue and gives foreground work priority.
	fn queue_draft_status(
		&mut self,
		ctx: &egui::Context,
		state: &State,
		messaging: &mut ui::MessagingUi,
		now: Instant,
	) {
		let enabled = |entry: &InstalledExtension| {
			entry.error.is_none()
				&& !self.disabled.contains(&entry.manifest.id)
				&& entry
					.manifest
					.capabilities
					.contains(&Capability::ComposerStatus)
		};
		if !self.scope_current(state)
			|| !ReactiveEvent::Draft.available(state)
			|| !self.installed.iter().any(|entry| {
				enabled(entry)
					&& entry
						.manifest
						.actions
						.iter()
						.any(|action| action.surface == Surface::Draft)
			}) {
			self.draft_status_input = None;
			self.draft_status_due = None;
			self.draft_status_completed.clear();
			messaging.extensions.clear_composer_status();
			return;
		}
		if self
			.draft_status_input
			.as_ref()
			.is_none_or(|input| !input.is_current(state))
		{
			self.draft_status_input = Some(ExtensionContext::capture(state, true));
			self.draft_status_due = Some(now + DRAFT_STATUS_DELAY);
			self.draft_status_completed.clear();
			messaging.extensions.clear_composer_status();
			self.message_events
				.retain(|queued| !matches!(queued.event, ReactiveEvent::Draft));
		}
		let due = self.draft_status_due.unwrap_or(now);
		if now < due {
			ctx.request_repaint_after(due - now);
			return;
		}
		let Some(context) = self.draft_status_input.as_ref() else {
			return;
		};
		let mut bytes = self
			.message_events
			.iter()
			.map(QueuedEvent::bytes)
			.sum::<usize>();
		for entry in self.installed.iter().filter(|entry| enabled(entry)) {
			let Some(action) = entry
				.manifest
				.actions
				.iter()
				.find(|action| action.surface == Surface::Draft)
			else {
				continue;
			};
			let id = &entry.manifest.id;
			if self.draft_status_completed.contains(id)
				|| self.message_events.iter().any(|queued| {
					queued.id == *id
						&& matches!(queued.event, ReactiveEvent::Draft)
						&& queued.context.is_current(state)
				})
				|| self.pending.values().any(|pending| {
					pending
						.invocation
						.as_ref()
						.is_some_and(|(running, input, context)| {
							running == id
								&& input.hook == Some(extensions::Hook::Draft)
								&& context.is_current(state)
						})
				}) {
				continue;
			}
			let event = QueuedEvent {
				id: id.clone(),
				action: action.id.clone(),
				context: context.clone(),
				event: ReactiveEvent::Draft,
			};
			let size = event.bytes();
			if size > MAX_MESSAGE_EVENT_BYTES {
				self.draft_status_completed.insert(id.clone());
				messaging.extensions.notify(
					ui::design::Level::Warning,
					"The composer draft is too large for a plugin status.",
				);
				continue;
			}
			if self.message_events.len() >= MAX_MESSAGE_EVENTS
				|| bytes + size > MAX_MESSAGE_EVENT_BYTES
			{
				ctx.request_repaint_after(MESSAGE_EVENT_INTERVAL);
				return;
			}
			self.message_events.push_back(event);
			bytes += size;
		}
		self.draft_status_due = None;
	}
	fn schedule_ticks(
		&mut self,
		account: &Option<String>,
		generation: u64,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		let Some(account) = account else {
			self.ticks.clear();
			self.transitions.clear();
			return;
		};
		let now = Instant::now();
		let active: BTreeSet<String> = self
			.installed
			.iter()
			.filter(|entry| {
				entry.error.is_none()
					&& !self.disabled.contains(&entry.manifest.id)
					&& entry
						.manifest
						.actions
						.iter()
						.any(|action| action.surface == Surface::Tick)
			})
			.map(|entry| entry.manifest.id.clone())
			.collect();
		self.ticks.retain(|id, _| active.contains(id));
		self.transitions.retain(|id, _| active.contains(id));
		for id in &active {
			self.ticks.entry(id.clone()).or_insert(TickSchedule {
				enabled_at: now,
				next_due: now,
				paused: false,
			});
		}

		if self.host.as_ref().is_some_and(|host| !host.busy()) {
			let due = active.iter().find(|id| {
				self.ticks
					.get(*id)
					.is_some_and(|schedule| !schedule.paused && now >= schedule.next_due)
					&& !self.tick_pending(generation, id)
			});
			if let Some(id) = due.cloned()
				&& let Some(action) = self
					.installed
					.iter()
					.find(|entry| entry.manifest.id == id)
					.and_then(|entry| {
						entry
							.manifest
							.actions
							.iter()
							.find(|action| action.surface == Surface::Tick)
					})
					.map(|action| action.id.clone())
			{
				let elapsed = now
					.saturating_duration_since(self.ticks[&id].enabled_at)
					.as_millis()
					.min(u128::from(u64::MAX)) as u64;
				let job = Job::Invoke {
					id: id.clone(),
					account: account.clone(),
					invocation: Invocation {
						action,
						tick_ms: Some(elapsed),
						..Default::default()
					},
				};
				match self.host.as_mut().unwrap().submit(job, &repaint(ctx)) {
					Ok(token) => {
						self.pending.insert(
							token,
							Pending {
								catalog: false,
								theme_save: false,
								generation,
								cleanup: false,
								reconcile: false,
								preview: None,
								invocation: None,
								tick: Some(id),
								delivery: None,
							},
						);
					}
					Err(error) => {
						self.ticks.get_mut(&id).unwrap().paused = true;
						messaging.extensions.notify(ui::design::Level::Warning, format!(
							"{id} animation paused because its tick could not start; disable and re-enable it to retry. {error}"
						));
					}
				}
			}
		}

		let easing = self
			.transitions
			.values()
			.any(|transition| now < transition.start + transition.duration);
		if easing {
			self.apply_theme(ctx);
			ctx.request_repaint_after(Duration::from_millis(TRANSITION_REPAINT_MS));
		} else if self.host.as_ref().is_some_and(|host| !host.busy())
			&& let Some(wait) = self
				.ticks
				.iter()
				.filter(|(id, schedule)| !schedule.paused && !self.tick_pending(generation, id))
				.map(|(_, schedule)| schedule.next_due.saturating_duration_since(now))
				.min()
		{
			ctx.request_repaint_after(wait);
		}
	}
	fn refresh_catalog_on_open(&mut self, page: Option<ExtensionKind>, busy: bool) -> bool {
		if page != self.catalog_page {
			self.catalog_refresh_pending = page.is_some();
		}
		self.catalog_page = page;
		if self.catalog_refresh_pending && !busy {
			self.catalog_refresh_pending = false;
			return true;
		}
		false
	}

	fn cancel_background_for_request(
		&mut self,
		request: &ExtensionRequest,
		messaging: &mut ui::MessagingUi,
	) {
		if !matches!(
			request,
			ExtensionRequest::Preview { .. } | ExtensionRequest::ActionResult { .. }
		) && !self.pending.is_empty()
			&& self
				.pending
				.values()
				.all(|pending| pending.preview.is_some() || pending.catalog || pending.reactive())
		{
			self.cancel_previews(messaging);
			self.host.as_mut().unwrap().cancel();
			self.pending.clear();
		}
	}

	fn cancel_previews(&self, messaging: &mut ui::MessagingUi) {
		for (id, _) in self
			.pending
			.values()
			.filter_map(|pending| pending.preview.as_ref())
		{
			messaging.extensions.retry_preview(id);
		}
	}
	fn submit(
		&mut self,
		job: Job,
		invocation: Option<(String, Invocation, ExtensionContext)>,
		generation: u64,
		ctx: &egui::Context,
		messaging: &mut ui::MessagingUi,
	) {
		if matches!(job, Job::Load { .. }) {
			self.api_proxy_loaded = false;
		}
		let preview = match &job {
			Job::Preview { id, preview, .. } => Some((id.clone(), preview.sha256.clone())),
			_ => None,
		};
		let cleanup = matches!(job, Job::Disable { .. } | Job::Logout { .. });
		let theme_save = matches!(job, Job::SaveTheme { .. });
		let catalog = matches!(job, Job::RefreshCatalog);
		let reconcile =
			cleanup || theme_save || matches!(job, Job::Enable { .. } | Job::SelectTheme { .. });
		match self.host.as_mut().unwrap().submit(job, &repaint(ctx)) {
			Ok(token) => {
				self.pending.insert(
					token,
					Pending {
						catalog,
						theme_save,
						cleanup,
						reconcile,
						preview,
						generation,
						invocation,
						tick: None,
						delivery: None,
					},
				);
			}
			Err(error) => {
				if let Some((id, _)) = preview {
					messaging.extensions.receive_preview(id, None);
				} else {
					messaging.extensions.report_error(error);
				}
			}
		}
	}
	fn source_for(&self, id: &str, sha256: &str, reviewed: bool) -> Option<InstallSource> {
		self.starters
			.get(id)
			.filter(|entry| reviewed && source_hash(&entry.source) == sha256)
			.map(|entry| entry.source.clone())
			.or_else(|| {
				self.catalog
					.get(id)
					.filter(|entry| reviewed && entry.sha256 == sha256)
					.cloned()
					.map(InstallSource::Catalog)
			})
			.or_else(|| {
				self.imported
					.as_ref()
					.filter(|source| {
						!reviewed && source_id(source) == id && source_hash(source) == sha256
					})
					.cloned()
			})
	}

	fn entries(&self, messaging: &mut ui::MessagingUi) {
		messaging.extensions.catalog_origins = self
			.catalog
			.iter()
			.filter_map(|(id, entry)| {
				let source = entry.catalog_source.as_deref()?;
				let name = messaging
					.extensions
					.catalog_sources
					.iter()
					.find(|status| status.source.id == source)
					.map_or(source, |status| status.source.name.as_str());
				Some((id.clone(), name.to_owned()))
			})
			.collect();
		messaging.extensions.active_theme = self
			.installed
			.iter()
			.find(|entry| entry.active_theme && !self.disabled.contains(&entry.manifest.id))
			.map(|entry| entry.manifest.id.clone());
		let mut entries: BTreeMap<String, ExtensionEntry> = self
			.catalog
			.iter()
			.map(|(id, entry)| {
				(
					id.clone(),
					ExtensionEntry {
						manifest: entry.manifest.clone(),
						description: entry.description.clone(),
						preview: entry.preview.clone(),
						theme_preview: None,
						cover_image: None,
						local_theme: false,
						sha256: entry.sha256.clone(),
						reviewed: true,
						download_bytes: entry.download_bytes,
						enabled: false,
						update_available: false,
						update_manifest: None,
						cleanup_pending: false,
					},
				)
			})
			.collect();
		for (id, starter) in &self.starters {
			if entries.contains_key(id) {
				continue;
			}
			let InstallSource::Bundled {
				manifest, sha256, ..
			} = &starter.source
			else {
				continue;
			};
			entries.insert(
				id.clone(),
				ExtensionEntry {
					manifest: manifest.clone(),
					description: starter.description.into(),
					preview: None,
					theme_preview: starter.theme.clone(),
					cover_image: None,
					local_theme: false,
					sha256: sha256.clone(),
					reviewed: true,
					download_bytes: starter.download_bytes,
					enabled: false,
					update_available: false,
					update_manifest: None,
					cleanup_pending: false,
				},
			);
		}
		for installed in &self.installed {
			let available = entries.get(&installed.manifest.id).filter(|entry| {
				!installed.local_theme
					&& installed.reviewed
					&& entry.manifest.kind == installed.manifest.kind
			});
			let update = available.filter(|entry| {
				entry.manifest.version != installed.manifest.version
					|| !entry.sha256.eq_ignore_ascii_case(&installed.sha256)
			});
			let entry = ExtensionEntry {
				manifest: installed.manifest.clone(),
				description: available.map_or_else(String::new, |entry| entry.description.clone()),
				preview: available.and_then(|entry| entry.preview.clone()),
				theme_preview: installed.theme.clone(),
				cover_image: installed.cover_image.clone(),
				local_theme: installed.local_theme,
				sha256: available
					.map_or_else(|| installed.sha256.clone(), |entry| entry.sha256.clone()),
				reviewed: available.map_or(installed.reviewed, |entry| entry.reviewed),
				download_bytes: available
					.map_or(installed.download_bytes, |entry| entry.download_bytes),
				enabled: !self.disabled.contains(&installed.manifest.id),
				cleanup_pending: self.disabled.contains(&installed.manifest.id),
				update_available: update.is_some(),
				update_manifest: update.map(|entry| entry.manifest.clone()),
			};
			entries.insert(installed.manifest.id.clone(), entry);
		}
		messaging
			.extensions
			.set_entries(entries.into_values().collect());
	}
	fn blended_theme(&self, id: &str) -> Option<extensions::Theme> {
		let transition = self.transitions.get(id)?;
		let t = if transition.duration.is_zero() {
			1.0
		} else {
			(Instant::now()
				.saturating_duration_since(transition.start)
				.as_secs_f64()
				/ transition.duration.as_secs_f64())
			.clamp(0.0, 1.0)
		};
		Some(blend_theme(&transition.from, &transition.to, t))
	}
	/// Applies one plugin invocation result the host accepted: its theme, presence,
	/// tweaks, restated interface tree, device start screen, API proxy and granted background
	/// changes, and shows a result window only when a foreground action has something to display.
	fn apply_invoked(
		&mut self,
		ctx: &egui::Context,
		state: &State,
		messaging: &mut ui::MessagingUi,
		id: &str,
		output: &mut extensions::Output,
		invocation: (Invocation, ExtensionContext),
	) {
		let (invocation, context) = invocation;
		if invocation.hook == Some(extensions::Hook::Draft) {
			if context.is_current(state) && ReactiveEvent::Draft.available(state) {
				self.draft_status_completed.insert(id.to_owned());
				messaging.extensions.set_composer_status(
					id,
					output.composer_status.take(),
					&context,
				);
			}
			return;
		}
		self.show_captions(state, messaging, id, output.captions.take());
		self.set_media_state(id, output.media_state.take());
		if let Some(pick) = output.pick.take() {
			if self.file_pick.is_some() || self.pick_request.is_some() {
				messaging.extensions.notify(
					ui::design::Level::Warning,
					"Finish the open folder or file picker first.",
				);
			} else {
				self.pick_request = Some((id.to_owned(), pick));
			}
		}
		if context.is_current(state)
			&& let Some(appearance) = &output.appearance
		{
			self.transitions.remove(id);
			if let Some(installed) = self
				.installed
				.iter_mut()
				.find(|entry| entry.manifest.id == id)
			{
				installed.theme = Some(appearance.clone());
			}
			self.apply_theme(ctx);
		}
		if context.is_current(state)
			&& let Some(update) = &output.rich_presence
			&& let Some(installed) = self
				.installed
				.iter_mut()
				.find(|entry| entry.manifest.id == id)
		{
			self.rich_presence_changed = true;
			installed.rich_presence = match update {
				extensions::RichPresenceUpdate::Set { presence } => Some(presence.clone()),
				extensions::RichPresenceUpdate::Clear => None,
			};
		}
		if let Some(tweaks) = &output.interface_tweaks
			&& let Some(installed) = self
				.installed
				.iter_mut()
				.find(|entry| entry.manifest.id == id)
		{
			installed.interface_tweaks.clone_from(tweaks);
		}
		// Every result restates the plugin's interface: a tree replaces the one shown, and
		// its absence restores the normal layout. Hooks cannot return one, so keep it.
		let hook = invocation.send_target.is_some()
			|| invocation.annotate.is_some()
			|| invocation.page_request.is_some();
		if !hook
			&& let Some(installed) = self
				.installed
				.iter_mut()
				.find(|entry| entry.manifest.id == id)
		{
			installed.interface_ui.clone_from(&output.interface_ui);
		}
		// Omitted keeps the device start screen; `null` clears this plugin's.
		if let Some(start) = output.start_screen.take()
			&& let Some(installed) = self
				.installed
				.iter_mut()
				.find(|entry| entry.manifest.id == id)
		{
			installed.start_screen = Some(start);
			self.refresh_start_screen();
		}
		if context.is_current(state)
			&& let Some(config) = &output.api_proxy
			&& let Some(installed) = self
				.installed
				.iter_mut()
				.find(|entry| entry.manifest.id == id)
		{
			installed.api_proxy = Some(config.clone());
			self.refresh_api_proxy();
		}
		if !output.background_effects.is_empty() {
			messaging
				.extensions
				.queue_background_effects(id, &context, &output.background_effects);
		}
		let has_alternatives = !output.alternatives.is_empty();
		if has_alternatives
			&& context.is_current(state)
			&& extension_host::message_events::available(state)
			&& alternative_origin_current(state, &invocation)
		{
			let alternatives = std::mem::take(&mut output.alternatives)
				.into_iter()
				.filter_map(|item| {
					let channel = model::Id(item.channel_id.parse().ok()?);
					let id = model::Id(item.message_id.parse().ok()?);
					let message = extension_host::message_events::loaded_text(state, id)?;
					(message.channel == channel).then(|| {
						(
							id,
							channel,
							std::sync::Arc::from(message.content.as_str()),
							item,
						)
					})
				});
			for message in messaging
				.extensions
				.set_message_alternatives(id, alternatives)
			{
				for seen in self.shown_seen.values_mut() {
					seen.remove(&message);
				}
			}
		}
		// A row click, local preview, message alternative or composer toggle with nothing to review updates in
		// place instead of opening the result window.
		let is_toggle = self.installed.iter().any(|entry| {
			entry.manifest.id == id
				&& entry
					.manifest
					.actions
					.iter()
					.any(|action| action.id == invocation.action && action.toggle)
		});
		let silent_result = (invocation.action == extensions::INTERFACE_CLICK_ACTION
			|| output.local_message.is_some()
			|| has_alternatives
			|| is_toggle)
			&& output.panel.is_empty()
			&& output.effects.is_empty()
			&& output.replacement.is_none();
		if invocation.message_event.is_none() && invocation.app_event.is_none() && !silent_result {
			messaging.extensions.present_output(
				id.to_owned(),
				invocation,
				context,
				output.clone(),
				state,
			);
		}
	}
	fn apply_theme(&self, ctx: &egui::Context) {
		// Explicit theme first, then enabled plugin appearances in stable ID order.
		let mut entries: Vec<_> = self
			.installed
			.iter()
			.filter(|entry| {
				entry.error.is_none()
					&& !self.disabled.contains(&entry.manifest.id)
					&& entry.theme.is_some()
					&& (entry.manifest.kind == ExtensionKind::Plugin
						|| entry.active_theme && self.theme_preview.is_none())
			})
			.collect();
		entries.sort_by_key(|entry| {
			(
				entry.manifest.kind == ExtensionKind::Plugin,
				&entry.manifest.id,
			)
		});
		let mut appearance = self
			.theme_preview
			.as_ref()
			.map_or_else(extensions::Theme::default, |(theme, _)| (**theme).clone());
		for entry in &entries {
			let blended = self.blended_theme(&entry.manifest.id);
			appearance.overlay(
				blended
					.as_ref()
					.unwrap_or_else(|| entry.theme.as_ref().unwrap()),
			);
		}
		ui::design::set_extension_theme(
			(!entries.is_empty() || self.theme_preview.is_some()).then_some(&appearance),
		);
		ui::design::set_background_image(
			ctx,
			self.theme_preview.as_ref().map_or_else(
				|| {
					entries
						.iter()
						.find(|entry| entry.active_theme)
						.and_then(|entry| entry.background_image.clone())
				},
				|(_, image)| image.clone(),
			),
		);
		ui::design::apply(ctx);
	}
}
fn source_id(source: &InstallSource) -> &str {
	match source {
		InstallSource::Catalog(entry) => &entry.manifest.id,
		InstallSource::Local { manifest, .. } | InstallSource::Bundled { manifest, .. } => {
			&manifest.id
		}
	}
}

fn source_hash(source: &InstallSource) -> &str {
	match source {
		InstallSource::Catalog(entry) => &entry.sha256,
		InstallSource::Local { sha256, .. } | InstallSource::Bundled { sha256, .. } => sha256,
	}
}

/// Adds a preview only to the active conversation and unchanged action context.
fn apply_local_message_preview(
	state: &mut State,
	context: &ExtensionContext,
	preview: extensions::LocalMessage,
) {
	if context.is_current(state)
		&& let Some(channel) = context.channel
		&& (preview.channel_id.is_empty()
			|| preview.channel_id.parse::<u64>().ok() == Some(channel.0))
	{
		state.push_local_message(channel, preview.content);
	}
}

fn shown_signature(event: &MessageEvent) -> Option<(model::Id, u64)> {
	use std::hash::{DefaultHasher, Hash, Hasher};
	if event.kind != extensions::MessageEventKind::Shown {
		return None;
	}
	let mut signature = DefaultHasher::new();
	event.content.hash(&mut signature);
	Some((
		model::Id(event.message_id.parse().ok()?),
		signature.finish(),
	))
}

/// Discards late results if their triggering message changed, was deleted or left scope.
fn alternative_origin_current(state: &State, input: &Invocation) -> bool {
	let matches = || {
		if let Some(event) = &input.message_event {
			let id = model::Id(event.message_id.parse().ok()?);
			let message = extension_host::message_events::loaded_text(state, id)?;
			return Some(event.content.as_deref()? == message.content);
		}
		let reference = input.selected_message_ref.as_ref()?;
		let id = model::Id(reference.message_id.parse().ok()?);
		let message = extension_host::message_events::loaded_text(state, id)?;
		Some(input.selected_message.as_deref()? == message.display_text())
	};
	matches().unwrap_or(false)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn tick_pending_tracks_the_current_job_and_color_blending_is_continuous() {
		let mut bridge = Bridge::default();
		bridge.pending.insert(
			1,
			Pending {
				catalog: false,
				theme_save: false,
				generation: 7,
				cleanup: false,
				reconcile: false,
				preview: None,
				invocation: None,
				tick: Some("rainbow".into()),
				delivery: None,
			},
		);
		assert!(bridge.tick_pending(7, "rainbow"));
		assert!(!bridge.tick_pending(8, "rainbow"));
		assert_eq!(
			lerp_hex("#000000", "#ffffff", 0.5).as_deref(),
			Some("#808080")
		);
	}

	fn message_events_fixture() -> (Bridge, State, MessageEvent) {
		let state = test_support::demo_state();
		let manifest = serde_json::from_str(include_str!(
			"../../../examples/extensions/message-counter/manifest.json"
		))
		.unwrap();
		let installed = InstalledExtension {
			background_image: None,
			cover_image: None,
			local_theme: false,
			active_theme: false,
			manifest,
			theme: None,
			reviewed: false,
			sha256: "a".repeat(64),
			download_bytes: 1,
			error: None,
			preserve_deleted_messages: false,
			image_sharing: false,
			rich_presence: None,
			api_proxy: None,
			interface_tweaks: Vec::new(),
			interface_ui: None,
			start_screen: None,
		};
		let bridge = Bridge {
			scope: Some((
				state.generation,
				Some(state.user.as_ref().unwrap().id.0.to_string()),
			)),
			installed: vec![installed],
			..Default::default()
		};
		let event = MessageEvent {
			kind: extensions::MessageEventKind::Create,
			channel_id: state.selected.unwrap().0.to_string(),
			message_id: "2".into(),
			author_id: Some("3".into()),
			content: Some("Synthetic message".into()),
		};
		assert!(bridge.has_message_events(&state));
		(bridge, state, event)
	}

	/// Local previews are dismissible and cannot move to a different conversation.
	#[test]
	fn local_message_preview_stays_in_its_invocation_context() {
		let (_, mut state, _) = message_events_fixture();
		let context = ExtensionContext::capture(&state, false);
		let preview = |channel_id: String| extensions::LocalMessage {
			channel_id,
			content: "private preview".into(),
		};
		let timeline_len = state.timeline.len();
		apply_local_message_preview(&mut state, &context, preview(u64::MAX.to_string()));
		assert!(state.interactions.ephemeral.is_empty());
		apply_local_message_preview(&mut state, &context, preview(String::new()));
		let rows = &state.interactions.ephemeral;
		assert_eq!(rows.len(), 1);
		assert_eq!(rows[0].content, "private preview");
		assert_eq!(Some(rows[0].author.id), state.user.as_ref().map(|u| u.id));
		assert_eq!(state.timeline.len(), timeline_len);
		let id = rows[0].id;
		state.expire_interaction(Instant::now());
		assert_eq!(state.interactions.ephemeral[0].id, id);
		state.dismiss_ephemeral(id);
		state.selected = None;
		apply_local_message_preview(&mut state, &context, preview(String::new()));
		assert!(state.interactions.ephemeral.is_empty());
	}

	/// Accepted reactive output reaches the real command queue once, without a foreground click.
	#[test]
	fn reactive_notification_change_reaches_the_command_queue_once() {
		let (mut bridge, mut state, event) = message_events_fixture();
		bridge.installed[0]
			.manifest
			.capabilities
			.extend([Capability::ChannelControl, Capability::BackgroundEffects]);
		let mut messaging = ui::MessagingUi::default();
		bridge.entries(&mut messaging);
		let ctx = egui::Context::default();
		let id = bridge.installed[0].manifest.id.clone();
		let invocation = Invocation {
			action: "message-event".into(),
			message_event: Some(Box::new(event)),
			..Default::default()
		};
		let context = ExtensionContext::capture(&state, false);
		let mut output = extensions::Output {
			background_effects: vec![extensions::HostEffect::AppAction {
				action: extensions::AppAction::SetServerNotifications {
					guild_id: "10".into(),
					level: Some(1),
					muted: None,
					suppress_everyone: Some(true),
					suppress_roles: Some(true),
				},
			}],
			..Default::default()
		};
		bridge.apply_invoked(
			&ctx,
			&state,
			&mut messaging,
			&id,
			&mut output,
			(invocation, context),
		);
		let mut notification_commands = || {
			let mut count = 0;
			ctx.run_ui(egui::RawInput::default(), |ui| {
				count += messaging
					.show(ui, &mut state)
					.into_iter()
					.filter(|command| {
						matches!(
							command,
							client_core::Command::ServerAction {
								action: client_core::server_actions::Action::Notifications {
									guild: model::Id(10),
									..
								},
								..
							}
						)
					})
					.count();
			})
			.drop_without_applying_deltas();
			count
		};
		assert_eq!(notification_commands(), 1);
		assert_eq!(notification_commands(), 0);
	}

	#[test]
	fn shown_events_only_go_to_granted_providers_once_per_text() {
		let (mut bridge, state, mut event) = message_events_fixture();
		event.kind = extensions::MessageEventKind::Shown;
		bridge.message_event(&state, event.clone());
		assert!(bridge.message_events.is_empty());
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::MessageAlternatives);
		bridge.message_event(&state, event.clone());
		bridge.message_event(&state, event.clone());
		assert_eq!(bridge.message_events.len(), 1);
		event.content = Some("Edited synthetic message".into());
		bridge.message_event(&state, event.clone());
		assert_eq!(bridge.message_events.len(), 2);
		// Viewport events stop at half the queue, silently, so live changes still fit.
		for id in 10..10 + MAX_MESSAGE_EVENTS as u64 {
			event.message_id = id.to_string();
			bridge.message_event(&state, event.clone());
		}
		assert_eq!(bridge.message_events.len(), MAX_MESSAGE_EVENTS / 2);
		assert!(!bridge.message_events_dropped);
		event.kind = extensions::MessageEventKind::Create;
		bridge.message_event(&state, event);
		assert_eq!(bridge.message_events.len(), MAX_MESSAGE_EVENTS / 2 + 1);
		assert!(!bridge.message_events_dropped);
	}

	#[test]
	fn discarded_shown_events_can_be_delivered_after_access_recovers() {
		let (mut bridge, state, mut event) = message_events_fixture();
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::MessageAlternatives);
		event.kind = extensions::MessageEventKind::Shown;
		bridge.message_event(&state, event.clone());
		assert_eq!(bridge.message_events.len(), 1);
		bridge.access_changed(&mut ui::MessagingUi::default());
		assert!(bridge.message_events.is_empty());
		bridge.message_event(&state, event);
		assert_eq!(bridge.message_events.len(), 1);
	}

	#[test]
	fn refresh_allows_cancelled_shown_text_to_retry_but_keeps_delivered_text() {
		let (mut bridge, state, mut interrupted) = message_events_fixture();
		let plugin = &mut bridge.installed[0].manifest;
		plugin.capabilities.push(Capability::MessageAlternatives);
		let plugin_id = plugin.id.clone();
		bridge.host = Some(ExtensionHost::new(Default::default()));
		interrupted.kind = extensions::MessageEventKind::Shown;
		let delivered = MessageEvent {
			message_id: "4".into(),
			..interrupted.clone()
		};
		bridge.shown_seen.insert(
			plugin_id.clone(),
			BTreeMap::from([shown_signature(&delivered).unwrap()]),
		);
		bridge.pending.insert(
			1,
			Pending {
				catalog: false,
				theme_save: false,
				generation: state.generation,
				cleanup: false,
				reconcile: false,
				preview: None,
				tick: None,
				delivery: None,
				invocation: Some((
					plugin_id,
					Invocation {
						message_event: Some(Box::new(interrupted.clone())),
						..Default::default()
					},
					ExtensionContext::capture(&state, false),
				)),
			},
		);
		bridge.message_event(&state, interrupted.clone());
		assert!(bridge.message_events.is_empty());
		bridge.cancel_background_for_request(
			&ExtensionRequest::RefreshCatalog,
			&mut ui::MessagingUi::default(),
		);
		bridge.message_event(&state, delivered);
		assert!(bridge.message_events.is_empty());
		bridge.message_event(&state, interrupted.clone());
		assert!(matches!(
			&bridge.message_events.front().unwrap().event,
			ReactiveEvent::Message(event) if event == &interrupted
		));
	}

	/// Typing coalesces until the pause and changing drafts invalidates queued work.
	#[test]
	fn draft_status_debounces_and_drops_old_edits() {
		let (mut bridge, mut state, _) = message_events_fixture();
		let manifest = &mut bridge.installed[0].manifest;
		manifest.capabilities.extend([
			Capability::Composer,
			Capability::ComposerStatus,
			Capability::AppContext,
		]);
		manifest.actions.push(extensions::Action {
			id: "draft".into(),
			label: "Draft status".into(),
			surface: Surface::Draft,
			icon: None,
			placement: None,
			menu: None,
			toggle: false,
			icon_on: None,
			needs_draft: false,
		});
		let id = manifest.id.clone();
		let channel = state.selected.unwrap();
		assert!(state.can_send(channel));
		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let now = Instant::now();
		bridge.queue_draft_status(&ctx, &state, &mut messaging, now);
		assert!(bridge.message_events.is_empty());
		state.drafts.insert(channel, "new draft".into());
		let changed = now + Duration::from_millis(100);
		bridge.queue_draft_status(&ctx, &state, &mut messaging, changed);
		bridge.queue_draft_status(&ctx, &state, &mut messaging, now + DRAFT_STATUS_DELAY);
		assert!(bridge.message_events.is_empty());
		bridge.queue_draft_status(&ctx, &state, &mut messaging, changed + DRAFT_STATUS_DELAY);
		assert_eq!(bridge.message_events.len(), 1);
		assert_eq!(
			bridge.message_events[0].context.draft.as_deref(),
			Some("new draft")
		);
		// Foreground work can clear the queued hook. An unchanged draft must still be retried.
		bridge.message_events.clear();
		bridge.queue_draft_status(&ctx, &state, &mut messaging, changed + DRAFT_STATUS_DELAY);
		assert_eq!(bridge.message_events.len(), 1);
		// An access change removes an app-using plugin's status, so it must be requested again.
		bridge.message_events.clear();
		bridge.draft_status_completed.insert(id);
		bridge.queue_draft_status(&ctx, &state, &mut messaging, changed + DRAFT_STATUS_DELAY);
		assert!(bridge.message_events.is_empty());
		bridge.access_changed(&mut messaging);
		bridge.queue_draft_status(&ctx, &state, &mut messaging, changed + DRAFT_STATUS_DELAY);
		assert_eq!(bridge.message_events.len(), 1);
		state.drafts.insert(channel, "newer draft".into());
		bridge.queue_draft_status(&ctx, &state, &mut messaging, changed + DRAFT_STATUS_DELAY);
		assert!(bridge.message_events.is_empty());
	}

	#[test]
	fn stale_draft_completion_does_not_consume_the_replacement_draft() {
		let (mut bridge, mut state, _) = message_events_fixture();
		let channel = state.selected.unwrap();
		state.drafts.insert(channel, "old draft".into());
		let old = ExtensionContext::capture(&state, true);
		state.drafts.insert(channel, "new draft".into());
		let new = ExtensionContext::capture(&state, true);
		let id = bridge.installed[0].manifest.id.clone();
		let ctx = egui::Context::default();
		let mut messaging = ui::MessagingUi::default();
		let input = || Invocation {
			hook: Some(extensions::Hook::Draft),
			..Default::default()
		};
		let mut stale = extensions::Output {
			composer_status: Some("stale".into()),
			..Default::default()
		};
		bridge.apply_invoked(
			&ctx,
			&state,
			&mut messaging,
			&id,
			&mut stale,
			(input(), old),
		);
		assert!(!bridge.draft_status_completed.contains(&id));
		assert_eq!(stale.composer_status.as_deref(), Some("stale"));
		let mut current = extensions::Output {
			composer_status: Some("current".into()),
			..Default::default()
		};
		bridge.apply_invoked(
			&ctx,
			&state,
			&mut messaging,
			&id,
			&mut current,
			(input(), new),
		);
		assert!(bridge.draft_status_completed.contains(&id));
		assert!(current.composer_status.is_none());
	}

	#[test]
	fn api_proxy_route_survives_pending_reload_and_plugin_errors() {
		let (mut bridge, _, _) = message_events_fixture();
		let config = extensions::ApiProxyConfig::Url {
			url: "http://localhost:8080".into(),
		};
		bridge.installed[0].manifest.capabilities = vec![Capability::ApiProxy];
		bridge.installed[0].api_proxy = Some(config.clone());
		bridge.installed[0].error = Some("failed activation".into());
		bridge.refresh_api_proxy();
		assert!(!bridge.api_proxy_ready());
		bridge.installed[0].error = None;
		bridge.refresh_api_proxy();
		assert!(bridge.api_proxy_ready());
		assert_eq!(bridge.api_proxy(), config);
		bridge.installed[0].error = Some("failed activation".into());
		bridge.refresh_api_proxy();
		assert!(!bridge.api_proxy_ready());
		assert_eq!(bridge.api_proxy(), config);
		bridge.installed.clear();
		assert_eq!(bridge.api_proxy(), config);
		bridge.refresh_api_proxy();
		assert!(bridge.api_proxy_ready());
		assert_eq!(bridge.api_proxy(), extensions::ApiProxyConfig::Direct);
	}

	#[test]
	fn custom_presence_requires_capability_and_clears_with_disable_error_and_logout() {
		let (mut bridge, _, _) = message_events_fixture();
		bridge.installed[0].rich_presence = Some(Box::new(extensions::CustomRichPresence {
			application_id: "123".into(),
			name: "Synthetic".into(),
			..Default::default()
		}));
		assert!(bridge.rich_presence().is_none());
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::RichPresence);
		assert_eq!(bridge.rich_presence().unwrap().name, "Synthetic");
		let id = bridge.installed[0].manifest.id.clone();
		bridge.disabled.insert(id.clone());
		assert!(bridge.rich_presence().is_none());
		bridge.disabled.remove(&id);
		bridge.installed[0].error = Some("Failed".into());
		assert!(bridge.rich_presence().is_none());
		bridge.installed[0].error = None;
		let _ = bridge.logout(&egui::Context::default());
		assert!(bridge.rich_presence().is_none());
	}

	/// Checks that plugin tweaks need the capability and switch off when the plugin is
	/// disabled, fails or the account logs out.
	#[test]
	fn interface_tweaks_require_capability_and_clear_with_disable_error_and_logout() {
		use extensions::InterfaceTweak;
		let (mut bridge, _, _) = message_events_fixture();
		bridge.installed[0].interface_tweaks = vec![InterfaceTweak::ExpandedRoles];
		assert!(bridge.interface_tweaks().is_empty());
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::InterfaceTweaks);
		assert_eq!(
			bridge.interface_tweaks(),
			[InterfaceTweak::ExpandedRoles].into()
		);
		let id = bridge.installed[0].manifest.id.clone();
		bridge.disabled.insert(id.clone());
		assert!(bridge.interface_tweaks().is_empty());
		bridge.disabled.remove(&id);
		bridge.installed[0].error = Some("Failed".into());
		assert!(bridge.interface_tweaks().is_empty());
		bridge.installed[0].error = None;
		let _ = bridge.logout(&egui::Context::default());
		assert!(bridge.interface_tweaks().is_empty());
	}

	/// Checks that a plugin interface needs the capability, names its owning plugin, and
	/// clears when the plugin is disabled, fails or the account logs out.
	#[test]
	fn plugin_interface_requires_capability_and_clears_with_disable_error_and_logout() {
		let (mut bridge, _, _) = message_events_fixture();
		let tree = extensions::InterfaceUi {
			nodes: Vec::new(),
			window: Some(extensions::InterfaceWindow::Call),
			..Default::default()
		};
		bridge.installed[0].interface_ui = Some(tree.clone());
		assert!(bridge.plugin_interface().is_none());
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::InterfaceUi);
		let id = bridge.installed[0].manifest.id.clone();
		assert_eq!(
			bridge.plugin_interface(),
			Some(ui::PluginInterface {
				plugin: id.clone(),
				tree,
			})
		);
		bridge.disabled.insert(id.clone());
		assert!(bridge.plugin_interface().is_none());
		bridge.disabled.remove(&id);
		bridge.installed[0].error = Some("Failed".into());
		assert!(bridge.plugin_interface().is_none());
		bridge.installed[0].error = None;
		let _ = bridge.logout(&egui::Context::default());
		assert!(bridge.plugin_interface().is_none());
	}

	/// Checks the device start screen across a restart: an image screen reloads, it needs the
	/// capability, the lowest plugin id wins, a result without one keeps it, the owner's `null`
	/// hands it to the next plugin, and disabling the last owner removes the saved file.
	#[test]
	fn start_screen_persists_lowest_id_wins_and_clears_on_disable() {
		use crate::extension_start_screen::DeviceStartScreen;
		let (mut bridge, _, _) = message_events_fixture();
		let mut nonce = [0; 8];
		getrandom::fill(&mut nonce).unwrap();
		let root = std::env::temp_dir().join(format!(
			"serein-start-screen-test-{}",
			u64::from_le_bytes(nonce)
		));
		let ctx = egui::Context::default();
		let saved = || {
			DeviceStartScreen::load(&root, &ctx)
				.current()
				.and_then(|screen| screen.screen().title.clone())
		};
		let screen = |title: &str| {
			Some(Some(extensions::StartScreen {
				images: vec![extensions::StartImage {
					width: 2,
					height: 2,
					palette: vec!["#33aa55".into()],
					frames: vec!["bA==".into()],
					fps: 12,
					cell: 3,
				}],
				title: Some(title.into()),
				..Default::default()
			}))
		};
		let refresh = |bridge: &mut Bridge| {
			bridge.refresh_start_screen();
			bridge.start_screen.settle();
		};
		bridge.start_screen = DeviceStartScreen::load(&root, &ctx);
		bridge.start_screen_loaded = true;
		bridge.installed[0].start_screen = screen("Counter");
		refresh(&mut bridge);
		assert_eq!(saved(), None, "the capability is required");
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::StartScreen);
		let mut lower = bridge.installed[0].clone();
		lower.manifest.id = "aaa-loader".into();
		lower.start_screen = screen("Loader");
		bridge.installed.push(lower);
		refresh(&mut bridge);
		assert_eq!(saved().as_deref(), Some("Loader"), "lowest plugin id wins");
		bridge.installed[1].start_screen = None;
		refresh(&mut bridge);
		assert_eq!(saved().as_deref(), Some("Loader"), "omitted keeps it");
		bridge.installed[1].start_screen = Some(None);
		refresh(&mut bridge);
		assert_eq!(saved().as_deref(), Some("Counter"), "null hands it on");
		// A screen another account's plugin left behind: this account's candidate always
		// takes over, even with a higher plugin id.
		let foreign = screen("Foreign");
		bridge
			.start_screen
			.reconcile("foreign-account", [("aaa-foreign", &foreign)].into_iter());
		refresh(&mut bridge);
		assert_eq!(
			saved().as_deref(),
			Some("Counter"),
			"the current account wins"
		);
		bridge.disabled.insert("message-counter".into());
		refresh(&mut bridge);
		assert_eq!(saved(), None, "disabling the owner clears it");
		let _ = std::fs::remove_dir_all(&root);
	}

	/// Checks a granted interface plugin's host wiring without a shipped package: a manifest
	/// declaring the reserved `interface_click` action validates, a panel result combining an
	/// interface tree with dock and add-server and an effect parses and validates, the bridge
	/// publishes that tree for the plugin, and the follow-up app event carries the channel
	/// directory snapshot the tree is built from.
	#[test]
	fn granted_interface_plugin_result_publishes_its_tree() {
		let manifest = extensions::Manifest {
			api_version: extensions::API_VERSION,
			id: "interface-plugin".into(),
			name: "Interface plugin".into(),
			version: "1.0.0".into(),
			author: "Serein contributors".into(),
			license: "MIT".into(),
			source: "https://example.org/source".into(),
			kind: extensions::ExtensionKind::Plugin,
			network: Vec::new(),
			secrets: Vec::new(),
			broadcasts: Vec::new(),
			subscribes: Vec::new(),
			capabilities: vec![
				Capability::InterfaceUi,
				Capability::AppEvents,
				Capability::ChannelDirectory,
				Capability::MessageSend,
			],
			actions: vec![
				extensions::Action {
					id: "activate".into(),
					label: "Activate".into(),
					surface: Surface::Activation,
					icon: None,
					placement: None,
					menu: None,
					toggle: false,
					icon_on: None,
					needs_draft: false,
				},
				extensions::Action {
					id: extensions::INTERFACE_CLICK_ACTION.into(),
					label: "Interface row".into(),
					surface: Surface::Panel,
					icon: None,
					placement: None,
					menu: None,
					toggle: false,
					icon_on: None,
					needs_draft: false,
				},
				extensions::Action {
					id: "app-event".into(),
					label: "Observe".into(),
					surface: Surface::AppEvent,
					icon: None,
					placement: None,
					menu: None,
					toggle: false,
					icon_on: None,
					needs_draft: false,
				},
			],
		};
		manifest
			.validate()
			.expect("manifest with the reserved row action validates");
		let result: extensions::Output = serde_json::from_str(
			r#"{
				"interface_ui": {
					"nodes": [{"id": "channel:25", "icon": "speaker", "text": "Room 3,5"}],
					"dock": [{"id": "server:10", "label": "Voice club", "guild_id": "10", "selected": true}],
					"add_server": true
				},
				"effects": [{
					"type": "app_action",
					"action": {"type": "send_message", "channel_id": "20", "content": "Room open"}
				}]
			}"#,
		)
		.expect("combined interface and effects result parses");
		let click = Invocation {
			action: extensions::INTERFACE_CLICK_ACTION.into(),
			values: [("id".into(), "channel:25".into())].into(),
			..Default::default()
		};
		result
			.validate(&manifest, &click)
			.expect("combined result passes host validation");
		let tree = result.interface_ui.clone().expect("result restates a tree");
		assert_eq!(tree.dock.len(), 1);
		assert!(tree.add_server);
		let (mut bridge, _, _) = message_events_fixture();
		bridge.installed[0].manifest = manifest.clone();
		bridge.installed[0].interface_ui = Some(tree.clone());
		assert_eq!(
			bridge.plugin_interface().map(|shown| shown.tree),
			Some(tree)
		);
		// The follow-up app event carries the channel directory the tree is built from.
		// Directories are snapshotted only while connected, as in a live session.
		let mut state = test_support::voice_demo_state();
		state.gateway_connected = true;
		let messaging = ui::MessagingUi::default();
		let mut invocation = Invocation {
			action: "app-event".into(),
			app_event: Some(AppEventKind::Ready),
			..Default::default()
		};
		attach_app_data(
			&mut invocation,
			&state,
			&messaging,
			&manifest,
			bridge.installed[0].interface_ui.as_ref(),
		);
		let names: Vec<&str> = invocation
			.app
			.as_ref()
			.and_then(|app| app.channels.as_ref())
			.map(|directory| {
				directory
					.items
					.iter()
					.map(|channel| channel.name.as_str())
					.collect()
			})
			.unwrap_or_default();
		assert!(
			names.contains(&"Room 3,5"),
			"voice channels listed in the snapshot: {names:?}"
		);
	}

	/// Drives an interface plugin's invocation result through the host's `Event::Invoked`
	/// path rather than a hand-seeded entry: the result's tree replaces the published
	/// interface, its start screen persists to the device file with its owner, a later
	/// result without either restores the layout and clears the file, and a row click that
	/// only restates the interface still republishes its tree.
	#[test]
	fn invoked_interface_result_replaces_the_tree_and_persists_the_start_screen() {
		use crate::extension_start_screen::DeviceStartScreen;
		let manifest = extensions::Manifest {
			api_version: extensions::API_VERSION,
			id: "interface-plugin".into(),
			name: "Interface plugin".into(),
			version: "1.0.0".into(),
			author: "Serein contributors".into(),
			license: "MIT".into(),
			source: "https://example.org/source".into(),
			kind: extensions::ExtensionKind::Plugin,
			network: Vec::new(),
			secrets: Vec::new(),
			broadcasts: Vec::new(),
			subscribes: Vec::new(),
			capabilities: vec![Capability::InterfaceUi, Capability::StartScreen],
			actions: vec![
				extensions::Action {
					id: "activate".into(),
					label: "Activate".into(),
					surface: Surface::Activation,
					icon: None,
					placement: None,
					menu: None,
					toggle: false,
					icon_on: None,
					needs_draft: false,
				},
				extensions::Action {
					id: extensions::INTERFACE_CLICK_ACTION.into(),
					label: "Interface row".into(),
					surface: Surface::Panel,
					icon: None,
					placement: None,
					menu: None,
					toggle: false,
					icon_on: None,
					needs_draft: false,
				},
			],
		};
		manifest.validate().unwrap();
		let mut output: extensions::Output = serde_json::from_str(
			r##"{
				"interface_ui": {"nodes": [{"id": "channel:25", "icon": "speaker", "text": "Room 3,5"}]},
				"start_screen": {
					"images": [{"width": 2, "height": 2, "palette": ["#33aa55"], "frames": ["bA=="], "fps": 12, "cell": 3}],
					"title": "Driven"
				}
			}"##,
		)
		.unwrap();
		let invocation = Invocation {
			action: "activate".into(),
			..Default::default()
		};
		output.validate(&manifest, &invocation).unwrap();
		let (mut bridge, state, _) = message_events_fixture();
		bridge.installed[0].manifest = manifest.clone();
		let id = bridge.installed[0].manifest.id.clone();
		let mut nonce = [0; 8];
		getrandom::fill(&mut nonce).unwrap();
		let root = std::env::temp_dir().join(format!(
			"serein-invoked-start-screen-test-{}",
			u64::from_le_bytes(nonce)
		));
		let ctx = egui::Context::default();
		let saved = || {
			DeviceStartScreen::load(&root, &ctx)
				.current()
				.and_then(|screen| screen.screen().title.clone())
		};
		bridge.start_screen = DeviceStartScreen::load(&root, &ctx);
		bridge.start_screen_loaded = true;
		let mut messaging = ui::MessagingUi::default();
		bridge.apply_invoked(
			&ctx,
			&state,
			&mut messaging,
			&id,
			&mut output,
			(invocation, ExtensionContext::panel(&state)),
		);
		bridge.start_screen.settle();
		let published = bridge
			.plugin_interface()
			.expect("the result's tree publishes");
		assert_eq!(published.plugin, id);
		assert_eq!(published.tree.nodes.len(), 1);
		assert_eq!(
			saved().as_deref(),
			Some("Driven"),
			"the start screen persists"
		);
		// A later result with neither field restores the normal layout and clears the file.
		let mut cleared: extensions::Output =
			serde_json::from_str(r#"{"start_screen": null}"#).unwrap();
		bridge.apply_invoked(
			&ctx,
			&state,
			&mut messaging,
			&id,
			&mut cleared,
			(
				Invocation {
					action: "activate".into(),
					..Default::default()
				},
				ExtensionContext::panel(&state),
			),
		);
		bridge.start_screen.settle();
		assert!(bridge.plugin_interface().is_none(), "no tree, no interface");
		assert_eq!(saved(), None, "null clears the device file");
		// A row click that only restates a tree leaves no result to review.
		let mut row: extensions::Output = serde_json::from_str(
			r#"{"interface_ui": {"nodes": [{"id": "channel:25", "text": "Room 3,5"}]}}"#,
		)
		.unwrap();
		let click = Invocation {
			action: extensions::INTERFACE_CLICK_ACTION.into(),
			..Default::default()
		};
		row.validate(&manifest, &click).unwrap();
		bridge.apply_invoked(
			&ctx,
			&state,
			&mut messaging,
			&id,
			&mut row,
			(click, ExtensionContext::panel(&state)),
		);
		assert_eq!(
			bridge
				.plugin_interface()
				.map(|shown| shown.tree.nodes.len()),
			Some(1),
			"a silent row still restates the tree"
		);
		let _ = std::fs::remove_dir_all(&root);
	}

	#[test]
	fn extension_app_events_coalesce_and_share_message_queue_limits() {
		let (mut bridge, mut state, event) = message_events_fixture();
		let mut messaging = ui::MessagingUi::default();
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::AppEvents);
		bridge.installed[0]
			.manifest
			.actions
			.push(extensions::Action {
				id: "app-event".into(),
				label: "Observe".into(),
				surface: Surface::AppEvent,
				icon: None,
				placement: None,
				menu: None,
				toggle: false,
				icon_on: None,
				needs_draft: false,
			});
		bridge.app_events(&state, &messaging);
		assert_eq!(bridge.message_events.len(), 1);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::Ready)
		));
		bridge.app_events(&state, &messaging);
		assert_eq!(bridge.message_events.len(), 1);
		messaging.reading_preferences.zoom_percent = 110;
		bridge.app_events(&state, &messaging);
		assert_eq!(bridge.message_events.len(), 1);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::Settings)
		));
		bridge.access_changed(&mut messaging);
		state.gateway_connected = false;
		bridge.app_events(&state, &messaging);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::Connection)
		));
		state.gateway_connected = true;
		bridge.app_events(&state, &messaging);
		for _ in 0..MAX_MESSAGE_EVENTS {
			bridge.message_event(&state, event.clone());
		}
		assert_eq!(bridge.message_events.len(), MAX_MESSAGE_EVENTS);
		assert!(bridge.message_events_dropped);
		bridge
			.disabled
			.insert(bridge.installed[0].manifest.id.clone());
		bridge.app_events(&state, &messaging);
		assert!(bridge.app_key.is_none());
		bridge.access_changed(&mut messaging);
		assert!(bridge.message_events.is_empty());
	}

	#[test]
	fn data_events_are_opt_in_granted_and_coalesce_per_kind() {
		let (mut bridge, state, _) = message_events_fixture();
		let messaging = ui::MessagingUi::default();
		let manifest = &mut bridge.installed[0].manifest;
		manifest.capabilities.extend([
			Capability::AppEvents,
			Capability::Members,
			Capability::Presence,
		]);
		manifest.actions.push(extensions::Action {
			id: "data-event".into(),
			label: "Observe".into(),
			surface: Surface::AppEvent,
			icon: None,
			placement: None,
			menu: None,
			toggle: false,
			icon_on: None,
			needs_draft: false,
		});
		bridge.app_events(&state, &messaging);
		bridge.message_events.clear();
		let envelope = client_core::Envelope {
			generation: state.generation,
			event: client_core::Event::Members(model::MemberList {
				guild: Some(model::Id(10)),
				channel: state.selected.unwrap(),
				request: state.member_request,
				slots: Vec::new(),
				start: 0,
				lazy: false,
				groups: Vec::new(),
				ranges: Vec::new(),
				total: 0,
				freshness: model::Freshness::Fresh,
			}),
		};
		let changes = extension_host::data_events::Changes::capture(&state, &envelope);
		bridge.data_changed(changes);
		bridge.app_events(&state, &messaging);
		assert_eq!(bridge.message_events.len(), 1);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::Context)
		));
		bridge.message_events.clear();
		bridge.installed[0]
			.manifest
			.capabilities
			.push(Capability::DataEvents);
		for _ in 0..3 {
			bridge.data_changed(changes);
			bridge.app_events(&state, &messaging);
		}
		assert_eq!(bridge.message_events.len(), 2);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::Members)
		));
		assert!(matches!(
			bridge.message_events[1].event,
			ReactiveEvent::App(AppEventKind::Presence)
		));
		bridge.message_events.clear();
		bridge.installed[0]
			.manifest
			.capabilities
			.retain(|cap| *cap != Capability::Members);
		bridge.data_changed(changes);
		bridge.app_events(&state, &messaging);
		assert_eq!(bridge.message_events.len(), 1);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::Presence)
		));
	}

	#[test]
	fn selected_read_changes_are_observed_without_an_envelope() {
		let (mut bridge, mut state, _) = message_events_fixture();
		let messaging = ui::MessagingUi::default();
		let manifest = &mut bridge.installed[0].manifest;
		manifest.capabilities.extend([
			Capability::AppEvents,
			Capability::DataEvents,
			Capability::ReadState,
		]);
		manifest.actions.push(extensions::Action {
			id: "data-event".into(),
			label: "Observe".into(),
			surface: Surface::AppEvent,
			icon: None,
			placement: None,
			menu: None,
			toggle: false,
			icon_on: None,
			needs_draft: false,
		});
		let channel = state.selected.unwrap();
		state
			.apply_read_state(client_core::read_state::Event::Snapshot {
				entries: Some(vec![(channel, None, 3)]),
				version: None,
				partial: false,
			})
			.unwrap();
		bridge.app_events(&state, &messaging);
		bridge.message_events.clear();
		state
			.apply_read_state(client_core::read_state::Event::Ack {
				channel,
				message: Some(model::Id(99999)),
				manual: false,
				mention_count: Some(0),
				version: None,
			})
			.unwrap();
		bridge.app_events(&state, &messaging);
		assert_eq!(bridge.message_events.len(), 1);
		assert!(matches!(
			bridge.message_events[0].event,
			ReactiveEvent::App(AppEventKind::ReadState)
		));
		bridge.message_events.clear();
		bridge.app_events(&state, &messaging);
		assert!(bridge.message_events.is_empty());
	}

	#[test]
	fn message_event_queue_is_bounded_by_items_and_bytes() {
		let (mut bridge, state, mut event) = message_events_fixture();
		for _ in 0..MAX_MESSAGE_EVENTS + 1 {
			bridge.message_event(&state, event.clone());
		}
		assert_eq!(bridge.message_events.len(), MAX_MESSAGE_EVENTS);
		assert!(bridge.message_events_dropped);
		bridge.message_events.clear();
		bridge.message_events_dropped = false;
		event.content = Some("x".repeat(extensions::MAX_EVENT_CONTENT_BYTES));
		for _ in 0..4 {
			bridge.message_event(&state, event.clone());
		}
		assert_eq!(bridge.message_events.len(), 3);
		assert!(bridge.message_events_dropped);
		assert!(
			bridge
				.message_events
				.iter()
				.map(QueuedEvent::bytes)
				.sum::<usize>()
				<= MAX_MESSAGE_EVENT_BYTES
		);
		assert!(
			matches!(&bridge.message_events.front().unwrap().event, ReactiveEvent::Message(value) if *value == event)
		);
	}

	#[test]
	fn message_events_require_an_enabled_subscriber_in_the_current_scope() {
		for refusal in 0..7 {
			let (mut bridge, mut state, event) = message_events_fixture();
			match refusal {
				0 => bridge.installed.clear(),
				1 => bridge.installed[0].manifest.capabilities.clear(),
				2 => bridge.installed[0].manifest.actions.clear(),
				3 => bridge.installed[0].error = Some("Invalid package".into()),
				4 => {
					bridge.disabled.insert("message-counter".into());
				}
				5 => state.generation += 1,
				_ => bridge.scope.as_mut().unwrap().1 = Some("another-account".into()),
			}
			assert!(!bridge.has_message_events(&state));
			bridge.message_event(&state, event);
			assert!(bridge.message_events.is_empty());
		}
	}

	#[test]
	fn message_events_clear_when_conversation_session_or_access_changes() {
		for change in 0..4 {
			let (mut bridge, mut state, event) = message_events_fixture();
			bridge.message_event(&state, event);
			assert_eq!(bridge.message_events.len(), 1);
			match change {
				0 => state.selected = None,
				1 => state.generation += 1,
				2 => state.gateway_connected = false,
				_ => state.freshness = model::Freshness::Unavailable,
			}
			bridge.cancel_stale_message_events(&state);
			assert!(bridge.message_events.is_empty());
		}
		let (mut bridge, state, event) = message_events_fixture();
		bridge.message_event(&state, event);
		bridge.logout(&egui::Context::default()).unwrap();
		assert!(bridge.message_events.is_empty());
	}

	#[test]
	fn catalog_refresh_is_once_per_open_delayed_when_busy() {
		let mut bridge = Bridge::default();
		for page in [ExtensionKind::Theme, ExtensionKind::Plugin] {
			assert!(!bridge.refresh_catalog_on_open(Some(page), true));
			assert!(bridge.refresh_catalog_on_open(Some(page), false));
			assert!(!bridge.refresh_catalog_on_open(Some(page), false));
			assert!(!bridge.refresh_catalog_on_open(None, false));
			assert!(bridge.refresh_catalog_on_open(Some(page), false));
			assert!(!bridge.refresh_catalog_on_open(None, false));
		}
	}

	#[test]
	fn cancelled_import_cannot_replace_the_catalog_bytes_the_user_approved() {
		let package = extensions::parse_package(include_bytes!(
			"../../../extensions/themes/ocean.serein-extension"
		))
		.unwrap();
		let manifest = package.manifest;
		let id = manifest.id.clone();
		let imported = InstallSource::Local {
			path: PathBuf::from("original.serein-extension"),
			sha256: "a".repeat(64),
			manifest: manifest.clone(),
		};
		let catalog = CatalogEntry {
			description: String::new(),
			preview: None,
			manifest,
			sha256: "b".repeat(64),
			source_commit: "c".repeat(40),
			download_bytes: 100,
			release_url: "https://example.org/release.json".into(),
			catalog_source: None,
		};
		let starter = Starter {
			source: InstallSource::Bundled {
				bytes: b"synthetic",
				sha256: catalog.sha256.clone(),
				manifest: catalog.manifest.clone(),
			},
			theme: None,
			description: "Synthetic fixture",
			download_bytes: 100,
		};
		let mut bridge = Bridge {
			imported: Some(imported),
			starters: BTreeMap::from([(id.clone(), starter)]),
			catalog: BTreeMap::from([(id.clone(), catalog)]),
			..Default::default()
		};
		assert!(matches!(
			bridge.source_for(&id, &"b".repeat(64), true),
			Some(InstallSource::Bundled { .. })
		));
		bridge.starters.clear();
		assert!(matches!(
			bridge.source_for(&id, &"b".repeat(64), true),
			Some(InstallSource::Catalog(_))
		));
		assert!(matches!(
			bridge.source_for(&id, &"a".repeat(64), false),
			Some(InstallSource::Local { .. })
		));
		assert!(bridge.source_for(&id, &"a".repeat(64), true).is_none());
		assert!(bridge.source_for(&id, &"b".repeat(64), false).is_none());
		assert!(bridge.source_for(&id, &"d".repeat(64), true).is_none());
	}
}

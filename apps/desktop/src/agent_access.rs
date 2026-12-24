//! Agent access wiring: stored rules, the listener's lifetime and answering tool calls on the
//! UI thread, which owns the state they read. The listener runs only while the setting is on
//! and an account is signed in. File work happens on background threads.
use crate::{
	agent_changes::{Changes, Submission, admitted},
	agent_uploads::{self, MAX_PREPARING, Prepared},
};
use agent_host::{
	Call, Credential,
	tools::{Refusal, Reply, Tool},
};
use client_core::{Command, State, agent_changes::Change, auth::AuthState};
use eframe::egui;
use model::{
	Id,
	agent_access::{
		Agent, Config, LogEntry, MAX_AGENTS, Outcome, Permissions, Status, valid_folder, valid_name,
	},
};
use std::{
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, watch};

/// Fits every account's rules and log at their limits.
const MAX_FILE: u64 = 1024 * 1024;
/// Tool calls waiting for the next frame; more are refused.
const MAX_CALLS: usize = 16;
/// How long the account card names an agent after its last request.
const ACTIVE_FOR: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct AgentAccess {
	saved: Config,
	/// Nothing is written, and no port opened, before the stored rules are read.
	loading: Option<std::sync::mpsc::Receiver<Config>>,
	writer: Option<std::sync::mpsc::Sender<Config>>,
	running: Option<Running>,
	last_call: Option<Instant>,
	changes: Changes,
	/// The question the user's attention was drawn to.
	asked: Option<u64>,
	preparing: Vec<Preparing>,
	/// The open folder picker.
	picking: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
}

/// A change whose picture is being read.
struct Preparing {
	agent: u64,
	guild: Id,
	change: Change,
	file: String,
	reply: oneshot::Sender<Reply>,
	picture: std::sync::mpsc::Receiver<Result<Prepared, &'static str>>,
}

/// One listener, bound to the port and account it was started for.
struct Running {
	port: u16,
	account: Id,
	task: tokio::task::JoinHandle<()>,
	credentials: watch::Sender<Vec<Credential>>,
	calls: mpsc::Receiver<Call>,
	status: watch::Receiver<Status>,
}
impl Drop for Running {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl AgentAccess {
	pub fn load() -> Self {
		let (send, receive) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			let _ = send.send(file().and_then(|path| read(&path)).unwrap_or_default());
		});
		Self {
			loading: Some(receive),
			..Self::default()
		}
	}

	/// Opens the listener over synthetic data with one agent whose token is `demo`.
	#[cfg(feature = "demo")]
	pub fn seed_demo(messaging: &mut ui::MessagingUi, account: Id) {
		use sha2::Digest;
		let config = &mut messaging.agent_access.config;
		config.enabled = true;
		let mut permissions = Permissions::ASK;
		for area in model::agent_access::Area::ALL {
			permissions.set(area, model::agent_access::Access::Ask);
		}
		config.rules_mut(account).agents.push(Agent {
			id: 1,
			name: "Claude Code".into(),
			token_hash: sha2::Sha256::digest(b"demo").into(),
			guilds: vec![Id(10)],
			permissions,
			readable: vec![Id(20)],
			people: vec![Id(2), Id(29)],
		});
		config.rules_mut(account).folder = std::env::args().find_map(|arg| {
			arg.strip_prefix("--demo-agent-folder=")
				.map(ToOwned::to_owned)
		});
	}

	/// Closes the listener now and withdraws an unread token. `forget` also removes that
	/// account's rules and log.
	pub fn end_session(&mut self, messaging: &mut ui::MessagingUi, forget: Option<Id>) {
		let view = &mut messaging.agent_access;
		self.close(view);
		self.last_call = None;
		view.account = None;
		view.active = None;
		view.new_token = None;
		view.status = Status::Off;
		if let Some(account) = forget {
			view.config.forget(account);
		}
	}

	/// Closes the listener and drops unfinished changes.
	fn close(&mut self, view: &mut ui::AgentAccessUi) {
		if let Some(running) = self.running.take() {
			self.changes.stop(view.config.rules_mut(running.account));
		}
		self.preparing.clear();
		view.question = None;
		view.decision = None;
	}

	/// Opens the folder picker the settings page asked for and stores what the user picks.
	fn pick_folder(
		&mut self,
		view: &mut ui::AgentAccessUi,
		account: Id,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Runtime,
		window: &Arc<winit::window::Window>,
	) {
		if std::mem::take(&mut view.folder_requested) && self.picking.is_none() {
			let dialog = platform::save::plugin_pick(
				window.clone(),
				platform::save::Pick::Folder,
				ui::i18n::translate("agent-access-folder"),
			);
			let (send, receive) = std::sync::mpsc::sync_channel(1);
			let ctx = ctx.clone();
			runtime.spawn(async move {
				let _ = send.send(dialog.await);
				ctx.request_repaint();
			});
			self.picking = Some(receive);
		}
		let Some(picking) = &self.picking else {
			return;
		};
		match picking.try_recv() {
			Ok(picked) => {
				self.picking = None;
				if let Some(folder) = picked
					.and_then(|path| path.into_os_string().into_string().ok())
					.filter(|folder| valid_folder(folder))
				{
					view.config.rules_mut(account).folder = Some(folder);
				}
			}
			Err(std::sync::mpsc::TryRecvError::Disconnected) => self.picking = None,
			Err(std::sync::mpsc::TryRecvError::Empty) => {}
		}
	}

	/// Returns the change to send to Discord. `offline` keeps synthetic sessions out of the
	/// stored rules.
	pub fn tick(
		&mut self,
		state: &mut State,
		messaging: &mut ui::MessagingUi,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Runtime,
		window: &Arc<winit::window::Window>,
		offline: bool,
	) -> Option<Command> {
		let view = &mut messaging.agent_access;
		if let Some(loading) = &self.loading {
			let stored = match loading.try_recv() {
				Ok(stored) => stored,
				Err(std::sync::mpsc::TryRecvError::Disconnected) => Config::default(),
				Err(std::sync::mpsc::TryRecvError::Empty) => {
					ctx.request_repaint_after(Duration::from_millis(100));
					return None;
				}
			};
			self.loading = None;
			view.config = stored.clone();
			self.saved = stored;
		}
		view.ready = true;
		view.account = state
			.user
			.as_ref()
			.filter(|_| state.demo || state.auth == AuthState::Authenticated)
			.map(|user| user.id);
		if let (Some(name), Some(account)) = (view.pair_requested.take(), view.account) {
			pair(view, account, name);
		}
		if let Some(account) = view.account {
			self.pick_folder(view, account, ctx, runtime, window);
		}
		self.sync_listener(view, ctx, runtime);
		self.answer(state, view, ctx, runtime);
		let command = self.advance(state, view, ctx);
		if let Some(client_core::agent_account::Action::SetStatus {
			presence,
			text,
			clear_after_minutes,
		}) = self.changes.status.take()
		{
			messaging.set_own_status(presence, text, clear_after_minutes);
		}
		let view = &mut messaging.agent_access;
		if view.config != self.saved {
			view.config.sanitize();
			self.saved = view.config.clone();
			if !offline {
				let writer = self.writer.get_or_insert_with(spawn_writer);
				let _ = writer.send(self.saved.clone());
			}
		}
		command
	}

	fn advance(
		&mut self,
		state: &mut State,
		view: &mut ui::AgentAccessUi,
		ctx: &egui::Context,
	) -> Option<Command> {
		let account = self.running.as_ref()?.account;
		let now = Instant::now();
		let rules = view.config.rules_mut(account);
		let command = self
			.changes
			.advance(state, rules, view.decision.take(), now);
		// A question never changes while it is open, and its picture is too large to copy often.
		let open = view.question.take();
		view.question = self.changes.question().and_then(|asked| {
			let agent = rules.agent(asked.agent)?.name.clone();
			Some(match open.filter(|open| open.id == asked.id) {
				Some(open) => ui::AgentQuestion {
					more: asked.more,
					..open
				},
				None => ui::AgentQuestion {
					id: asked.id,
					agent,
					guild: asked.guild,
					change: asked.change.clone(),
					upload: asked.upload.cloned(),
					more: asked.more,
				},
			})
		});
		let asked = view.question.as_ref().map(|question| question.id);
		if asked.is_some() && asked != self.asked {
			ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
				egui::UserAttentionType::Informational,
			));
			ctx.request_repaint();
		}
		self.asked = asked;
		if let Some(after) = self.changes.wake_after(now) {
			ctx.request_repaint_after(after);
		}
		command
	}

	fn sync_listener(
		&mut self,
		view: &mut ui::AgentAccessUi,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Runtime,
	) {
		let wanted = view
			.account
			.filter(|_| view.config.enabled)
			.map(|account| (view.config.port, account));
		if self
			.running
			.as_ref()
			.is_some_and(|running| wanted != Some((running.port, running.account)))
		{
			self.close(view);
		}
		let Some((port, account)) = wanted else {
			view.status = Status::Off;
			return;
		};
		let running = self
			.running
			.get_or_insert_with(|| start(port, account, ctx, runtime));
		let credentials: Vec<_> = view
			.config
			.rules(account)
			.into_iter()
			.flat_map(|rules| &rules.agents)
			.map(|agent| Credential {
				agent: agent.id,
				hash: agent.token_hash,
				granted: agent.into(),
			})
			.collect();
		running.credentials.send_if_modified(|current| {
			let changed = *current != credentials;
			if changed {
				*current = credentials;
			}
			changed
		});
		view.status = *running.status.borrow();
	}

	/// Passes on the changes whose picture is ready.
	fn prepared(&mut self, state: &State, view: &mut ui::AgentAccessUi) {
		let Some(running) = &self.running else {
			return;
		};
		let rules = view.config.rules_mut(running.account);
		let mut index = 0;
		while let Some(waiting) = self.preparing.get(index) {
			let picture = match waiting.picture.try_recv() {
				Err(std::sync::mpsc::TryRecvError::Empty) => {
					index += 1;
					continue;
				}
				Ok(picture) => picture,
				Err(std::sync::mpsc::TryRecvError::Disconnected) => {
					Err("The picture could not be read.")
				}
			};
			let mut waiting = self.preparing.remove(index);
			let Some(agent) = rules.agent(waiting.agent) else {
				continue;
			};
			let tool = agent_host::changes::name(&waiting.change);
			let outcome = match picture {
				Ok(prepared) => {
					waiting.change.set_picture(prepared.picture);
					self.changes.submit(
						state,
						agent,
						Submission {
							guild: waiting.guild,
							change: waiting.change,
							upload: Some(ui::AgentUpload {
								file: waiting.file,
								preview: prepared.preview,
							}),
							reply: waiting.reply,
						},
						Instant::now(),
					)
				}
				Err(reason) => {
					let refusal = Refusal::Invalid(reason);
					let _ = waiting.reply.send(Err(refusal));
					Some(refusal.outcome())
				}
			};
			if let Some(outcome) = outcome {
				let entry = entry(agent, tool, Some(waiting.guild), outcome);
				rules.record(entry);
			}
		}
	}

	fn answer(
		&mut self,
		state: &State,
		view: &mut ui::AgentAccessUi,
		ctx: &egui::Context,
		runtime: &tokio::runtime::Runtime,
	) {
		self.prepared(state, view);
		if let Some(running) = &mut self.running {
			for _ in 0..MAX_CALLS {
				let Ok(call) = running.calls.try_recv() else {
					break;
				};
				let rules = view.config.rules_mut(running.account);
				let Some(agent) = rules.agent(call.agent) else {
					// Revoked after its token was checked: dropping the call refuses it.
					continue;
				};
				let now = Instant::now();
				view.active = Some(agent.name.clone());
				self.last_call = Some(now);
				let tool = call.tool.name();
				let (guild, outcome) = match call.tool {
					Tool::Read(read) => {
						let reply = read.run(state, agent, rules.folder.as_deref());
						let outcome = reply
							.as_ref()
							.map_or_else(|refusal| refusal.outcome(), |_| Outcome::Allowed);
						let _ = call.reply.send(reply);
						(read.guild(), Some(outcome))
					}
					// Logged once finished, unless refused here.
					Tool::Change {
						guild,
						change,
						file: None,
					} => (
						Some(guild),
						self.changes.submit(
							state,
							agent,
							Submission {
								guild,
								change: *change,
								upload: None,
								reply: call.reply,
							},
							now,
						),
					),
					Tool::Change {
						guild,
						change,
						file: Some(file),
					} => {
						// Nothing is read from the disk for an agent that may not send it.
						let picture = admitted(state, agent, guild, &change).and_then(|_| {
							if self.preparing.len() >= MAX_PREPARING {
								return Err(Refusal::TooMany);
							}
							let folder = rules.folder.as_deref().ok_or(Refusal::Folder)?;
							let kind = change
								.picture_kind()
								.ok_or(Refusal::Invalid("This change takes no picture."))?;
							agent_uploads::prepare(folder, &file, kind, ctx, runtime)
						});
						let outcome = match picture {
							Ok(picture) => {
								self.preparing.push(Preparing {
									agent: call.agent,
									guild,
									change: *change,
									file,
									reply: call.reply,
									picture,
								});
								None
							}
							Err(refusal) => {
								let _ = call.reply.send(Err(refusal));
								Some(refusal.outcome())
							}
						};
						(Some(guild), outcome)
					}
					Tool::GetChange(id) => {
						self.changes.watch(call.agent, id, call.reply, now);
						(None, None)
					}
				};
				if let Some(outcome) = outcome {
					let entry = entry(agent, tool, guild, outcome);
					rules.record(entry);
				}
			}
		}
		if let Some(last) = self.last_call {
			match ACTIVE_FOR.checked_sub(last.elapsed()) {
				Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
				_ => {
					self.last_call = None;
					view.active = None;
				}
			}
		}
	}
}

fn entry(agent: &Agent, tool: &str, guild: Option<Id>, outcome: Outcome) -> LogEntry {
	LogEntry {
		at: now_ms(),
		agent: agent.name.clone(),
		tool: tool.to_owned(),
		// Creating a server belongs to none yet.
		guild: guild.filter(|guild| guild.0 != 0),
		outcome,
	}
}

fn start(
	port: u16,
	account: Id,
	ctx: &egui::Context,
	runtime: &tokio::runtime::Runtime,
) -> Running {
	let (credentials, accepted) = watch::channel(Vec::new());
	let (send, calls) = mpsc::channel(MAX_CALLS);
	let (report, status) = watch::channel(Status::Starting);
	let wake = ctx.clone();
	let task = runtime.spawn(async move {
		let listener = agent_host::bind(port).await;
		report.send_replace(match &listener {
			Ok(_) => Status::Listening(port),
			Err(_) => Status::Failed(port),
		});
		wake.request_repaint();
		if let Ok(listener) = listener {
			agent_host::serve(listener, accepted, send, move || wake.request_repaint()).await;
		}
	});
	Running {
		port,
		account,
		task,
		credentials,
		calls,
		status,
	}
}

fn pair(view: &mut ui::AgentAccessUi, account: Id, name: String) {
	let rules = view.config.rules_mut(account);
	let mut id = [0_u8; 8];
	if !valid_name(&name)
		|| rules.agents.len() >= MAX_AGENTS
		|| getrandom::fill(&mut id).is_err()
		|| rules.agent(u64::from_le_bytes(id)).is_some()
	{
		return;
	}
	let Some((token, token_hash)) = agent_host::new_token() else {
		return;
	};
	rules.agents.push(Agent {
		id: u64::from_le_bytes(id),
		name: name.clone(),
		token_hash,
		guilds: Vec::new(),
		permissions: Permissions::ASK,
		readable: Vec::new(),
		people: Vec::new(),
	});
	view.new_token = Some((name, token));
}

pub fn now_ms() -> u64 {
	std::time::SystemTime::now()
		.duration_since(std::time::UNIX_EPOCH)
		.unwrap_or_default()
		.as_millis()
		.try_into()
		.unwrap_or(u64::MAX)
}

/// One writer applies changes in order and skips intermediate states.
fn spawn_writer() -> std::sync::mpsc::Sender<Config> {
	let (send, receive) = std::sync::mpsc::channel::<Config>();
	std::thread::spawn(move || {
		while let Ok(mut latest) = receive.recv() {
			while let Ok(newer) = receive.try_recv() {
				latest = newer;
			}
			if let Some(path) = file() {
				let _ = write(&path, &latest);
			}
		}
	});
	send
}

fn file() -> Option<PathBuf> {
	local_store::data_dir()
		.ok()
		.map(|root| root.join("agent_access.json"))
}

/// An unreadable file yields nothing, which leaves agent access off with no agents.
fn read(path: &Path) -> Option<Config> {
	(std::fs::metadata(path).ok()?.len() <= MAX_FILE).then_some(())?;
	let mut stored: Config = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
	stored.sanitize();
	Some(stored)
}

fn write(path: &Path, config: &Config) -> Option<()> {
	std::fs::create_dir_all(path.parent()?).ok()?;
	let bytes = serde_json::to_vec(config).ok()?;
	(bytes.len() as u64 <= MAX_FILE).then_some(())?;
	let partial = path.with_extension("json.partial");
	std::fs::write(&partial, bytes).ok()?;
	std::fs::rename(partial, path).ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	use model::agent_access::{DEFAULT_PORT, MAX_LOG};

	#[test]
	fn stored_rules_round_trip_and_damaged_files_leave_access_off() {
		let directory = std::env::temp_dir().join(format!("serein-agents-{}", std::process::id()));
		let path = directory.join("agent_access.json");
		let mut view = ui::AgentAccessUi::default();
		view.config.enabled = true;
		pair(&mut view, Id(1), "Agent".into());
		let (_, token) = view.new_token.take().unwrap();
		let rules = view.config.rules_mut(Id(1));
		rules.agents[0].guilds = vec![Id(3), Id(2), Id(3)];
		rules.folder = Some("not/absolute".into());
		for at in 0..MAX_LOG as u64 + 5 {
			rules.record(LogEntry {
				at,
				agent: "Agent".into(),
				tool: "list_servers".into(),
				guild: None,
				outcome: Outcome::Allowed,
			});
		}
		write(&path, &view.config).unwrap();
		// The token itself never reaches the disk.
		assert!(
			!std::fs::read_to_string(&path)
				.unwrap()
				.contains(token.trim_start_matches("serein_"))
		);
		let stored = read(&path).unwrap();
		let rules = stored.rules(Id(1)).unwrap();
		assert!(stored.enabled);
		assert_eq!(rules.agents[0].guilds, [Id(2), Id(3)]);
		assert_eq!(rules.folder, None);
		assert_eq!((rules.log.len(), rules.log[0].at), (MAX_LOG, 5));
		// Another account starts without this one's agents.
		assert!(stored.rules(Id(2)).is_none());
		std::fs::write(&path, br#"{"enabled":true,"port":80}"#).unwrap();
		let low = read(&path).unwrap();
		assert_eq!((low.enabled, low.port), (false, DEFAULT_PORT));
		std::fs::write(&path, b"{").unwrap();
		assert!(read(&path).is_none());
		std::fs::write(&path, vec![b' '; MAX_FILE as usize + 1]).unwrap();
		assert!(read(&path).is_none());
		let _ = std::fs::remove_dir_all(directory);
	}
}

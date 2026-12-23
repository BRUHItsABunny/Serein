//! Settings page for local agents: the listener switch and port, paired agents with the
//! servers each may read, and their recent requests. The desktop app runs the listener.
use crate::{
	MessagingUi, design,
	dialog::{Choice, Confirm},
	i18n::{translate as tr, translate_args},
	icons,
};
use client_core::State;
use egui::RichText;
use model::{
	Id,
	agent_access::{
		Access, Area, Config, MAX_AGENTS, MAX_NAME_CHARS, MAX_PEOPLE, MAX_READABLE, MIN_PORT,
		Outcome, Status, valid_name,
	},
};
use zeroize::Zeroizing;

#[derive(Default)]
pub struct AgentAccessUi {
	/// Edited here; the desktop app stores and applies it.
	pub config: Config,
	/// The stored rules have loaded, so edits cannot be overwritten by them.
	pub ready: bool,
	/// The signed-in account whose rules are shown.
	pub account: Option<Id>,
	pub status: Status,
	/// Name of an agent to pair; answered in `new_token`.
	pub pair_requested: Option<String>,
	/// Agent name and token, kept only until dismissed.
	pub new_token: Option<(String, Zeroizing<String>)>,
	/// The agent that made a request within the last minute.
	pub active: Option<String>,
	/// The change to ask the user about; answered in `decision` with its ID.
	pub question: Option<crate::AgentQuestion>,
	pub decision: Option<(u64, bool)>,
	/// The question on screen and when it appeared.
	pub(super) shown: Option<(u64, f64)>,
	/// The picture of the question on screen.
	pub(super) picture: Option<(u64, egui::TextureHandle)>,
	/// Asks the desktop app to open its folder picker.
	pub folder_requested: bool,
	name: String,
	port: Option<String>,
	confirming: bool,
	expanded: Option<u64>,
	/// The agent and server whose readable channels are being picked, or `Id(0)` for people.
	reading: Option<(u64, Id)>,
	people_filter: String,
}

impl AgentAccessUi {
	pub(super) fn settings(&mut self, ui: &mut egui::Ui, state: &State) {
		let Some(account) = self.account.filter(|_| self.ready) else {
			return;
		};
		design::group(ui, "notification-settings-tab-overview", |ui| {
			let mut enabled = self.config.enabled;
			if design::switch(
				ui,
				"agent-access-enable",
				Some("agent-access-enable-description"),
				&mut enabled,
			)
			.changed()
			{
				if enabled {
					self.confirming = true;
				} else {
					self.config.enabled = false;
				}
			}
			design::card_divider(ui);
			self.port_row(ui);
		});
		ui.add_space(8.0);
		match self.status {
			Status::Off => {}
			Status::Starting => design::hint(ui, "agent-access-status-starting"),
			Status::Listening(port) => design::notice(
				ui,
				design::Level::Success,
				&translate_args("agent-access-status-on", &[("address", &address(port))]),
			),
			Status::Failed(port) => design::notice(
				ui,
				design::Level::Error,
				&translate_args("agent-access-status-failed", &[("port", &port.to_string())]),
			),
		}
		if self.confirming {
			match Confirm::new(
				"agent-access-confirm",
				tr("agent-access-enable"),
				"agent-access-risk",
			)
			.danger()
			.confirm_label("agent-access-confirm")
			.show(ui.ctx())
			{
				Some(Choice::Confirmed) => {
					self.confirming = false;
					self.config.enabled = true;
				}
				Some(Choice::Cancelled) => self.confirming = false,
				None => {}
			}
		}
		ui.add_space(12.0);
		design::group(ui, "agent-access-agents", |ui| {
			self.token_notice(ui);
			self.agents(ui, state, account);
			design::card_divider(ui);
			self.pair_row(ui, account);
		});
		ui.add_space(12.0);
		design::card(ui, |ui| self.folder_row(ui, account));
		ui.add_space(12.0);
		self.activity(ui, state, account);
	}

	fn port_row(&mut self, ui: &mut egui::Ui) {
		design::row(
			ui,
			"agent-access-port",
			Some("agent-access-port-description"),
			|ui| {
				let mut text = self
					.port
					.clone()
					.unwrap_or_else(|| self.config.port.to_string());
				let response = ui
					.scope(|ui| {
						ui.set_max_width(96.0);
						design::input(ui, egui::TextEdit::singleline(&mut text).char_limit(5))
					})
					.inner;
				if response.changed() {
					self.port = Some(text);
				}
				// Applied on leaving the field, so a half-typed port is never opened.
				if response.lost_focus()
					&& let Some(port) = self.port.take().and_then(|text| text.trim().parse().ok())
					&& port >= MIN_PORT
				{
					self.config.port = port;
				}
			},
		);
	}

	fn folder_row(&mut self, ui: &mut egui::Ui, account: Id) {
		let folder = self
			.config
			.rules(account)
			.and_then(|rules| rules.folder.clone());
		design::row(
			ui,
			"agent-access-folder",
			Some("agent-access-folder-description"),
			|ui| {
				if folder.is_some()
					&& design::button(
						ui,
						"extensions-ui-files-remove",
						design::ButtonKind::Neutral,
					)
					.clicked()
				{
					self.config.rules_mut(account).folder = None;
				}
				if design::button(
					ui,
					"agent-access-folder-choose",
					design::ButtonKind::Outline,
				)
				.clicked()
				{
					self.folder_requested = true;
				}
			},
		);
		if let Some(folder) = folder {
			let colors = design::palette(ui);
			ui.add(
				egui::Label::new(RichText::new(folder).size(13.0).color(colors.text)).truncate(),
			);
		}
	}

	fn token_notice(&mut self, ui: &mut egui::Ui) {
		let Some((name, token)) = &self.new_token else {
			return;
		};
		design::notice(
			ui,
			design::Level::Warning,
			&translate_args("agent-access-token-hint", &[("name", name)]),
		);
		ui.add_space(4.0);
		let mut done = false;
		ui.horizontal_wrapped(|ui| {
			if design::button(ui, "agent-access-copy-command", design::ButtonKind::Primary)
				.clicked()
			{
				ui.ctx().copy_text(format!(
					"claude mcp add --transport http serein {} --header \"Authorization: Bearer {}\"",
					address(self.config.port),
					token.as_str()
				));
			}
			if design::button(ui, "agent-access-copy-token", design::ButtonKind::Outline).clicked()
			{
				ui.ctx().copy_text(token.to_string());
			}
			done =
				design::button(ui, "forwarding-show-done", design::ButtonKind::Neutral).clicked();
		});
		if done {
			self.new_token = None;
		}
		design::card_divider(ui);
	}

	fn agents(&mut self, ui: &mut egui::Ui, state: &State, account: Id) {
		if self
			.config
			.rules(account)
			.is_none_or(|rules| rules.agents.is_empty())
		{
			design::hint(ui, "agent-access-none");
			return;
		}
		let rules = self.config.rules_mut(account);
		let mut revoked = None;
		for (index, agent) in rules.agents.iter_mut().enumerate() {
			if index > 0 {
				design::card_divider(ui);
			}
			// Servers left since they were shared stay in the rules but are not counted.
			let shared = state
				.guilds
				.iter()
				.filter(|guild| agent.guilds.contains(&guild.id))
				.count();
			let detail =
				translate_args("agent-access-servers", &[("servers", &shared.to_string())]);
			let open = self.expanded == Some(agent.id);
			ui.push_id(agent.id, |ui| {
				design::row(ui, &agent.name, Some(&detail), |ui| {
					if design::button(ui, "agent-access-revoke", design::ButtonKind::Danger)
						.clicked()
					{
						revoked = Some(agent.id);
					}
					let label = if open {
						"forwarding-show-done"
					} else {
						"agent-access-choose"
					};
					if design::button(ui, label, design::ButtonKind::Outline).clicked() {
						self.expanded = (!open).then_some(agent.id);
					}
				});
				if open {
					design::hint(ui, "agent-access-mode-hint");
					for area in Area::ALL {
						if area == Area::Profile {
							design::card_divider(ui);
							design::hint(ui, "agent-access-account-hint");
						}
						let label = match area {
							Area::Channels => "agent-access-area-channels",
							Area::Roles => "agent-access-area-roles",
							Area::Settings => "server-settings-nav-title",
							Area::Invites => "server-settings-page-invites",
							Area::Posts => "agent-access-area-posts",
							Area::Messages => "extensions-ui-tag-messages",
							Area::Members => "server-settings-page-members",
							Area::Moderation => "agent-access-area-moderation",
							Area::Expressions => "agent-access-area-expressions",
							Area::Integrations => "agent-access-area-integrations",
							Area::Servers => "agent-access-area-servers",
							Area::Profile => "agent-access-area-profile",
							Area::Friends => "friends",
							Area::Direct => "direct-messages",
							Area::Bots => "agent-access-area-bots",
							Area::Memberships => "agent-access-area-memberships",
						};
						design::row(ui, label, None, |ui| {
							const MODES: [Access; 3] = [Access::Off, Access::Ask, Access::Allow];
							let current = agent.permissions.get(area);
							let picked = design::segmented(
								ui,
								&[
									"forum-settings-module-off",
									"agent-access-mode-ask",
									"agent-access-mode-allow",
								],
								MODES.iter().position(|mode| *mode == current).unwrap_or(0),
							);
							if let Some(mode) = picked.and_then(|index| MODES.get(index)) {
								agent.permissions.set(area, *mode);
							}
						});
						if area == Area::Direct && agent.permissions.get(area) != Access::Off {
							let here = (agent.id, Id(0));
							let open = self.reading == Some(here);
							if people(ui, state, &mut agent.people, open, &mut self.people_filter) {
								self.reading = (!open).then_some(here);
								self.people_filter.clear();
							}
						}
					}
					design::card_divider(ui);
					for guild in &state.guilds {
						let mut allowed = agent.guilds.contains(&guild.id);
						let changed = ui
							.push_id(guild.id, |ui| {
								design::switch(ui, &guild.name, None, &mut allowed).changed()
							})
							.inner;
						if changed && allowed {
							agent.guilds.push(guild.id);
						} else if changed {
							agent.guilds.retain(|id| *id != guild.id);
							agent.readable.retain(|id| {
								state
									.channel(*id)
									.is_some_and(|channel| channel.guild != Some(guild.id))
							});
						}
						if allowed {
							let here = (agent.id, guild.id);
							let open = self.reading == Some(here);
							let toggled = ui
								.push_id((guild.id, "read"), |ui| {
									readable(ui, state, guild.id, &mut agent.readable, open)
								})
								.inner;
							if toggled {
								self.reading = (!open).then_some(here);
							}
						}
					}
				}
			});
		}
		if let Some(id) = revoked {
			rules.agents.retain(|agent| agent.id != id);
			self.new_token = None;
		}
	}

	fn pair_row(&mut self, ui: &mut egui::Ui, account: Id) {
		let full = self
			.config
			.rules(account)
			.is_some_and(|rules| rules.agents.len() >= MAX_AGENTS);
		ui.add_enabled_ui(!full, |ui| {
			ui.horizontal(|ui| {
				let entered = ui
					.scope(|ui| {
						ui.set_max_width((ui.available_width() - 180.0).max(80.0));
						design::input(
							ui,
							egui::TextEdit::singleline(&mut self.name)
								.hint_text(tr("agent-access-name-hint"))
								.char_limit(MAX_NAME_CHARS),
						)
					})
					.inner
					.lost_focus()
					&& ui.input(|input| input.key_pressed(egui::Key::Enter));
				let valid = valid_name(&self.name);
				let clicked = ui
					.add_enabled_ui(valid, |ui| {
						design::button(ui, "agent-access-pair", design::ButtonKind::Primary)
							.clicked()
					})
					.inner;
				if valid && (clicked || entered) {
					self.pair_requested = Some(std::mem::take(&mut self.name).trim().to_owned());
				}
			});
		});
	}

	fn activity(&mut self, ui: &mut egui::Ui, state: &State, account: Id) {
		let mut clear = false;
		design::group(ui, "agent-access-log", |ui| {
			let Some(rules) = self
				.config
				.rules(account)
				.filter(|rules| !rules.log.is_empty())
			else {
				design::hint(ui, "agent-access-log-none");
				return;
			};
			let p = design::palette(ui);
			egui::ScrollArea::vertical()
				.max_height(220.0)
				.auto_shrink([false, true])
				.show(ui, |ui| {
					for entry in rules.log.iter().rev() {
						let (outcome, color) = match entry.outcome {
							Outcome::Allowed => ("agent-access-outcome-allowed", p.positive),
							Outcome::Denied => ("agent-access-outcome-denied", p.danger),
							Outcome::Failed => ("agent-access-outcome-failed", p.warning),
						};
						let server = entry.guild.map(|id| {
							state
								.guild(id)
								.map_or_else(|| id.to_string(), |guild| guild.name.clone())
						});
						let time = i64::try_from(entry.at / 1000)
							.ok()
							.and_then(|at| time::OffsetDateTime::from_unix_timestamp(at).ok())
							.map(crate::local_time::header)
							.unwrap_or_default();
						ui.horizontal_wrapped(|ui| {
							ui.label(RichText::new(tr(outcome)).size(13.0).color(color));
							ui.label(RichText::new(&entry.agent).size(13.0).color(p.text_strong));
							ui.label(RichText::new(&entry.tool).size(13.0).monospace());
							if let Some(server) = server {
								ui.label(RichText::new(server).size(13.0).color(p.text));
							}
							ui.label(RichText::new(time).size(12.0).color(p.muted));
						});
					}
				});
			design::card_divider(ui);
			clear = design::button(
				ui,
				"account-menu-custom-status-actions-clear",
				design::ButtonKind::Outline,
			)
			.clicked();
		});
		if clear {
			self.config.rules_mut(account).log.clear();
		}
	}
}

/// The server's channels an agent may read. Returns whether the list was opened or closed.
fn readable(
	ui: &mut egui::Ui,
	state: &State,
	guild: Id,
	readable: &mut Vec<Id>,
	open: bool,
) -> bool {
	let mut channels: Vec<_> = state
		.channels
		.iter()
		.filter(|channel| {
			channel.guild == Some(guild)
				&& matches!(channel.kind, 0 | 2 | 5 | 13 | 15 | 16)
				&& state.can_view(channel.id)
		})
		.collect();
	channels.sort_by_key(|channel| (channel.position, channel.id));
	let picked = channels
		.iter()
		.filter(|channel| readable.contains(&channel.id))
		.count();
	let count = format!("{picked}/{}", channels.len());
	let toggled = design::row(ui, "agent-access-readable", Some(&count), |ui| {
		let label = if open {
			"forwarding-show-done"
		} else {
			"agent-access-choose"
		};
		design::button(ui, label, design::ButtonKind::Outline).clicked()
	});
	if !open {
		return toggled;
	}
	design::hint(ui, "agent-access-readable-hint");
	egui::ScrollArea::vertical()
		.max_height(260.0)
		.auto_shrink([false, true])
		.show(ui, |ui| {
			for channel in channels {
				let mut on = readable.contains(&channel.id);
				let full = !on && readable.len() >= MAX_READABLE;
				let changed = ui
					.push_id(channel.id, |ui| {
						ui.add_enabled_ui(!full, |ui| {
							design::switch(ui, &channel.name, None, &mut on).changed()
						})
						.inner
					})
					.inner;
				if changed && on {
					readable.push(channel.id);
				} else if changed {
					readable.retain(|id| *id != channel.id);
				}
			}
		});
	design::card_divider(ui);
	toggled
}

/// The people and groups an agent may write to. Returns whether the list was opened or closed.
fn people(
	ui: &mut egui::Ui,
	state: &State,
	picked: &mut Vec<Id>,
	open: bool,
	filter: &mut String,
) -> bool {
	/// Rows on screen; the filter finds the rest.
	const SHOWN: usize = 50;
	let count = picked.len().to_string();
	let toggled = design::row(ui, "agent-access-people", Some(&count), |ui| {
		let label = if open {
			"forwarding-show-done"
		} else {
			"agent-access-choose"
		};
		design::button(ui, label, design::ButtonKind::Outline).clicked()
	});
	if !open {
		return toggled;
	}
	design::hint(ui, "agent-access-people-hint");
	design::input(
		ui,
		egui::TextEdit::singleline(filter)
			.hint_text(tr("extensions-ui-picker-user"))
			.char_limit(MAX_NAME_CHARS),
	);
	let mut known = std::collections::BTreeMap::new();
	for channel in state.channels.iter().filter(|c| c.guild.is_none()) {
		if let Some(id) = state.agent_correspondent(channel.id) {
			let name = if channel.kind == 3 {
				crate::agent_question::conversation_name(state, channel)
			} else {
				state.agent_person(id).unwrap_or_else(|| id.to_string())
			};
			known.insert(id, name);
		}
	}
	for friend in state.friends() {
		known.entry(friend.id).or_insert_with(|| {
			state
				.agent_person(friend.id)
				.unwrap_or_else(|| friend.name.clone())
		});
	}
	// Someone picked who is no longer in any list can still be taken off.
	for id in picked.iter() {
		known.entry(*id).or_insert_with(|| id.to_string());
	}
	let wanted = filter.trim().to_lowercase();
	let mut rows: Vec<_> = known
		.into_iter()
		.filter(|(_, name)| name.to_lowercase().contains(&wanted))
		.collect();
	rows.sort_by_cached_key(|(id, name)| (!picked.contains(id), name.to_lowercase()));
	egui::ScrollArea::vertical()
		.id_salt("agent-people")
		// Inside the scrolling page it would otherwise shrink to one row.
		.min_scrolled_height(260.0)
		.max_height(260.0)
		.auto_shrink([false, true])
		.show(ui, |ui| {
			for (id, name) in rows.iter().take(SHOWN) {
				let mut on = picked.contains(id);
				let full = !on && picked.len() >= MAX_PEOPLE;
				let changed = ui
					.push_id(id, |ui| {
						ui.add_enabled_ui(!full, |ui| {
							design::switch(ui, name, None, &mut on).changed()
						})
						.inner
					})
					.inner;
				if changed && on {
					picked.push(*id);
				} else if changed {
					picked.retain(|known| known != id);
				}
			}
		});
	design::card_divider(ui);
	toggled
}

impl MessagingUi {
	/// Account-card strip shown for as long as the port is open; it opens the settings page.
	/// Returns whether it was drawn.
	pub(super) fn agent_access_banner(&mut self, ui: &mut egui::Ui, first: bool) -> bool {
		if !matches!(self.agent_access.status, Status::Listening(_)) {
			return false;
		}
		let colors = design::palette(ui);
		let (label, tint) = match &self.agent_access.active {
			Some(name) => (
				translate_args("agent-access-banner-active", &[("name", name)]),
				colors.accent,
			),
			None => (tr("agent-access-banner"), colors.muted),
		};
		let (rect, response) =
			ui.allocate_exact_size(egui::vec2(ui.available_width(), 28.0), egui::Sense::click());
		let top = if first { 8 } else { 0 };
		let hovered = response.hovered() || response.has_focus();
		ui.painter().rect_filled(
			rect,
			egui::CornerRadius {
				nw: top,
				ne: top,
				sw: 0,
				se: 0,
			},
			tint.gamma_multiply(if hovered { 0.18 } else { 0.12 }),
		);
		let mut content = ui.new_child(
			egui::UiBuilder::new()
				.max_rect(rect.shrink2(egui::vec2(10.0, 0.0)))
				.layout(egui::Layout::left_to_right(egui::Align::Center)),
		);
		content.spacing_mut().item_spacing.x = 8.0;
		let (mark, _) = content.allocate_exact_size(egui::vec2(15.0, 15.0), egui::Sense::hover());
		icons::paint(content.painter(), icons::Icon::Link, mark, tint);
		let text = design::medium(&content, &label, 12.0).color(tint);
		content.add(egui::Label::new(text).truncate().selectable(false));
		response
			.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), &label));
		if response.clicked() {
			self.open_agent_access_settings();
		}
		true
	}
}

fn address(port: u16) -> String {
	format!("http://127.0.0.1:{port}/mcp")
}

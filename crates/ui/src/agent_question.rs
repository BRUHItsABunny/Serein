//! The approval window for one agent change. It names every value that will be sent, so the
//! user never approves something the window does not show.
use crate::{
	AgentAccessUi, design, dialog,
	i18n::{translate as tr, translate_args},
	icons,
};
use client_core::{
	State,
	agent_changes::{Change, ChannelEdit, ChannelKind},
};
use egui::RichText;
use model::{
	Id, Patch,
	permissions::{self as p, Overwrite},
	server_roles,
};

/// Approving is possible only after a window was up this long, so a click meant for the
/// previous window, or for something else, cannot approve this one.
const SETTLE_SECONDS: f64 = 0.7;

#[derive(Clone, Debug, PartialEq)]
pub struct AgentQuestion {
	pub id: u64,
	pub agent: String,
	pub guild: Id,
	pub change: Change,
	/// Further changes waiting behind this one.
	pub more: usize,
}

const PERMISSIONS: [(u128, &str); 37] = [
	(p::ADMINISTRATOR, "server-roles-permissions-administrator"),
	(p::VIEW_CHANNEL, "channel-permissions-add-view-channels"),
	(
		p::MANAGE_CHANNELS,
		"channel-permissions-add-manage-channels",
	),
	(p::MANAGE_ROLES, "server-roles-permissions-manage-roles"),
	(p::MANAGE_GUILD, "server-roles-permissions-manage-server"),
	(
		p::MANAGE_WEBHOOKS,
		"channel-permissions-add-manage-webhooks",
	),
	(1, "channel-permissions-add-create-invite"),
	(
		p::CREATE_GUILD_EXPRESSIONS,
		"server-roles-permissions-create-expressions",
	),
	(
		p::MANAGE_GUILD_EXPRESSIONS,
		"server-roles-permissions-manage-expressions",
	),
	(
		p::CHANGE_NICKNAME,
		"server-admin-member-menu-change-nickname",
	),
	(
		p::MANAGE_NICKNAMES,
		"server-roles-permissions-manage-nicknames",
	),
	(p::KICK_MEMBERS, "server-roles-permissions-kick-members"),
	(p::BAN_MEMBERS, "agent-access-ban-members"),
	(p::VIEW_AUDIT_LOG, "agent-access-view-audit-log"),
	(
		p::MODERATE_MEMBERS,
		"server-roles-permissions-timeout-members",
	),
	(p::SEND_MESSAGES, "channel-permissions-add-send-messages"),
	(
		p::SEND_MESSAGES_IN_THREADS,
		"channel-permissions-add-send-messages-in-threads",
	),
	(
		p::CREATE_PUBLIC_THREADS,
		"channel-permissions-add-create-public-threads",
	),
	(
		p::CREATE_PRIVATE_THREADS,
		"channel-permissions-add-create-private-threads",
	),
	(p::EMBED_LINKS, "channel-permissions-add-embed-links"),
	(p::ATTACH_FILES, "channel-permissions-add-attach-files"),
	(p::ADD_REACTIONS, "channel-permissions-add-add-reactions"),
	(
		p::USE_EXTERNAL_EMOJIS,
		"channel-permissions-add-use-external-emoji",
	),
	(
		p::USE_EXTERNAL_STICKERS,
		"channel-permissions-add-use-external-stickers",
	),
	(
		p::MENTION_EVERYONE,
		"channel-permissions-add-mention-everyone-here-and-all-roles",
	),
	(
		p::MANAGE_MESSAGES,
		"channel-permissions-add-manage-messages",
	),
	(p::PIN_MESSAGES, "channel-permissions-add-pin-messages"),
	(p::MANAGE_THREADS, "channel-permissions-add-manage-threads"),
	(
		p::READ_MESSAGE_HISTORY,
		"channel-permissions-add-read-message-history",
	),
	(
		p::SEND_TTS_MESSAGES,
		"channel-permissions-add-send-text-to-speech-messages",
	),
	(p::CONNECT, "channel-permissions-add-connect"),
	(p::SPEAK, "channel-permissions-add-speak"),
	(p::STREAM, "channel-permissions-add-video"),
	(p::USE_VAD, "channel-permissions-add-use-voice-activity"),
	(p::MUTE_MEMBERS, "channel-permissions-add-mute-members"),
	(p::DEAFEN_MEMBERS, "channel-permissions-add-deafen-members"),
	(p::MOVE_MEMBERS, "channel-permissions-add-move-members"),
];

impl AgentAccessUi {
	pub(super) fn ask(&mut self, ctx: &egui::Context, state: &State) {
		let Some(question) = &self.question else {
			self.shown = None;
			return;
		};
		let now = ctx.input(|input| input.time);
		let since = match self.shown {
			Some((id, since)) if id == question.id => since,
			_ => now,
		};
		self.shown = Some((question.id, since));
		let settled = now - since >= SETTLE_SECONDS;
		if !settled {
			ctx.request_repaint_after_secs((SETTLE_SECONDS - (now - since)) as f32);
		}
		let server = state
			.guild(question.guild)
			.map_or_else(|| question.guild.to_string(), |guild| guild.name.clone());
		let (action, dangerous) = title(&question.change);
		let mut window = dialog::Dialog::new("agent-question", tr(action))
			.subtitle(translate_args(
				"agent-access-question",
				&[("name", &question.agent), ("server", &server)],
			))
			.icon(icons::Icon::Link)
			.width(480.0);
		if dangerous {
			window = window.danger();
		}
		let rows = details(state, question.guild, &question.change);
		let mut decision = None;
		let mut stop = false;
		let response = window.show(ctx, |body| {
			body.scroll(260.0, |ui| {
				let colors = design::palette(ui);
				for (label, value) in rows {
					ui.label(design::medium(ui, tr(label), 12.0).color(colors.muted));
					ui.label(RichText::new(value).size(14.0).color(colors.text_strong));
					ui.add_space(4.0);
				}
				if question.more > 0 {
					ui.label(
						RichText::new(translate_args(
							"agent-access-question-more",
							&[("count", &question.more.to_string())],
						))
						.size(13.0)
						.color(colors.muted),
					);
				}
			});
			body.footer(|ui| {
				let kind = if dangerous {
					dialog::Action::Danger
				} else {
					dialog::Action::Primary
				};
				ui.add_enabled_ui(settled, |ui| {
					if dialog::action(ui, "agent-access-approve", kind).clicked() {
						decision = Some(true);
					}
				});
				if dialog::action(ui, "stage-decline-invite", dialog::Action::Outline).clicked() {
					decision = Some(false);
				}
				stop = dialog::action(ui, "agent-access-stop", dialog::Action::Neutral).clicked();
			});
		});
		if response.close && decision.is_none() {
			decision = Some(false);
		}
		if stop {
			self.config.enabled = false;
			self.question = None;
		} else if let Some(approve) = decision {
			self.decision = Some((question.id, approve));
			self.question = None;
		}
	}
}

/// The change's name, and whether it takes something away for good.
fn title(change: &Change) -> (&'static str, bool) {
	match change {
		Change::CreateChannel { .. } => ("channel-menu-context-create-channel", false),
		Change::EditChannel { .. } => ("agent-access-edit-channel", false),
		Change::DeleteChannel(_) => ("channel-menu-navigation-delete-channel", true),
		Change::SetOverwrite { .. } => ("agent-access-set-permissions", false),
		Change::ClearOverwrite { .. } => ("agent-access-clear-permissions", false),
		Change::CreateRole(_) => ("server-roles-list-create-role", false),
		Change::EditRole { .. } => ("agent-access-edit-role", false),
		Change::MoveRole { .. } => ("agent-access-move-role", false),
		Change::DeleteRole(_) => ("server-roles-list-delete-role", true),
		Change::EditServer(_) | Change::LoadServer => ("agent-access-edit-server", false),
		Change::CreateInvite { .. } => ("server-menu-header-create-invite", false),
		Change::CreatePost { .. } => ("forum-toolbar-new-post", false),
		Change::RevokeInvite(_) | Change::LoadInvites => {
			("server-invites-show-revoke-invite", true)
		}
	}
}

type Rows = Vec<(&'static str, String)>;

fn details(state: &State, guild: Id, change: &Change) -> Rows {
	let channel = |id: Id| ("extensions-ui-picker-channel", channel_name(state, id));
	let role = |id: Id| {
		(
			"channel-permissions-targets-role",
			target_name(state, guild, 0, id),
		)
	};
	let mut rows = Rows::new();
	match change {
		Change::CreateChannel {
			kind,
			edit,
			overwrites,
		} => {
			rows.push((
				"channel-menu-overview-channel-type",
				tr(match kind {
					ChannelKind::Text => "categories-paint-shelf-rule-text-channel",
					ChannelKind::Voice => "extensions-ui-tag-voice",
					ChannelKind::Category => "agent-access-category",
					ChannelKind::Announcement => "categories-paint-shelf-rule-announcement-channel",
					ChannelKind::Stage => "categories-paint-shelf-rule-stage-channel",
					ChannelKind::Forum => "channel-pill-forum",
				}),
			));
			channel_rows(state, edit, &mut rows);
			for row in overwrites {
				overwrite_rows(state, guild, row, &mut rows);
			}
		}
		Change::EditChannel { channel: id, edit } => {
			rows.push(channel(*id));
			channel_rows(state, edit, &mut rows);
		}
		Change::DeleteChannel(id) => rows.push(channel(*id)),
		Change::SetOverwrite { channel: id, row } => {
			rows.push(channel(*id));
			overwrite_rows(state, guild, row, &mut rows);
		}
		Change::ClearOverwrite {
			channel: id,
			target,
		} => {
			rows.push(channel(*id));
			let is_role = state
				.guild_roles(guild)
				.is_some_and(|roles| roles.iter().any(|role| role.id == *target));
			rows.push(if is_role {
				role(*target)
			} else {
				("channel-permissions-targets-member-id", target.to_string())
			});
		}
		Change::CreateRole(edit) => role_rows(edit, &mut rows),
		Change::EditRole { role: id, edit } => {
			rows.push(role(*id));
			role_rows(edit, &mut rows);
		}
		Change::MoveRole { role: id, position } => {
			rows.push(role(*id));
			rows.push(("agent-access-position", position.to_string()));
		}
		Change::DeleteRole(id) => rows.push(role(*id)),
		Change::EditServer(edit) => server_rows(state, edit, &mut rows),
		Change::CreateInvite {
			channel: id,
			options,
		} => {
			rows.push(channel(*id));
			rows.push((
				"server-invite-settings-expire-after",
				// The picker's labels cover only its own choices.
				if matches!(
					options.max_age,
					0 | 1800 | 3600 | 21600 | 43200 | 86400 | 604_800 | 2_592_000
				) {
					crate::server_invite::expiry_label(options.max_age)
				} else {
					duration(options.max_age)
				},
			));
			rows.push((
				"server-invite-settings-max-number-of-uses",
				if options.max_uses == 0 {
					tr("server-invite-uses-label-no-limit")
				} else {
					options.max_uses.to_string()
				},
			));
			if options.temporary {
				rows.push((
					"server-invite-settings-grant-temporary-membership",
					yes_no(true),
				));
			}
		}
		Change::RevokeInvite(code) => {
			rows.push(("server-invite-picker-invite", format!("discord.gg/{code}")));
		}
		Change::CreatePost {
			channel: id,
			title,
			content,
			tags,
		} => {
			rows.push(channel(*id));
			rows.push(("forum-composer-title", title.clone()));
			rows.push(("agent-access-post-text", content.clone()));
			if !tags.is_empty() {
				let offered = state.forum_tags(*id);
				let names: Vec<_> = tags
					.iter()
					.map(|id| {
						offered
							.iter()
							.find(|tag| tag.id == *id)
							.map_or_else(|| id.to_string(), |tag| tag.name.clone())
					})
					.collect();
				rows.push(("forum-settings-show-tags", names.join(", ")));
			}
		}
		Change::LoadServer | Change::LoadInvites => {}
	}
	rows
}

fn channel_rows(state: &State, edit: &ChannelEdit, rows: &mut Rows) {
	if let Some(name) = &edit.name {
		rows.push(("extensions-ui-sources-name", name.clone()));
	}
	if let Some(topic) = &edit.topic {
		rows.push(("channel-menu-overview-topic", text(topic)));
	}
	match edit.category {
		Patch::Value(id) => rows.push(("agent-access-category", channel_name(state, id))),
		Patch::Null => rows.push((
			"agent-access-category",
			tr("server-settings-channel-picker-none"),
		)),
		Patch::Absent => {}
	}
	if let Some(seconds) = edit.slowmode {
		rows.push((
			"channel-menu-overview-slowmode",
			if seconds == 0 {
				tr("forum-settings-module-off")
			} else {
				duration(seconds)
			},
		));
	}
	if let Some(nsfw) = edit.nsfw {
		rows.push(("channel-menu-overview-age-restricted-channel", yes_no(nsfw)));
	}
	if let Some(limit) = edit.user_limit {
		rows.push((
			"agent-access-user-limit",
			if limit == 0 {
				tr("server-invite-uses-label-no-limit")
			} else {
				limit.to_string()
			},
		));
	}
	if let Some(position) = edit.position {
		rows.push(("agent-access-position", position.to_string()));
	}
}

fn overwrite_rows(state: &State, guild: Id, row: &Overwrite, rows: &mut Rows) {
	rows.push(if row.kind == 0 {
		(
			"channel-permissions-targets-role",
			target_name(state, guild, 0, row.id),
		)
	} else {
		("channel-permissions-targets-member-id", row.id.to_string())
	});
	rows.push(("channel-permissions-add-allow", permission_list(row.allow)));
	rows.push(("channel-permissions-add-deny", permission_list(row.deny)));
}

fn role_rows(edit: &server_roles::Edit, rows: &mut Rows) {
	if let Some(name) = &edit.name {
		rows.push(("server-roles-display-role-name", name.clone()));
	}
	if let Some(colors) = edit.colors {
		rows.push((
			"guild-folders-server-folders-colour",
			format!("#{:06x}", colors.primary),
		));
	}
	if let Some(bits) = edit.permissions {
		// A new role has no mask: its list is complete.
		if edit.permission_mask == 0 || bits & edit.permission_mask != 0 {
			rows.push(("channel-permissions-add-allow", permission_list(bits)));
		}
		let removed = edit.permission_mask & !bits;
		if removed != 0 {
			rows.push(("extensions-ui-card-body-remove", permission_list(removed)));
		}
	}
	for (value, label) in [
		(
			edit.hoist,
			"server-roles-display-display-role-members-separately-from-online-members",
		),
		(
			edit.mentionable,
			"server-roles-display-allow-anyone-to-mention-this-role",
		),
	] {
		if let Some(value) = value {
			rows.push((label, yes_no(value)));
		}
	}
}

fn server_rows(state: &State, edit: &model::server_settings::Edit, rows: &mut Rows) {
	if let Some(name) = &edit.name {
		rows.push(("server-settings-profile-form-name", name.clone()));
	}
	if let Some(description) = &edit.description {
		rows.push((
			"server-settings-profile-form-description",
			text(description),
		));
	}
	if let Some(level) = edit.default_message_notifications {
		rows.push((
			"server-settings-engagement-default-notification-settings",
			tr(if level == 0 {
				"server-notifications-all"
			} else {
				"server-settings-engagement-only-mentions"
			}),
		));
	}
	if let Some(level) = edit.verification_level {
		rows.push((
			"server-settings-safety-verification",
			tr(match level {
				0 => "server-settings-safety-verification-none",
				1 => "server-settings-safety-verification-low",
				2 => "server-settings-safety-verification-medium",
				3 => "server-settings-safety-verification-high",
				_ => "server-settings-safety-verification-highest",
			}),
		));
	}
	if let Some(level) = edit.explicit_content_filter {
		rows.push((
			"server-settings-safety-filter",
			tr(match level {
				0 => "server-settings-safety-filter-disabled",
				1 => "server-settings-safety-filter-no-roles",
				_ => "server-settings-safety-filter-all",
			}),
		));
	}
	for (patch, label) in [
		(&edit.system_channel_id, "agent-access-system-channel"),
		(
			&edit.afk_channel_id,
			"server-settings-engagement-inactive-channel",
		),
	] {
		match patch {
			Patch::Value(id) => rows.push((label, channel_name(state, *id))),
			Patch::Null => rows.push((label, tr("server-settings-channel-picker-none"))),
			Patch::Absent => {}
		}
	}
	if let Some(seconds) = edit.afk_timeout {
		rows.push((
			"server-settings-engagement-inactive-timeout",
			duration(seconds),
		));
	}
}

fn channel_name(state: &State, id: Id) -> String {
	state
		.channel(id)
		.map_or_else(|| id.to_string(), |channel| channel.name.clone())
}

fn target_name(state: &State, guild: Id, kind: u8, id: Id) -> String {
	if id == guild {
		return "@everyone".into();
	}
	state
		.guild_roles(guild)
		.filter(|_| kind == 0)
		.and_then(|roles| roles.iter().find(|role| role.id == id))
		.map_or_else(|| id.to_string(), |role| role.name.clone())
}

fn permission_list(bits: u128) -> String {
	if bits == 0 {
		return tr("server-settings-channel-picker-none");
	}
	let mut names: Vec<_> = PERMISSIONS
		.iter()
		.filter(|(bit, _)| bits & bit != 0)
		.map(|(_, label)| tr(label))
		.collect();
	// Permissions without a translated label still have to be visible.
	let labelled = PERMISSIONS.iter().fold(0, |all, (bit, _)| all | bit);
	names.extend(model::permission_names::list(bits & !labelled));
	names.join(", ")
}

fn yes_no(value: bool) -> String {
	tr(if value {
		"agent-access-yes"
	} else {
		"agent-access-no"
	})
}

fn text(value: &str) -> String {
	if value.is_empty() {
		tr("server-settings-channel-picker-none")
	} else {
		value.to_owned()
	}
}

/// Hours, minutes and seconds as a clock, which needs no translation.
fn duration(seconds: u32) -> String {
	format!(
		"{}:{:02}:{:02}",
		seconds / 3600,
		seconds / 60 % 60,
		seconds % 60
	)
}

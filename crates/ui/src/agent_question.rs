//! The approval window for one agent change. It names every value that will be sent, so the
//! user never approves something the window does not show.
use crate::{
	AgentAccessUi, design, dialog,
	i18n::{translate as tr, translate_args},
	icons,
};
use client_core::{
	State,
	agent_account::{Action as Account, GroupEdit},
	agent_changes::{Change, ChannelEdit, ChannelKind, ForumChange, TagEdit},
	agent_messages::{Action as Messages, ThreadEdit},
	channel_actions::Mute,
	user_actions::Action as Person,
};
use egui::RichText;
use model::{
	Id, Patch, ReactionEmoji, forum,
	permissions::{self as p, Overwrite},
	server_admin::Action as Admin,
	server_integrations::Action as Integrations,
	server_invites::Action as Invites,
	server_roles,
};
use std::sync::Arc;

/// Approving is possible only after a window was up this long, so a click meant for the
/// previous window, or for something else, cannot approve this one.
const SETTLE_SECONDS: f64 = 0.7;

#[derive(Clone, Debug, PartialEq)]
pub struct AgentQuestion {
	pub id: u64,
	pub agent: String,
	pub guild: Id,
	pub change: Change,
	pub upload: Option<AgentUpload>,
	/// Further changes waiting behind this one.
	pub more: usize,
}

/// The picture a change sends, as it will look, and the file it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentUpload {
	pub file: String,
	pub preview: Arc<egui::ColorImage>,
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
			self.picture = None;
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
		if let Some(upload) = &question.upload
			&& self
				.picture
				.as_ref()
				.is_none_or(|(shown, _)| *shown != question.id)
		{
			let image = egui::ImageData::Color(upload.preview.clone());
			let texture = ctx.load_texture("agent-upload", image, egui::TextureOptions::LINEAR);
			self.picture = Some((question.id, texture));
		}
		let picture = self
			.picture
			.as_ref()
			.filter(|(shown, _)| *shown == question.id)
			.map(|(_, texture)| texture);
		let (action, dangerous) = title(&question.change);
		let mut window = dialog::Dialog::new("agent-question", tr(action))
			.subtitle(match question.change {
				Change::CreateServer { .. } => {
					translate_args("agent-access-question-new", &[("name", &question.agent)])
				}
				_ if question.guild.0 == 0 => translate_args(
					"agent-access-question-account",
					&[("name", &question.agent)],
				),
				_ => translate_args(
					"agent-access-question",
					&[("name", &question.agent), ("server", &server)],
				),
			})
			.icon(icons::Icon::Link)
			.width(480.0);
		if dangerous {
			window = window.danger();
		}
		let mut rows = details(state, question.guild, &question.change);
		if let Some(upload) = &question.upload {
			rows.push(("app-menu-file", upload.file.clone()));
		}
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
				if let Some(picture) = picture {
					let size = picture.resolution_vec2();
					// A message's picture is sent as it is, so it has to be recognizable.
					let edge = if matches!(question.change, Change::Messages(_)) {
						240.0
					} else {
						96.0
					};
					ui.image((picture.id(), size * (edge / size.max_elem()).min(1.0)));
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
		Change::EditForum { edit, .. } => ("agent-access-edit-forum", !edit.remove_tags.is_empty()),
		Change::DuplicateChannel { .. } => {
			("channel-menu-report-capacity-duplicate-channel", false)
		}
		Change::CreateServer { .. } => ("agent-access-create-server", false),
		Change::Account(action) => match &**action {
			Account::LoadProfile { .. }
			| Account::EditProfile { .. }
			| Account::EditServerProfile { .. } => ("profiles-show-edit-profile", false),
			Account::SetStatus { .. } => ("agent-access-set-status", false),
			Account::ArrangeServers { .. } => ("agent-access-arrange-servers", false),
			Account::ServerNotifications(_) | Account::ChannelNotifications { .. } => {
				("server-notifications-title", false)
			}
			Account::MuteChannel {
				mute: Mute::Unmute, ..
			} => ("channel-menu-context-unmute-channel", false),
			Account::MuteChannel { .. } => ("channel-menu-context-mute-channel", false),
			Account::MarkRead => ("channel-menu-context-mark-as-read", false),
			Account::Person(action) => match action {
				Person::Nickname { .. } => ("profiles-more-menu-add-friend-nickname", false),
				Person::AddFriend { .. } => ("friends-add", false),
				Person::ResolveFriend { accept: true, .. } => ("friends-accept-request", false),
				Person::ResolveFriend { .. } => ("friends-decline-request", false),
				Person::ProfileFriend { .. } => ("profiles-more-menu-remove-friend", true),
				Person::Block { blocked: true, .. } => ("profiles-more-menu-block", true),
				Person::Block { .. } => ("profiles-more-menu-unblock", false),
				Person::Ignore { ignored: true, .. } => ("profiles-ignore", false),
				Person::Ignore { .. } => ("profiles-unignore", false),
				Person::OpenDm(_) => ("agent-access-open-conversation", false),
				Person::CloseDm(_) => ("user-menu-contents-close-dm", false),
				Person::Mute { muted: true, .. } => ("user-menu-contents-mute-conversation", false),
				Person::Mute { .. } => ("user-menu-contents-unmute-conversation", false),
				Person::CreateGroup { .. } => ("agent-access-create-group", false),
				_ => ("contact-editor-show-note", false),
			},
			Account::Group { edit, .. } => match edit {
				GroupEdit::Rename(_) => ("agent-access-rename-group", false),
				GroupEdit::Add(_) => ("agent-access-add-to-group", false),
				GroupEdit::Remove(_) => ("agent-access-remove-from-group", true),
				GroupEdit::Leave => ("group-menu-menu-leave-group", true),
			},
			Account::LoadInvite(_) | Account::JoinServer(_) => {
				("join-server-choose-join-a-server", false)
			}
			Account::LeaveServer => ("server-menu-show-leave-server-2", true),
			Account::DeleteServer => ("server-settings-delete-dialog-delete-server", true),
			Account::LoadCommands { .. } | Account::RunCommand { .. } => {
				("agent-access-run-command", false)
			}
			Account::PressButton { .. } => ("agent-access-press-button", false),
		},
		Change::Messages(action) => match &**action {
			Messages::Poll { .. } => ("polls-creator-title", false),
			Messages::Edit { .. } => ("timeline-message-actions-edit-message", false),
			Messages::Delete { .. } => ("agent-access-delete-message", true),
			Messages::React { add: true, .. } => ("reactions-add-button-add-reaction", false),
			Messages::React { .. } => ("agent-access-remove-reaction", false),
			Messages::Pin { pinned: true, .. } => ("timeline-message-actions-pin-message", false),
			Messages::Pin { .. } => ("timeline-message-actions-unpin-message", false),
			Messages::StartThread { .. } => ("thread-create-show-create-thread", false),
			Messages::EditThread { edit, .. } => (
				match edit {
					ThreadEdit::Rename(_) => "post-menu-context-edit-thread",
					ThreadEdit::Archive(true) => "post-menu-context-close-thread",
					ThreadEdit::Archive(false) => "agent-access-reopen-thread",
					ThreadEdit::Lock(true) => "post-menu-context-lock-thread",
					ThreadEdit::Lock(false) => "post-menu-context-unlock-thread",
					ThreadEdit::Pin(true) => "post-menu-context-pin-thread",
					ThreadEdit::Pin(false) => "post-menu-context-unpin-thread",
				},
				false,
			),
			Messages::DeleteThread(_) => ("post-menu-context-delete-thread", true),
			// Reads never ask.
			_ => ("lib-ime-updates-text-send-message", false),
		},
		Change::Admin(action) => match &**action {
			Admin::Invites(Invites::SetPaused { paused: false }) => {
				("server-invites-show-resume-invites", false)
			}
			Admin::Invites(_) => ("server-invites-show-pause-invites", false),
			Admin::SetRole { assigned: true, .. } => ("agent-access-give-role", false),
			Admin::SetRole { .. } => ("agent-access-remove-role", false),
			Admin::SetNickname { .. } => ("server-admin-member-menu-change-nickname", false),
			Admin::Timeout { seconds: None, .. } => ("moderation-remove-timeout", false),
			Admin::Timeout { .. } => ("moderation-confirm-timeout", false),
			Admin::Kick { .. } => ("server-admin-dialog-kick-member", true),
			Admin::Ban { .. } => ("agent-access-ban-member", true),
			Admin::Prune { .. } => ("server-admin-dialog-prune-members", true),
			Admin::CreateEmoji { .. } => ("server-admin-emojis-upload-emoji", false),
			Admin::RenameEmoji { .. } => ("agent-access-rename-emoji", false),
			Admin::DeleteEmoji { .. } => ("server-admin-emojis-delete-emoji", true),
			Admin::CreateSticker { .. } => ("server-stickers-show-upload-sticker", false),
			Admin::EditSticker { .. } => ("agent-access-edit-sticker", false),
			Admin::DeleteSticker { .. } => ("server-stickers-show-delete-sticker", true),
			Admin::Integrations(action) => match action {
				Integrations::CreateWebhook { .. } => {
					("server-integrations-show-create-webhook", false)
				}
				Integrations::DeleteWebhook { .. } => ("agent-access-delete-webhook", true),
				Integrations::DeleteIntegration { .. } => {
					("server-integrations-app-remove-integration", true)
				}
				_ => ("server-integrations-show-edit-webhook", false),
			},
			// Reads never ask, and agents have no tool for the rest.
			_ => ("agent-access-edit-server", true),
		},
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
		Change::EditForum { channel: id, edit } => {
			rows.push(channel(*id));
			forum_rows(state, *id, edit, &mut rows);
		}
		Change::DuplicateChannel { channel: id, name } => {
			rows.push(channel(*id));
			rows.push(("agent-access-new-name", name.clone()));
		}
		Change::CreateServer { name, .. } => {
			rows.push(("join-server-customize-server-name", name.clone()));
		}
		Change::Admin(action) => admin_rows(state, guild, action, &mut rows),
		Change::Messages(action) => message_rows(state, action, &mut rows),
		Change::Account(action) => account_rows(state, guild, action, &mut rows),
		Change::LoadServer | Change::LoadInvites => {}
	}
	rows
}

fn admin_rows(state: &State, guild: Id, action: &Admin, rows: &mut Rows) {
	let listed = state.agent_listed(guild);
	let webhook = |id: Id| {
		let name = listed
			.and_then(|listed| listed.webhook(id))
			.and_then(|hook| hook.name.clone());
		(
			"search-filters-show-webhook-2",
			name.unwrap_or_else(|| id.to_string()),
		)
	};
	let sticker = |id: Id| {
		(
			"agent-access-sticker",
			listed
				.and_then(|listed| listed.sticker(id))
				.map_or_else(|| id.to_string(), |row| row.sticker.name.clone()),
		)
	};
	let emoji = |id: Id| {
		(
			"server-admin-emojis-emoji",
			listed
				.and_then(|listed| listed.emoji(id))
				.map_or_else(|| id.to_string(), |row| format!(":{}:", row.emoji.name)),
		)
	};
	let member = |user: Id| {
		(
			"channel-permissions-targets-member",
			member_name(state, guild, user),
		)
	};
	match action {
		Admin::SetRole { user, role, .. } => {
			rows.push((
				"channel-permissions-targets-member",
				member_name(state, guild, *user),
			));
			rows.push((
				"channel-permissions-targets-role",
				target_name(state, guild, 0, *role),
			));
		}
		Admin::SetNickname { user, nick } => {
			rows.push(member(*user));
			rows.push(("server-admin-dialog-nickname", text(nick)));
		}
		Admin::Timeout { user, seconds } => {
			rows.push(member(*user));
			if let Some(seconds) = seconds {
				rows.push(("polls-creator-duration", duration(*seconds)));
			}
		}
		Admin::Kick { user } => rows.push(member(*user)),
		Admin::Ban {
			user,
			delete_seconds,
		} => {
			rows.push(member(*user));
			rows.push((
				"moderation-delete-history",
				if *delete_seconds == 0 {
					tr("moderation-delete-none")
				} else {
					duration(*delete_seconds)
				},
			));
		}
		Admin::Prune { days, .. } => {
			rows.push((
				"server-admin-dialog-inactive-for",
				duration(u32::from(*days) * 86400),
			));
			if let Some((counted, count)) = listed.and_then(|listed| listed.prunable)
				&& counted == *days
			{
				rows.push(("agent-access-prune-count", count.to_string()));
			}
		}
		Admin::CreateEmoji { name, .. } => {
			rows.push(("server-admin-emojis-name", name.clone()));
		}
		Admin::RenameEmoji { id, name } => {
			rows.push(emoji(*id));
			rows.push(("agent-access-new-name", name.clone()));
		}
		Admin::DeleteEmoji { id } => rows.push(emoji(*id)),
		Admin::CreateSticker {
			name,
			description,
			tags,
			..
		} => {
			rows.push(("server-stickers-show-name", name.clone()));
			rows.push((
				"server-settings-profile-form-description",
				text(description),
			));
			rows.push(("server-stickers-show-related-emoji", tags.clone()));
		}
		Admin::EditSticker {
			id,
			name,
			description,
			tags,
		} => {
			rows.push(sticker(*id));
			rows.push(("agent-access-new-name", name.clone()));
			rows.push((
				"server-settings-profile-form-description",
				text(description),
			));
			rows.push(("server-stickers-show-related-emoji", tags.clone()));
		}
		Admin::DeleteSticker { id } => rows.push(sticker(*id)),
		Admin::Integrations(action) => match action {
			Integrations::CreateWebhook { channel, name, .. } => {
				rows.push(("server-integrations-editor-name", name.clone()));
				rows.push((
					"extensions-ui-picker-channel",
					channel_name(state, *channel),
				));
			}
			Integrations::EditWebhook {
				webhook: id,
				channel,
				name,
				..
			} => {
				rows.push(webhook(*id));
				rows.push(("agent-access-new-name", name.clone()));
				rows.push((
					"extensions-ui-picker-channel",
					channel_name(state, *channel),
				));
			}
			Integrations::DeleteWebhook { webhook: id, .. } => rows.push(webhook(*id)),
			Integrations::DeleteIntegration { integration } => rows.push((
				"server-admin-join-method-integration",
				listed
					.and_then(|listed| listed.integration(*integration))
					.map_or_else(|| integration.to_string(), |app| app.name.clone()),
			)),
			_ => {}
		},
		_ => {}
	}
}

fn account_rows(state: &State, guild: Id, action: &Account, rows: &mut Rows) {
	if let Some(server) = state.guild(guild) {
		rows.push(("extensions-ui-picker-server", server.name.clone()));
	}
	let mut patch = |label, value: &Option<Option<String>>| {
		if let Some(value) = value {
			rows.push((label, text(value.as_deref().unwrap_or_default())));
		}
	};
	match action {
		Account::EditProfile { edit, .. } => {
			patch("settings-account-page-display-name", &edit.global_name);
			patch("profile-edit-form-about-me", &edit.bio.clone().map(Some));
			patch(
				"profile-edit-form-pronouns",
				&edit.pronouns.clone().map(Some),
			);
			// A new picture shows as the file and its picture.
			if edit.avatar == Some(None) {
				patch("agent-access-avatar", &Some(None));
			}
			if let Some(color) = edit.accent_color.flatten() {
				rows.push((
					"server-settings-profile-form-banner",
					format!("#{color:06x}"),
				));
			}
		}
		Account::EditServerProfile { edit, .. } => {
			patch("profile-edit-server-nickname", &edit.nick);
			patch("profile-edit-form-about-me", &edit.bio.clone().map(Some));
			patch(
				"profile-edit-form-pronouns",
				&edit.pronouns.clone().map(Some),
			);
			if edit.avatar == Some(None) {
				patch("profile-edit-server-picture", &Some(None));
			}
		}
		Account::SetStatus {
			presence,
			text: status,
			clear_after_minutes,
		} => {
			patch(
				"account-menu-custom-status-editor-status-text",
				&status.clone().map(Some),
			);
			if let Some(presence) = presence {
				rows.push((
					"network-auto-status",
					tr(crate::account_menu::presence_status_key(*presence)),
				));
			}
			if let Some(minutes) = clear_after_minutes {
				rows.push((
					"account-menu-custom-status-editor-clear-after",
					duration(minutes.saturating_mul(60)),
				));
			}
		}
		Account::ArrangeServers { folders, .. } => {
			let names = |ids: &[Id]| {
				ids.iter()
					.map(|id| {
						state
							.guild(*id)
							.map_or_else(|| id.to_string(), |guild| guild.name.clone())
					})
					.collect::<Vec<_>>()
					.join(", ")
			};
			let list: Vec<_> = folders
				.iter()
				.map(|folder| {
					let servers = names(&folder.guild_ids);
					match folder.id {
						None => servers,
						Some(_) => {
							format!("{} [{servers}]", folder.name.as_deref().unwrap_or_default())
						}
					}
				})
				.collect();
			rows.push(("agent-access-new-order", list.join("\n")));
		}
		Account::ServerNotifications(options) => {
			if let Some(level) = options.level {
				rows.push(("server-notifications-title", level_name(level)));
			}
			for (label, value) in [
				("profiles-more-menu-mute", options.muted),
				("server-notifications-everyone", options.suppress_everyone),
				("server-notifications-roles", options.suppress_roles),
			] {
				if let Some(value) = value {
					rows.push((label, yes_no(value)));
				}
			}
		}
		Account::ChannelNotifications { channel, level } => {
			rows.push((
				"extensions-ui-picker-channel",
				channel_name(state, *channel),
			));
			rows.push(("server-notifications-title", level_name(*level)));
		}
		Account::MuteChannel { channel, mute } => {
			rows.push((
				"extensions-ui-picker-channel",
				channel_name(state, *channel),
			));
			if let Mute::For(seconds) = mute {
				rows.push(("polls-creator-duration", duration(*seconds)));
			}
		}
		Account::Person(action) => person_rows(state, action, rows),
		Account::Group { channel, edit } => {
			rows.push(("extensions-ui-picker-group", channel_name(state, *channel)));
			match edit {
				GroupEdit::Rename(name) => rows.push(("agent-access-new-name", name.clone())),
				GroupEdit::Add(user) | GroupEdit::Remove(user) => {
					rows.push(("extensions-ui-picker-user", person_name(state, *user)));
				}
				GroupEdit::Leave => {}
			}
		}
		Account::JoinServer(code) => {
			if let Some((name, _)) = state.agent_seen_invite(code) {
				rows.push(("extensions-ui-picker-server", name.to_owned()));
			}
			rows.push(("server-invite-picker-invite", format!("discord.gg/{code}")));
		}
		Account::RunCommand {
			channel,
			command,
			path,
			values,
			..
		} => {
			rows.push((
				"extensions-ui-picker-channel",
				channel_name(state, *channel),
			));
			let known = state.agent_command(guild, *command);
			if let Some(known) = known {
				rows.push((
					"server-admin-join-method-application",
					known.application_name.clone(),
				));
			}
			let mut line = format!("/{}", known.map_or("?", |known| &known.name));
			for part in path {
				line.push(' ');
				line.push_str(part);
			}
			for (name, value) in values {
				line.push_str(&format!("\n{name}: {value}"));
			}
			rows.push(("agent-access-command", line));
		}
		Account::PressButton {
			channel,
			message,
			button,
			..
		} => {
			rows.push((
				"extensions-ui-picker-channel",
				channel_name(state, *channel),
			));
			if let Some(known) = state.agent_known_message(*channel, *message) {
				rows.push(("agent-access-author", known.author_name.clone()));
				rows.push(("profiles-show-message", text(&known.excerpt)));
				let label = known.buttons.iter().find(|known| known.id == *button);
				rows.push((
					"agent-access-button",
					label.map_or_else(|| button.clone(), |known| text(&known.label)),
				));
			}
		}
		Account::LoadProfile { .. }
		| Account::MarkRead
		| Account::LeaveServer
		| Account::DeleteServer
		| Account::LoadInvite(_)
		| Account::LoadCommands { .. } => {}
	}
}

fn person_name(state: &State, user: Id) -> String {
	state.agent_person(user).unwrap_or_else(|| user.to_string())
}

fn person_rows(state: &State, action: &Person, rows: &mut Rows) {
	let who = "extensions-ui-picker-user";
	match action {
		Person::AddFriend { username } => rows.push(("friends-username", username.clone())),
		Person::CreateGroup { recipients } => {
			let names: Vec<_> = recipients
				.iter()
				.map(|user| person_name(state, *user))
				.collect();
			rows.push((who, names.join("\n")));
		}
		Person::CloseDm(channel)
		| Person::Mute { channel, .. }
		| Person::MessageRequest { channel, .. } => {
			rows.push(("direct-messages", channel_name(state, *channel)));
		}
		Person::Note { user, text: note } => {
			rows.push((who, person_name(state, *user)));
			rows.push(("contact-editor-show-note", text(note)));
		}
		Person::Nickname { user, text: name } => {
			rows.push((who, person_name(state, *user)));
			rows.push(("contact-editor-show-nickname", text(name)));
		}
		Person::LoadNote(user)
		| Person::OpenDm(user)
		| Person::ResolveFriend { user, .. }
		| Person::ProfileFriend { user, .. }
		| Person::Block { user, .. }
		| Person::Ignore { user, .. } => rows.push((who, person_name(state, *user))),
	}
}

fn level_name(level: u8) -> String {
	tr(match level {
		0 => "server-notifications-all",
		1 => "server-notifications-mentions",
		2 => "server-notifications-nothing",
		_ => "server-notifications-default",
	})
}

fn message_rows(state: &State, action: &Messages, rows: &mut Rows) {
	let place = ("extensions-ui-picker-channel", action.channel());
	rows.push(match action {
		Messages::EditThread { thread, .. } | Messages::DeleteThread(thread) => {
			("channel-pill-thread", channel_name(state, *thread))
		}
		_ if state.agent_correspondent(place.1).is_some() => {
			("direct-messages", channel_name(state, place.1))
		}
		_ => (place.0, channel_name(state, place.1)),
	});
	let known = |label, id: Id, rows: &mut Rows| {
		let Some(message) = state.agent_known_message(place.1, id) else {
			rows.push((label, id.to_string()));
			return;
		};
		rows.push(("agent-access-author", message.author_name.clone()));
		rows.push((label, text(&message.excerpt)));
	};
	let message = "profiles-show-message";
	match action {
		Messages::Send {
			content,
			reply,
			ping,
			..
		} => {
			if let Some(reply) = reply {
				known("lib-ime-updates-text-replying-to", *reply, rows);
			}
			if *ping {
				rows.push(("lib-mention-switch-ping-the-original-author", yes_no(true)));
			}
			rows.push((message, text(content)));
		}
		Messages::Poll { poll, .. } => {
			rows.push(("polls-creator-question", poll.question.clone()));
			let answers: Vec<_> = poll
				.answers
				.iter()
				.map(|answer| match &answer.emoji {
					Some(emoji) => format!("{} {}", emoji.label(), answer.text),
					None => answer.text.clone(),
				})
				.collect();
			rows.push(("polls-creator-answers", answers.join("\n")));
			rows.push((
				"polls-creator-duration",
				duration(u32::from(poll.duration) * 3600),
			));
			rows.push(("polls-creator-multiple-answers", yes_no(poll.multiselect)));
		}
		Messages::Edit {
			message: id,
			content,
			..
		} => {
			known(message, *id, rows);
			rows.push(("agent-access-new-text", content.clone()));
		}
		Messages::Delete { message: id, .. } | Messages::Pin { message: id, .. } => {
			known(message, *id, rows);
		}
		Messages::React {
			message: id, emoji, ..
		} => {
			known(message, *id, rows);
			let emoji = Patch::Value(emoji.clone());
			emoji_row(state, "emoji-picker-popup-emoji", &emoji, rows);
		}
		Messages::StartThread {
			message: from,
			name,
			..
		} => {
			if let Some(from) = from {
				known(message, *from, rows);
			}
			rows.push(("thread-create-show-thread-name", name.clone()));
		}
		Messages::EditThread {
			edit: ThreadEdit::Rename(name),
			..
		} => rows.push(("agent-access-new-name", name.clone())),
		_ => {}
	}
}

/// The username always shows: anyone can take the display name of someone else.
fn member_name(state: &State, guild: Id, user: Id) -> String {
	let Some(member) = state
		.agent_listed(guild)
		.and_then(|listed| listed.member(user))
	else {
		return user.to_string();
	};
	let shown = member.nick.as_ref().unwrap_or(&member.user.name);
	match &member.user.username {
		Some(username) => format!("{shown} (@{username})"),
		None => format!("{shown} ({user})"),
	}
}

fn forum_rows(state: &State, channel: Id, edit: &ForumChange, rows: &mut Rows) {
	let known = state.forum_tags(channel);
	let tag_name = |id: Id| {
		known
			.iter()
			.find(|tag| tag.id == id)
			.map_or_else(|| id.to_string(), |tag| tag.name.clone())
	};
	let tag_rows = |tag: &TagEdit, rows: &mut Rows| {
		if let Some(name) = &tag.name {
			rows.push(("forum-settings-tag-editor-tag-name", name.clone()));
		}
		emoji_row(state, "forum-settings-tag-editor-emoji", &tag.emoji, rows);
		if let Some(moderated) = tag.moderated {
			rows.push((
				"forum-settings-tag-editor-only-allow-moderators-to-apply-this-tag",
				yes_no(moderated),
			));
		}
	};
	for tag in &edit.add_tags {
		rows.push((
			"forum-settings-tag-editor-add-tag",
			tag.name.clone().unwrap_or_default(),
		));
		let rest = TagEdit {
			name: None,
			..tag.clone()
		};
		tag_rows(&rest, rows);
	}
	for (id, tag) in &edit.edit_tags {
		rows.push(("forum-settings-tag-editor-edit-tag", tag_name(*id)));
		tag_rows(tag, rows);
	}
	if !edit.remove_tags.is_empty() {
		let names: Vec<_> = edit.remove_tags.iter().map(|id| tag_name(*id)).collect();
		rows.push(("forum-settings-tags-delete-tag", names.join(", ")));
	}
	if let Some(required) = edit.require_tag {
		rows.push((
			"forum-settings-show-require-people-to-select-tags-when-posting",
			yes_no(required),
		));
	}
	emoji_row(
		state,
		"forum-settings-show-default-reaction",
		&edit.reaction,
		rows,
	);
	if let Some(seconds) = edit.message_slowmode {
		rows.push(("agent-access-message-slowmode", duration(seconds)));
	}
	if let Some(layout) = edit.layout {
		rows.push((
			"forum-settings-show-default-layout",
			tr(match layout {
				forum::Layout::List => "forum-settings-show-list-view",
				forum::Layout::Gallery => "forum-settings-show-gallery-view",
			}),
		));
	}
	if let Some(sort) = edit.sort {
		rows.push((
			"forum-settings-show-sort-order",
			tr(match sort {
				forum::Sort::Activity => "forum-settings-show-recent-activity",
				forum::Sort::Created => "forum-settings-show-creation-time",
			}),
		));
	}
	if let Some(all) = edit.match_all {
		rows.push((
			"forum-settings-show-tag-matching",
			tr(if all {
				"forum-settings-show-match-all"
			} else {
				"forum-settings-show-match-some"
			}),
		));
	}
	if let Some(minutes) = edit.hide_after {
		rows.push((
			"forum-settings-show-hide-after-inactivity",
			duration(minutes.saturating_mul(60)),
		));
	}
}

fn emoji_row(state: &State, label: &'static str, emoji: &Patch<ReactionEmoji>, rows: &mut Rows) {
	match emoji {
		Patch::Value(ReactionEmoji { id: Some(id), .. }) => {
			let name = state
				.guilds
				.iter()
				.filter_map(|guild| guild.emojis.as_ref())
				.flatten()
				.find(|emoji| emoji.id == *id)
				.map(|emoji| format!(":{}:", emoji.name));
			rows.push((label, name.unwrap_or_else(|| id.to_string())));
		}
		Patch::Value(emoji) => rows.push((label, emoji.label())),
		Patch::Null => rows.push((label, tr("server-settings-channel-picker-none"))),
		Patch::Absent => {}
	}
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
	// A new icon shows as the file and its picture.
	if edit.icon == Patch::Null {
		rows.push((
			"server-settings-profile-form-icon",
			tr("server-settings-channel-picker-none"),
		));
	}
	if let Some(color) = edit.banner_color {
		rows.push((
			"server-settings-profile-form-banner",
			format!("#{color:06x}"),
		));
	}
	if let Some(traits) = &edit.traits {
		let names: Vec<_> = traits
			.iter()
			.map(|row| match &row.emoji {
				Some(emoji) => format!("{emoji} {}", row.label),
				None => row.label.clone(),
			})
			.collect();
		rows.push((
			"server-settings-profile-form-traits",
			text(&names.join(", ")),
		));
	}
	if let Some(on) = edit.activity_feed {
		rows.push((
			"server-settings-engagement-display-activity-feed-in-this-server",
			yes_no(on),
		));
	}
	if let Some(off) = edit.system_channel_flags {
		// Each has its own bit, set while the message is off.
		for (bit, label) in [
			"server-settings-engagement-system-welcome",
			"server-settings-engagement-system-boost",
			"server-settings-engagement-system-tips",
			"server-settings-engagement-system-welcome-sticker",
		]
		.into_iter()
		.enumerate()
		{
			rows.push((label, yes_no(off & (1 << bit) == 0)));
		}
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

/// A private conversation by who is in it: anyone in a group can rename it.
pub(super) fn conversation_name(state: &State, channel: &model::Channel) -> String {
	let people = || {
		channel
			.recipients
			.iter()
			.map(|user| person_name(state, user.id))
			.collect::<Vec<_>>()
			.join(", ")
	};
	match channel.kind {
		1 => people(),
		_ if channel.name.is_empty() => people(),
		_ => format!("{} [{}]", channel.name, people()),
	}
}

/// A thread the user has not opened is known only from what the agent listed.
fn channel_name(state: &State, id: Id) -> String {
	if let Some(channel) = state.channel(id).filter(|known| known.guild.is_none()) {
		return conversation_name(state, channel);
	}
	let named = |id: Id| state.channel(id).map(|channel| channel.name.as_str());
	let (name, parent) = match (state.channel(id), state.agent_known_thread(id)) {
		(Some(channel), _) => (
			channel.name.as_str(),
			channel
				.parent_id
				.filter(|_| matches!(channel.kind, 10..=12)),
		),
		(None, Some(thread)) => (thread.name.as_str(), Some(thread.parent)),
		(None, None) => return id.to_string(),
	};
	match parent.and_then(named) {
		Some(parent) => format!("{parent} › {name}"),
		None => name.to_owned(),
	}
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

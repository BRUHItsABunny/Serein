//! Tools that change a server: argument parsing, schemas and results. The state owner checks
//! the user's rules, asks for approval and runs them.
use crate::{account, audit, messages, people};
use client_core::{
	agent_changes::{Change, ChannelEdit, ChannelKind, ForumChange, Outcome, TagEdit},
	server_actions::InviteOptions,
};
use model::{
	Id, Patch, ReactionEmoji,
	agent_access::{Access, Area, Permissions},
	forum, permission_names,
	permissions::Overwrite,
	server_admin::{self, Action as Admin},
	server_audit_log,
	server_integrations::Action as Integrations,
	server_invites::Action as Invites,
	server_roles, server_settings,
};
use serde_json::{Map, Value, json};

const KINDS: [(&str, ChannelKind); 6] = [
	("text", ChannelKind::Text),
	("voice", ChannelKind::Voice),
	("category", ChannelKind::Category),
	("announcement", ChannelKind::Announcement),
	("stage", ChannelKind::Stage),
	("forum", ChannelKind::Forum),
];
const NOTIFICATIONS: [&str; 2] = ["all_messages", "only_mentions"];
const VERIFICATION: [&str; 5] = ["none", "low", "medium", "high", "highest"];
const FILTER: [&str; 3] = ["off", "members_without_roles", "all_members"];
/// In the order of the bits that turn them off.
const SYSTEM_MESSAGES: [&str; 4] = ["welcome", "boosts", "setup_tips", "welcome_reply_stickers"];
const LAYOUTS: [&str; 2] = ["list", "gallery"];
const SORTS: [&str; 2] = ["recent_activity", "creation_time"];
const MATCHES: [&str; 2] = ["any_tag", "all_tags"];

/// Arguments are taken out one by one, so a misspelled or unsupported one is reported instead
/// of silently ignored.
pub(crate) struct Args(Map<String, Value>);
pub(crate) type Parsed<T> = Result<T, String>;

impl Args {
	pub(crate) fn new(arguments: &Value) -> Parsed<Self> {
		match arguments {
			Value::Null => Ok(Self(Map::new())),
			Value::Object(map) => Ok(Self(map.clone())),
			_ => Err("arguments must be an object".into()),
		}
	}
	pub(crate) fn finish(self) -> Parsed<()> {
		if self.0.is_empty() {
			Ok(())
		} else {
			Err("Unknown argument; see the tool's input schema".into())
		}
	}
	pub(crate) fn take<T>(
		&mut self,
		key: &str,
		expected: &str,
		read: impl FnOnce(&Value) -> Option<T>,
	) -> Parsed<Option<T>> {
		self.0
			.remove(key)
			.map(|value| read(&value).ok_or_else(|| format!("{key} must be {expected}")))
			.transpose()
	}
	pub(crate) fn required<T>(key: &str, value: Option<T>) -> Parsed<T> {
		value.ok_or_else(|| format!("{key} is required"))
	}
	pub(crate) fn id(&mut self, key: &str) -> Parsed<Id> {
		let id = self.take(key, "an ID as a decimal string", id)?;
		Self::required(key, id)
	}
	pub(crate) fn maybe_id(&mut self, key: &str) -> Parsed<Option<Id>> {
		self.take(key, "an ID as a decimal string", id)
	}
	pub(crate) fn text(&mut self, key: &str) -> Parsed<Option<String>> {
		self.take(key, "a string", |value| value.as_str().map(str::to_owned))
	}
	pub(crate) fn flag(&mut self, key: &str) -> Parsed<Option<bool>> {
		self.take(key, "true or false", Value::as_bool)
	}
	pub(crate) fn number<T: TryFrom<u64>>(&mut self, key: &str) -> Parsed<Option<T>> {
		self.take(key, "a whole number in range", |value| {
			value.as_u64()?.try_into().ok()
		})
	}
	/// Null clears the value.
	fn optional_id(&mut self, key: &str) -> Parsed<Patch<Id>> {
		Ok(self
			.take(key, "an ID as a decimal string, or null", |value| {
				if value.is_null() {
					Some(Patch::Null)
				} else {
					id(value).map(Patch::Value)
				}
			})?
			.unwrap_or(Patch::Absent))
	}
	pub(crate) fn choice(&mut self, key: &str, choices: &[&str]) -> Parsed<Option<u8>> {
		self.take(key, &format!("one of: {}", choices.join(", ")), |value| {
			let index = choices.iter().position(|choice| value == choice)?;
			u8::try_from(index).ok()
		})
	}
	fn permissions(&mut self, key: &str) -> Parsed<Option<u128>> {
		self.take(key, "a list of permission names", |value| {
			value.as_array()?.iter().try_fold(0, |bits, name| {
				Some(bits | permission_names::parse(name.as_str()?)?)
			})
		})
	}
	pub(crate) fn color(&mut self, key: &str) -> Parsed<Option<u32>> {
		self.take(key, "a color such as #5865f2", |value| {
			let hex = value.as_str()?.strip_prefix('#')?;
			if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
				return None;
			}
			u32::from_str_radix(hex, 16).ok()
		})
	}
	/// A Unicode emoji, the ID of a custom one, or null for none.
	pub(crate) fn emoji(&mut self, key: &str) -> Parsed<Patch<ReactionEmoji>> {
		Ok(self
			.take(key, "an emoji, a custom emoji's ID, or null", |value| {
				if value.is_null() {
					return Some(Patch::Null);
				}
				let custom = id(value);
				let name = value.as_str().filter(|text| !text.is_empty())?;
				Some(Patch::Value(ReactionEmoji {
					id: custom,
					name: custom.is_none().then(|| name.to_owned()),
				}))
			})?
			.unwrap_or(Patch::Absent))
	}
	/// Objects in a list, each read with the same strictness as the arguments themselves.
	pub(crate) fn list<T>(
		&mut self,
		key: &str,
		read: impl Fn(&mut Self) -> Parsed<T>,
	) -> Parsed<Option<Vec<T>>> {
		self.take(key, "a list of objects", |value| value.as_array().cloned())?
			.map(|rows| {
				rows.iter()
					.map(|row| {
						let mut row = Self::new(row)?;
						let value = read(&mut row)?;
						row.finish()?;
						Ok(value)
					})
					.collect()
			})
			.transpose()
	}
	pub(crate) fn ids(&mut self, key: &str) -> Parsed<Option<Vec<Id>>> {
		self.take(key, "a list of IDs as decimal strings", |value| {
			value.as_array()?.iter().map(id).collect()
		})
	}
	fn tag(&mut self) -> Parsed<TagEdit> {
		Ok(TagEdit {
			name: self.text("name")?,
			moderated: self.flag("moderators_only")?,
			emoji: self.emoji("emoji")?,
		})
	}
	fn forum(&mut self) -> Parsed<ForumChange> {
		Ok(ForumChange {
			add_tags: self
				.list("add_tags", |row| {
					let tag = row.tag()?;
					Self::required("name", tag.name.as_ref())?;
					Ok(tag)
				})?
				.unwrap_or_default(),
			edit_tags: self
				.list("edit_tags", |row| Ok((row.id("tag_id")?, row.tag()?)))?
				.unwrap_or_default(),
			remove_tags: self.ids("remove_tag_ids")?.unwrap_or_default(),
			require_tag: self.flag("tag_required")?,
			reaction: self.emoji("default_reaction")?,
			message_slowmode: self.number("message_slowmode_seconds")?,
			layout: self
				.choice("default_layout", &LAYOUTS)?
				.map(|index| match index {
					0 => forum::Layout::List,
					_ => forum::Layout::Gallery,
				}),
			sort: self
				.choice("default_sort", &SORTS)?
				.map(|index| match index {
					0 => forum::Sort::Activity,
					_ => forum::Sort::Created,
				}),
			match_all: self
				.choice("tag_matching", &MATCHES)?
				.map(|index| index == 1),
			hide_after: self.number("hide_after_minutes")?,
		})
	}
	fn channel(&mut self) -> Parsed<ChannelEdit> {
		Ok(ChannelEdit {
			name: self.text("name")?,
			topic: self.text("topic")?,
			slowmode: self.number("slowmode_seconds")?,
			nsfw: self.flag("age_restricted")?,
			user_limit: self.number("user_limit")?,
			category: self.optional_id("category_id")?,
			position: self.number("position")?,
		})
	}
	fn role(&mut self) -> Parsed<server_roles::Edit> {
		Ok(server_roles::Edit {
			name: self.text("name")?,
			colors: self.color("color")?.map(|primary| server_roles::Colors {
				primary,
				..Default::default()
			}),
			hoist: self.flag("shown_separately")?,
			mentionable: self.flag("mentionable")?,
			..Default::default()
		})
	}
}

pub(crate) fn id(value: &Value) -> Option<Id> {
	// Snowflakes exceed what JSON numbers keep exactly, so only strings are accepted.
	value
		.as_str()
		.filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
		.and_then(|text| text.parse().ok())
		.filter(|id| *id != 0)
		.map(Id)
}

fn target(args: &mut Args) -> Parsed<Overwrite> {
	Ok(Overwrite {
		id: args.id("target_id")?,
		kind: Args::required(
			"target_type",
			args.choice("target_type", &["role", "member"])?,
		)?,
		allow: args.permissions("allow")?.unwrap_or(0),
		deny: args.permissions("deny")?.unwrap_or(0),
	})
}

/// A change, with the file in the user's upload folder it still needs.
pub(crate) type Request = (Change, Option<String>);

/// `None` when `name` is not one of these tools.
pub(crate) fn parse(name: &str, args: &mut Args) -> Parsed<Option<Request>> {
	let mut file = None;
	let change = match name {
		"create_channel" => {
			let kind = args.take("type", "a channel type", |value| {
				KINDS
					.iter()
					.find(|(name, _)| value == name)
					.map(|(_, kind)| *kind)
			})?;
			let rows = args.list("permission_overwrites", target)?;
			Change::CreateChannel {
				kind: Args::required("type", kind)?,
				edit: {
					let edit = args.channel()?;
					Args::required("name", edit.name.as_ref())?;
					edit
				},
				overwrites: rows.unwrap_or_default(),
			}
		}
		"edit_channel" => Change::EditChannel {
			channel: args.id("channel_id")?,
			edit: args.channel()?,
		},
		"delete_channel" => Change::DeleteChannel(args.id("channel_id")?),
		"set_channel_permissions" => Change::SetOverwrite {
			channel: args.id("channel_id")?,
			row: target(args)?,
		},
		"clear_channel_permissions" => Change::ClearOverwrite {
			channel: args.id("channel_id")?,
			target: args.id("target_id")?,
		},
		"create_role" => {
			let mut edit = args.role()?;
			Args::required("name", edit.name.as_ref())?;
			// Left out, Discord would copy the permissions of @everyone.
			edit.permissions = Some(args.permissions("permissions")?.unwrap_or(0));
			Change::CreateRole(edit)
		}
		"edit_role" => {
			let mut edit = args.role()?;
			let grant = args.permissions("grant")?.unwrap_or(0);
			let revoke = args.permissions("revoke")?.unwrap_or(0);
			if grant & revoke != 0 {
				return Err("A permission cannot be both granted and revoked".into());
			}
			if grant | revoke != 0 {
				edit.permissions = Some(grant);
				edit.permission_mask = grant | revoke;
			}
			Change::EditRole {
				role: args.id("role_id")?,
				edit,
			}
		}
		"move_role" => Change::MoveRole {
			role: args.id("role_id")?,
			position: Args::required("position", args.number("position")?)?,
		},
		"delete_role" => Change::DeleteRole(args.id("role_id")?),
		"edit_server" => Change::EditServer(Box::new(server_settings::Edit {
			icon: args
				.take("icon_file", "a file name, or null", |value| match value {
					Value::Null => Some(Patch::Null),
					Value::String(name) => {
						file = Some(name.clone());
						Some(Patch::Absent)
					}
					_ => None,
				})?
				.unwrap_or(Patch::Absent),
			banner_color: args.color("banner_color")?,
			traits: args.list("traits", |row| {
				Ok(server_settings::Trait {
					label: Args::required("label", row.text("label")?)?,
					emoji: row.text("emoji")?,
				})
			})?,
			activity_feed: args.flag("activity_feed")?,
			system_channel_flags: args.take(
				"system_messages",
				&format!("a list of: {}", SYSTEM_MESSAGES.join(", ")),
				|value| {
					value.as_array()?.iter().try_fold(
						server_settings::SYSTEM_MESSAGE_MASK,
						|off, message| {
							let bit = SYSTEM_MESSAGES.iter().position(|name| message == name)?;
							Some(off & !(1 << bit))
						},
					)
				},
			)?,
			name: args.text("name")?,
			description: args.text("description")?,
			default_message_notifications: args.choice("default_notifications", &NOTIFICATIONS)?,
			verification_level: args.choice("verification_level", &VERIFICATION)?,
			explicit_content_filter: args.choice("media_content_filter", &FILTER)?,
			system_channel_id: args.optional_id("system_channel_id")?,
			afk_channel_id: args.optional_id("inactive_channel_id")?,
			afk_timeout: args.number("inactive_timeout_seconds")?,
			..Default::default()
		})),
		"create_invite" => Change::CreateInvite {
			channel: args.id("channel_id")?,
			options: InviteOptions {
				max_age: args.number("max_age_seconds")?.unwrap_or(7 * 86400),
				max_uses: args.number("max_uses")?.unwrap_or(0),
				temporary: args.flag("temporary_membership")?.unwrap_or(false),
			},
		},
		"revoke_invite" => Change::RevokeInvite(Args::required("code", args.text("code")?)?),
		"create_forum_post" => Change::CreatePost {
			channel: args.id("channel_id")?,
			title: Args::required("title", args.text("title")?)?,
			content: Args::required("content", args.text("content")?)?,
			tags: args.ids("tag_ids")?.unwrap_or_default(),
		},
		"edit_forum" => Change::EditForum {
			channel: args.id("channel_id")?,
			edit: Box::new(args.forum()?),
		},
		"duplicate_channel" => Change::DuplicateChannel {
			channel: args.id("channel_id")?,
			name: Args::required("name", args.text("name")?)?,
		},
		"create_server" => {
			file = args.text("icon_file")?;
			Change::CreateServer {
				name: Args::required("name", args.text("name")?)?,
				icon: None,
			}
		}
		"get_server_settings" => Change::LoadServer,
		"list_invites" => Change::LoadInvites,
		_ => {
			if let Some(action) = messages::parse(name, args, &mut file)? {
				Change::Messages(Box::new(action))
			} else if let Some(action) = account::parse(name, args, &mut file)? {
				Change::Account(Box::new(action))
			} else if let Some(action) = people::parse(name, args)? {
				Change::Account(Box::new(action))
			} else if let Some(action) = admin(name, args, &mut file)? {
				Change::Admin(Box::new(action))
			} else {
				return Ok(None);
			}
		}
	};
	Ok(Some((change, file)))
}

fn admin(name: &str, args: &mut Args, file: &mut Option<String>) -> Parsed<Option<Admin>> {
	Ok(Some(match name {
		"pause_invites" => Admin::Invites(Invites::SetPaused {
			paused: Args::required("paused", args.flag("paused")?)?,
		}),
		"list_members" => Admin::LoadMembers(server_admin::Query {
			search: args.text("search")?.unwrap_or_default(),
			after: args.take("after", "the next_page of an earlier answer", |value| {
				let mut row = Args::new(value).ok()?;
				let cursor = server_admin::Cursor {
					user: row.id("user_id").ok()?,
					joined_at: row.number::<u64>("joined_at").ok()??.try_into().ok()?,
				};
				row.finish().ok()?;
				Some(cursor)
			})?,
			..Default::default()
		}),
		"give_role" | "remove_role" => Admin::SetRole {
			user: args.id("user_id")?,
			role: args.id("role_id")?,
			assigned: name == "give_role",
		},
		"set_nickname" => Admin::SetNickname {
			user: args.id("user_id")?,
			nick: Args::required("nickname", args.text("nickname")?)?,
		},
		"timeout_member" => Admin::Timeout {
			user: args.id("user_id")?,
			seconds: Some(
				Args::required("minutes", args.number::<u32>("minutes")?)?.saturating_mul(60),
			),
		},
		"remove_timeout" => Admin::Timeout {
			user: args.id("user_id")?,
			seconds: None,
		},
		"kick_member" => Admin::Kick {
			user: args.id("user_id")?,
		},
		"ban_member" => Admin::Ban {
			user: args.id("user_id")?,
			delete_seconds: args
				.number::<u32>("delete_message_hours")?
				.unwrap_or(0)
				.saturating_mul(3600),
		},
		"get_prune_count" | "prune_members" => Admin::Prune {
			days: Args::required("days", args.number("days")?)?,
			execute: name == "prune_members",
		},
		"list_audit_log" => Admin::AuditLog(server_audit_log::Query {
			user: args.maybe_id("user_id")?,
			action: args.take("action", "an action name as in the answer", |value| {
				audit::ACTIONS
					.iter()
					.find(|(_, name)| value == name)
					.map(|(action, _)| *action)
			})?,
			before: args.maybe_id("before")?,
		}),
		"list_emojis" => Admin::LoadEmojis,
		"create_emoji" => {
			*file = Some(Args::required("file", args.text("file")?)?);
			Admin::CreateEmoji {
				name: Args::required("name", args.text("name")?)?,
				image: String::new(),
			}
		}
		"rename_emoji" => Admin::RenameEmoji {
			id: args.id("emoji_id")?,
			name: Args::required("name", args.text("name")?)?,
		},
		"delete_emoji" => Admin::DeleteEmoji {
			id: args.id("emoji_id")?,
		},
		"list_stickers" => Admin::LoadStickers,
		"create_sticker" => {
			*file = Some(Args::required("file", args.text("file")?)?);
			Admin::CreateSticker {
				name: Args::required("name", args.text("name")?)?,
				description: args.text("description")?.unwrap_or_default(),
				tags: Args::required("related_emoji", args.text("related_emoji")?)?,
				filename: "sticker.png".into(),
				content_type: "image/png".into(),
				file: Vec::new(),
			}
		}
		"edit_sticker" => Admin::EditSticker {
			id: args.id("sticker_id")?,
			name: Args::required("name", args.text("name")?)?,
			description: Args::required("description", args.text("description")?)?,
			tags: Args::required("related_emoji", args.text("related_emoji")?)?,
		},
		"delete_sticker" => Admin::DeleteSticker {
			id: args.id("sticker_id")?,
		},
		"list_webhooks" | "list_integrations" => Admin::Integrations(Integrations::Load {
			channel: None,
			integrations: name == "list_integrations",
			webhooks: name == "list_webhooks",
		}),
		"create_webhook" => Admin::Integrations(Integrations::CreateWebhook {
			scope: None,
			channel: args.id("channel_id")?,
			name: Args::required("name", args.text("name")?)?,
		}),
		"edit_webhook" => Admin::Integrations(Integrations::EditWebhook {
			scope: None,
			webhook: args.id("webhook_id")?,
			channel: args.id("channel_id")?,
			name: Args::required("name", args.text("name")?)?,
		}),
		"delete_webhook" => Admin::Integrations(Integrations::DeleteWebhook {
			scope: None,
			webhook: args.id("webhook_id")?,
		}),
		"remove_integration" => Admin::Integrations(Integrations::DeleteIntegration {
			integration: args.id("integration_id")?,
		}),
		_ => return Ok(None),
	}))
}

pub fn name(change: &Change) -> &'static str {
	match change {
		Change::CreateChannel { .. } => "create_channel",
		Change::EditChannel { .. } => "edit_channel",
		Change::DeleteChannel(_) => "delete_channel",
		Change::SetOverwrite { .. } => "set_channel_permissions",
		Change::ClearOverwrite { .. } => "clear_channel_permissions",
		Change::CreateRole(_) => "create_role",
		Change::EditRole { .. } => "edit_role",
		Change::MoveRole { .. } => "move_role",
		Change::DeleteRole(_) => "delete_role",
		Change::EditServer(_) => "edit_server",
		Change::CreateInvite { .. } => "create_invite",
		Change::RevokeInvite(_) => "revoke_invite",
		Change::CreatePost { .. } => "create_forum_post",
		Change::EditForum { .. } => "edit_forum",
		Change::DuplicateChannel { .. } => "duplicate_channel",
		Change::CreateServer { .. } => "create_server",
		Change::LoadServer => "get_server_settings",
		Change::LoadInvites => "list_invites",
		Change::Messages(action) => messages::name(action),
		Change::Account(action) => account::name(action),
		Change::Admin(action) => match &**action {
			Admin::Invites(_) => "pause_invites",
			Admin::LoadMembers(_) => "list_members",
			Admin::SetRole { assigned: true, .. } => "give_role",
			Admin::SetRole { .. } => "remove_role",
			Admin::SetNickname { .. } => "set_nickname",
			Admin::Timeout { seconds: None, .. } => "remove_timeout",
			Admin::Timeout { .. } => "timeout_member",
			Admin::Kick { .. } => "kick_member",
			Admin::Ban { .. } => "ban_member",
			Admin::Prune { execute: true, .. } => "prune_members",
			Admin::Prune { .. } => "get_prune_count",
			Admin::AuditLog(_) => "list_audit_log",
			Admin::LoadEmojis => "list_emojis",
			Admin::CreateEmoji { .. } => "create_emoji",
			Admin::RenameEmoji { .. } => "rename_emoji",
			Admin::DeleteEmoji { .. } => "delete_emoji",
			Admin::LoadStickers => "list_stickers",
			Admin::CreateSticker { .. } => "create_sticker",
			Admin::EditSticker { .. } => "edit_sticker",
			Admin::DeleteSticker { .. } => "delete_sticker",
			Admin::Integrations(action) => match action {
				Integrations::Load { webhooks: true, .. } => "list_webhooks",
				Integrations::Load { .. } => "list_integrations",
				Integrations::CreateWebhook { .. } => "create_webhook",
				Integrations::EditWebhook { .. } => "edit_webhook",
				Integrations::DeleteWebhook { .. } => "delete_webhook",
				Integrations::DeleteIntegration { .. } => "remove_integration",
				Integrations::CopyWebhookUrl { .. } => "other",
			},
			_ => "other",
		},
	}
}

/// What the agent learns from a finished change. Invites leave out who made them.
pub fn result(change: &Change, outcome: &Outcome) -> Value {
	match outcome {
		Outcome::Channel { channel, .. } => {
			let mut value = json!({
				"channel_id": channel.id,
				"name": channel.name,
				"category_id": channel.parent_id,
				"position": channel.position,
			});
			if matches!(change, Change::EditForum { .. }) {
				value["tags"] = channel
					.tags
					.iter()
					.flat_map(|tags| &tags.available)
					.map(|tag| json!({"id": tag.id, "name": tag.name}))
					.collect();
			}
			value
		}
		Outcome::ServerCreated(id) => json!({
			"server_id": id,
			"note": "Shared with you. It appears in list_servers once Discord has loaded it.",
		}),
		Outcome::Admin(result) => admin_result(change, result),
		Outcome::Messages { action, answer } => messages::result(action, answer),
		Outcome::Account { action, answer } => account::result(action, answer),
		Outcome::ChannelDeleted(id) => json!({"deleted_channel_id": id}),
		Outcome::Roles { catalog, selected } => match (change, selected) {
			(Change::DeleteRole(id), _) => json!({"deleted_role_id": id}),
			(_, Some(id)) => catalog
				.items
				.iter()
				.find(|role| role.id == *id)
				.map_or_else(
					|| json!({"role_id": id}),
					|role| {
						json!({
							"role_id": role.id,
							"name": role.name,
							"position": role.position,
							"permissions": permission_names::list(role.permissions),
						})
					},
				),
			_ => json!({}),
		},
		Outcome::Server(settings) => json!({
			"name": settings.name,
			"description": settings.description,
			"default_notifications":
				NOTIFICATIONS.get(usize::from(settings.default_message_notifications)),
			"verification_level": VERIFICATION.get(usize::from(settings.verification_level)),
			"media_content_filter": FILTER.get(usize::from(settings.explicit_content_filter)),
			"system_channel_id": settings.system_channel_id,
			"inactive_channel_id": settings.afk_channel_id,
			"inactive_timeout_seconds": settings.afk_timeout,
			"community": settings.community(),
			"has_icon": settings.icon.is_some(),
			"banner_color": settings.banner_color.map(|color| format!("#{color:06x}")),
			"traits": settings
				.traits
				.iter()
				.map(|row| json!({"label": row.label, "emoji": row.emoji}))
				.collect::<Vec<_>>(),
			"activity_feed": settings.activity_feed,
			"system_messages": SYSTEM_MESSAGES
				.iter()
				.enumerate()
				.filter(|(bit, _)| settings.system_channel_flags & (1 << bit) == 0)
				.map(|(_, name)| name)
				.collect::<Vec<_>>(),
			"member_count": settings.member_count,
		}),
		Outcome::Post(post) => json!({
			"post_id": post.id,
			"title": post.name,
			"channel_id": post.parent_id,
		}),
		Outcome::InviteCreated(code) => {
			json!({"code": code, "url": format!("https://discord.gg/{code}")})
		}
		Outcome::Invites(_) if matches!(change, Change::RevokeInvite(_)) => {
			json!({"revoked": true})
		}
		Outcome::Invites(snapshot) => json!({
			"paused": snapshot.paused(),
			"invites": snapshot
				.items
				.iter()
				.map(|invite| json!({
					"code": invite.code,
					"channel_id": invite.channel,
					"uses": invite.uses,
					"max_uses": invite.max_uses,
					"expires_at": invite
						.expires_at
						.and_then(|nanos| i64::try_from(nanos / 1_000_000_000).ok()),
					"temporary_membership": invite.temporary,
				}))
				.collect::<Vec<_>>(),
		}),
	}
}

fn audit_log(page: &server_audit_log::Page) -> Value {
	let person = |id: Option<Id>| {
		let user = page.users.iter().find(|user| Some(user.id) == id);
		json!({"id": id, "username": user.and_then(|user| user.username.as_deref())})
	};
	let value = |patch: &Patch<String>| match patch {
		Patch::Value(text) => json!(text),
		_ => Value::Null,
	};
	json!({
		"entries": page
			.entries
			.iter()
			.map(|entry| json!({
				"id": entry.id,
				"at": model::threads::snowflake_ms(entry.id) / 1000,
				"action": audit::ACTIONS
					.iter()
					.find(|(action, _)| *action == entry.action_type)
					.map_or_else(|| json!(entry.action_type), |(_, name)| json!(name)),
				"by": person(entry.user_id),
				"target_id": entry.target_id,
				"reason": entry.reason,
				"changes": entry
					.changes
					.iter()
					.map(|change| json!({
						"field": change.key,
						"old": value(&change.old),
						"new": value(&change.new),
					}))
					.collect::<Vec<_>>(),
				"details": entry
					.options
					.iter()
					.map(|detail| json!({"field": detail.key, "value": detail.value}))
					.collect::<Vec<_>>(),
			}))
			.collect::<Vec<_>>(),
		"next_before": page.entries.last().filter(|_| page.has_more).map(|entry| entry.id),
	})
}

/// Webhook addresses are secrets: only the settings screen can copy them.
fn admin_result(change: &Change, result: &server_admin::Result) -> Value {
	let Change::Admin(action) = change else {
		return json!({});
	};
	let seconds = |millis: i128| i64::try_from(millis / 1000).ok();
	match (&**action, result) {
		(Admin::DeleteEmoji { id }, _) => json!({"deleted_emoji_id": id}),
		(Admin::DeleteSticker { id }, _) => json!({"deleted_sticker_id": id}),
		(Admin::Integrations(Integrations::DeleteWebhook { webhook, .. }), _) => {
			json!({"deleted_webhook_id": webhook})
		}
		(Admin::Integrations(Integrations::DeleteIntegration { integration }), _) => {
			json!({"removed_integration_id": integration})
		}
		(action, server_admin::Result::Emojis(page)) => json!({
			"emojis": page
				.items
				.iter()
				.filter(|row| match action {
					Admin::CreateEmoji { name, .. } => row.emoji.name == *name,
					Admin::RenameEmoji { id, .. } => row.emoji.id == *id,
					_ => true,
				})
				.map(|row| json!({
					"id": row.emoji.id,
					"name": row.emoji.name,
					"animated": row.emoji.animated,
					"managed_by_integration": row.emoji.managed,
				}))
				.collect::<Vec<_>>(),
			"static_limit": page.static_limit,
			"animated_limit": page.animated_limit,
		}),
		(action, server_admin::Result::Stickers(page)) => json!({
			"stickers": page
				.items
				.iter()
				.filter(|row| match action {
					Admin::CreateSticker { name, .. } => row.sticker.name == *name,
					Admin::EditSticker { id, .. } => row.sticker.id == *id,
					_ => true,
				})
				.map(|row| json!({
					"id": row.sticker.id,
					"name": row.sticker.name,
					"description": row.sticker.description,
					"related_emoji": row.sticker.tags,
				}))
				.collect::<Vec<_>>(),
			"limit": page.limit,
		}),
		(_, server_admin::Result::Members(page)) => json!({
			"members": page
				.items
				.iter()
				.map(|member| json!({
					"user_id": member.user.id,
					"username": member.user.username,
					"display_name": member.user.name,
					"nickname": member.nick,
					"role_ids": member.roles,
					"joined_at": member.joined_at.and_then(seconds),
				}))
				.collect::<Vec<_>>(),
			"total": page.total,
			"next_page": page.next.map(|next| {
				json!({"user_id": next.user, "joined_at": next.joined_at})
			}),
		}),
		(_, server_admin::Result::Member(member)) => json!({
			"user_id": member.user.id,
			"role_ids": member.roles,
			"nickname": member.nick,
			"timed_out_until": member.timeout_until.and_then(seconds),
		}),
		(Admin::Ban { user, .. }, _) => json!({"banned_user_id": user}),
		(_, server_admin::Result::Kicked(user)) => json!({"removed_user_id": user}),
		(Admin::Prune { execute: true, .. }, _) => json!({
			"started": true,
			"note": "Discord removes the members in the background.",
		}),
		(_, server_admin::Result::Pruned(count)) => json!({"members": count}),
		(_, server_admin::Result::AuditLog(page)) => audit_log(page),
		(_, server_admin::Result::Invites(snapshot)) => json!({"paused": snapshot.paused()}),
		(action, server_admin::Result::Integrations(page)) => {
			if let Some(items) = &page.integrations {
				return json!({
					"integrations": items
						.iter()
						.map(|item| json!({
							"id": item.id,
							"name": item.name,
							"type": item.kind,
							"enabled": item.enabled,
							"role_id": item.role_id,
						}))
						.collect::<Vec<_>>(),
				});
			}
			json!({
				"webhooks": page
					.webhooks
					.iter()
					.flatten()
					.filter(|hook| match action {
						Admin::Integrations(Integrations::CreateWebhook {
							channel, name, ..
						}) => hook.channel == Some(*channel) && hook.name.as_ref() == Some(name),
						Admin::Integrations(Integrations::EditWebhook { webhook, .. }) => {
							hook.id == *webhook
						}
						_ => true,
					})
					.map(|hook| json!({
						"id": hook.id,
						"name": hook.name,
						"channel_id": hook.channel,
						"follows_another_channel": hook.kind == 2,
						"made_by_app": hook.application_id.is_some(),
					}))
					.collect::<Vec<_>>(),
			})
		}
		_ => json!({}),
	}
}

pub(crate) fn text(description: &str) -> Value {
	json!({"type": "string", "description": description})
}
pub(crate) fn flag(description: &str) -> Value {
	json!({"type": "boolean", "description": description})
}
pub(crate) fn number(minimum: u32, maximum: u32, description: &str) -> Value {
	json!({
		"type": "integer",
		"minimum": minimum,
		"maximum": maximum,
		"description": description,
	})
}
pub(crate) fn choice(choices: &[&str]) -> Value {
	json!({"type": "string", "enum": choices})
}
pub(crate) fn nullable(description: &str) -> Value {
	json!({"type": ["string", "null"], "description": description})
}
/// One tool as `tools/list` describes it.
pub(crate) fn definition(
	name: &str,
	title: &str,
	description: &str,
	mut fields: Value,
	required: &[&str],
	on_server: bool,
) -> Value {
	let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| name.starts_with(prefix));
	let mut required = required.to_vec();
	if on_server {
		fields["server_id"] = text("Server ID from list_servers");
		required.push("server_id");
	}
	json!({
		"name": name,
		"title": title,
		"description": description,
		"inputSchema": {
			"type": "object",
			"properties": fields,
			"required": required,
			"additionalProperties": false,
		},
		"annotations": {
			"readOnlyHint": starts(&["list_", "get_", "search_"]),
			"destructiveHint": starts(&[
				"delete_", "remove_", "revoke_", "clear_", "kick_", "ban_", "prune_", "leave_", "block_",
			]),
			"idempotentHint": false,
			"openWorldHint": true,
		},
	})
}

/// Only what the user's rules leave on, so an agent is not tempted by, or billed for, the rest.
pub(crate) fn definitions(granted: Permissions) -> Vec<Value> {
	let permissions = |description: &str| {
		json!({
			"type": "array",
			"items": {"type": "string"},
			"description": format!(
				"{description} Names as in list_roles, for example VIEW_CHANNEL."
			),
		})
	};
	let channel = text("Channel ID from list_channels");
	let role = text("Role ID from list_roles");
	let row = json!({
		"target_id": text(
			"Role or member ID. The @everyone role has the server's own ID."
		),
		"target_type": choice(&["role", "member"]),
		"allow": permissions("Permissions to allow."),
		"deny": permissions("Permissions to deny."),
	});
	let channel_fields = json!({
		"name": text("Up to 100 characters"),
		"topic": text("Text, announcement and forum channels only"),
		"slowmode_seconds": number(0, 21600, "0 turns slowmode off"),
		"age_restricted": flag("Whether members must confirm their age"),
		"user_limit": number(0, 10000, "Voice (at most 99) and stage channels; 0 means no limit"),
		"category_id": nullable("Category to place the channel in; null for none"),
		"position": number(0, 1000, "Sorting position within the server"),
	});
	let role_fields = json!({
		"name": text("Up to 100 characters"),
		"color": text("Such as #5865f2; #000000 means no color"),
		"shown_separately": flag("List members with this role separately"),
		"mentionable": flag("Whether everyone may mention this role"),
	});
	let with = |mut fields: Value, extra: Value| {
		if let (Some(fields), Value::Object(extra)) = (fields.as_object_mut(), extra) {
			fields.extend(extra);
		}
		fields
	};
	let tool = |areas: &[Area],
	            name: &str,
	            title: &str,
	            description: &str,
	            fields: Value,
	            required: &[&str]| {
		areas
			.iter()
			.all(|area| granted.get(*area) != Access::Off)
			.then(|| {
				let on_server = areas != [Area::Servers];
				definition(name, title, description, fields, required, on_server)
			})
	};
	let file = text(
		"Name of a PNG, JPEG, GIF or WebP file, at most 8 MB, in the upload_folder from list_servers. No path.",
	);
	let emoji = nullable("An emoji such as 🎮, or a custom emoji's ID; null for none");
	let tag = json!({
		"name": text("Up to 20 characters"),
		"emoji": emoji.clone(),
		"moderators_only": flag("Only moderators may apply it"),
	});
	let user = text("Member's user ID from list_members");
	let moderate = &[Area::Moderation, Area::Members][..];
	let sticker_fields = json!({
		"name": text("2 to 30 characters"),
		"description": text("Empty, or 2 to 100 characters"),
		"related_emoji": text("The emoji it stands for, such as 👋"),
	});
	let hook_fields = json!({
		"channel_id": channel.clone(),
		"name": text("Up to 80 characters, shown as the sender. Not 'discord' or 'clyde'."),
	});
	[
		tool(
			&[Area::Channels],
			"create_channel",
			"Create channel",
			"Creates a channel or category. In a category it starts with the category's permissions; permission_overwrites replace those of the same role or member.",
			with(
				channel_fields.clone(),
				json!({
					"type": choice(&KINDS.map(|(name, _)| name)),
					"permission_overwrites": {
						"type": "array",
						"maxItems": client_core::agent_changes::MAX_NEW_OVERWRITES,
						"items": {
							"type": "object",
							"properties": row.clone(),
							"required": ["target_id", "target_type"],
							"additionalProperties": false,
						},
					},
				}),
			),
			&["name", "type"],
		),
		tool(
			&[Area::Channels],
			"edit_channel",
			"Edit channel",
			"Changes only the given fields of a channel or category. Moving a channel to another category keeps its permissions.",
			with(channel_fields, json!({"channel_id": channel.clone()})),
			&["channel_id"],
		),
		tool(
			&[Area::Channels],
			"delete_channel",
			"Delete channel",
			"Permanently deletes a channel with its messages. Deleting a category keeps its channels.",
			json!({"channel_id": channel.clone()}),
			&["channel_id"],
		),
		tool(
			&[Area::Roles],
			"set_channel_permissions",
			"Set channel permissions",
			"Replaces everything one role or member is allowed and denied in a channel. Permissions in neither list are inherited.",
			with(row, json!({"channel_id": channel.clone()})),
			&["channel_id", "target_id", "target_type"],
		),
		tool(
			&[Area::Roles],
			"clear_channel_permissions",
			"Clear channel permissions",
			"Removes one role's or member's permission entry from a channel, so it inherits everything.",
			json!({"channel_id": channel.clone(), "target_id": text("Role or member ID")}),
			&["channel_id", "target_id"],
		),
		tool(
			&[Area::Roles],
			"create_role",
			"Create role",
			"Creates a role above @everyone and below every other role. It has no permissions unless given.",
			with(
				role_fields.clone(),
				json!({"permissions": permissions("Permissions the role has.")}),
			),
			&["name"],
		),
		tool(
			&[Area::Roles],
			"edit_role",
			"Edit role",
			"Changes only the given fields of a role. Permissions in neither grant nor revoke stay as they are.",
			with(
				role_fields,
				json!({
					"role_id": role.clone(),
					"grant": permissions("Permissions to add."),
					"revoke": permissions("Permissions to remove."),
				}),
			),
			&["role_id"],
		),
		tool(
			&[Area::Roles],
			"move_role",
			"Move role",
			"Moves a role to a position from list_roles; a higher number ranks higher.",
			json!({"role_id": role.clone(), "position": number(1, 4096, "New position")}),
			&["role_id", "position"],
		),
		tool(
			&[Area::Roles],
			"delete_role",
			"Delete role",
			"Permanently deletes a role and takes it from every member.",
			json!({"role_id": role}),
			&["role_id"],
		),
		tool(
			&[Area::Settings],
			"edit_server",
			"Edit server",
			"Changes only the given server settings.",
			json!({
				"name": text("2 to 100 characters"),
				"icon_file": nullable(
					"Name of a picture in the upload_folder from list_servers, cropped to a square; null removes the icon"
				),
				"banner_color": text("Such as #5865f2"),
				"traits": {
					"type": "array",
					"maxItems": 5,
					"description": "Replaces the interests shown on the server's profile",
					"items": {
						"type": "object",
						"properties": {"label": text("Interest"), "emoji": text("Such as 🎮")},
						"required": ["label"],
						"additionalProperties": false,
					},
				},
				"activity_feed": flag("Show members' game activity"),
				"system_messages": {
					"type": "array",
					"items": choice(&SYSTEM_MESSAGES),
					"description": "Every automatic message that stays on; the others are turned off",
				},
				"description": text("Up to 300 characters"),
				"default_notifications": choice(&NOTIFICATIONS),
				"verification_level": choice(&VERIFICATION),
				"media_content_filter": choice(&FILTER),
				"system_channel_id": nullable("Text channel for welcome messages; null for none"),
				"inactive_channel_id": nullable("Voice channel for idle members; null for none"),
				"inactive_timeout_seconds": {"type": "integer", "enum": [60, 300, 900, 1800, 3600]},
			}),
			&[],
		),
		tool(
			&[Area::Invites],
			"create_invite",
			"Create invite",
			"Creates an invite link to a channel. It lasts 7 days with unlimited uses unless given.",
			json!({
				"channel_id": channel.clone(),
				"max_age_seconds": number(0, 30 * 86400, "0 means it never expires"),
				"max_uses": number(0, 100, "0 means unlimited"),
				"temporary_membership": flag(
					"Remove members who go offline without having been given a role"
				),
			}),
			&["channel_id"],
		),
		tool(
			&[Area::Invites],
			"revoke_invite",
			"Revoke invite",
			"Permanently disables an invite link.",
			json!({"code": text("Code from list_invites")}),
			&["code"],
		),
		tool(
			&[Area::Posts],
			"create_forum_post",
			"Create forum post",
			"Publishes a new post in a forum channel, written as the user. Members can see it and may be notified.",
			json!({
				"channel_id": channel.clone(),
				"title": text("Up to 100 characters"),
				"content": text("The post's first message, in Discord Markdown; up to 2000 characters, or 4000 with Nitro"),
				"tag_ids": {
					"type": "array",
					"maxItems": model::forum::MAX_APPLIED_TAGS,
					"items": {"type": "string"},
					"description": "Tag IDs from get_channel. Needed when tag_required is true.",
				},
			}),
			&["channel_id", "title", "content"],
		),
		tool(
			&[Area::Settings],
			"get_server_settings",
			"Get server settings",
			"Loads the settings edit_server can change.",
			json!({}),
			&[],
		),
		tool(
			&[Area::Invites],
			"list_invites",
			"List invites",
			"Loads the server's invite links. expires_at is in Unix seconds.",
			json!({}),
			&[],
		),
		tool(
			&[Area::Invites],
			"pause_invites",
			"Pause invites",
			"Stops every invite link of the server from working until resumed.",
			json!({"paused": flag("false resumes them")}),
			&["paused"],
		),
		tool(
			&[Area::Channels],
			"edit_forum",
			"Edit forum",
			"Changes a forum's tags and defaults. Everything left out stays as it is. Use edit_channel for its name, guidelines (topic) and slowmode.",
			json!({
				"channel_id": channel.clone(),
				"add_tags": {
					"type": "array",
					"maxItems": forum::MAX_TAGS,
					"items": {
						"type": "object",
						"properties": tag.clone(),
						"required": ["name"],
						"additionalProperties": false,
					},
				},
				"edit_tags": {
					"type": "array",
					"items": {
						"type": "object",
						"properties": with(
							tag,
							json!({"tag_id": text("Tag ID from get_channel")}),
						),
						"required": ["tag_id"],
						"additionalProperties": false,
					},
				},
				"remove_tag_ids": {
					"type": "array",
					"items": {"type": "string"},
					"description": "Deletes these tags and takes them from every post",
				},
				"tag_required": flag("Every new post needs a tag"),
				"default_reaction": emoji,
				"message_slowmode_seconds": number(0, 21600, "Slowmode for messages in new posts"),
				"default_layout": choice(&LAYOUTS),
				"default_sort": choice(&SORTS),
				"tag_matching": choice(&MATCHES),
				"hide_after_minutes": {
					"type": "integer",
					"enum": client_core::channel_actions::HIDE_AFTER,
					"description": "Inactivity after which a post leaves the channel list",
				},
			}),
			&["channel_id"],
		),
		tool(
			&[Area::Channels],
			"duplicate_channel",
			"Duplicate channel",
			"Creates a copy of a channel with the same settings and permissions, without its messages.",
			json!({"channel_id": channel, "name": text("Name of the copy")}),
			&["channel_id", "name"],
		),
		tool(
			&[Area::Members],
			"list_members",
			"List members",
			"Loads up to 100 members with their roles, newest first. joined_at is in Unix seconds.",
			json!({
				"search": text("Start of a username or nickname, or a user ID"),
				"after": {
					"type": "object",
					"description": "next_page of the previous answer, for the members after it",
				},
			}),
			&[],
		),
		tool(
			&[Area::Members, Area::Roles],
			"give_role",
			"Give role",
			"Gives a member a role. Load the member with list_members first.",
			json!({"user_id": user.clone(), "role_id": text("Role ID from list_roles")}),
			&["user_id", "role_id"],
		),
		tool(
			&[Area::Members, Area::Roles],
			"remove_role",
			"Remove role",
			"Takes a role from a member. Load the member with list_members first.",
			json!({"user_id": user.clone(), "role_id": text("Role ID from list_roles")}),
			&["user_id", "role_id"],
		),
		tool(
			moderate,
			"set_nickname",
			"Set nickname",
			"Changes a member's nickname in this server. Load the member with list_members first.",
			json!({
				"user_id": user.clone(),
				"nickname": text("Up to 32 characters; empty removes it"),
			}),
			&["user_id", "nickname"],
		),
		tool(
			moderate,
			"timeout_member",
			"Time out member",
			"Stops a member from writing, reacting and joining voice for a while. Load the member with list_members first.",
			json!({"user_id": user.clone(), "minutes": number(1, 40320, "At most 28 days")}),
			&["user_id", "minutes"],
		),
		tool(
			moderate,
			"remove_timeout",
			"Remove timeout",
			"Ends a member's timeout early. Load the member with list_members first.",
			json!({"user_id": user.clone()}),
			&["user_id"],
		),
		tool(
			moderate,
			"kick_member",
			"Kick member",
			"Removes a member, who can return with a new invite. The user is always asked. Load the member with list_members first.",
			json!({"user_id": user.clone()}),
			&["user_id"],
		),
		tool(
			moderate,
			"ban_member",
			"Ban member",
			"Bans a member. Serein cannot lift a ban. The user is always asked. Load the member with list_members first.",
			json!({
				"user_id": user,
				"delete_message_hours": number(0, 168, "Also deletes their messages from this many past hours; 0 unless given"),
			}),
			&["user_id"],
		),
		tool(
			&[Area::Moderation],
			"get_prune_count",
			"Count inactive members",
			"Counts members without roles who have been inactive for a number of days.",
			json!({"days": number(1, 30, "Days of inactivity")}),
			&["days"],
		),
		tool(
			&[Area::Moderation],
			"prune_members",
			"Prune members",
			"Removes every member without roles who has been inactive. Call get_prune_count with the same days first. The user is always asked.",
			json!({"days": number(1, 30, "Days of inactivity")}),
			&["days"],
		),
		tool(
			&[Area::Moderation],
			"list_audit_log",
			"List audit log",
			"Loads up to 50 entries of who changed what in the server, newest first. at is in Unix seconds.",
			json!({
				"user_id": text("Only actions by this user"),
				"action": text("Only this action, named as in the answer, for example banned_member"),
				"before": text("next_before of the previous answer, for older entries"),
			}),
			&[],
		),
		tool(
			&[Area::Expressions],
			"list_emojis",
			"List emoji",
			"Loads the server's custom emoji and how many it can have.",
			json!({}),
			&[],
		),
		tool(
			&[Area::Expressions],
			"create_emoji",
			"Create emoji",
			"Uploads a custom emoji. Pictures are fitted to 128 pixels; an animated GIF is sent as it is, at most 256 KB.",
			json!({"name": text("2 to 32 letters, digits or underscores"), "file": file.clone()}),
			&["name", "file"],
		),
		tool(
			&[Area::Expressions],
			"rename_emoji",
			"Rename emoji",
			"Renames a custom emoji from list_emojis.",
			json!({
				"emoji_id": text("Emoji ID from list_emojis"),
				"name": text("2 to 32 letters, digits or underscores"),
			}),
			&["emoji_id", "name"],
		),
		tool(
			&[Area::Expressions],
			"delete_emoji",
			"Delete emoji",
			"Permanently deletes a custom emoji.",
			json!({"emoji_id": text("Emoji ID from list_emojis")}),
			&["emoji_id"],
		),
		tool(
			&[Area::Expressions],
			"list_stickers",
			"List stickers",
			"Loads the server's stickers and how many it can have.",
			json!({}),
			&[],
		),
		tool(
			&[Area::Expressions],
			"create_sticker",
			"Create sticker",
			"Uploads a still sticker, cropped to a square and fitted to 320 pixels.",
			with(sticker_fields.clone(), json!({"file": file.clone()})),
			&["name", "related_emoji", "file"],
		),
		tool(
			&[Area::Expressions],
			"edit_sticker",
			"Edit sticker",
			"Replaces a sticker's name, description and related emoji.",
			with(
				sticker_fields,
				json!({"sticker_id": text("Sticker ID from list_stickers")}),
			),
			&["sticker_id", "name", "description", "related_emoji"],
		),
		tool(
			&[Area::Expressions],
			"delete_sticker",
			"Delete sticker",
			"Permanently deletes a sticker.",
			json!({"sticker_id": text("Sticker ID from list_stickers")}),
			&["sticker_id"],
		),
		tool(
			&[Area::Integrations],
			"list_webhooks",
			"List webhooks",
			"Loads the server's webhooks. Their addresses are not included: the user can copy one in Serein's server settings.",
			json!({}),
			&[],
		),
		tool(
			&[Area::Integrations],
			"create_webhook",
			"Create webhook",
			"Creates a webhook, through which another program can post in a channel. The user copies its address in Serein's server settings.",
			hook_fields.clone(),
			&["channel_id", "name"],
		),
		tool(
			&[Area::Integrations],
			"edit_webhook",
			"Edit webhook",
			"Renames a webhook or moves it to another channel. Give both values.",
			with(
				hook_fields,
				json!({"webhook_id": text("Webhook ID from list_webhooks")}),
			),
			&["webhook_id", "channel_id", "name"],
		),
		tool(
			&[Area::Integrations],
			"delete_webhook",
			"Delete webhook",
			"Permanently deletes a webhook; programs using it can no longer post.",
			json!({"webhook_id": text("Webhook ID from list_webhooks")}),
			&["webhook_id"],
		),
		tool(
			&[Area::Integrations],
			"list_integrations",
			"List integrations",
			"Loads the bots, apps and services connected to the server.",
			json!({}),
			&[],
		),
		tool(
			&[Area::Integrations],
			"remove_integration",
			"Remove integration",
			"Removes a bot, app or service from the server, with its role and webhooks.",
			json!({"integration_id": text("ID from list_integrations")}),
			&["integration_id"],
		),
		tool(
			&[Area::Servers],
			"create_server",
			"Create server",
			"Creates a new server owned by the user, who approves each one. It is then shared with you.",
			json!({"name": text("2 to 100 characters"), "icon_file": file}),
			&["name"],
		),
	]
	.into_iter()
	.flatten()
	.collect()
}

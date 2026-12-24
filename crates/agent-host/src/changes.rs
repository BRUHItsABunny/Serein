//! Tools that change a server: argument parsing, schemas and results. The state owner checks
//! the user's rules, asks for approval and runs them.
use client_core::{
	agent_changes::{Change, ChannelEdit, ChannelKind, Outcome},
	server_actions::InviteOptions,
};
use model::{Id, Patch, permission_names, permissions::Overwrite, server_roles, server_settings};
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

/// Arguments are taken out one by one, so a misspelled or unsupported one is reported instead
/// of silently ignored.
pub(crate) struct Args(Map<String, Value>);
type Parsed<T> = Result<T, String>;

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
	fn take<T>(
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
	fn required<T>(key: &str, value: Option<T>) -> Parsed<T> {
		value.ok_or_else(|| format!("{key} is required"))
	}
	pub(crate) fn id(&mut self, key: &str) -> Parsed<Id> {
		let id = self.take(key, "an ID as a decimal string", id)?;
		Self::required(key, id)
	}
	fn text(&mut self, key: &str) -> Parsed<Option<String>> {
		self.take(key, "a string", |value| value.as_str().map(str::to_owned))
	}
	fn flag(&mut self, key: &str) -> Parsed<Option<bool>> {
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
	fn choice(&mut self, key: &str, choices: &[&str]) -> Parsed<Option<u8>> {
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
	fn color(&mut self) -> Parsed<Option<server_roles::Colors>> {
		self.take("color", "a color such as #5865f2", |value| {
			let hex = value.as_str()?.strip_prefix('#')?;
			if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
				return None;
			}
			Some(server_roles::Colors {
				primary: u32::from_str_radix(hex, 16).ok()?,
				..Default::default()
			})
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
			colors: self.color()?,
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

fn overwrite(value: &Value) -> Parsed<Overwrite> {
	let mut args = Args::new(value)?;
	let row = target(&mut args)?;
	args.finish()?;
	Ok(row)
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

/// `None` when `name` is not one of these tools.
pub(crate) fn parse(name: &str, args: &mut Args) -> Parsed<Option<Change>> {
	Ok(Some(match name {
		"create_channel" => {
			let kind = args.take("type", "a channel type", |value| {
				KINDS
					.iter()
					.find(|(name, _)| value == name)
					.map(|(_, kind)| *kind)
			})?;
			let rows = args.take("permission_overwrites", "a list", |value| {
				value.as_array().cloned()
			})?;
			Change::CreateChannel {
				kind: Args::required("type", kind)?,
				edit: {
					let edit = args.channel()?;
					Args::required("name", edit.name.as_ref())?;
					edit
				},
				overwrites: rows
					.unwrap_or_default()
					.iter()
					.map(overwrite)
					.collect::<Parsed<_>>()?,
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
			tags: args
				.take("tag_ids", "a list of IDs as decimal strings", |value| {
					value.as_array()?.iter().map(id).collect()
				})?
				.unwrap_or_default(),
		},
		"get_server_settings" => Change::LoadServer,
		"list_invites" => Change::LoadInvites,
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
		Change::LoadServer => "get_server_settings",
		Change::LoadInvites => "list_invites",
	}
}

/// What the agent learns from a finished change. Invites leave out who made them.
pub fn result(change: &Change, outcome: &Outcome) -> Value {
	match outcome {
		Outcome::Channel { channel, .. } => json!({
			"channel_id": channel.id,
			"name": channel.name,
			"category_id": channel.parent_id,
			"position": channel.position,
		}),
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

pub(crate) fn definitions() -> Vec<Value> {
	let text = |description: &str| json!({"type": "string", "description": description});
	let flag = |description: &str| json!({"type": "boolean", "description": description});
	let number = |minimum: u32, maximum: u32, description: &str| {
		json!({
			"type": "integer",
			"minimum": minimum,
			"maximum": maximum,
			"description": description,
		})
	};
	let choice = |choices: &[&str]| json!({"type": "string", "enum": choices});
	let nullable =
		|description: &str| json!({"type": ["string", "null"], "description": description});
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
	let tool = |name: &str, title: &str, description: &str, fields: Value, required: &[&str]| {
		let read = matches!(name, "get_server_settings" | "list_invites");
		let destructive = matches!(
			name,
			"delete_channel" | "delete_role" | "revoke_invite" | "clear_channel_permissions"
		);
		let required: Vec<_> = std::iter::once(&"server_id").chain(required).collect();
		json!({
			"name": name,
			"title": title,
			"description": description,
			"inputSchema": {
				"type": "object",
				"properties": with(
					fields,
					json!({"server_id": text("Server ID from list_servers")}),
				),
				"required": required,
				"additionalProperties": false,
			},
			"annotations": {
				"readOnlyHint": read,
				"destructiveHint": destructive,
				"idempotentHint": false,
				"openWorldHint": true,
			},
		})
	};
	vec![
		tool(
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
			"edit_channel",
			"Edit channel",
			"Changes only the given fields of a channel or category. Moving a channel to another category keeps its permissions.",
			with(channel_fields, json!({"channel_id": channel.clone()})),
			&["channel_id"],
		),
		tool(
			"delete_channel",
			"Delete channel",
			"Permanently deletes a channel with its messages. Deleting a category keeps its channels.",
			json!({"channel_id": channel.clone()}),
			&["channel_id"],
		),
		tool(
			"set_channel_permissions",
			"Set channel permissions",
			"Replaces everything one role or member is allowed and denied in a channel. Permissions in neither list are inherited.",
			with(row, json!({"channel_id": channel.clone()})),
			&["channel_id", "target_id", "target_type"],
		),
		tool(
			"clear_channel_permissions",
			"Clear channel permissions",
			"Removes one role's or member's permission entry from a channel, so it inherits everything.",
			json!({"channel_id": channel.clone(), "target_id": text("Role or member ID")}),
			&["channel_id", "target_id"],
		),
		tool(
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
			"move_role",
			"Move role",
			"Moves a role to a position from list_roles; a higher number ranks higher.",
			json!({"role_id": role.clone(), "position": number(1, 4096, "New position")}),
			&["role_id", "position"],
		),
		tool(
			"delete_role",
			"Delete role",
			"Permanently deletes a role and takes it from every member.",
			json!({"role_id": role}),
			&["role_id"],
		),
		tool(
			"edit_server",
			"Edit server",
			"Changes only the given server settings.",
			json!({
				"name": text("2 to 100 characters"),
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
			"revoke_invite",
			"Revoke invite",
			"Permanently disables an invite link.",
			json!({"code": text("Code from list_invites")}),
			&["code"],
		),
		tool(
			"create_forum_post",
			"Create forum post",
			"Publishes a new post in a forum channel, written as the user. Members can see it and may be notified.",
			json!({
				"channel_id": channel,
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
			"get_server_settings",
			"Get server settings",
			"Loads the settings edit_server can change.",
			json!({}),
			&[],
		),
		tool(
			"list_invites",
			"List invites",
			"Loads the server's invite links. expires_at is in Unix seconds.",
			json!({}),
			&[],
		),
	]
}

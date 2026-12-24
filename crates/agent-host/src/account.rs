//! Tools for the user's own account: profile, status, server list and notifications.
use crate::{
	changes::{Args, Parsed, choice, definition, flag, nullable, number, text},
	people,
};
use client_core::{
	State,
	agent_account::{Action, Answer},
	channel_actions::Mute,
	server_actions::NotificationOptions,
};
use model::{
	Id, PresenceStatus, ProfileEdit, ServerProfileEdit,
	agent_access::{Access, Area, Permissions},
	guild_folders::{Folder, Settings},
};
use serde_json::{Value, json};

const LEVELS: [&str; 4] = ["all_messages", "only_mentions", "nothing", "default"];
const PRESENCES: [&str; 4] = ["online", "idle", "do_not_disturb", "invisible"];
/// The periods Discord offers.
const MUTES: [(&str, Mute); 6] = [
	("15_minutes", Mute::For(900)),
	("1_hour", Mute::For(3600)),
	("3_hours", Mute::For(10800)),
	("8_hours", Mute::For(28800)),
	("24_hours", Mute::For(86400)),
	("until_unmuted", Mute::Forever),
];

/// Null clears the value.
fn clearable(args: &mut Args, key: &str) -> Parsed<Option<Option<String>>> {
	args.take(key, "a string, or null", |value| match value {
		Value::Null => Some(None),
		value => value.as_str().map(|text| Some(text.to_owned())),
	})
}
/// A picture to upload, which leaves its slot empty, or null to remove the current one.
fn avatar(args: &mut Args, file: &mut Option<String>) -> Parsed<Option<Option<String>>> {
	Ok(match clearable(args, "avatar_file")? {
		Some(None) => Some(None),
		Some(name) => {
			*file = name;
			None
		}
		None => None,
	})
}
fn folder(row: &mut Args) -> Parsed<Folder> {
	if let Some(server) = row.maybe_id("server_id")? {
		return Ok(Folder {
			guild_ids: vec![server],
			..Default::default()
		});
	}
	Ok(Folder {
		// A folder without an ID is new and gets one below.
		id: Some(row.maybe_id("folder_id")?.map_or(0, |id| id.0)),
		name: row.text("name")?,
		color: row.color("color")?,
		guild_ids: Args::required("server_ids", row.ids("server_ids")?)?,
	})
}

/// `None` when `name` is not one of these tools.
pub(crate) fn parse(
	name: &str,
	args: &mut Args,
	file: &mut Option<String>,
) -> Parsed<Option<Action>> {
	let level = |args: &mut Args| args.choice("level", &LEVELS);
	Ok(Some(match name {
		"get_profile" => Action::LoadProfile { user: Id(0) },
		"edit_profile" => Action::EditProfile {
			user: Id(0),
			edit: Box::new(ProfileEdit {
				global_name: clearable(args, "display_name")?,
				bio: args.text("about_me")?,
				pronouns: args.text("pronouns")?,
				accent_color: args.color("banner_color")?.map(Some),
				avatar: avatar(args, file)?,
			}),
		},
		"edit_server_profile" => Action::EditServerProfile {
			user: Id(0),
			edit: Box::new(ServerProfileEdit {
				nick: clearable(args, "nickname")?,
				bio: args.text("about_me")?,
				pronouns: args.text("pronouns")?,
				avatar: avatar(args, file)?,
			}),
		},
		"set_status" => Action::SetStatus {
			presence: args
				.choice("presence", &PRESENCES)?
				.and_then(|index| PresenceStatus::ALL.get(usize::from(index)).copied()),
			text: args.text("text")?,
			clear_after_minutes: args.number("clear_after_minutes")?,
		},
		"arrange_servers" => {
			let mut folders = Args::required("items", args.list("items", folder)?)?;
			let mut next = 1;
			for index in 0..folders.len() {
				if folders[index].id == Some(0) {
					while folders.iter().any(|folder| folder.id == Some(next)) {
						next += 1;
					}
					folders[index].id = Some(next);
				}
			}
			Action::ArrangeServers {
				base: Settings::default(),
				folders,
			}
		}
		"set_server_notifications" => Action::ServerNotifications(NotificationOptions {
			level: level(args)?,
			muted: args.flag("muted")?,
			suppress_everyone: args.flag("suppress_everyone")?,
			suppress_roles: args.flag("suppress_roles")?,
		}),
		"set_channel_notifications" => Action::ChannelNotifications {
			channel: args.id("channel_id")?,
			level: Args::required("level", level(args)?)?,
		},
		"mute_channel" => Action::MuteChannel {
			channel: args.id("channel_id")?,
			mute: args
				.choice("duration", &MUTES.map(|(name, _)| name))?
				.and_then(|index| MUTES.get(usize::from(index)))
				.map_or(Mute::Forever, |(_, mute)| *mute),
		},
		"unmute_channel" => Action::MuteChannel {
			channel: args.id("channel_id")?,
			mute: Mute::Unmute,
		},
		"mark_server_read" => Action::MarkRead,
		_ => return Ok(None),
	}))
}

pub(crate) fn name(action: &Action) -> &'static str {
	match action {
		Action::LoadProfile { .. } => "get_profile",
		Action::EditProfile { .. } => "edit_profile",
		Action::EditServerProfile { .. } => "edit_server_profile",
		Action::SetStatus { .. } => "set_status",
		Action::ArrangeServers { .. } => "arrange_servers",
		Action::ServerNotifications(_) => "set_server_notifications",
		Action::ChannelNotifications { .. } => "set_channel_notifications",
		Action::MuteChannel {
			mute: Mute::Unmute, ..
		} => "unmute_channel",
		Action::MuteChannel { .. } => "mute_channel",
		Action::MarkRead => "mark_server_read",
		action => people::name(action),
	}
}

pub(crate) fn result(action: &Action, answer: &Answer) -> Value {
	match answer {
		Answer::Profile(profile) => {
			let mut value = json!({
				"username": profile.username,
				"display_name": profile.global_name,
				"about_me": profile.bio,
				"pronouns": profile.pronouns,
				"banner_color": profile.accent_color.map(|color| format!("#{color:06x}")),
				"has_avatar": profile.user.avatar.is_some(),
			});
			if let Some(server) = &profile.guild {
				value["on_server"] = json!({
					"nickname": server.nick,
					"about_me": server.bio,
					"pronouns": server.pronouns,
					"has_avatar": server.avatar.is_some(),
				});
			}
			value
		}
		Answer::Folders(settings) => json!({"items": items(settings, None)}),
		Answer::Channel {
			muted,
			level,
			mute_until,
		} => json!({
			"muted": muted,
			"muted_until": mute_until,
			"level": level.and_then(|level| LEVELS.get(usize::from(level))),
		}),
		Answer::Done => match action {
			Action::MarkRead => json!({"marked_read": true}),
			Action::EditProfile { .. }
			| Action::SetStatus { .. }
			| Action::ServerNotifications(_) => json!({"saved": true}),
			action => people::result(action, answer),
		},
		answer => people::result(action, answer),
	}
}

/// Server names are only known where the state is at hand.
fn items(settings: &Settings, state: Option<&State>) -> Vec<Value> {
	settings
		.folders
		.iter()
		.filter_map(|folder| {
			let servers: Vec<_> = folder
				.guild_ids
				.iter()
				.filter(|id| state.is_none_or(|state| state.guild(**id).is_some()))
				.collect();
			let Some(id) = folder.id else {
				let server = servers.first()?;
				return Some(match state.and_then(|state| state.guild(**server)) {
					Some(guild) => json!({"server_id": server, "name": guild.name}),
					None => json!({"server_id": server}),
				});
			};
			let mut value = json!({
				"folder_id": id.to_string(),
				"name": folder.name,
				"color": folder.color.map(|color| format!("#{color:06x}")),
				"server_ids": servers,
			});
			if let Some(state) = state {
				value["server_names"] = servers
					.iter()
					.filter_map(|id| state.guild(**id))
					.map(|guild| guild.name.as_str())
					.collect();
			}
			Some(value)
		})
		.collect()
}

/// Every joined server in the order the user sees, or `None` before it has loaded.
pub(crate) fn server_folders(state: &State) -> Option<Value> {
	let settings = state.guild_folders.as_ref()?;
	let mut rows: Vec<_> = state
		.guilds
		.iter()
		// Servers joined since the layout was saved come first.
		.filter(|guild| {
			!settings
				.folders
				.iter()
				.any(|folder| folder.guild_ids.contains(&guild.id))
		})
		.map(|guild| json!({"server_id": guild.id, "name": guild.name}))
		.collect();
	rows.extend(items(settings, Some(state)));
	Some(json!({"items": rows}))
}

pub(crate) fn definitions(granted: Permissions) -> Vec<Value> {
	let on = |area| granted.get(area) != Access::Off;
	let file = || {
		nullable(
			"Name of a PNG, JPEG, GIF or WebP file, at most 8 MB, in the upload_folder from list_servers. No path. null removes the picture.",
		)
	};
	let channel = text("Channel ID from list_channels");
	let server = text("Server ID from list_servers");
	let level = choice(&LEVELS);
	let mut tools = Vec::new();
	let mut add = |name, title, description, fields, required: &[&str], on_server| {
		tools.push(definition(
			name,
			title,
			description,
			fields,
			required,
			on_server,
		));
	};
	if on(Area::Profile) {
		add(
			"get_profile",
			"Get profile",
			"Shows the user's own profile, or with server_id also their profile on that server.",
			json!({"server_id": server}),
			&[],
			false,
		);
		add(
			"edit_profile",
			"Edit profile",
			"Changes the user's own profile everywhere. Only the given fields change.",
			json!({
				"display_name": nullable("Up to 32 characters; null uses the username"),
				"about_me": text("Up to 190 characters"),
				"pronouns": text("Up to 40 characters"),
				"banner_color": text("Such as #5865f2"),
				"avatar_file": file(),
			}),
			&[],
			false,
		);
		add(
			"edit_server_profile",
			"Edit server profile",
			"Changes how the user appears on one server. All but the nickname may need Nitro.",
			json!({
				"nickname": nullable("Up to 32 characters; null uses the display name"),
				"about_me": text("Up to 190 characters"),
				"pronouns": text("Up to 40 characters"),
				"avatar_file": file(),
			}),
			&[],
			true,
		);
		add(
			"set_status",
			"Set status",
			"Sets the user's presence, their custom status text, or both.",
			json!({
				"presence": choice(&PRESENCES),
				"text": text("Up to 128 characters; empty clears it"),
				"clear_after_minutes": number(1, 10080, "Clears the text later; needs text"),
			}),
			&[],
			false,
		);
		add(
			"list_server_folders",
			"List server folders",
			"Lists every server the user is in, shared with you or not, in the order and folders of their server list.",
			json!({}),
			&[],
			false,
		);
		add(
			"arrange_servers",
			"Arrange servers",
			"Replaces the order and folders of the user's server list. Each server from list_server_folders must appear exactly once.",
			json!({
				"items": {
					"type": "array",
					"description": "Top to bottom. Each item is either {server_id} or a folder {server_ids, folder_id, name, color}; leave folder_id out for a new folder.",
					"items": {
						"type": "object",
						"properties": {
							"server_id": text("A server outside folders"),
							"server_ids": {"type": "array", "items": {"type": "string"}},
							"folder_id": text("An existing folder's ID"),
							"name": text("Up to 100 characters"),
							"color": text("Such as #5865f2"),
						},
						"additionalProperties": false,
					},
				},
			}),
			&["items"],
			false,
		);
		add(
			"set_server_notifications",
			"Set server notifications",
			"Changes what one server notifies the user about.",
			json!({
				"level": level.clone(),
				"muted": flag("Mute the server until it is unmuted"),
				"suppress_everyone": flag("Ignore @everyone and @here"),
				"suppress_roles": flag("Ignore mentions of roles"),
			}),
			&[],
			true,
		);
		add(
			"set_channel_notifications",
			"Set channel notifications",
			"Changes what one channel notifies the user about.",
			json!({"channel_id": channel.clone(), "level": level}),
			&["channel_id", "level"],
			true,
		);
		add(
			"mute_channel",
			"Mute channel",
			"Mutes a channel for the user, until unmuted unless a duration is given.",
			json!({"channel_id": channel.clone(), "duration": choice(&MUTES.map(|(name, _)| name))}),
			&["channel_id"],
			true,
		);
		add(
			"unmute_channel",
			"Unmute channel",
			"Unmutes a channel for the user.",
			json!({"channel_id": channel}),
			&["channel_id"],
			true,
		);
		add(
			"mark_server_read",
			"Mark server read",
			"Marks every channel of a server as read for the user.",
			json!({}),
			&[],
			true,
		);
	}
	tools
}

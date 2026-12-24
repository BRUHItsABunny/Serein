//! Every tool an agent can call, and the reading ones: those answer from the state Serein
//! already holds and send no Discord request.
use crate::{
	account,
	changes::{self, Args},
	messages, people,
};
use client_core::{State, agent_changes::Change};
use model::{
	Id,
	agent_access::{Access, Agent, Area, Outcome, Permissions},
	permission_names,
};
use serde_json::{Value, json};

const MAX_REPLY: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
	ListServers,
	GetServer(Id),
	ListChannels(Id),
	GetChannel {
		guild: Id,
		channel: Id,
	},
	ListRoles(Id),
	/// Every server the user is in, as their server list shows it.
	ListFolders,
	ListFriends,
	/// Conversations with the people and groups picked for the agent.
	ListConversations,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tool {
	Read(Read),
	/// Runs through Discord once the user's rules, or the user, admit it.
	Change {
		guild: Id,
		change: Box<Change>,
		/// A picture in the user's upload folder that has to be put into the change first.
		file: Option<String>,
	},
	/// The state of a change this agent started earlier.
	GetChange(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
	/// Not shared with this agent, or not joined: an agent cannot tell which.
	Server,
	Channel,
	Unavailable,
	TooLarge,
	Stopped,
	/// The user's rules leave this area off.
	Area,
	/// The user has not picked this channel for reading.
	Reading,
	/// The user has not picked this person or group.
	Person,
	/// The user has not picked a folder agents may upload from.
	Folder,
	Declined,
	Unanswered,
	TooMany,
	NoSuchChange,
	/// Refused before anything was sent.
	Invalid(&'static str),
	/// Discord's failure, or an unknown outcome.
	Failed(&'static str),
}
impl Refusal {
	pub fn message(self) -> &'static str {
		match self {
			Self::Server => {
				"This server is not shared with you. The user can allow it in Serein under Settings > Agent Access."
			}
			Self::Channel => "No such channel in this server, or the user cannot see it.",
			Self::Unavailable => "Serein has not loaded this yet. Try again shortly.",
			Self::TooLarge => "The answer is too large to return.",
			Self::Stopped => "Agent access was turned off.",
			Self::Area => {
				"The user has not allowed you to do this. They can change it in Serein under Settings > Agent Access."
			}
			Self::Reading => {
				"The user has not allowed you to read this channel. They can pick channels in Serein under Settings > Agent Access."
			}
			Self::Person => {
				"The user has not allowed you to write to this person or group. They can pick people in Serein under Settings > Agent Access."
			}
			Self::Folder => {
				"The user has not chosen an upload folder. They can in Serein under Settings > Agent Access."
			}
			Self::Declined => {
				"The user declined this change. Do not repeat it without asking them."
			}
			Self::Unanswered => "The user did not answer in time, so nothing changed.",
			Self::TooMany => "Too many unfinished changes. Wait for some to finish.",
			Self::NoSuchChange => "No such change, or it finished long ago.",
			Self::Invalid(reason) | Self::Failed(reason) => reason,
		}
	}
	pub fn outcome(self) -> Outcome {
		match self {
			Self::Server
			| Self::Channel
			| Self::Area
			| Self::Reading
			| Self::Person
			| Self::Folder
			| Self::Declined
			| Self::Unanswered => Outcome::Denied,
			_ => Outcome::Failed,
		}
	}
}

pub type Reply = Result<Value, Refusal>;

impl Tool {
	pub(crate) fn parse(name: Option<&str>, arguments: &Value) -> Result<Self, String> {
		let name = name.unwrap_or_default();
		let mut args = Args::new(arguments)?;
		let tool = match name {
			"list_servers" => Self::Read(Read::ListServers),
			"list_server_folders" => Self::Read(Read::ListFolders),
			"list_friends" => Self::Read(Read::ListFriends),
			"list_conversations" => Self::Read(Read::ListConversations),
			"get_change" => {
				Self::GetChange(args.number("change_id")?.ok_or("change_id is required")?)
			}
			_ => {
				let given = args.maybe_id("server_id")?;
				let guild = || Args::required("server_id", given);
				match name {
					"get_server" => Self::Read(Read::GetServer(guild()?)),
					"list_channels" => Self::Read(Read::ListChannels(guild()?)),
					"list_roles" => Self::Read(Read::ListRoles(guild()?)),
					"get_channel" => Self::Read(Read::GetChannel {
						guild: guild()?,
						channel: args.id("channel_id")?,
					}),
					_ => {
						let (change, file) =
							changes::parse(name, &mut args)?.ok_or("Unknown tool")?;
						// The account itself stands for no server.
						let guild = given.unwrap_or(Id(0));
						if !change.fits(guild) {
							return Err(match given {
								Some(_) => "This tool takes no server_id".into(),
								None => "server_id is required".into(),
							});
						}
						Self::Change {
							guild,
							change: Box::new(change),
							file,
						}
					}
				}
			}
		};
		args.finish()?;
		Ok(tool)
	}
	pub fn name(&self) -> &'static str {
		match self {
			Self::Read(Read::ListServers) => "list_servers",
			Self::Read(Read::GetServer(_)) => "get_server",
			Self::Read(Read::ListChannels(_)) => "list_channels",
			Self::Read(Read::GetChannel { .. }) => "get_channel",
			Self::Read(Read::ListRoles(_)) => "list_roles",
			Self::Read(Read::ListFolders) => "list_server_folders",
			Self::Read(Read::ListFriends) => "list_friends",
			Self::Read(Read::ListConversations) => "list_conversations",
			Self::Change { change, .. } => changes::name(change),
			Self::GetChange(_) => "get_change",
		}
	}
	/// Whether the answer can take as long as the user does.
	pub(crate) fn waits(&self) -> bool {
		!matches!(self, Self::Read(_))
	}
}

impl Read {
	pub fn guild(self) -> Option<Id> {
		match self {
			Self::ListServers | Self::ListFolders | Self::ListFriends | Self::ListConversations => {
				None
			}
			Self::GetServer(guild)
			| Self::ListChannels(guild)
			| Self::GetChannel { guild, .. }
			| Self::ListRoles(guild) => Some(guild),
		}
	}
	/// The area that has to be on; the rest depends on the shared servers alone.
	fn area(self) -> Option<Area> {
		match self {
			Self::ListFolders => Some(Area::Profile),
			Self::ListFriends => Some(Area::Friends),
			Self::ListConversations => Some(Area::Direct),
			_ => None,
		}
	}
	/// Answers from `state` as far as `agent`'s rules allow. `folder` is where it may upload
	/// pictures from.
	pub fn run(self, state: &State, agent: &Agent, folder: Option<&str>) -> Reply {
		if let Some(guild) = self.guild()
			&& (!agent.guilds.contains(&guild) || state.guild(guild).is_none())
		{
			return Err(Refusal::Server);
		}
		if self
			.area()
			.is_some_and(|area| agent.permissions.get(area) == Access::Off)
		{
			return Err(Refusal::Area);
		}
		let mut reply = match self {
			Self::ListFolders => account::server_folders(state).ok_or(Refusal::Unavailable)?,
			Self::ListFriends => people::friends(state, agent).ok_or(Refusal::Unavailable)?,
			Self::ListConversations => people::conversations(state, agent),
			Self::ListServers => json!({
				"servers": state
					.guilds
					.iter()
					.filter(|guild| agent.guilds.contains(&guild.id))
					.map(|guild| json!({"id": guild.id, "name": guild.name}))
					.collect::<Vec<_>>(),
				"upload_folder": folder.filter(|_| {
					[
						Area::Settings,
						Area::Expressions,
						Area::Servers,
						Area::Messages,
						Area::Profile,
						Area::Direct,
					]
						.iter()
						.any(|area| agent.permissions.get(*area) != Access::Off)
				}),
			}),
			Self::GetServer(guild) => {
				let mut value = server(state, guild)?;
				value["your_access"] = access(agent);
				value
			}
			Self::ListChannels(guild) => {
				let mut channels: Vec<_> = state
					.channels
					.iter()
					.filter(|channel| channel.guild == Some(guild) && listed(state, channel))
					.collect();
				channels.sort_by_key(|channel| (channel.position, channel.id));
				json!({
					"channels": channels
						.into_iter()
						.map(|channel| {
							let mut value = describe(state, channel);
							value["you_can_read"] = agent.readable.contains(&channel.id).into();
							value
						})
						.collect::<Vec<_>>(),
				})
			}
			Self::GetChannel { guild, channel } => {
				let channel = state
					.channel(channel)
					.filter(|channel| channel.guild == Some(guild) && listed(state, channel))
					.ok_or(Refusal::Channel)?;
				let mut value = describe(state, channel);
				value["permission_overwrites"] = state
					.permissions
					.channels
					.get(&channel.id)
					.and_then(|known| known.overwrites.as_ref())
					.ok_or(Refusal::Unavailable)?
					.iter()
					.map(|row| {
						json!({
							"id": row.id,
							"type": if row.kind == 0 { "role" } else { "member" },
							"allow": permission_names::list(row.allow),
							"deny": permission_names::list(row.deny),
						})
					})
					.collect();
				if matches!(channel.kind, 15 | 16) {
					value["tag_required"] = state.forum_requires_tag(channel.id).into();
					value["tags"] = state
						.forum_tags(channel.id)
						.iter()
						.map(|tag| {
							json!({
								"id": tag.id,
								"name": tag.name,
								"emoji": tag
									.emoji_id
									.map(|id| id.to_string())
									.or_else(|| tag.emoji_name.clone()),
								"moderators_only": tag.moderated,
								"user_can_apply": state.can_apply_tag(channel.id, tag),
							})
						})
						.collect();
				}
				value
			}
			Self::ListRoles(guild) => {
				let mut roles: Vec<_> = state
					.guild_roles(guild)
					.ok_or(Refusal::Unavailable)?
					.iter()
					.collect();
				roles.sort_by_key(|role| (std::cmp::Reverse(role.position), role.id));
				json!({
					"roles": roles
						.into_iter()
						.map(|role| json!({
							"id": role.id,
							"name": role.name,
							"position": role.position,
							"color": format!("#{:06x}", role.color),
							"permissions": permission_names::list(role.bits),
							"shown_separately": role.hoist,
							"managed_by_integration": role.managed,
							"everyone": role.id == guild,
						}))
						.collect::<Vec<_>>(),
				})
			}
		};
		// Kept state can be stale while the Gateway reconnects; say so rather than fail.
		reply["live"] = (state.demo || state.gateway_connected).into();
		if reply.to_string().len() > MAX_REPLY {
			return Err(Refusal::TooLarge);
		}
		Ok(reply)
	}
}

fn access(agent: &Agent) -> Value {
	let label = |area| match agent.permissions.get(area) {
		Access::Off => "off",
		Access::Ask => "user_approves_each_change",
		Access::Allow => "allowed",
	};
	json!({
		"channels": label(Area::Channels),
		"roles_and_permissions": label(Area::Roles),
		"server_settings": label(Area::Settings),
		"invites": label(Area::Invites),
		"forum_posts": label(Area::Posts),
		"members": label(Area::Members),
		"emoji_and_stickers": label(Area::Expressions),
		"webhooks_and_apps": label(Area::Integrations),
		"create_servers": label(Area::Servers),
		"messages": label(Area::Messages),
		"moderation": label(Area::Moderation),
		"profile_and_server_list": label(Area::Profile),
		"friends": label(Area::Friends),
		"private_conversations": label(Area::Direct),
		"bots": label(Area::Bots),
		"join_leave_delete_servers": label(Area::Memberships),
		"readable_channels": agent.readable.len(),
	})
}

/// Threads are conversations rather than server structure, so the list leaves them out.
fn listed(state: &State, channel: &model::Channel) -> bool {
	!matches!(channel.kind, 10..=12) && state.can_view(channel.id)
}

fn server(state: &State, id: Id) -> Reply {
	let guild = state.guild(id).ok_or(Refusal::Server)?;
	let owner = state.permissions.guilds.get(&id).and_then(|g| g.owner);
	Ok(json!({
		"id": id,
		"name": guild.name,
		"owner_id": owner,
		"user_is_owner": owner.is_some() && owner == state.user.as_ref().map(|user| user.id),
		"user_can_manage_server": state.can_manage_guild(id),
		"default_notifications": match guild.default_message_notifications {
			Some(0) => Some("all_messages"),
			Some(1) => Some("only_mentions"),
			_ => None,
		},
		"visible_channels": state
			.channels
			.iter()
			.filter(|channel| channel.guild == Some(id) && listed(state, channel))
			.count(),
		"roles": state.guild_roles(id).map(<[_]>::len),
	}))
}

fn describe(state: &State, channel: &model::Channel) -> Value {
	let kind = match channel.kind {
		0 => "text",
		2 => "voice",
		4 => "category",
		5 => "announcement",
		13 => "stage",
		14 => "directory",
		15 => "forum",
		16 => "media",
		_ => "unknown",
	};
	let mut value = json!({
		"id": channel.id,
		"name": channel.name,
		"type": kind,
		"category_id": channel.parent_id,
		"position": channel.position,
		"user_can_manage": state.can_manage_channel(channel.id),
	});
	if matches!(channel.kind, 2 | 13) {
		value["user_limit"] = channel.user_limit.into();
		value["bitrate"] = channel.bitrate.into();
	} else if channel.kind != 4 {
		value["slowmode_seconds"] = channel.slowmode.into();
	}
	value
}

/// What decides the tools an agent is offered. The state owner checks every call itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Granted {
	pub permissions: Permissions,
	/// The user lets it read at least one channel.
	pub reads: bool,
}
impl From<&Agent> for Granted {
	fn from(agent: &Agent) -> Self {
		Self {
			permissions: agent.permissions,
			reads: !agent.readable.is_empty(),
		}
	}
}

pub(crate) fn definitions(granted: Granted) -> Value {
	let server = json!({"type": "string", "description": "Server ID from list_servers"});
	let on_server = json!({
		"type": "object",
		"properties": {"server_id": server},
		"required": ["server_id"],
		"additionalProperties": false,
	});
	let tool = |name: &str, title: &str, description: &str, schema: Value| {
		json!({
			"name": name,
			"title": title,
			"description": description,
			"inputSchema": schema,
			"annotations": {"readOnlyHint": true, "openWorldHint": false},
		})
	};
	let mut tools = vec![
		tool(
			"list_servers",
			"List servers",
			"Lists the Discord servers the user shared with you, and the folder pictures are uploaded from.",
			json!({"type": "object", "properties": {}, "additionalProperties": false}),
		),
		tool(
			"get_server",
			"Get server",
			"Describes one shared server, including whether the user may manage it and what you may change.",
			on_server.clone(),
		),
		tool(
			"list_channels",
			"List channels",
			"Lists the categories and channels of a shared server that the user can see. Threads, listed by list_threads, and topics are not included.",
			on_server.clone(),
		),
		tool(
			"get_channel",
			"Get channel",
			"Describes one channel with its permission overwrites, and a forum's tags.",
			json!({
				"type": "object",
				"properties": {
					"server_id": server,
					"channel_id": {"type": "string", "description": "Channel ID from list_channels"},
				},
				"required": ["server_id", "channel_id"],
				"additionalProperties": false,
			}),
		),
		tool(
			"list_roles",
			"List roles",
			"Lists a shared server's roles from highest to lowest with their permissions.",
			on_server,
		),
		tool(
			"get_change",
			"Get change",
			"Waits up to 45 seconds for a change that was still running or awaiting the user's approval, and returns its result.",
			json!({
				"type": "object",
				"properties": {
					"change_id": {"type": "integer", "description": "From the tool that made the change"},
				},
				"required": ["change_id"],
				"additionalProperties": false,
			}),
		),
	];
	tools.extend(changes::definitions(granted.permissions));
	tools.extend(account::definitions(granted.permissions));
	tools.extend(people::definitions(granted.permissions));
	tools.extend(messages::definitions(
		granted.reads,
		granted.permissions.get(Area::Messages) != Access::Off,
		granted.permissions.get(Area::Direct) != Access::Off,
	));
	tools.into()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_agent_reads_only_shared_servers_and_visible_channels() {
		let mut state = test_support::demo_state();
		let shared = state.guilds[0].id;
		let mut agent = Agent {
			id: 1,
			name: "Agent".into(),
			token_hash: [0; 32],
			guilds: Vec::new(),
			permissions: Default::default(),
			readable: Vec::new(),
			people: Vec::new(),
		};
		assert_eq!(
			Read::ListServers.run(&state, &agent, None).unwrap()["servers"],
			json!([])
		);
		assert_eq!(
			Read::ListRoles(shared).run(&state, &agent, None),
			Err(Refusal::Server)
		);
		agent.guilds.push(shared);
		let servers = Read::ListServers.run(&state, &agent, None).unwrap();
		assert_eq!(servers["servers"][0]["id"], shared.to_string());
		assert_eq!(servers["servers"].as_array().unwrap().len(), 1);
		// Sharing one server must not open a channel of another through its ID.
		let foreign = state
			.channels
			.iter()
			.find(|channel| channel.guild != Some(shared))
			.unwrap()
			.id;
		assert_eq!(
			Read::GetChannel {
				guild: shared,
				channel: foreign
			}
			.run(&state, &agent, None),
			Err(Refusal::Channel)
		);
		let listed = |state: &State| {
			Read::ListChannels(shared).run(state, &agent, None).unwrap()["channels"]
				.as_array()
				.unwrap()
				.len()
		};
		assert!(listed(&state) > 0);
		// Losing sight of the server's channels hides them from the agent as well.
		state.permissions.guilds.remove(&shared);
		state.permissions.clear_cache();
		assert_eq!(listed(&state), 0);
	}

	#[test]
	fn ids_are_exact_decimal_strings() {
		let parse = |value| Tool::parse(Some("get_server"), &json!({"server_id": value}));
		assert_eq!(
			parse(json!("1234567890123456789")),
			Ok(Tool::Read(Read::GetServer(Id(1234567890123456789))))
		);
		for bad in [json!(12), json!("+12"), json!("0"), json!(""), json!(null)] {
			assert!(parse(bad).is_err());
		}
	}

	#[test]
	fn changes_parse_strictly_and_never_drop_an_argument() {
		let parse = |name, arguments| Tool::parse(Some(name), &arguments);
		let channel = json!({
			"server_id": "10", "type": "text", "name": "rules", "category_id": "20",
			"permission_overwrites": [
				{"target_id": "10", "target_type": "role", "deny": ["SEND_MESSAGES"]},
			],
		});
		let Ok(Tool::Change { guild, change, .. }) = parse("create_channel", channel.clone())
		else {
			panic!("a complete channel parses");
		};
		let Change::CreateChannel {
			edit, overwrites, ..
		} = *change
		else {
			panic!("create_channel creates a channel");
		};
		assert_eq!(
			(guild, edit.category),
			(Id(10), model::Patch::Value(Id(20)))
		);
		assert_eq!(overwrites[0].deny, model::permissions::SEND_MESSAGES);
		// An edit touches only the permissions it names.
		let Ok(Tool::Change { change, .. }) = parse(
			"edit_role",
			json!({"server_id": "10", "role_id": "5", "grant": ["CONNECT"], "revoke": ["SPEAK"]}),
		) else {
			panic!("a role edit parses");
		};
		let Change::EditRole { edit, .. } = *change else {
			panic!("edit_role edits a role");
		};
		assert_eq!(
			(edit.permissions, edit.permission_mask),
			(Some(1 << 20), 1 << 20 | 1 << 21)
		);
		let with = |key: &str, value| {
			let mut arguments = channel.clone();
			arguments[key] = value;
			parse("create_channel", arguments)
		};
		for (key, value) in [
			("private", json!(true)),
			("name", json!(null)),
			("type", json!("dm")),
			("slowmode_seconds", json!(-1)),
			("category_id", json!(20)),
			(
				"permission_overwrites",
				json!([{"target_id": "10", "target_type": "role", "allow": ["BIT_60"]}]),
			),
			(
				"permission_overwrites",
				json!([{"target_id": "10", "target_type": "role", "alow": []}]),
			),
		] {
			assert!(with(key, value.clone()).is_err(), "{key}: {value}");
		}
		let post = |tags| {
			parse(
				"create_forum_post",
				json!({
					"server_id": "10", "channel_id": "20", "title": "Rules",
					"content": "Be kind.", "tag_ids": tags,
				}),
			)
		};
		assert!(post(json!(["70"])).is_ok());
		assert!(post(json!([70])).is_err());
		assert!(parse("join_voice", json!({"server_id": "10"})).is_err());
		// Two edits at once would show the user only one of them.
		let thread = |fields: Value| {
			let mut arguments = json!({"server_id": "10", "thread_id": "30"});
			for (key, value) in fields.as_object().unwrap() {
				arguments[key] = value.clone();
			}
			parse("edit_thread", arguments)
		};
		assert!(thread(json!({"locked": true})).is_ok());
		assert!(thread(json!({"locked": true, "closed": true})).is_err());
		assert!(thread(json!({})).is_err());
		// An account change must not look like one about a server, nor the reverse.
		let server = json!({"server_id": "10"});
		assert!(parse("get_profile", json!({})).is_ok());
		assert!(parse("get_profile", server.clone()).is_ok());
		assert!(parse("set_status", json!({"server_id": "10", "text": "hi"})).is_err());
		assert!(parse("mark_server_read", json!({})).is_err());
		assert!(parse("mark_server_read", server).is_ok());
		// Only a private conversation does without a server.
		assert!(parse("send_message", json!({"channel_id": "5", "content": "a"})).is_ok());
		assert!(parse("delete_server", json!({})).is_err());
		// Values stay text, whatever the option's type; the command itself decides.
		let run = |options| {
			parse(
				"run_bot_command",
				json!({
					"server_id": "10", "channel_id": "20", "command_id": "30",
					"subcommand": "roles add", "options": options,
				}),
			)
		};
		assert!(run(json!([{"name": "count", "value": "5"}])).is_ok());
		assert!(run(json!([{"name": "count", "value": 5}])).is_err());
		// The system messages named are the ones that stay on; Discord stores those turned off.
		let Ok(Tool::Change { change, file, .. }) = parse(
			"edit_server",
			json!({"server_id": "10", "system_messages": ["boosts"], "icon_file": "a.png"}),
		) else {
			panic!("server settings parse");
		};
		let Change::EditServer(edit) = *change else {
			panic!("edit_server edits the server");
		};
		assert_eq!(edit.system_channel_flags, Some(0b1101));
		assert_eq!(file.as_deref(), Some("a.png"));
		let forum = |tags| {
			parse(
				"edit_forum",
				json!({"server_id": "10", "channel_id": "20", "edit_tags": tags}),
			)
		};
		assert!(forum(json!([{"tag_id": "7", "emoji": "🎮"}])).is_ok());
		assert!(forum(json!([{"tag_id": "7", "emojis": "🎮"}])).is_err());
		assert!(forum(json!([{"emoji": "🎮"}])).is_err());
	}

	#[test]
	fn every_listed_tool_is_callable() {
		let mut permissions = Permissions::ASK;
		for area in Area::ALL {
			permissions.set(area, Access::Ask);
		}
		for tool in definitions(Granted {
			permissions,
			reads: true,
		})
		.as_array()
		.unwrap()
		{
			let name = tool["name"].as_str().unwrap();
			// Every required argument by its schema alone, so a renamed one shows up here.
			let schema = &tool["inputSchema"];
			let mut arguments = serde_json::Map::new();
			for key in schema["required"].as_array().into_iter().flatten() {
				let key = key.as_str().unwrap();
				let field = &schema["properties"][key];
				let value = match field["type"].as_str() {
					_ if field["enum"].is_array() => field["enum"][0].clone(),
					Some("boolean") => json!(true),
					Some("integer") => json!(1),
					Some("array") => json!([]),
					_ => json!("10"),
				};
				arguments.insert(key.into(), value);
			}
			if name == "edit_thread" {
				arguments.insert("locked".into(), json!(true));
			}
			let parsed = Tool::parse(Some(name), &arguments.into());
			assert_eq!(parsed.map(|tool| tool.name()), Ok(name));
			assert!(name.len() <= 32, "{name} would not fit the activity log");
		}
	}

	#[test]
	fn areas_the_user_left_off_are_not_offered() {
		let named = |granted| -> Vec<String> {
			let tools = definitions(granted);
			let tools = tools.as_array().unwrap().iter();
			tools
				.map(|tool| tool["name"].as_str().unwrap().to_owned())
				.collect()
		};
		let names = |permissions| {
			named(Granted {
				permissions,
				reads: false,
			})
		};
		let offered = |permissions: Permissions, name: &str| {
			names(permissions).iter().any(|offered| offered == name)
		};
		let mut permissions = Permissions::default();
		assert_eq!(names(permissions).len(), 6);
		permissions.set(Area::Members, Access::Ask);
		assert!(offered(permissions, "list_members"));
		// Giving a role is about both, so either one being off hides it.
		assert!(!offered(permissions, "give_role"));
		permissions.set(Area::Roles, Access::Allow);
		assert!(offered(permissions, "give_role"));
		assert!(!offered(permissions, "create_server"));
		// Writing messages does not let an agent read them, nor the other way round.
		permissions.set(Area::Messages, Access::Allow);
		assert!(offered(permissions, "send_message"));
		assert!(!offered(permissions, "list_messages"));
		let reader = named(Granted {
			reads: true,
			..Default::default()
		});
		assert!(reader.iter().any(|name| name == "list_messages"));
		assert!(reader.iter().all(|name| name != "send_message"));
	}
}

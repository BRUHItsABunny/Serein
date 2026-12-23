//! Read-only tools over the state Serein already holds; none of them sends a Discord request.
use client_core::State;
use model::{
	Id,
	agent_access::{Agent, Outcome},
};
use serde_json::{Value, json};

const MAX_REPLY: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
	ListServers,
	GetServer(Id),
	ListChannels(Id),
	GetChannel { guild: Id, channel: Id },
	ListRoles(Id),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
	/// Not shared with this agent, or not joined: an agent cannot tell which.
	Server,
	Channel,
	Unavailable,
	TooLarge,
	Stopped,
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
		}
	}
	pub fn outcome(self) -> Outcome {
		match self {
			Self::Server | Self::Channel => Outcome::Denied,
			_ => Outcome::Failed,
		}
	}
}

pub type Reply = Result<Value, Refusal>;

impl Tool {
	pub(crate) fn parse(name: Option<&str>, arguments: &Value) -> Result<Self, &'static str> {
		// Snowflakes exceed what JSON numbers keep exactly, so only strings are accepted.
		let id = |key: &str, reason| {
			arguments[key]
				.as_str()
				.filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
				.and_then(|text| text.parse().ok())
				.filter(|id| *id != 0)
				.map(Id)
				.ok_or(reason)
		};
		let server = || id("server_id", "server_id must be a decimal string");
		match name {
			Some("list_servers") => Ok(Self::ListServers),
			Some("get_server") => server().map(Self::GetServer),
			Some("list_channels") => server().map(Self::ListChannels),
			Some("list_roles") => server().map(Self::ListRoles),
			Some("get_channel") => Ok(Self::GetChannel {
				guild: server()?,
				channel: id("channel_id", "channel_id must be a decimal string")?,
			}),
			_ => Err("Unknown tool"),
		}
	}
	pub fn name(self) -> &'static str {
		match self {
			Self::ListServers => "list_servers",
			Self::GetServer(_) => "get_server",
			Self::ListChannels(_) => "list_channels",
			Self::GetChannel { .. } => "get_channel",
			Self::ListRoles(_) => "list_roles",
		}
	}
	pub fn guild(self) -> Option<Id> {
		match self {
			Self::ListServers => None,
			Self::GetServer(guild)
			| Self::ListChannels(guild)
			| Self::GetChannel { guild, .. }
			| Self::ListRoles(guild) => Some(guild),
		}
	}
	/// Answers from `state` as far as `agent`'s rules allow.
	pub fn run(self, state: &State, agent: &Agent) -> Reply {
		if let Some(guild) = self.guild()
			&& (!agent.guilds.contains(&guild) || state.guild(guild).is_none())
		{
			return Err(Refusal::Server);
		}
		let mut reply = match self {
			Self::ListServers => json!({
				"servers": state
					.guilds
					.iter()
					.filter(|guild| agent.guilds.contains(&guild.id))
					.map(|guild| json!({"id": guild.id, "name": guild.name}))
					.collect::<Vec<_>>(),
			}),
			Self::GetServer(guild) => server(state, guild)?,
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
						.map(|channel| describe(state, channel))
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
							"allow": row.allow.to_string(),
							"deny": row.deny.to_string(),
						})
					})
					.collect();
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
							"permissions": role.bits.to_string(),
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

pub(crate) fn definitions() -> Value {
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
	json!([
		tool(
			"list_servers",
			"List servers",
			"Lists the Discord servers the user shared with you.",
			json!({"type": "object", "properties": {}, "additionalProperties": false}),
		),
		tool(
			"get_server",
			"Get server",
			"Describes one shared server, including whether the user may manage it.",
			on_server.clone(),
		),
		tool(
			"list_channels",
			"List channels",
			"Lists the categories and channels of a shared server that the user can see. Threads and topics are not included.",
			on_server.clone(),
		),
		tool(
			"get_channel",
			"Get channel",
			"Describes one channel with its permission overwrites. allow and deny are decimal Discord permission bit fields.",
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
			"Lists a shared server's roles from highest to lowest. permissions is a decimal Discord permission bit field.",
			on_server,
		),
	])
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
		};
		assert_eq!(
			Tool::ListServers.run(&state, &agent).unwrap()["servers"],
			json!([])
		);
		assert_eq!(
			Tool::ListRoles(shared).run(&state, &agent),
			Err(Refusal::Server)
		);
		agent.guilds.push(shared);
		let servers = Tool::ListServers.run(&state, &agent).unwrap();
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
			Tool::GetChannel {
				guild: shared,
				channel: foreign
			}
			.run(&state, &agent),
			Err(Refusal::Channel)
		);
		let listed = |state: &State| {
			Tool::ListChannels(shared).run(state, &agent).unwrap()["channels"]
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
			Ok(Tool::GetServer(Id(1234567890123456789)))
		);
		for bad in [json!(12), json!("+12"), json!("0"), json!(""), json!(null)] {
			assert!(parse(bad).is_err());
		}
	}
}

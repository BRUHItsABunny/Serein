//! Synthetic answers to agent changes; this module never reaches a network adapter.
use client_core::{
	Event, State,
	agent_changes::{self, Change, ChannelEdit, Outcome},
	auth::Failure,
};
use model::{Channel, Id, Patch, permissions::Overwrite, server_roles};

pub fn execute(state: &State, guild: Id, request: u64, change: Change, next_id: &mut u64) -> Event {
	Event::AgentChange(agent_changes::Event {
		guild,
		request,
		result: outcome(state, guild, change, next_id).ok_or(Failure::Forbidden),
	})
}

fn outcome(state: &State, guild: Id, change: Change, next_id: &mut u64) -> Option<Outcome> {
	let rows = |channel: Id| -> Vec<Overwrite> {
		state
			.permissions
			.channels
			.get(&channel)
			.and_then(|known| known.overwrites.clone())
			.unwrap_or_default()
	};
	let mut id = || {
		*next_id += 1;
		Id(*next_id)
	};
	Some(match change {
		Change::CreateChannel {
			kind,
			edit,
			overwrites,
		} => {
			// Any channel will do as a template; every field that matters is replaced.
			let mut channel = state
				.channels
				.iter()
				.find(|c| c.guild == Some(guild))?
				.clone();
			channel.id = id();
			channel.kind = kind.wire_kind();
			channel.parent_id = None;
			channel.position = i32::try_from(state.channels.len()).ok()?;
			channel.icon = None;
			channel.last_message = None;
			channel.message_count = None;
			channel.user_limit = None;
			channel.bitrate = None;
			channel.slowmode = 0;
			channel.tags = None;
			apply(&edit, &mut channel);
			let mut inherited = channel.parent_id.map(rows).unwrap_or_default();
			inherited.retain(|row| !overwrites.iter().any(|new| new.id == row.id));
			inherited.extend(overwrites);
			Outcome::Channel {
				channel: Box::new(channel),
				overwrites: Some(inherited),
			}
		}
		Change::EditChannel { channel, edit } => {
			let mut channel = state.channel(channel)?.clone();
			apply(&edit, &mut channel);
			Outcome::Channel {
				overwrites: Some(rows(channel.id)),
				channel: Box::new(channel),
			}
		}
		Change::DeleteChannel(channel) => Outcome::ChannelDeleted(channel),
		Change::SetOverwrite { channel, row } => {
			let mut rows = rows(channel);
			rows.retain(|old| old.id != row.id);
			rows.push(row);
			Outcome::Channel {
				channel: Box::new(state.channel(channel)?.clone()),
				overwrites: Some(rows),
			}
		}
		Change::ClearOverwrite { channel, target } => {
			let mut rows = rows(channel);
			rows.retain(|old| old.id != target);
			Outcome::Channel {
				channel: Box::new(state.channel(channel)?.clone()),
				overwrites: Some(rows),
			}
		}
		Change::CreateRole(_)
		| Change::EditRole { .. }
		| Change::MoveRole { .. }
		| Change::DeleteRole(_) => {
			let mut items: Vec<_> = state
				.guild_roles(guild)?
				.iter()
				.map(|role| server_roles::Role {
					id: role.id,
					name: role.name.clone(),
					colors: role.colors(),
					permissions: role.bits,
					position: role.position,
					hoist: role.hoist,
					managed: role.managed,
					..Default::default()
				})
				.collect();
			let mut selected = None;
			match change {
				Change::CreateRole(edit) => {
					for role in items.iter_mut().filter(|role| role.position >= 1) {
						role.position += 1;
					}
					let mut role = server_roles::Role {
						id: id(),
						position: 1,
						..Default::default()
					};
					edit.apply(&mut role);
					role.permissions = edit.permissions.unwrap_or_default();
					selected = Some(role.id);
					items.push(role);
				}
				Change::EditRole { role, edit } => {
					edit.apply(items.iter_mut().find(|item| item.id == role)?);
					selected = Some(role);
				}
				Change::MoveRole { role, position } => {
					items.iter_mut().find(|item| item.id == role)?.position = position;
					selected = Some(role);
				}
				Change::DeleteRole(role) => items.retain(|item| item.id != role),
				_ => return None,
			}
			Outcome::Roles {
				catalog: server_roles::Catalog {
					guild,
					items,
					features: Vec::new(),
				},
				selected,
			}
		}
		Change::EditServer(_) | Change::LoadServer => {
			let edit = match change {
				Change::EditServer(edit) => Some(edit),
				_ => None,
			};
			match super::server_settings_demo::execute(state, guild, 0, edit) {
				Event::ServerSettings(event) => Outcome::Server(event.result.ok()?),
				_ => return None,
			}
		}
		Change::CreateInvite { .. } => Outcome::InviteCreated(format!("demo-{}", id())),
		Change::RevokeInvite(code) => Outcome::Invites(super::server_settings_demo::invites(
			state,
			guild,
			model::server_invites::Action::Revoke { code },
		)),
		Change::CreatePost {
			channel,
			title,
			tags,
			..
		} => {
			let mut post = state.channel(channel)?.clone();
			post.id = id();
			post.kind = 11;
			post.parent_id = Some(channel);
			post.name = title;
			post.last_message = None;
			post.message_count = Some(0);
			post.tags = (!tags.is_empty()).then(|| {
				Box::new(model::forum::Tags {
					applied: tags,
					..Default::default()
				})
			});
			Outcome::Post(Box::new(post))
		}
		Change::LoadInvites => Outcome::Invites(super::server_settings_demo::invites(
			state,
			guild,
			model::server_invites::Action::Load,
		)),
	})
}

fn apply(edit: &ChannelEdit, channel: &mut Channel) {
	if let Some(name) = &edit.name {
		channel.name.clone_from(name);
	}
	if let Some(seconds) = edit.slowmode.and_then(|seconds| seconds.try_into().ok()) {
		channel.slowmode = seconds;
	}
	if let Some(limit) = edit.user_limit {
		channel.user_limit = limit.try_into().ok().filter(|limit| *limit != 0);
	}
	match edit.category {
		Patch::Value(id) => channel.parent_id = Some(id),
		Patch::Null => channel.parent_id = None,
		Patch::Absent => {}
	}
	if let Some(position) = edit.position {
		channel.position = position;
	}
}

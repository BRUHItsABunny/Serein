//! Synthetic answers to agent changes; this module never reaches a network adapter.
use client_core::{
	Event, State,
	agent_account::{self, Action as Account},
	agent_changes::{self, Change, ChannelEdit, Outcome},
	agent_messages::{Action as Messages, Answer, ThreadEdit},
	auth::Failure,
	channel_actions::ForumEdit,
	user_actions::Action as Person,
};
use model::{Channel, Id, Patch, permissions::Overwrite, server_roles};

pub fn execute(
	state: &mut State,
	guild: Id,
	request: u64,
	change: Change,
	next_id: &mut u64,
) -> Event {
	if let Change::CreateServer { name, .. } = change {
		*next_id += 1;
		let id = Id(*next_id);
		join(state, id, name);
		return Event::AgentChange(agent_changes::Event {
			guild,
			request,
			result: Ok(Outcome::ServerCreated(id)),
		});
	}
	Event::AgentChange(agent_changes::Event {
		guild,
		request,
		result: outcome(state, guild, change, next_id).ok_or(Failure::Forbidden),
	})
}

/// What the Gateway would say about the new server, with the user as its owner.
fn join(state: &mut State, id: Id, name: String) {
	let everyone = model::permissions::Role {
		id,
		bits: model::permissions::VIEW_CHANNEL | model::permissions::SEND_MESSAGES,
		name: "@everyone".into(),
		color: 0,
		secondary_color: None,
		tertiary_color: None,
		position: 0,
		hoist: false,
		managed: false,
	};
	let owner = state.user.as_ref().map(|user| user.id);
	for event in [
		Event::GuildJoined(model::Guild {
			banner: None,
			default_message_notifications: None,
			stickers: None,
			id,
			name,
			icon: None,
			emojis: None,
			premium_tier: None,
			premium_subscription_count: None,
			premium_progress_bar_enabled: None,
		}),
		Event::Permissions(client_core::permissions::Event::Guild(
			model::permissions::Guild {
				id,
				owner,
				roles: Some(vec![everyone]),
				member: Some(model::permissions::Member {
					roles: Vec::new(),
					timeout_until: None,
				}),
			},
		)),
	] {
		let generation = state.generation;
		state.apply(client_core::Envelope { generation, event });
	}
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
		Change::EditForum { channel, edit } => {
			let mut channel = state.channel(channel)?.clone();
			let mut tags = channel.tags.take().unwrap_or_default();
			let mut forum = ForumEdit {
				tags: tags.available,
				require_tag: tags.required,
				reaction: tags.reaction,
				layout: tags.layout,
				sort: tags.sort,
				match_all: tags.match_all,
				..Default::default()
			};
			edit.apply(&mut forum).ok()?;
			for tag in forum.tags.iter_mut().filter(|tag| tag.id.0 == 0) {
				tag.id = id();
			}
			tags.available = forum.tags;
			tags.required = forum.require_tag;
			tags.reaction = forum.reaction;
			tags.layout = forum.layout;
			tags.sort = forum.sort;
			tags.match_all = forum.match_all;
			channel.tags = Some(tags);
			Outcome::Channel {
				overwrites: Some(rows(channel.id)),
				channel: Box::new(channel),
			}
		}
		Change::DuplicateChannel { channel, name } => {
			let rows = rows(channel);
			let mut copy = state.channel(channel)?.clone();
			copy.id = id();
			copy.name = name;
			copy.last_message = None;
			Outcome::Channel {
				channel: Box::new(copy),
				overwrites: Some(rows),
			}
		}
		Change::Admin(action) => {
			match super::server_settings_demo::execute_admin(state, guild, 0, *action) {
				Event::ServerAdmin(event) => Outcome::Admin(Box::new(event.result.ok()?)),
				_ => return None,
			}
		}
		Change::Account(action) => {
			let answer = account(state, guild, &action, id())?;
			Outcome::Account { action, answer }
		}
		Change::Messages(action) => {
			let answer = message(state, guild, &action, id())?;
			Outcome::Messages { action, answer }
		}
		// Answered before this, since it changes the state.
		Change::CreateServer { .. } => return None,
		Change::LoadInvites => Outcome::Invites(super::server_settings_demo::invites(
			state,
			guild,
			model::server_invites::Action::Load,
		)),
	})
}

fn account(state: &State, guild: Id, action: &Account, id: Id) -> Option<agent_account::Answer> {
	use agent_account::Answer;
	Some(match action {
		Account::LoadProfile { .. }
		| Account::EditProfile { .. }
		| Account::EditServerProfile { .. } => {
			let mut profile = ui::synthetic_own_profile(state.user.as_ref()?);
			let (bio, pronouns) = match action {
				Account::EditProfile { edit, .. } => {
					if let Some(name) = &edit.global_name {
						profile.global_name.clone_from(name);
					}
					(edit.bio.clone(), edit.pronouns.clone())
				}
				Account::EditServerProfile { edit, .. } => {
					profile.guild = Some(model::GuildProfile {
						guild,
						roles: Vec::new(),
						nick: edit.nick.clone().flatten(),
						avatar: None,
						banner: None,
						bio: edit.bio.clone().unwrap_or_default(),
						pronouns: edit.pronouns.clone().unwrap_or_default(),
						joined_at: None,
					});
					(None, None)
				}
				_ => (None, None),
			};
			profile.bio = bio.unwrap_or(profile.bio);
			profile.pronouns = pronouns.unwrap_or(profile.pronouns);
			Answer::Profile(Box::new(profile))
		}
		Account::ArrangeServers { base, folders } => {
			Answer::Folders(model::guild_folders::Settings {
				folders: folders.clone(),
				version: base.version,
			})
		}
		Account::ChannelNotifications { level, .. } => Answer::Channel {
			muted: None,
			level: Some(*level),
			mute_until: None,
		},
		Account::MuteChannel { mute, .. } => Answer::Channel {
			muted: Some(*mute != client_core::channel_actions::Mute::Unmute),
			level: None,
			mute_until: None,
		},
		Account::Person(Person::LoadNote(_)) => Answer::Note("Synthetic note".into()),
		Account::Person(Person::OpenDm(user)) => {
			let known = state
				.channels
				.iter()
				.find(|channel| state.agent_correspondent(channel.id) == Some(*user));
			Answer::Conversation(Box::new(match known {
				Some(channel) => channel.clone(),
				None => conversation(state, id, 1, &[*user])?,
			}))
		}
		Account::Person(Person::CreateGroup { recipients }) => {
			Answer::Conversation(Box::new(conversation(state, id, 3, recipients)?))
		}
		Account::LoadInvite(code) => Answer::Invite(Box::new(model::InvitePreview {
			guild: Some(id),
			channel: None,
			embed: model::Embed {
				title: Some(format!("Synthetic {code}")),
				..Default::default()
			},
			about: None,
			guild_icon: None,
			voice_channel: None,
		})),
		Account::JoinServer(_) => Answer::Joined(model::JoinedTarget::Guild(id)),
		Account::LoadCommands { .. } => Answer::Commands(vec![command()].into()),
		_ => Answer::Done,
	})
}

fn conversation(state: &State, id: Id, kind: u8, people: &[Id]) -> Option<Channel> {
	let mut channel = state.channels.iter().find(|c| c.guild.is_none())?.clone();
	channel.id = id;
	channel.kind = kind;
	channel.last_message = None;
	channel.recipients = people
		.iter()
		.map(|user| state.friend(*user).cloned())
		.collect::<Option<_>>()?;
	channel.name = String::new();
	Some(channel)
}

fn command() -> model::application_commands::Command {
	use model::application_commands::{Command, CommandOption};
	Command {
		id: Id(70),
		version: Id(71),
		application_id: Id(72),
		guild_id: None,
		kind: 1,
		name: "remind".into(),
		description: "Sets a reminder".into(),
		options: vec![CommandOption {
			kind: 3,
			name: "about".into(),
			description: "What to remind you of".into(),
			required: true,
			..Default::default()
		}],
		contexts: None,
		integration_types: None,
		raw: String::new(),
		application_name: "Reminder".into(),
		application_icon: None,
		default_member_permissions: None,
		permissions: Default::default(),
		application_permissions: Default::default(),
	}
}

/// Conversations are read from the demo's own timeline, newest first.
fn message(state: &State, guild: Id, action: &Messages, id: Id) -> Option<Answer> {
	let channel = action.channel();
	let written = |content: &str| {
		let mut message = state.timeline.iter().next()?.clone();
		message.id = id;
		message.channel = channel;
		message.author = state.user.clone()?;
		message.content = content.to_owned();
		message.kind = 0;
		message.reply_to = None;
		message.attachments = Vec::new();
		message.embeds = Vec::new();
		message.reactions = None;
		message.poll = None;
		Some(message)
	};
	let thread = |parent, name: &str, id| {
		let mut thread = state.channel(parent)?.clone();
		thread.id = id;
		thread.kind = 11;
		thread.parent_id = Some(parent);
		thread.name = name.to_owned();
		thread.message_count = Some(1);
		thread.tags = None;
		Some(thread)
	};
	Some(match action {
		Messages::Read { .. } => Answer::Messages {
			messages: state
				.timeline
				.iter()
				.filter(|message| message.channel == channel)
				.cloned()
				.collect::<Vec<_>>()
				.into_iter()
				.rev()
				.take(50)
				.collect(),
			more: false,
		},
		Messages::Search { .. } | Messages::Pins { .. } => {
			let page = model::SearchPage {
				hits: Vec::new(),
				total: 0,
				partial: false,
				pin_cursor: None,
			};
			if matches!(action, Messages::Pins { .. }) {
				Answer::Pins(page)
			} else {
				Answer::Found(page)
			}
		}
		Messages::Threads { archived, .. } => Answer::Threads {
			threads: state
				.channels
				.iter()
				.filter(|thread| {
					!archived && thread.guild == Some(guild) && thread.parent_id == Some(channel)
				})
				.filter(|thread| matches!(thread.kind, 10 | 11))
				.cloned()
				.collect(),
			next: None,
		},
		Messages::Send { content, .. } => Answer::Message(Box::new(written(content)?)),
		Messages::Poll { poll, .. } => Answer::Message(Box::new(written(&poll.question)?)),
		Messages::Edit {
			message, content, ..
		} => {
			let mut edited = written(content)?;
			edited.id = *message;
			Answer::Message(Box::new(edited))
		}
		Messages::StartThread { name, .. } => Answer::Thread(Box::new(thread(channel, name, id)?)),
		Messages::EditThread { thread: id, edit } => {
			let known = state.agent_known_thread(*id);
			let parent = known
				.map(|known| known.parent)
				.or_else(|| state.channel(*id)?.parent_id)?;
			let name = match edit {
				ThreadEdit::Rename(name) => name.clone(),
				_ => known.map_or_else(String::new, |known| known.name.clone()),
			};
			Answer::Thread(Box::new(thread(parent, &name, *id)?))
		}
		Messages::Delete { .. }
		| Messages::React { .. }
		| Messages::Pin { .. }
		| Messages::DeleteThread(_) => Answer::Done,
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

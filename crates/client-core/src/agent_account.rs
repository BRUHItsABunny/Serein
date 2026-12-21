//! What paired agents do for the account itself rather than inside one server: the user's
//! profile, status, server list and notifications, friends, private conversations, bot commands
//! and memberships.
use crate::{
	State,
	agent_changes::{Change, plain},
	agent_messages::person,
	channel_actions::{Action as ChannelAction, Mute},
	group_actions::Action as GroupAction,
	server_actions::NotificationOptions,
	user_actions::{Action as Person, MAX_GROUP_RECIPIENTS, valid_personal_text, valid_username},
};
use model::{
	Id, InvitePreview, JoinedTarget, Patch, PresenceStatus, ProfileEdit, ServerProfileEdit,
	UserProfile,
	agent_access::Area,
	application_commands::{Command as BotCommand, Invocation},
	guild_folders::{Folder, Settings},
	permissions as p,
};
use std::sync::Arc;

/// Invites agents looked up lately, so the user can be told where one leads.
const MAX_INVITES: usize = 32;
/// A custom status can clear itself after at most a week.
const MAX_STATUS_MINUTES: u32 = 7 * 24 * 60;

#[derive(Clone, PartialEq)]
pub enum Action {
	/// The user's profile, or the one for a server.
	/// `user` is filled in here and below from the signed-in account.
	LoadProfile {
		user: Id,
	},
	EditProfile {
		user: Id,
		edit: Box<ProfileEdit>,
	},
	EditServerProfile {
		user: Id,
		edit: Box<ServerProfileEdit>,
	},
	/// Serein's own connection carries it, so nothing is requested from Discord.
	SetStatus {
		presence: Option<PresenceStatus>,
		text: Option<String>,
		clear_after_minutes: Option<u32>,
	},
	/// The whole server list in its new order. `base` is filled in from what Serein knows.
	ArrangeServers {
		base: Settings,
		folders: Vec<Folder>,
	},
	ServerNotifications(NotificationOptions),
	ChannelNotifications {
		channel: Id,
		level: u8,
	},
	MuteChannel {
		channel: Id,
		mute: Mute,
	},
	MarkRead,
	/// The app's own friend and conversation actions.
	Person(Person),
	Group {
		channel: Id,
		edit: GroupEdit,
	},
	LoadInvite(String),
	JoinServer(String),
	LeaveServer,
	DeleteServer,
	LoadCommands {
		channel: Id,
		query: String,
	},
	RunCommand {
		channel: Id,
		command: Id,
		/// Subcommand group and subcommand, where the command has them.
		path: Vec<String>,
		values: Vec<(String, String)>,
		/// Filled in from the command as last listed.
		invocation: Option<Box<Invocation>>,
	},
	PressButton {
		channel: Id,
		message: Id,
		button: String,
		/// The app and the message's flags, filled in from the message as last read.
		target: Option<(Id, u64)>,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupEdit {
	Rename(String),
	Add(Id),
	Remove(Id),
	Leave,
}
impl GroupEdit {
	pub fn action(&self, channel: Id) -> GroupAction {
		match self {
			Self::Rename(name) => GroupAction::Edit {
				channel,
				name: Some(name.trim().to_owned()),
				icon: Patch::Absent,
			},
			Self::Add(user) => GroupAction::AddRecipient {
				channel,
				user: *user,
			},
			Self::Remove(user) => GroupAction::RemoveRecipient {
				channel,
				user: *user,
			},
			Self::Leave => GroupAction::Leave(channel),
		}
	}
}
impl std::fmt::Debug for Action {
	/// Leaves out what the user or other people wrote.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Account")
			.field(&std::mem::discriminant(self))
			.finish()
	}
}
impl Action {
	pub fn write(&self) -> bool {
		!matches!(
			self,
			Self::LoadProfile { .. }
				| Self::Person(Person::LoadNote(_))
				| Self::LoadInvite(_)
				| Self::LoadCommands { .. }
		)
	}
	pub fn areas(&self) -> &'static [Area] {
		match self {
			Self::Person(
				Person::OpenDm(_)
				| Person::CreateGroup { .. }
				| Person::CloseDm(_)
				| Person::Mute { .. },
			)
			| Self::Group { .. } => &[Area::Direct],
			Self::Person(_) => &[Area::Friends],
			Self::LoadInvite(_) | Self::JoinServer(_) | Self::LeaveServer | Self::DeleteServer => {
				&[Area::Memberships]
			}
			Self::LoadCommands { .. } | Self::RunCommand { .. } | Self::PressButton { .. } => {
				&[Area::Bots]
			}
			_ => &[Area::Profile],
		}
	}
	/// Whether it takes a server (`true`), belongs to the whole account, or can do either.
	pub fn on_server(&self) -> Option<bool> {
		match self {
			Self::LoadProfile { .. } => None,
			Self::EditProfile { .. }
			| Self::SetStatus { .. }
			| Self::ArrangeServers { .. }
			| Self::Person(_)
			| Self::Group { .. }
			| Self::LoadInvite(_)
			| Self::JoinServer(_) => Some(false),
			_ => Some(true),
		}
	}
	/// The notification action the app's own channel menu would send.
	pub fn channel_action(&self) -> Option<(Id, ChannelAction)> {
		match self {
			Self::ChannelNotifications { channel, level } => {
				Some((*channel, ChannelAction::Notifications(*level)))
			}
			Self::MuteChannel { channel, mute } => Some((*channel, ChannelAction::Mute(*mute))),
			_ => None,
		}
	}
}

pub enum Answer {
	Profile(Box<UserProfile>),
	Folders(Settings),
	Channel {
		muted: Option<bool>,
		level: Option<u8>,
		mute_until: Option<i64>,
	},
	Note(String),
	/// The conversation that was opened or created.
	Conversation(Box<model::Channel>),
	Invite(Box<InvitePreview>),
	Joined(JoinedTarget),
	Commands(Arc<Vec<BotCommand>>),
	Done,
}
impl Answer {
	pub fn bytes(&self) -> usize {
		match self {
			Self::Profile(profile) => profile.bytes(),
			Self::Folders(settings) => settings.heap_bytes(),
			Self::Note(text) => text.capacity(),
			Self::Conversation(channel) => channel.bytes(),
			Self::Invite(preview) => preview.bytes(),
			Self::Commands(commands) => model::application_commands::catalog_bytes(commands),
			_ => 0,
		}
	}
}

/// What agents looked up for the account, until the connection drops.
#[derive(Default)]
pub struct Seen {
	/// Code, server name and server of each invite; the oldest give way.
	invites: Vec<(String, String, Option<Id>)>,
	/// Every command of the server whose commands were listed last.
	commands: Option<(Id, Arc<Vec<BotCommand>>)>,
}

const NO_CONVERSATION: &str =
	"No such conversation. Use list_conversations, or open_conversation to start one.";
const NO_PERSON: &str = "Serein does not know this user. Use a username with add_friend, or list_friends or list_members first.";
const NO_COMMAND: &str = "No such command. Call list_bot_commands for this server first.";
const OUT_OF_RANGE: &str = "A value is out of range; see the tool's description.";
const HIDDEN: &str = "A value has hidden characters.";
const DENIED: &str = "The user's own Discord permissions do not allow this.";
const NOTHING: &str = "Nothing to change.";

impl State {
	pub(crate) fn check_agent_account(
		&self,
		guild: Id,
		action: &Action,
	) -> Result<(), &'static str> {
		let shown = |texts: &[Option<&str>]| {
			texts
				.iter()
				.flatten()
				.all(|text| plain(text))
				.then_some(())
				.ok_or(HIDDEN)
		};
		let nullable = |text: &'_ Option<Option<String>>| text.clone().flatten();
		if let Some((channel, change)) = action.channel_action() {
			if self
				.channel(channel)
				.is_none_or(|known| known.guild != Some(guild) || !self.can_view(channel))
			{
				return Err("No such channel in this server, or the user cannot see it.");
			}
			return change.valid().then_some(()).ok_or(OUT_OF_RANGE);
		}
		match action {
			Action::LoadProfile { .. } => Ok(()),
			Action::EditProfile { edit, .. } => {
				if **edit == ProfileEdit::default() {
					return Err(NOTHING);
				}
				if !edit.valid() {
					return Err(OUT_OF_RANGE);
				}
				shown(&[
					nullable(&edit.global_name).as_deref(),
					edit.bio.as_deref(),
					edit.pronouns.as_deref(),
				])
			}
			Action::EditServerProfile { edit, .. } => {
				if **edit == ServerProfileEdit::default() {
					return Err(NOTHING);
				}
				if !edit.valid() {
					return Err(OUT_OF_RANGE);
				}
				if edit.nick.is_some() && !self.guild_permission(guild, p::CHANGE_NICKNAME) {
					return Err(DENIED);
				}
				shown(&[
					nullable(&edit.nick).as_deref(),
					edit.bio.as_deref(),
					edit.pronouns.as_deref(),
				])
			}
			Action::SetStatus {
				presence,
				text,
				clear_after_minutes,
			} => {
				if presence.is_none() && text.is_none() {
					return Err(NOTHING);
				}
				let own = model::OwnPresence {
					custom_status: text.clone().unwrap_or_default(),
					..Default::default()
				};
				if !own.valid()
					|| clear_after_minutes.is_some_and(|minutes| {
						own.custom_status.is_empty() || !(1..=MAX_STATUS_MINUTES).contains(&minutes)
					}) {
					return Err(
						"text must be at most 128 characters on one line, and clear_after_minutes needs it.",
					);
				}
				shown(&[text.as_deref()])
			}
			Action::ArrangeServers { folders, .. } => {
				if self.guild_folders.is_none() || self.folders_pending {
					return Err("Serein has not loaded the server list yet. Try again shortly.");
				}
				let settings = Settings {
					folders: folders.clone(),
					version: 0,
				};
				if !settings.valid() || folders.len() > model::agent_access::MAX_GUILDS {
					return Err(
						"Name each server once, and give folders up to 100 characters of name.",
					);
				}
				let named: Vec<Id> = folders
					.iter()
					.flat_map(|folder| folder.guild_ids.iter().copied())
					.collect();
				if named.len() != self.guilds.len()
					|| !self.guilds.iter().all(|guild| named.contains(&guild.id))
				{
					return Err(
						"Every server from list_server_folders has to appear exactly once.",
					);
				}
				if folders
					.iter()
					.filter_map(|folder| folder.name.as_deref())
					.all(plain)
				{
					Ok(())
				} else {
					Err(HIDDEN)
				}
			}
			Action::ServerNotifications(options) => {
				options.valid().then_some(()).ok_or(OUT_OF_RANGE)
			}
			Action::Person(action) => self.check_agent_person(action),
			Action::Group { channel, edit } => {
				if !self.is_group_dm(*channel) {
					return Err(NO_CONVERSATION);
				}
				let member = |id: Id| {
					self.channel(*channel)
						.is_some_and(|group| group.recipients.iter().any(|user| user.id == id))
				};
				match edit {
					GroupEdit::Rename(name) => {
						if !edit.action(*channel).valid() || !plain(name) {
							return Err("name must be 1 to 100 characters on one line.");
						}
						Ok(())
					}
					GroupEdit::Add(user) => {
						(self.group_dm_slots(*channel).is_some_and(|slots| slots > 0)
							&& self.group_recipient_eligible(*channel, *user))
						.then_some(())
						.ok_or("Only the user's friends can be added, up to 10 people in all.")
					}
					GroupEdit::Remove(user) => {
						if !member(*user) || self.user.as_ref().is_none_or(|own| own.id == *user) {
							return Err("This user is not in the group.");
						}
						Ok(())
					}
					GroupEdit::Leave => self.leave_group_reason(*channel).map_or(Ok(()), Err),
				}
			}
			Action::LoadInvite(code) => model::server_invites::valid_code(code)
				.then_some(())
				.ok_or("Not an invite code."),
			Action::JoinServer(code) => {
				let (_, target) = self
					.agent_seen_invite(code)
					.ok_or("Call get_invite for this invite first.")?;
				if target.is_some_and(|guild| self.guild(guild).is_some()) {
					return Err("The user is already in this server.");
				}
				Ok(())
			}
			Action::LeaveServer => self.leave_server_reason(guild).map_or(Ok(()), Err),
			Action::DeleteServer => self.delete_server_reason(guild).map_or(Ok(()), Err),
			Action::LoadCommands { channel, query } => {
				if query.chars().count() > 100 {
					return Err(OUT_OF_RANGE);
				}
				self.agent_bot_channel(guild, *channel)
			}
			Action::RunCommand {
				channel,
				command,
				path,
				values,
				..
			} => {
				self.agent_bot_channel(guild, *channel)?;
				let command = self.agent_command(guild, *command).ok_or(NO_COMMAND)?;
				if !self.command_permitted(*channel, command) {
					return Err(DENIED);
				}
				if !values.iter().all(|(_, value)| plain(value)) {
					return Err(HIDDEN);
				}
				command.invocation(path, values)?;
				for option in command.options_at(path)?.iter().filter(|o| o.kind == 7) {
					let given = values.iter().find(|(name, _)| *name == option.name);
					if given.is_some_and(|(_, value)| {
						value.parse().map_or(true, |id| {
							self.channel(Id(id))
								.is_none_or(|known| known.guild != Some(guild))
								|| !self.can_view(Id(id))
						})
					}) {
						return Err("An option names a channel the user cannot see.");
					}
				}
				Ok(())
			}
			Action::PressButton {
				channel,
				message,
				button,
				..
			} => {
				if self
					.agent_home(guild, *channel)
					.is_none_or(|home| !self.can_view(home))
				{
					return Err("No such channel in this server, or the user cannot see it.");
				}
				self.agent_known_message(*channel, *message)
					.filter(|known| {
						known.application.is_some()
							&& known.buttons.iter().any(|known| known.id == *button)
					})
					.map(|_| ())
					.ok_or("No such button. Read the message with list_messages first.")
			}
			Action::MarkRead => self
				.can_mark_guild_read(guild)
				.then_some(())
				.ok_or("Nothing here is unread."),
			// Handled above.
			Action::ChannelNotifications { .. } | Action::MuteChannel { .. } => Err(OUT_OF_RANGE),
		}
	}
	fn check_agent_person(&self, action: &Person) -> Result<(), &'static str> {
		let known = |user: Id| {
			if self.user.as_ref().is_some_and(|own| own.id == user) {
				return Err("This is the user's own account.");
			}
			self.agent_person(user).map(|_| ()).ok_or(NO_PERSON)
		};
		let when = |holds: bool, reason| holds.then_some(()).ok_or(reason);
		let conversation = |channel: Id| {
			self.agent_correspondent(channel)
				.map(|_| ())
				.ok_or(NO_CONVERSATION)
		};
		match action {
			Person::LoadNote(user) => known(*user),
			Person::Note { user, text } | Person::Nickname { user, text } => {
				known(*user)?;
				let nickname = matches!(action, Person::Nickname { .. });
				if nickname && self.friend(*user).is_none() {
					return Err("Only friends can have a nickname.");
				}
				when(
					valid_personal_text(text, nickname) && plain(text),
					"A note has up to 256 characters, a nickname up to 32 on one line.",
				)
			}
			Person::AddFriend { username } => {
				when(valid_username(username), "Not a Discord username.")?;
				when(
					self.friends_known() && self.friend_requests_known(),
					"Serein has not loaded the friend list yet. Try again shortly.",
				)?;
				let taken = |known: &str| known == username;
				when(
					!self
						.friends()
						.any(|user| self.friend_username(user.id).is_some_and(taken))
						&& !self.pending_friends().any(|(_, name, _)| taken(name)),
					"Already friends, or a request is pending.",
				)
			}
			Person::ResolveFriend { user, accept } => when(
				self.pending_friends()
					.any(|(known, _, incoming)| known.id == *user && (*incoming || !accept)),
				"No such friend request. Call list_friends first.",
			),
			Person::ProfileFriend {
				user,
				friend: false,
			} => when(self.friend(*user).is_some(), "This user is not a friend."),
			Person::Block { user, blocked } => {
				known(*user)?;
				when(
					self.user_blocked(*user) == Some(!blocked),
					"This user is already in that state, or it is not known yet.",
				)
			}
			Person::Ignore { user, ignored } => {
				known(*user)?;
				when(
					self.user_blocked(*user) == Some(false)
						&& self.user_ignored(*user) == Some(!ignored),
					"This user is already in that state, or it is not known yet.",
				)
			}
			Person::OpenDm(user) => {
				known(*user)?;
				when(self.dm_target_allowed(*user, false), DENIED)
			}
			Person::CreateGroup { recipients } => when(
				(2..=MAX_GROUP_RECIPIENTS).contains(&recipients.len())
					&& recipients.iter().enumerate().all(|(index, user)| {
						!recipients[..index].contains(user) && self.dm_target_allowed(*user, true)
					}),
				"A group needs 2 to 9 different friends of the user.",
			),
			Person::CloseDm(channel) => {
				conversation(*channel)?;
				when(
					!self.is_group_dm(*channel),
					"This is a group. Use leave_group.",
				)?;
				when(
					!self
						.pending
						.iter()
						.any(|sending| sending.channel == *channel)
						&& self
							.voice
							.active
							.as_ref()
							.is_none_or(|call| call.channel != *channel),
					"The user is in a call or sending a message there.",
				)
			}
			Person::Mute { channel, .. } => conversation(*channel),
			_ => Err("Agents cannot do this."),
		}
	}
	/// Bots can be used here as far as this account may write.
	fn agent_bot_channel(&self, guild: Id, channel: Id) -> Result<(), &'static str> {
		if self
			.channel(channel)
			.is_none_or(|known| known.guild != Some(guild) || !self.can_view(channel))
		{
			return Err("No such channel in this server, or the user cannot see it.");
		}
		self.commands_reachable(channel).then_some(()).ok_or(DENIED)
	}
	/// The person a private conversation is with, or the conversation itself for a group.
	/// This is what the user picks for an agent.
	pub fn agent_correspondent(&self, channel: Id) -> Option<Id> {
		let known = self
			.channel(channel)
			.filter(|known| known.guild.is_none())?;
		match (known.kind, known.recipients.as_slice()) {
			(1, [user]) => Some(user.id),
			(3, _) => Some(channel),
			_ => None,
		}
	}
	/// Everyone the user must have picked for a change to a private conversation. Unknown
	/// conversations are left to the check that follows.
	pub fn agent_people(&self, change: &Change) -> Vec<Id> {
		let of = |channel: Id| self.agent_correspondent(channel).into_iter().collect();
		match change {
			Change::Messages(action) => of(action.channel()),
			Change::Account(action) => match &**action {
				Action::Person(Person::OpenDm(user)) => vec![*user],
				Action::Person(Person::CreateGroup { recipients }) => recipients.clone(),
				Action::Person(Person::CloseDm(channel) | Person::Mute { channel, .. }) => {
					of(*channel)
				}
				Action::Group { channel, edit } => {
					let mut people: Vec<_> = of(*channel);
					if let GroupEdit::Add(user) = edit {
						people.push(*user);
					}
					people
				}
				_ => Vec::new(),
			},
			_ => Vec::new(),
		}
	}
	/// Someone the user or an agent has come across, by a name nobody else can take.
	pub fn agent_person(&self, user: Id) -> Option<String> {
		let named = |user: &model::User, username: &str| format!("{} (@{username})", user.name);
		if let Some(friend) = self.friend(user) {
			return Some(match self.friend_username(user) {
				Some(username) => named(friend, username),
				None => person(friend),
			});
		}
		self.pending_friends()
			.chain(self.restricted_users())
			.find(|(known, _, _)| known.id == user)
			.map(|(known, username, _)| named(known, username))
			.or_else(|| {
				self.channels
					.iter()
					.filter(|channel| channel.guild.is_none())
					.flat_map(|channel| &channel.recipients)
					.find(|known| known.id == user)
					.map(person)
			})
			.or_else(|| self.agent_acquaintance(user))
	}
	/// The server an invite leads to, once an agent looked it up.
	pub fn agent_seen_invite(&self, code: &str) -> Option<(&str, Option<Id>)> {
		self.agent_seen()
			.invites
			.iter()
			.find(|(known, _, _)| known == code)
			.map(|(_, name, guild)| (name.as_str(), *guild))
	}
	pub fn agent_command(&self, guild: Id, id: Id) -> Option<&BotCommand> {
		self.agent_seen()
			.commands
			.as_ref()
			.filter(|(listed, _)| *listed == guild)?
			.1
			.iter()
			.find(|command| command.id == id)
	}
	/// Whether the user must approve it however much the agent may do alone: anything that
	/// reaches someone new, runs somebody's bot, or is hard to take back.
	pub(crate) fn agent_account_needs_approval(action: &Action) -> bool {
		match action {
			Action::Person(action) => matches!(
				action,
				Person::AddFriend { .. }
					| Person::ResolveFriend { accept: true, .. }
					| Person::ProfileFriend { .. }
					| Person::Block { .. }
					| Person::CreateGroup { .. }
			),
			Action::Group { edit, .. } => !matches!(edit, GroupEdit::Rename(_)),
			Action::JoinServer(_)
			| Action::LeaveServer
			| Action::DeleteServer
			| Action::RunCommand { .. }
			| Action::PressButton { .. } => true,
			_ => false,
		}
	}
	pub(crate) fn complete_agent_account(&self, guild: Id, action: &mut Action) {
		if let Action::LoadProfile { user }
		| Action::EditProfile { user, .. }
		| Action::EditServerProfile { user, .. } = action
			&& let Some(own) = &self.user
		{
			*user = own.id;
		}
		if let Action::RunCommand {
			command,
			path,
			values,
			invocation,
			..
		} = action
		{
			*invocation = self
				.agent_command(guild, *command)
				.and_then(|command| command.invocation(path, values).ok())
				.map(Box::new);
		}
		if let Action::PressButton {
			channel,
			message,
			target,
			..
		} = action
		{
			*target = self
				.agent_known_message(*channel, *message)
				.and_then(|known| Some((known.application?, known.flags)));
		}
		if let Action::ArrangeServers { base, folders } = action
			&& let Some(known) = &self.guild_folders
		{
			base.clone_from(known);
			// Discord may still list servers Serein does not know; they keep their entry.
			for id in known.folders.iter().flat_map(|folder| &folder.guild_ids) {
				if self.guild(*id).is_none() {
					folders.push(Folder {
						guild_ids: vec![*id],
						..Default::default()
					});
				}
			}
		}
	}
	/// Shows a confirmed change that the Gateway does not repeat to this window.
	pub(crate) fn apply_agent_account(&mut self, guild: Id, action: &Action, answer: &Answer) {
		let _ = match (action, answer) {
			(Action::ArrangeServers { .. }, Answer::Folders(settings)) if !self.folders_pending => {
				self.guild_folders = Some(settings.clone());
				self.revision = self.revision.wrapping_add(1);
				Ok(())
			}
			(_, Answer::Conversation(channel)) => {
				self.apply(crate::Envelope {
					generation: self.generation,
					event: crate::Event::ChannelCreated((**channel).clone()),
				});
				Ok(())
			}
			(Action::LoadInvite(code), Answer::Invite(preview)) => {
				let seen = self.agent_seen_mut();
				seen.invites.retain(|(known, _, _)| known != code);
				if seen.invites.len() >= MAX_INVITES {
					seen.invites.remove(0);
				}
				seen.invites
					.push((code.clone(), invite_name(preview), preview.guild));
				Ok(())
			}
			(_, Answer::Commands(commands)) => {
				self.agent_seen_mut().commands = Some((guild, commands.clone()));
				Ok(())
			}
			(Action::ServerNotifications(options), _) => {
				self.confirm_server_notifications(guild, *options)
			}
			(
				Action::ChannelNotifications { channel, .. } | Action::MuteChannel { channel, .. },
				Answer::Channel {
					muted,
					level,
					mute_until,
				},
			) => self
				.confirm_channel_preferences(guild, *channel, *muted, *level)
				.and_then(|()| self.confirm_channel_mute_timer(*channel, *muted, *mute_until)),
			_ => Ok(()),
		};
	}
}

/// What an invite's card is titled with: the server's name.
pub fn invite_name(preview: &InvitePreview) -> String {
	preview
		.embed
		.title
		.clone()
		.unwrap_or_else(|| "?".into())
		.chars()
		.take(100)
		.collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_new_server_order_never_loses_a_server() {
		let mut state = State {
			guild_folders: Some(Settings::default()),
			..State::default()
		};
		for id in [10, 11] {
			state.guilds.push(model::Guild {
				banner: None,
				default_message_notifications: None,
				stickers: None,
				id: Id(id),
				name: "Synthetic".into(),
				icon: None,
				emojis: None,
				premium_tier: None,
				premium_subscription_count: None,
				premium_progress_bar_enabled: None,
			});
		}
		let check = |rows: &[(Option<u64>, &[u64])]| {
			let folders = rows
				.iter()
				.map(|(id, guilds)| Folder {
					id: *id,
					guild_ids: guilds.iter().copied().map(Id).collect(),
					..Default::default()
				})
				.collect();
			let base = Settings::default();
			state.check_agent_account(Id(0), &Action::ArrangeServers { base, folders })
		};
		assert!(check(&[(Some(1), &[11, 10])]).is_ok());
		assert!(check(&[(None, &[10])]).is_err());
		assert!(check(&[(None, &[10]), (None, &[10])]).is_err());
		assert!(check(&[(None, &[10]), (None, &[11]), (None, &[12])]).is_err());
	}
}

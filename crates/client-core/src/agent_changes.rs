//! Server changes a paired agent asks for: what they are, whether this account may make them,
//! and which ones always need the user's approval. One runs at a time, apart from the settings
//! screens' own requests, and none is ever repeated automatically.
use crate::{
	Command, State,
	agent_account::{self, Action as Account},
	agent_messages::{self, Action as Messages, Answer},
	auth::{AuthState, Failure},
	channel_actions::{ForumEdit, HIDE_AFTER, valid_name, valid_tag_name},
	guild_creation,
	server_actions::InviteOptions,
};
use model::{
	Id, Patch, ReactionEmoji,
	agent_access::Area,
	forum,
	permissions::{self as p, Overwrite},
	server_admin::{self, Action as Admin},
	server_integrations::{Action as Integrations, Webhook},
	server_invites::Action as Invites,
	server_roles, server_settings,
};

/// Permissions that let their holder act on other people or on the server itself.
pub const POWERFUL: u128 = p::ADMINISTRATOR
	| p::MANAGE_GUILD
	| p::MANAGE_ROLES
	| p::MANAGE_CHANNELS
	| p::MANAGE_WEBHOOKS
	| p::MANAGE_MESSAGES
	| p::MANAGE_THREADS
	| p::MANAGE_NICKNAMES
	| p::MANAGE_GUILD_EXPRESSIONS
	| p::KICK_MEMBERS
	| p::BAN_MEMBERS
	| p::MODERATE_MEMBERS
	| p::MUTE_MEMBERS
	| p::DEAFEN_MEMBERS
	| p::MOVE_MEMBERS
	| p::MENTION_EVERYONE
	| p::VIEW_AUDIT_LOG;
/// Overwrites one creation may set; a category's own are copied besides.
pub const MAX_NEW_OVERWRITES: usize = 50;
/// Members kept from an agent's searches, so it can act on them; the oldest give way.
const MAX_LISTED_MEMBERS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKind {
	Text,
	Voice,
	Category,
	Announcement,
	Stage,
	Forum,
}
impl ChannelKind {
	pub fn wire_kind(self) -> u8 {
		match self {
			Self::Text => 0,
			Self::Voice => 2,
			Self::Category => 4,
			Self::Announcement => 5,
			Self::Stage => 13,
			Self::Forum => 15,
		}
	}
}

/// Only the fields that are set change.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelEdit {
	pub name: Option<String>,
	pub topic: Option<String>,
	pub slowmode: Option<u32>,
	pub nsfw: Option<bool>,
	pub user_limit: Option<u32>,
	pub category: Patch<Id>,
	pub position: Option<i32>,
}
impl ChannelEdit {
	/// Whether every field exists on, and fits, a channel of this kind.
	fn valid(&self, kind: u8) -> bool {
		let topic_limit = match kind {
			0 | 5 => 1024,
			15 | 16 => 4096,
			_ => 0,
		};
		let user_limit = match kind {
			2 => 99,
			13 => 10_000,
			_ => 0,
		};
		self.name
			.as_ref()
			.is_none_or(|name| valid_name(name) && plain(name))
			&& self.topic.as_ref().is_none_or(|topic| {
				topic_limit > 0
					&& topic.chars().count() <= topic_limit
					&& topic
						.chars()
						.all(|c| !c.is_control() || matches!(c, '\n' | '\t'))
					&& plain(topic)
			})
			&& self
				.slowmode
				.is_none_or(|seconds| kind != 4 && seconds <= 21600)
			&& (self.nsfw.is_none() || kind != 4)
			&& self
				.user_limit
				.is_none_or(|limit| user_limit > 0 && limit <= user_limit)
			&& (self.category == Patch::Absent || kind != 4)
			&& self
				.position
				.is_none_or(|position| (0..=1000).contains(&position))
	}
}

/// A tag to add, or the new values of an existing one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagEdit {
	pub name: Option<String>,
	pub moderated: Option<bool>,
	pub emoji: Patch<ReactionEmoji>,
}
impl TagEdit {
	fn valid(&self) -> bool {
		self.name
			.as_ref()
			.is_none_or(|name| valid_tag_name(name) && plain(name))
			&& valid_emoji(&self.emoji)
	}
	fn apply(&self, tag: &mut forum::Tag) {
		if let Some(name) = &self.name {
			tag.name.clone_from(name);
		}
		if let Some(moderated) = self.moderated {
			tag.moderated = moderated;
		}
		match &self.emoji {
			Patch::Value(emoji) => {
				tag.emoji_id = emoji.id;
				tag.emoji_name.clone_from(&emoji.name);
			}
			Patch::Null => (tag.emoji_id, tag.emoji_name) = (None, None),
			Patch::Absent => {}
		}
	}
}
fn valid_emoji(emoji: &Patch<ReactionEmoji>) -> bool {
	!matches!(emoji, Patch::Value(emoji) if !emoji.valid()
		|| !emoji.name.as_deref().is_none_or(plain))
}

/// Only the fields that are set change. Tags are named one by one, so a tag someone else adds
/// meanwhile survives.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForumChange {
	pub add_tags: Vec<TagEdit>,
	pub edit_tags: Vec<(Id, TagEdit)>,
	pub remove_tags: Vec<Id>,
	pub require_tag: Option<bool>,
	pub reaction: Patch<ReactionEmoji>,
	pub message_slowmode: Option<u32>,
	pub layout: Option<forum::Layout>,
	pub sort: Option<forum::Sort>,
	pub match_all: Option<bool>,
	pub hide_after: Option<u32>,
}
impl ForumChange {
	/// Fails when a named tag is gone or the result would exceed Discord's limits.
	pub fn apply(&self, forum: &mut ForumEdit) -> Result<(), &'static str> {
		const GONE: &str = "No such tag in this forum. Call get_channel for its tags.";
		for id in &self.remove_tags {
			let known = forum.tags.len();
			forum.tags.retain(|tag| tag.id != *id);
			if forum.tags.len() == known {
				return Err(GONE);
			}
		}
		for (id, edit) in &self.edit_tags {
			edit.apply(
				forum
					.tags
					.iter_mut()
					.find(|tag| tag.id == *id)
					.ok_or(GONE)?,
			);
		}
		for edit in &self.add_tags {
			let mut tag = forum::Tag {
				id: Id(0),
				name: String::new(),
				moderated: false,
				emoji_id: None,
				emoji_name: None,
			};
			edit.apply(&mut tag);
			forum.tags.push(tag);
		}
		if forum.tags.len() > forum::MAX_TAGS {
			return Err("A forum can have at most 20 tags.");
		}
		if let Some(require) = self.require_tag {
			forum.require_tag = require;
		}
		match &self.reaction {
			Patch::Value(emoji) => forum.reaction = Some(emoji.clone()),
			Patch::Null => forum.reaction = None,
			Patch::Absent => {}
		}
		if let Some(seconds) = self.message_slowmode {
			forum.message_slowmode = seconds;
		}
		if let Some(layout) = self.layout {
			forum.layout = layout;
		}
		if let Some(sort) = self.sort {
			forum.sort = sort;
		}
		if let Some(all) = self.match_all {
			forum.match_all = all;
		}
		if let Some(minutes) = self.hide_after {
			forum.hide_after = minutes;
		}
		Ok(())
	}
	fn valid(&self) -> bool {
		self.add_tags.len() <= forum::MAX_TAGS
			&& self
				.add_tags
				.iter()
				.all(|tag| tag.name.is_some() && tag.valid())
			&& self
				.edit_tags
				.iter()
				.all(|(_, tag)| *tag != TagEdit::default() && tag.valid())
			&& valid_emoji(&self.reaction)
			&& self.message_slowmode.is_none_or(|seconds| seconds <= 21600)
			&& self
				.hide_after
				.is_none_or(|minutes| HIDE_AFTER.contains(&minutes))
	}
}

/// What a picture read from the user's upload folder becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PictureKind {
	Icon,
	Emoji,
	Sticker,
	Message,
}
/// A prepared picture: re-encoded pixels, or a validated GIF for an animated emoji.
pub enum Picture {
	DataUri(String),
	Png(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Change {
	CreateChannel {
		kind: ChannelKind,
		edit: ChannelEdit,
		overwrites: Vec<Overwrite>,
	},
	EditChannel {
		channel: Id,
		edit: ChannelEdit,
	},
	DeleteChannel(Id),
	/// Replaces what one role or member may do in a channel.
	SetOverwrite {
		channel: Id,
		row: Overwrite,
	},
	ClearOverwrite {
		channel: Id,
		target: Id,
	},
	CreateRole(server_roles::Edit),
	EditRole {
		role: Id,
		edit: server_roles::Edit,
	},
	MoveRole {
		role: Id,
		position: i32,
	},
	DeleteRole(Id),
	EditServer(Box<server_settings::Edit>),
	CreateInvite {
		channel: Id,
		options: InviteOptions,
	},
	RevokeInvite(String),
	/// A new post in a forum channel, with its first message.
	CreatePost {
		channel: Id,
		title: String,
		content: String,
		tags: Vec<Id>,
	},
	/// Forum settings that other channels lack.
	EditForum {
		channel: Id,
		edit: Box<ForumChange>,
	},
	DuplicateChannel {
		channel: Id,
		name: String,
	},
	/// Emoji, stickers, a member's roles, webhooks, apps and pausing invites, with the same
	/// requests as the settings screens.
	Admin(Box<Admin>),
	/// Messages and threads. Reading them is allowed per channel, not by an area.
	Messages(Box<Messages>),
	/// The user's own account, across servers or as a member of one.
	Account(Box<Account>),
	/// Not tied to a shared server; the new one is shared with the agent that asked.
	CreateServer {
		name: String,
		icon: Option<String>,
	},
	/// Reads that need Discord; they follow the same access setting as changes.
	LoadServer,
	LoadInvites,
}
impl Change {
	/// Whether it can be made in this server, or, for `Id(0)`, for the account itself.
	pub fn fits(&self, guild: Id) -> bool {
		let server = guild.0 != 0;
		match self {
			Self::CreateServer { .. } => !server,
			// Channels of a server, or the user's private conversations.
			Self::Messages(_) => true,
			Self::Account(action) => action.on_server().is_none_or(|needed| needed == server),
			_ => server,
		}
	}
	/// Every area whose setting must admit this change.
	pub fn areas(&self, guild: Id) -> &'static [Area] {
		match self {
			Self::Messages(_) if guild.0 == 0 => &[Area::Direct],
			Self::CreateChannel { overwrites, .. } if !overwrites.is_empty() => {
				&[Area::Channels, Area::Roles]
			}
			Self::CreateChannel { .. }
			| Self::EditChannel { .. }
			| Self::DeleteChannel(_)
			| Self::EditForum { .. }
			| Self::DuplicateChannel { .. } => &[Area::Channels],
			Self::SetOverwrite { .. }
			| Self::ClearOverwrite { .. }
			| Self::CreateRole(_)
			| Self::EditRole { .. }
			| Self::MoveRole { .. }
			| Self::DeleteRole(_) => &[Area::Roles],
			Self::EditServer(_) | Self::LoadServer => &[Area::Settings],
			Self::CreateInvite { .. } | Self::RevokeInvite(_) | Self::LoadInvites => {
				&[Area::Invites]
			}
			Self::CreatePost { .. } => &[Area::Posts],
			Self::CreateServer { .. } => &[Area::Servers],
			Self::Messages(action) if action.write() => &[Area::Messages],
			Self::Messages(_) => &[],
			Self::Account(action) => action.areas(),
			Self::Admin(action) => match **action {
				Admin::Invites(_) => &[Area::Invites],
				Admin::Integrations(_) => &[Area::Integrations],
				Admin::SetRole { .. } => &[Area::Members, Area::Roles],
				// Their target has to be found with list_members.
				Admin::SetNickname { .. }
				| Admin::Timeout { .. }
				| Admin::Kick { .. }
				| Admin::Ban { .. } => &[Area::Moderation, Area::Members],
				Admin::Prune { .. } | Admin::AuditLog(_) => &[Area::Moderation],
				Admin::LoadEmojis
				| Admin::CreateEmoji { .. }
				| Admin::RenameEmoji { .. }
				| Admin::DeleteEmoji { .. }
				| Admin::LoadStickers
				| Admin::CreateSticker { .. }
				| Admin::EditSticker { .. }
				| Admin::DeleteSticker { .. } => &[Area::Expressions],
				_ => &[Area::Members],
			},
		}
	}
	pub fn write(&self) -> bool {
		match self {
			Self::LoadServer | Self::LoadInvites => false,
			Self::Admin(action) => action.write(),
			Self::Messages(action) => action.write(),
			Self::Account(action) => action.write(),
			_ => true,
		}
	}
	/// The picture slot this change has, whether or not it is filled.
	pub fn picture_kind(&self) -> Option<PictureKind> {
		match self {
			Self::EditServer(_) | Self::CreateServer { .. } => Some(PictureKind::Icon),
			Self::Admin(action) => match **action {
				Admin::CreateEmoji { .. } => Some(PictureKind::Emoji),
				Admin::CreateSticker { .. } => Some(PictureKind::Sticker),
				_ => None,
			},
			Self::Messages(action) if matches!(**action, Messages::Send { .. }) => {
				Some(PictureKind::Message)
			}
			Self::Account(action)
				if matches!(
					**action,
					Account::EditProfile { .. } | Account::EditServerProfile { .. }
				) =>
			{
				Some(PictureKind::Icon)
			}
			_ => None,
		}
	}
	/// The channel or thread this reads messages from.
	pub fn reads(&self) -> Option<Id> {
		match self {
			Self::Messages(action) if !action.write() => Some(action.channel()),
			_ => None,
		}
	}
	pub fn set_picture(&mut self, picture: Picture) {
		match (self, picture) {
			(Self::EditServer(edit), Picture::DataUri(uri)) => edit.icon = Patch::Value(uri),
			(Self::CreateServer { icon, .. }, Picture::DataUri(uri)) => *icon = Some(uri),
			(Self::Account(action), Picture::DataUri(uri)) => match &mut **action {
				Account::EditProfile { edit, .. } => edit.avatar = Some(Some(uri)),
				Account::EditServerProfile { edit, .. } => edit.avatar = Some(Some(uri)),
				_ => {}
			},
			(Self::Admin(action), picture) => match (&mut **action, picture) {
				(Admin::CreateEmoji { image, .. }, Picture::DataUri(uri)) => *image = uri,
				(Admin::CreateSticker { file, .. }, Picture::Png(bytes)) => *file = bytes,
				_ => {}
			},
			(Self::Messages(action), Picture::Png(bytes)) => {
				if let Messages::Send { image, .. } = &mut **action {
					*image = Some(bytes);
				}
			}
			_ => {}
		}
	}
}

/// Text the user may be asked to approve must look like what is sent.
pub(crate) fn plain(text: &str) -> bool {
	!text.chars().any(
		|c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'),
	)
}

pub enum Outcome {
	Channel {
		channel: Box<model::Channel>,
		overwrites: Option<Vec<Overwrite>>,
	},
	ChannelDeleted(Id),
	Roles {
		catalog: server_roles::Catalog,
		selected: Option<Id>,
	},
	Server(Box<server_settings::Settings>),
	InviteCreated(String),
	Invites(model::server_invites::Snapshot),
	Post(Box<model::Channel>),
	Admin(Box<server_admin::Result>),
	ServerCreated(Id),
	Messages {
		action: Box<Messages>,
		answer: Answer,
	},
	Account {
		action: Box<Account>,
		answer: agent_account::Answer,
	},
}
impl Outcome {
	pub fn bytes(&self) -> usize {
		match self {
			Self::Channel {
				channel,
				overwrites,
			} => {
				channel.bytes()
					+ overwrites
						.as_ref()
						.map_or(0, |rows| rows.capacity() * size_of::<Overwrite>())
			}
			Self::ChannelDeleted(_) | Self::ServerCreated(_) => 0,
			Self::Admin(result) => result.bytes(),
			Self::Messages { answer, .. } => answer.bytes(),
			Self::Account { answer, .. } => answer.bytes(),
			Self::Roles { catalog, .. } => catalog.bytes(),
			Self::Server(settings) => {
				size_of::<server_settings::Settings>() + settings.heap_bytes()
			}
			Self::InviteCreated(code) => code.capacity(),
			Self::Invites(snapshot) => snapshot.bytes(),
			Self::Post(post) => post.bytes(),
		}
	}
}

pub struct Event {
	pub guild: Id,
	pub request: u64,
	pub result: Result<Outcome, Failure>,
}

/// What agents last listed in one server. Changes to these need it: it proves the item exists
/// there, gives the user its name to approve, and tells how a member ranks.
#[derive(Default)]
pub struct Listed {
	guild: Option<Id>,
	pub emojis: Option<server_admin::Emojis>,
	pub stickers: Option<server_admin::Stickers>,
	pub members: Vec<server_admin::Member>,
	pub integrations: Option<Vec<model::server_integrations::Integration>>,
	pub webhooks: Option<Vec<Webhook>>,
	/// Days of inactivity last counted, and how many members a prune would remove.
	pub prunable: Option<(u8, u64)>,
}
impl Listed {
	fn remember(&mut self, guild: Id, counted_days: Option<u8>, result: &server_admin::Result) {
		if self.guild != Some(guild) {
			*self = Self {
				guild: Some(guild),
				..Self::default()
			};
		}
		let mut member = |member: &server_admin::Member| {
			self.members.retain(|known| known.user.id != member.user.id);
			if self.members.len() >= MAX_LISTED_MEMBERS {
				self.members.remove(0);
			}
			self.members.push(member.clone());
		};
		match result {
			server_admin::Result::Members(page) => page.items.iter().for_each(member),
			server_admin::Result::Member(one) => member(one),
			server_admin::Result::Kicked(user) => {
				self.members.retain(|known| known.user.id != *user);
			}
			server_admin::Result::Pruned(count) => {
				self.prunable = counted_days.zip(*count);
			}
			server_admin::Result::Emojis(page) => self.emojis = Some(page.clone()),
			server_admin::Result::Stickers(page) => self.stickers = Some(page.clone()),
			server_admin::Result::Integrations(page) => {
				if page.integrations.is_some() {
					self.integrations.clone_from(&page.integrations);
				}
				if page.webhooks.is_some() {
					self.webhooks.clone_from(&page.webhooks);
				}
			}
			_ => {}
		}
	}
	pub fn emoji(&self, id: Id) -> Option<&server_admin::Emoji> {
		let page = self.emojis.as_ref()?;
		page.items.iter().find(|row| row.emoji.id == id)
	}
	pub fn sticker(&self, id: Id) -> Option<&server_admin::Sticker> {
		let page = self.stickers.as_ref()?;
		page.items.iter().find(|row| row.sticker.id == id)
	}
	pub fn member(&self, user: Id) -> Option<&server_admin::Member> {
		self.members.iter().find(|member| member.user.id == user)
	}
	pub fn webhook(&self, id: Id) -> Option<&Webhook> {
		self.webhooks.as_ref()?.iter().find(|hook| hook.id == id)
	}
	pub fn integration(&self, id: Id) -> Option<&model::server_integrations::Integration> {
		self.integrations.as_ref()?.iter().find(|app| app.id == id)
	}
}

#[derive(Default)]
pub struct Tracker {
	sequence: u64,
	pending: Option<(u64, Id)>,
	finished: Option<(u64, Result<Outcome, Failure>)>,
	listed: Listed,
	/// Days of inactivity the running request counts members for.
	counting: Option<u8>,
	/// The running request marks a server read, under this number.
	marking: Option<u64>,
	known: agent_messages::Known,
	seen: agent_account::Seen,
}

const MISSING_CHANNEL: &str = "No such channel in this server, or the user cannot see it.";
const NO_PERMISSION: &str = "The user's own Discord permissions do not allow this.";
const NO_STICKER: &str = "No such sticker. Call list_stickers first.";
const NOT_OFFERED: &str = "Agents cannot do this.";
const INVALID: &str = "A value is out of range or does not apply to this kind of channel.";

impl State {
	/// What agents last listed in this server.
	pub fn agent_listed(&self, guild: Id) -> Option<&Listed> {
		Some(&self.agent_changes.listed).filter(|listed| listed.guild == Some(guild))
	}
	pub(crate) fn agent_known(&self) -> &agent_messages::Known {
		&self.agent_changes.known
	}
	pub(crate) fn agent_seen(&self) -> &agent_account::Seen {
		&self.agent_changes.seen
	}
	pub(crate) fn agent_seen_mut(&mut self) -> &mut agent_account::Seen {
		&mut self.agent_changes.seen
	}
	/// Someone an agent met as a member or as the author of a message.
	pub(crate) fn agent_acquaintance(&self, user: Id) -> Option<String> {
		self.agent_changes
			.listed
			.member(user)
			.map(|member| agent_messages::person(&member.user))
			.or_else(|| self.agent_changes.known.author(user))
	}
	pub fn agent_change_pending(&self) -> bool {
		self.agent_changes.pending.is_some()
	}
	/// Why this account cannot make the change now. Discord stays authoritative.
	pub fn check_agent_change(&self, guild: Id, change: &Change) -> Result<(), &'static str> {
		if !change.fits(guild) {
			return Err("This does not apply here.");
		}
		let channel = |id: Id| {
			self.channel(id)
				.filter(|channel| {
					channel.guild == Some(guild)
						&& matches!(channel.kind, 0 | 2 | 4 | 5 | 13 | 15 | 16)
						&& self.can_view(id)
				})
				.ok_or(MISSING_CHANNEL)
		};
		let permitted = |allowed: bool| allowed.then_some(()).ok_or(NO_PERMISSION);
		let category = |patch: &Patch<Id>| match patch {
			Patch::Value(id) => {
				if channel(*id)?.kind != 4 {
					return Err("category_id is not a category.");
				}
				permitted(self.can_manage_channel(*id))
			}
			_ => Ok(()),
		};
		let role = |id: Id| {
			self.current_role(guild, id)
				.ok_or("No such role in this server.")
		};
		let editable_role = |id: Id| {
			let target = role(id)?;
			if target.managed {
				return Err("An integration manages this role.");
			}
			permitted(
				self.can_open_role_settings(guild)
					&& (id == guild
						|| self.owns_guild(guild)
						|| self
							.own_highest_role(guild)
							.is_some_and(|own| own.cmp_hierarchy(target).is_gt())),
			)
		};
		match change {
			Change::CreateChannel {
				kind,
				edit,
				overwrites,
			} => {
				if edit.name.is_none() || !edit.valid(kind.wire_kind()) {
					return Err(INVALID);
				}
				category(&edit.category)?;
				if !matches!(edit.category, Patch::Value(_)) {
					permitted(self.guild_permission(guild, p::MANAGE_CHANNELS))?;
				}
				if overwrites.len() > MAX_NEW_OVERWRITES || !distinct(overwrites) {
					return Err("Too many or repeated permission entries.");
				}
				for row in overwrites {
					if row.kind == 0 {
						role(row.id)?;
					}
					permitted(
						self.guild_permission(guild, p::MANAGE_ROLES | row.allow | row.deny),
					)?;
				}
				Ok(())
			}
			Change::EditChannel { channel: id, edit } => {
				let target = channel(*id)?;
				if *edit == ChannelEdit::default() {
					return Err("Nothing to change.");
				}
				if !edit.valid(target.kind) {
					return Err(INVALID);
				}
				category(&edit.category)?;
				permitted(self.can_manage_channel(*id))
			}
			Change::DeleteChannel(id) => {
				channel(*id)?;
				permitted(self.can_manage_channel(*id))?;
				if self.pending.iter().any(|message| message.channel == *id)
					|| self
						.voice
						.active
						.as_ref()
						.is_some_and(|call| call.channel == *id)
				{
					return Err("The user is in a call or sending a message there.");
				}
				Ok(())
			}
			Change::SetOverwrite { channel: id, row } => {
				channel(*id)?;
				if row.kind == 0 {
					role(row.id)?;
				}
				if !distinct(std::slice::from_ref(row)) {
					return Err("A permission cannot be both allowed and denied.");
				}
				let old = self.overwrite(guild, *id, row.id)?;
				let bits = (old.allow ^ row.allow) | (old.deny ^ row.deny);
				permitted(self.can_edit_channel_permission(*id, bits))
			}
			Change::ClearOverwrite {
				channel: id,
				target,
			} => {
				channel(*id)?;
				let old = self.overwrite(guild, *id, *target)?;
				permitted(self.can_edit_channel_permission(*id, old.allow | old.deny))
			}
			Change::CreateRole(edit) => {
				if !edit.name.as_deref().is_some_and(plain) || !edit.valid() {
					return Err(INVALID);
				}
				if self
					.guild_roles(guild)
					.is_none_or(|roles| roles.len() >= 250)
				{
					return Err("This server has no room for another role.");
				}
				permitted(
					self.can_open_role_settings(guild) && self.role_edit_allowed(guild, None, edit),
				)
			}
			Change::EditRole { role: id, edit } => {
				editable_role(*id)?;
				if edit.is_empty() {
					return Err("Nothing to change.");
				}
				if !edit.valid() || !edit.name.as_deref().is_none_or(plain) {
					return Err(INVALID);
				}
				if *id == guild && !edit.only_permissions() {
					return Err("Only the permissions of @everyone can change.");
				}
				permitted(self.role_edit_allowed(guild, Some(*id), edit))
			}
			Change::MoveRole { role: id, position } => {
				if *id == guild {
					return Err("@everyone cannot move.");
				}
				editable_role(*id)?;
				let highest = self
					.guild_roles(guild)
					.and_then(|roles| roles.iter().map(|role| role.position).max());
				if *position < 1 || highest.is_none_or(|highest| *position > highest) {
					return Err("position must be between 1 and the highest role's position.");
				}
				permitted(
					self.owns_guild(guild)
						|| self
							.own_highest_role(guild)
							.is_some_and(|own| *position < own.position),
				)
			}
			Change::DeleteRole(id) => {
				if *id == guild {
					return Err("@everyone cannot be deleted.");
				}
				editable_role(*id)
			}
			Change::EditServer(edit) => {
				if edit.is_empty() {
					return Err("Nothing to change.");
				}
				if !edit.valid()
					|| !edit.name.as_deref().is_none_or(plain)
					|| !edit.description.as_deref().is_none_or(plain)
					|| !edit
						.traits
						.iter()
						.flatten()
						.all(|row| plain(&row.label) && row.emoji.as_deref().is_none_or(plain))
				{
					return Err("A value is out of range.");
				}
				for (patch, kinds) in [
					(&edit.system_channel_id, &[0, 5][..]),
					(&edit.afk_channel_id, &[2][..]),
				] {
					if let Patch::Value(id) = patch
						&& !kinds.contains(&channel(*id)?.kind)
					{
						return Err("That kind of channel cannot be used for this setting.");
					}
				}
				permitted(self.can_manage_guild(guild))
			}
			Change::CreateInvite {
				channel: id,
				options,
			} => {
				channel(*id)?;
				if !options.valid() {
					return Err("A value is out of range.");
				}
				permitted(self.can_create_server_invite(guild, *id))
			}
			Change::RevokeInvite(code) => {
				if !model::server_invites::valid_code(code) {
					return Err("Not an invite code.");
				}
				permitted(self.can_manage_guild(guild))
			}
			Change::CreatePost {
				channel: id,
				title,
				content,
				tags,
			} => {
				if channel(*id)?.kind != 15 {
					return Err("Posts can only be created in a forum channel.");
				}
				if title.trim().is_empty()
					|| title.chars().count() > crate::forum::MAX_TITLE
					|| title.chars().any(char::is_control)
					|| !plain(title)
				{
					return Err("title must be 1 to 100 characters on one line.");
				}
				if !model::message_options::valid(content, self.content_limit(), false)
					|| !plain(content)
				{
					return Err("content is empty, too long or has hidden characters.");
				}
				self.check_post_tags(*id, tags)?;
				permitted(self.permission(*id, p::SEND_MESSAGES) == Some(true))
			}
			Change::EditForum { channel: id, edit } => {
				if !matches!(channel(*id)?.kind, 15 | 16) {
					return Err("This is not a forum channel.");
				}
				if **edit == ForumChange::default() {
					return Err("Nothing to change.");
				}
				if !edit.valid() {
					return Err("A value is out of range. Tag names have 1 to 20 characters.");
				}
				edit.apply(&mut ForumEdit {
					tags: self.forum_tags(*id).to_vec(),
					..Default::default()
				})?;
				permitted(self.can_manage_channel(*id))
			}
			Change::DuplicateChannel { channel: id, name } => {
				channel(*id)?;
				if !valid_name(name) || !plain(name) {
					return Err(INVALID);
				}
				permitted(
					self.can_manage_channel(*id)
						&& self.guild_permission(guild, p::MANAGE_CHANNELS),
				)
			}
			Change::Admin(action) => self.check_agent_admin(guild, action),
			Change::Messages(action) => self.check_agent_message(guild, action),
			Change::Account(action) => self.check_agent_account(guild, action),
			Change::CreateServer { name, icon } => {
				if plain(name) && guild_creation::Request::new(name.clone(), icon.clone()).is_some()
				{
					Ok(())
				} else {
					Err("name must be 2 to 100 characters on one line.")
				}
			}
			Change::LoadServer | Change::LoadInvites => permitted(self.can_manage_guild(guild)),
		}
	}
	/// The settings screens' actions agents may use. Anything about an existing item or member
	/// needs it listed first.
	fn check_agent_admin(&self, guild: Id, action: &Admin) -> Result<(), &'static str> {
		let permitted = |allowed: bool| allowed.then_some(()).ok_or(NO_PERMISSION);
		let listed = self.agent_listed(guild);
		if !action.valid() {
			return Err("A value is out of range; see the tool's description.");
		}
		// Whoever uploaded an emoji or sticker may manage it without the wider permission.
		let expression = |uploader: Option<&model::User>| {
			permitted(
				self.guild_permission(guild, p::MANAGE_GUILD_EXPRESSIONS)
					|| self.can_create_guild_emoji(guild)
						&& uploader.is_some_and(|uploader| {
							self.user.as_ref().is_some_and(|own| own.id == uploader.id)
						}),
			)
		};
		match action {
			Admin::Invites(Invites::SetPaused { .. }) => permitted(self.can_manage_guild(guild)),
			Admin::LoadEmojis => permitted(self.can_open_emoji_settings(guild)),
			Admin::LoadStickers => permitted(self.can_open_sticker_settings(guild)),
			Admin::CreateEmoji { .. } => permitted(self.can_create_guild_emoji(guild)),
			Admin::RenameEmoji { id, .. } | Admin::DeleteEmoji { id } => {
				let row = listed
					.and_then(|listed| listed.emoji(*id))
					.ok_or("No such emoji. Call list_emojis first.")?;
				if row.emoji.managed {
					return Err("An integration manages this emoji.");
				}
				expression(row.uploader.as_ref())
			}
			Admin::CreateSticker {
				name,
				description,
				tags,
				..
			} => {
				if ![name, description, tags]
					.into_iter()
					.all(|text| plain(text))
				{
					return Err("A value has hidden characters.");
				}
				permitted(self.can_create_guild_sticker(guild))
			}
			Admin::EditSticker {
				id,
				name,
				description,
				tags,
			} => {
				if ![name, description, tags]
					.into_iter()
					.all(|text| plain(text))
				{
					return Err("A value has hidden characters.");
				}
				expression(
					listed
						.and_then(|listed| listed.sticker(*id))
						.ok_or(NO_STICKER)?
						.uploader
						.as_ref(),
				)
			}
			Admin::DeleteSticker { id } => expression(
				listed
					.and_then(|listed| listed.sticker(*id))
					.ok_or(NO_STICKER)?
					.uploader
					.as_ref(),
			),
			Admin::LoadMembers(_) => permitted(self.can_open_member_settings(guild)),
			Admin::SetRole { user, role, .. } => {
				let member = listed
					.and_then(|listed| listed.member(*user))
					.ok_or("Find this member with list_members first.")?;
				let target = self
					.current_role(guild, *role)
					.ok_or("No such role in this server.")?;
				if target.managed || *role == guild {
					return Err("This role cannot be given or taken by hand.");
				}
				let own = self.user.as_ref().is_some_and(|own| own.id == *user);
				permitted(
					self.guild_permission(guild, p::MANAGE_ROLES)
						&& self.role_below_own(guild, *role)
						&& (own || self.outranks_member(guild, *user, &member.roles)),
				)
			}
			Admin::SetNickname { user, nick } => {
				if !plain(nick) {
					return Err("nickname has hidden characters.");
				}
				self.check_agent_target(guild, *user, p::MANAGE_NICKNAMES)
			}
			Admin::Kick { user } => self.check_agent_target(guild, *user, p::KICK_MEMBERS),
			Admin::Ban { user, .. } => self.check_agent_target(guild, *user, p::BAN_MEMBERS),
			Admin::Timeout { user, .. } => {
				self.check_agent_target(guild, *user, p::MODERATE_MEMBERS)?;
				let held = listed
					.and_then(|listed| listed.member(*user))
					.map_or(&[][..], |member| &member.roles);
				if self.guild_roles(guild).is_none_or(|roles| {
					roles.iter().any(|role| {
						(role.id == guild || held.contains(&role.id))
							&& role.bits & p::ADMINISTRATOR != 0
					})
				}) {
					return Err("Discord does not time out administrators.");
				}
				Ok(())
			}
			Admin::Prune { days, execute } => {
				if *execute {
					match listed.and_then(|listed| listed.prunable) {
						Some((counted, _)) if counted != *days => {
							return Err("Call get_prune_count for this number of days first.");
						}
						None => return Err("Call get_prune_count first."),
						Some((_, 0)) => return Err("No member has been inactive that long."),
						Some(_) => {}
					}
				}
				permitted(self.guild_permission(guild, p::MANAGE_GUILD | p::KICK_MEMBERS))
			}
			Admin::AuditLog(_) => permitted(self.can_open_audit_log_settings(guild)),
			Admin::Integrations(action) => {
				let hook = |id: Id| {
					let hook = listed
						.and_then(|listed| listed.webhook(id))
						.ok_or("No such webhook. Call list_webhooks first.")?;
					permitted(
						hook.channel
							.is_some_and(|channel| self.can_manage_webhook_channel(guild, channel)),
					)?;
					Ok::<_, &'static str>(hook)
				};
				let named = |name: &str| {
					plain(name)
						.then_some(())
						.ok_or("A value has hidden characters.")
				};
				match action {
					Integrations::Load {
						integrations: true,
						webhooks: false,
						channel: None,
					} => permitted(self.can_manage_guild(guild)),
					Integrations::Load {
						integrations: false,
						webhooks: true,
						channel: None,
					} => permitted(self.can_manage_guild_webhooks(guild)),
					Integrations::CreateWebhook {
						scope: None,
						channel,
						name,
					} => {
						named(name)?;
						permitted(
							self.can_manage_guild_webhooks(guild)
								&& self.can_manage_webhook_channel(guild, *channel),
						)
					}
					Integrations::EditWebhook {
						scope: None,
						webhook,
						channel,
						name,
					} => {
						named(name)?;
						if hook(*webhook)?.kind != 1 {
							return Err("Only ordinary webhooks can be edited.");
						}
						permitted(
							self.can_manage_guild_webhooks(guild)
								&& self.can_manage_webhook_channel(guild, *channel),
						)
					}
					Integrations::DeleteWebhook {
						scope: None,
						webhook,
					} => {
						hook(*webhook)?;
						permitted(self.can_manage_guild_webhooks(guild))
					}
					Integrations::DeleteIntegration { integration } => {
						listed
							.and_then(|listed| listed.integration(*integration))
							.ok_or("No such app. Call list_integrations first.")?;
						permitted(self.can_manage_guild(guild))
					}
					// A webhook's address lets anyone post, so agents never get one.
					_ => Err(NOT_OFFERED),
				}
			}
			_ => Err(NOT_OFFERED),
		}
	}
	/// A member an agent acts on: listed, someone else, and ranked below the user.
	fn check_agent_target(
		&self,
		guild: Id,
		user: Id,
		permission: u128,
	) -> Result<(), &'static str> {
		let member = self
			.agent_listed(guild)
			.and_then(|listed| listed.member(user))
			.ok_or("Find this member with list_members first.")?;
		if self.user.as_ref().is_some_and(|own| own.id == user) {
			return Err("This is the user's own account.");
		}
		(self.guild_permission(guild, permission)
			&& self.outranks_member(guild, user, &member.roles))
		.then_some(())
		.ok_or(NO_PERMISSION)
	}
	/// Whether the user must approve this even where the agent may otherwise act alone:
	/// deletions, powerful permissions, anything that opens access up, and safety settings.
	pub fn agent_change_needs_approval(&self, guild: Id, change: &Change) -> bool {
		match change {
			Change::DeleteChannel(_)
			| Change::DeleteRole(_)
			| Change::RevokeInvite(_)
			| Change::ClearOverwrite { .. } => true,
			// A new channel starts with its category's entries, so replacing one opens it up too.
			Change::CreateChannel {
				edit, overwrites, ..
			} => overwrites.iter().any(|row| match edit.category {
				Patch::Value(category) => self.opens_access(guild, category, row),
				_ => row.allow & POWERFUL != 0,
			}),
			Change::SetOverwrite { channel, row } => self.opens_access(guild, *channel, row),
			Change::CreateRole(edit) => edit.permissions.is_some_and(|bits| bits & POWERFUL != 0),
			Change::EditRole { role, edit } => {
				let held = self.current_role(guild, *role).map_or(0, |role| role.bits);
				edit.permissions.is_some_and(|bits| {
					*role == guild || bits & edit.permission_mask & !held & POWERFUL != 0
				})
			}
			Change::MoveRole { role, .. } => self
				.current_role(guild, *role)
				.is_none_or(|role| role.bits & POWERFUL != 0),
			Change::EditServer(edit) => {
				edit.verification_level.is_some() || edit.explicit_content_filter.is_some()
			}
			// Anything that could notify people.
			Change::CreatePost { content, .. } => agent_messages::mentions(content),
			Change::Messages(action) => self.agent_message_needs_approval(guild, action),
			Change::Account(action) => Self::agent_account_needs_approval(action),
			Change::CreateServer { .. } => true,
			Change::EditForum { edit, .. } => !edit.remove_tags.is_empty(),
			Change::Admin(action) => match &**action {
				Admin::DeleteEmoji { .. }
				| Admin::DeleteSticker { .. }
				| Admin::Kick { .. }
				| Admin::Ban { .. }
				| Admin::Prune { .. } => true,
				Admin::SetRole {
					role,
					assigned: true,
					..
				} => self.role_is_powerful(guild, *role),
				Admin::Invites(Invites::SetPaused { paused }) => !paused,
				// Renaming alone changes nothing about who can post where.
				Admin::Integrations(Integrations::EditWebhook {
					webhook, channel, ..
				}) => self
					.agent_listed(guild)
					.and_then(|listed| listed.webhook(*webhook))
					.is_none_or(|hook| hook.channel != Some(*channel)),
				Admin::Integrations(action) => action.write(),
				_ => false,
			},
			Change::EditChannel { .. }
			| Change::DuplicateChannel { .. }
			| Change::CreateInvite { .. }
			| Change::LoadServer
			| Change::LoadInvites => false,
		}
	}
	/// Whether holding the role gives something sensitive, in the server or in any channel.
	fn role_is_powerful(&self, guild: Id, role: Id) -> bool {
		self.current_role(guild, role)
			.is_none_or(|role| role.bits & POWERFUL != 0)
			|| self
				.permissions
				.channels
				.values()
				.filter(|channel| channel.guild == guild)
				.filter_map(|channel| channel.overwrites.as_ref())
				.flatten()
				.any(|row| row.id == role && row.allow & POWERFUL != 0)
	}
	/// Whether the entry grants something sensitive or drops a denial the channel has now.
	fn opens_access(&self, guild: Id, channel: Id, row: &Overwrite) -> bool {
		self.overwrite(guild, channel, row.id).map_or(true, |old| {
			let allowed = row.allow & !old.allow;
			allowed & POWERFUL != 0 || old.deny & !row.deny != 0 || row.id == guild && allowed != 0
		})
	}
	/// The target's current entry, empty when it has none.
	fn overwrite(&self, guild: Id, channel: Id, target: Id) -> Result<Overwrite, &'static str> {
		self.permissions
			.channels
			.get(&channel)
			.filter(|known| known.guild == guild)
			.and_then(|known| known.overwrites.as_ref())
			.map(|rows| {
				rows.iter()
					.find(|row| row.id == target)
					.copied()
					.unwrap_or(Overwrite {
						id: target,
						kind: 0,
						allow: 0,
						deny: 0,
					})
			})
			.ok_or("Serein has not loaded this channel's permissions yet. Try again shortly.")
	}
	/// The request number to pass to [`Self::take_agent_change`], with the command to send.
	pub fn request_agent_change(
		&mut self,
		guild: Id,
		mut change: Change,
	) -> Result<(u64, Command), &'static str> {
		if !self.demo && (self.auth != AuthState::Authenticated || !self.gateway_connected) {
			return Err("Serein is not connected to Discord. Try again shortly.");
		}
		if self.agent_change_pending() {
			return Err("Another change is running.");
		}
		self.check_agent_change(guild, &change)?;
		self.agent_changes.marking = None;
		match &mut change {
			Change::Messages(action) => self.complete_agent_message(action),
			Change::Account(action) => {
				self.complete_agent_account(guild, action);
				// What is unread now is what gets marked, not what arrives meanwhile.
				if **action == Account::MarkRead
					&& let Some(Command::MarkGuildRead { request, .. }) =
						self.prepare_mark_guild_read(guild)
				{
					self.agent_changes.marking = Some(request);
				}
			}
			_ => {}
		}
		self.agent_changes.sequence += 1;
		let request = self.agent_changes.sequence;
		self.agent_changes.pending = Some((request, guild));
		self.agent_changes.counting = match &change {
			Change::Admin(action) => match **action {
				Admin::Prune {
					days,
					execute: false,
				} => Some(days),
				_ => None,
			},
			_ => None,
		};
		self.agent_changes.finished = None;
		Ok((
			request,
			Command::AgentChange {
				guild,
				request,
				change: Box::new(change),
			},
		))
	}
	pub fn take_agent_change(&mut self, request: u64) -> Option<Result<Outcome, Failure>> {
		self.agent_changes
			.finished
			.take_if(|(finished, _)| *finished == request)
			.map(|(_, result)| result)
	}
	/// The connection dropped: a request already sent may still have worked.
	pub(crate) fn cancel_agent_change(&mut self) {
		if let Some((request, _)) = self.agent_changes.pending.take() {
			self.agent_changes.finished = Some((request, Err(Failure::Ambiguous)));
		}
		// Updates may be missed from here on, so agents list again.
		self.agent_changes.listed = Listed::default();
		self.agent_changes.known = agent_messages::Known::default();
		self.agent_changes.seen = agent_account::Seen::default();
	}
	/// Shows the confirmed change at once, so the agent can build on it before the Gateway
	/// repeats it.
	pub(crate) fn apply_agent_change(&mut self, event: Event) -> Result<(), &'static str> {
		let Event {
			guild,
			request,
			mut result,
		} = event;
		if matches!(&result, Ok(Outcome::Admin(result)) if !result.valid()) {
			result = Err(Failure::ProtocolAt("Discord's answer was too large."));
		}
		if self
			.agent_changes
			.pending
			.take_if(|pending| *pending == (request, guild))
			.is_none()
		{
			return Ok(());
		}
		let apply = |state: &mut Self, event| {
			state.apply(crate::Envelope {
				generation: state.generation,
				event,
			});
		};
		if let Some(marking) = self.agent_changes.marking.take() {
			let result = result.as_ref().map(|_| ()).map_err(|failure| *failure);
			let _ = self.apply_read_state(crate::read_state::Event::GuildAck {
				guild,
				request: marking,
				result,
			});
		}
		match &result {
			Ok(Outcome::Account { action, answer }) => {
				self.apply_agent_account(guild, action, answer);
			}
			// The Gateway repeats new messages and threads to every window.
			Ok(Outcome::Messages { action, answer }) => {
				self.agent_changes.known.remember(action, answer);
			}
			Ok(_) if self.guild(guild).is_none() => {}
			Ok(Outcome::Channel {
				channel,
				overwrites,
			}) => {
				apply(self, crate::Event::ChannelCreated((**channel).clone()));
				if let Some(overwrites) = overwrites {
					apply(
						self,
						crate::Event::Permissions(crate::permissions::Event::Channel {
							channel: channel.id,
							guild: Some(guild),
							overwrites: Patch::Value(overwrites.clone()),
						}),
					);
				}
			}
			Ok(Outcome::ChannelDeleted(channel)) => {
				apply(self, crate::Event::Unavailable(*channel));
			}
			Ok(Outcome::Roles { catalog, .. }) => {
				if let Some(mut metadata) = self.permissions.guilds.get(&guild).cloned() {
					metadata.roles = Some(
						catalog
							.items
							.iter()
							.map(server_roles::Role::permission_role)
							.collect(),
					);
					apply(
						self,
						crate::Event::Permissions(crate::permissions::Event::Guild(metadata)),
					);
				}
			}
			Ok(Outcome::Server(settings)) => {
				if let Some(known) = self.guilds.iter_mut().find(|known| known.id == guild) {
					known.name.clone_from(&settings.name);
					known.default_message_notifications =
						Some(settings.default_message_notifications);
				}
				self.invalidate_navigation();
			}
			Ok(Outcome::Post(post)) => {
				self.agent_changes.known.thread(post, true);
				// Without room for it here the post still exists; the forum's list loads it.
				if let Some(parent) = post.parent_id {
					let _ = self.insert_post(parent, post);
				}
			}
			Ok(Outcome::Admin(result)) => {
				let days = self.agent_changes.counting;
				self.agent_changes.listed.remember(guild, days, result);
			}
			Ok(Outcome::InviteCreated(_) | Outcome::Invites(_) | Outcome::ServerCreated(_)) => {}
			Err(failure) if failure.ends_session() => self.fail(*failure),
			Err(_) => {}
		}
		self.agent_changes.finished = Some((request, result));
		Ok(())
	}
}

fn distinct(rows: &[Overwrite]) -> bool {
	rows.iter().enumerate().all(|(index, row)| {
		row.id.0 != 0
			&& row.kind <= 1
			&& row.allow & row.deny == 0
			&& !rows[..index].iter().any(|other| other.id == row.id)
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Envelope, Event as StateEvent};

	const GUILD: Id = Id(2);
	const CHANNEL: Id = Id(20);

	/// A manager (role 3) below an admin role (6), in a channel @everyone cannot see.
	fn state() -> State {
		let role = |id, position, bits| p::Role {
			id: Id(id),
			bits,
			name: format!("role {id}"),
			color: 0,
			secondary_color: None,
			tertiary_color: None,
			position,
			hoist: false,
			managed: false,
		};
		let mut state = State {
			demo: true,
			user: Some(model::User {
				username: None,
				primary_guild: None,
				cosmetics: None,
				id: Id(1),
				name: "Synthetic".into(),
				avatar: None,
				discriminator: 0,
				kind: Default::default(),
				webhook: false,
			}),
			guilds: vec![model::Guild {
				banner: None,
				default_message_notifications: None,
				stickers: None,
				id: GUILD,
				name: "Synthetic".into(),
				icon: None,
				emojis: None,
				premium_tier: None,
				premium_subscription_count: None,
				premium_progress_bar_enabled: None,
			}],
			channels: vec![model::Channel {
				icon: None,
				last_message: None,
				owner: None,
				id: CHANNEL,
				guild: Some(GUILD),
				parent_id: None,
				position: 0,
				name: "staff".into(),
				kind: 0,
				recipients: Vec::new(),
				member_list_id: None,
				message_count: None,
				user_limit: None,
				bitrate: None,
				topic: None,
				slowmode: 0,
				tags: None,
			}],
			..State::default()
		};
		let manager = p::MANAGE_ROLES
			| p::MANAGE_CHANNELS
			| p::MANAGE_GUILD
			| p::VIEW_CHANNEL
			| p::SEND_MESSAGES;
		state
			.permissions
			.replace(p::Snapshot {
				guilds: vec![p::Guild {
					id: GUILD,
					owner: Some(Id(99)),
					roles: Some(vec![
						role(2, 0, 0),
						role(3, 3, manager),
						role(4, 1, 0),
						role(6, 5, p::ADMINISTRATOR),
					]),
					member: Some(p::Member {
						roles: vec![Id(3)],
						timeout_until: None,
					}),
				}],
				channels: vec![p::Channel {
					id: CHANNEL,
					guild: GUILD,
					overwrites: Some(vec![
						Overwrite {
							id: GUILD,
							kind: 0,
							allow: 0,
							deny: p::VIEW_CHANNEL,
						},
						Overwrite {
							id: Id(3),
							kind: 0,
							allow: p::VIEW_CHANNEL,
							deny: 0,
						},
					]),
				}],
			})
			.unwrap();
		state
	}
	fn grant(role: u64, bits: u128) -> Change {
		Change::EditRole {
			role: Id(role),
			edit: server_roles::Edit {
				permissions: Some(bits),
				permission_mask: bits,
				..Default::default()
			},
		}
	}
	fn overwrite(target: Id, allow: u128, deny: u128) -> Change {
		Change::SetOverwrite {
			channel: CHANNEL,
			row: Overwrite {
				id: target,
				kind: 0,
				allow,
				deny,
			},
		}
	}

	#[test]
	fn an_agent_cannot_exceed_the_users_own_rank_or_permissions() {
		let state = state();
		let check = |change| state.check_agent_change(GUILD, &change);
		assert_eq!(check(grant(4, p::SEND_MESSAGES)), Ok(()));
		assert_eq!(check(grant(4, p::BAN_MEMBERS)), Err(NO_PERMISSION));
		assert_eq!(check(grant(6, p::SEND_MESSAGES)), Err(NO_PERMISSION));
		assert_eq!(check(Change::DeleteRole(Id(6))), Err(NO_PERMISSION));
		let to = |position| Change::MoveRole {
			role: Id(4),
			position,
		};
		assert_eq!(check(to(2)), Ok(()));
		assert_eq!(check(to(3)), Err(NO_PERMISSION));
		assert_eq!(
			check(overwrite(Id(4), p::ADMINISTRATOR, 0)),
			Err(NO_PERMISSION)
		);
		// A channel ID of another server, or an invisible one, reveals nothing.
		assert_eq!(
			state.check_agent_change(Id(7), &Change::DeleteChannel(CHANNEL)),
			Err(MISSING_CHANNEL)
		);
		// Text that would read differently in the approval window is refused.
		let renamed = |name: &str| Change::EditChannel {
			channel: CHANNEL,
			edit: ChannelEdit {
				name: Some(name.into()),
				..Default::default()
			},
		};
		assert_eq!(check(renamed("general")), Ok(()));
		assert_eq!(check(renamed("a\u{202e}b")), Err(INVALID));
	}

	#[test]
	fn risky_changes_always_ask() {
		let state = state();
		// Inside a private category, with an @everyone entry replacing the inherited one.
		let create = |allow, deny| Change::CreateChannel {
			kind: ChannelKind::Text,
			edit: ChannelEdit {
				name: Some("new".into()),
				category: Patch::Value(CHANNEL),
				..Default::default()
			},
			overwrites: vec![Overwrite {
				id: GUILD,
				kind: 0,
				allow,
				deny,
			}],
		};
		for (change, asks) in [
			(grant(4, p::SEND_MESSAGES), false),
			(grant(4, p::MANAGE_ROLES), true),
			// The role already holds it, so nothing is granted.
			(grant(3, p::MANAGE_ROLES), false),
			(grant(GUILD.0, p::SEND_MESSAGES), true),
			(overwrite(Id(4), p::SEND_MESSAGES, 0), false),
			(overwrite(Id(4), p::MENTION_EVERYONE, 0), true),
			// Opening the private channel, by allowing or by dropping the denial.
			(overwrite(GUILD, p::VIEW_CHANNEL, 0), true),
			(overwrite(GUILD, 0, p::SEND_MESSAGES), true),
			(
				overwrite(GUILD, 0, p::VIEW_CHANNEL | p::SEND_MESSAGES),
				false,
			),
			(create(p::VIEW_CHANNEL, 0), true),
			(create(0, p::SEND_MESSAGES), true),
			(create(0, p::VIEW_CHANNEL | p::SEND_MESSAGES), false),
			(Change::DeleteChannel(CHANNEL), true),
			(
				Change::MoveRole {
					role: Id(3),
					position: 1,
				},
				true,
			),
			(
				Change::EditServer(Box::new(server_settings::Edit {
					verification_level: Some(0),
					..Default::default()
				})),
				true,
			),
		] {
			assert_eq!(
				state.agent_change_needs_approval(GUILD, &change),
				asks,
				"{change:?}"
			);
		}
	}

	#[test]
	fn members_and_apps_have_to_be_listed_and_sensitive_roles_ask() {
		let mut state = state();
		let admin = |action| Change::Admin(Box::new(action));
		let give = |user, role| {
			admin(Admin::SetRole {
				user: Id(user),
				role: Id(role),
				assigned: true,
			})
		};
		let list = |state: &mut State, user, roles: Vec<Id>| {
			let (request, _) = state
				.request_agent_change(GUILD, admin(Admin::LoadMembers(Default::default())))
				.unwrap();
			let mut known = state.user.clone().unwrap();
			known.id = Id(user);
			let member = server_admin::Member {
				user: known,
				nick: None,
				roles,
				joined_at: None,
				join_source: None,
				invite_code: None,
				flags: None,
				unusual_dm_until: None,
				timeout_until: None,
			};
			let page = server_admin::Members {
				items: vec![member],
				..Default::default()
			};
			state.apply(Envelope {
				generation: state.generation,
				event: StateEvent::AgentChange(Event {
					guild: GUILD,
					request,
					result: Ok(Outcome::Admin(Box::new(server_admin::Result::Members(
						page,
					)))),
				}),
			});
		};
		// Rank is unknown until the member is listed, here or in another server.
		assert!(state.check_agent_change(GUILD, &give(50, 4)).is_err());
		list(&mut state, 50, vec![Id(4)]);
		list(&mut state, 60, vec![Id(6)]);
		assert_eq!(state.check_agent_change(GUILD, &give(50, 4)), Ok(()));
		assert!(state.agent_listed(Id(7)).is_none());
		// Neither a member who ranks above the user, nor a role that does.
		for refused in [give(60, 4), give(50, 6), give(50, 3), give(50, GUILD.0)] {
			assert!(state.check_agent_change(GUILD, &refused).is_err());
		}
		// A role with nothing of its own may still hold power in one channel.
		assert!(!state.agent_change_needs_approval(GUILD, &give(50, 4)));
		state.apply(Envelope {
			generation: state.generation,
			event: StateEvent::Permissions(crate::permissions::Event::Channel {
				channel: CHANNEL,
				guild: Some(GUILD),
				overwrites: Patch::Value(vec![Overwrite {
					id: Id(4),
					kind: 0,
					allow: p::MANAGE_MESSAGES,
					deny: 0,
				}]),
			}),
		});
		assert!(state.agent_change_needs_approval(GUILD, &give(50, 4)));
		// Moderation needs its own permission, someone else as target, and a lower rank.
		let kick = |user| admin(Admin::Kick { user: Id(user) });
		assert_eq!(
			state.check_agent_change(GUILD, &kick(50)),
			Err(NO_PERMISSION)
		);
		assert!(state.agent_change_needs_approval(GUILD, &kick(50)));
		// A webhook's address is not offered, even to the owner.
		state.permissions.guilds.get_mut(&GUILD).unwrap().owner = Some(Id(1));
		state.permissions.clear_cache();
		assert_eq!(state.check_agent_change(GUILD, &kick(50)), Ok(()));
		assert!(state.check_agent_change(GUILD, &kick(1)).is_err());
		// Administrators cannot be timed out, whoever asks.
		let timeout = |user| {
			admin(Admin::Timeout {
				user: Id(user),
				seconds: Some(60),
			})
		};
		assert_eq!(state.check_agent_change(GUILD, &timeout(50)), Ok(()));
		assert!(state.check_agent_change(GUILD, &timeout(60)).is_err());
		// The user approves a prune by its count, so it has to be known for the same days.
		let prune = |days, execute| admin(Admin::Prune { days, execute });
		assert!(state.check_agent_change(GUILD, &prune(7, true)).is_err());
		let (request, _) = state.request_agent_change(GUILD, prune(7, false)).unwrap();
		state.apply(Envelope {
			generation: state.generation,
			event: StateEvent::AgentChange(Event {
				guild: GUILD,
				request,
				result: Ok(Outcome::Admin(Box::new(server_admin::Result::Pruned(
					Some(3),
				)))),
			}),
		});
		assert_eq!(state.check_agent_change(GUILD, &prune(7, true)), Ok(()));
		assert!(state.check_agent_change(GUILD, &prune(1, true)).is_err());
		assert!(state.agent_change_needs_approval(GUILD, &prune(7, true)));
		let address = admin(Admin::Integrations(Integrations::CopyWebhookUrl {
			scope: None,
			webhook: Id(9),
			channel: CHANNEL,
		}));
		assert_eq!(state.check_agent_change(GUILD, &address), Err(NOT_OFFERED));
		// Updates may be missed while disconnected, so the list does not outlive it.
		state.cancel_agent_change();
		assert!(state.check_agent_change(GUILD, &give(50, 4)).is_err());
	}

	#[test]
	fn posts_follow_the_forums_rules_and_mentions_always_ask() {
		let mut state = state();
		let forum = &mut state.channels[0];
		forum.kind = 15;
		forum.tags = Some(Box::new(model::forum::Tags {
			available: vec![model::forum::Tag {
				id: Id(70),
				name: "guide".into(),
				moderated: false,
				emoji_id: None,
				emoji_name: None,
			}],
			required: true,
			..Default::default()
		}));
		let post = |content: &str, tags: &[u64]| Change::CreatePost {
			channel: CHANNEL,
			title: "Welcome".into(),
			content: content.into(),
			tags: tags.iter().copied().map(Id).collect(),
		};
		let check = |state: &State, change| state.check_agent_change(GUILD, &change);
		assert_eq!(check(&state, post("hello", &[70])), Ok(()));
		assert!(check(&state, post("hello", &[])).is_err());
		assert!(check(&state, post("hello", &[71])).is_err());
		assert!(check(&state, post(" ", &[70])).is_err());
		assert!(check(&state, post(&"a".repeat(2001), &[70])).is_err());
		for (content, asks) in [("hello", false), ("hi @everyone", true), ("hi <@&4>", true)] {
			assert_eq!(
				state.agent_change_needs_approval(GUILD, &post(content, &[70])),
				asks
			);
		}
		// A confirmed post appears, without taking the user to it.
		let (request, _) = state
			.request_agent_change(GUILD, post("hello", &[70]))
			.unwrap();
		let mut created = state.channels[0].clone();
		(created.id, created.kind, created.parent_id) = (Id(90), 11, Some(CHANNEL));
		let generation = state.generation;
		state.apply(Envelope {
			generation,
			event: StateEvent::AgentChange(Event {
				guild: GUILD,
				request,
				result: Ok(Outcome::Post(Box::new(created))),
			}),
		});
		assert_eq!(state.forum_posts(CHANNEL).len(), 1);
		assert!(state.posting.created.is_none());
		state.channels[0].kind = 0;
		assert!(check(&state, post("hello", &[])).is_err());
	}

	#[test]
	fn a_lost_connection_leaves_the_outcome_unknown_and_late_answers_are_ignored() {
		let mut state = state();
		let (request, _) = state
			.request_agent_change(GUILD, grant(4, p::SEND_MESSAGES))
			.unwrap();
		assert!(
			state
				.request_agent_change(GUILD, Change::LoadServer)
				.is_err()
		);
		state.cancel_agent_change();
		let generation = state.generation;
		state.apply(Envelope {
			generation,
			event: StateEvent::AgentChange(Event {
				guild: GUILD,
				request,
				result: Ok(Outcome::ChannelDeleted(CHANNEL)),
			}),
		});
		assert!(state.channel(CHANNEL).is_some());
		assert!(matches!(
			state.take_agent_change(request),
			Some(Err(Failure::Ambiguous))
		));
	}

	#[test]
	fn messages_are_read_before_they_are_touched_and_mentions_ask() {
		let mut state = state();
		let act = |action| Change::Messages(Box::new(action));
		let message = |id, author| {
			let mut message = crate::tests::message(id);
			message.channel = CHANNEL;
			message.author.id = Id(author);
			message
		};
		let page = vec![message(31, 50), message(30, 1)];
		let delete = |id| {
			act(Messages::Delete {
				channel: CHANNEL,
				message: Id(id),
			})
		};
		let edit = |id| {
			act(Messages::Edit {
				channel: CHANNEL,
				message: Id(id),
				content: "new".into(),
			})
		};
		assert!(state.check_agent_change(GUILD, &delete(30)).is_err());
		let read = act(Messages::Read {
			channel: CHANNEL,
			before: None,
		});
		let Change::Messages(action) = read.clone() else {
			unreachable!()
		};
		// Reading needs the permission to; the manager role lacks it at first.
		assert!(state.check_agent_change(GUILD, &read).is_err());
		let guild = state.permissions.guilds.get_mut(&GUILD).unwrap();
		for role in guild.roles.iter_mut().flatten() {
			if role.id == Id(3) {
				role.bits |= p::READ_MESSAGE_HISTORY;
			}
		}
		state.permissions.clear_cache();
		let (request, _) = state.request_agent_change(GUILD, read).unwrap();
		state.apply(Envelope {
			generation: state.generation,
			event: StateEvent::AgentChange(Event {
				guild: GUILD,
				request,
				result: Ok(Outcome::Messages {
					action,
					answer: Answer::Messages {
						messages: page,
						more: false,
					},
				}),
			}),
		});
		let check = |change| state.check_agent_change(GUILD, &change);
		assert_eq!(check(edit(30)), Ok(()));
		assert_eq!(check(delete(30)), Ok(()));
		// Someone else's message cannot be edited, nor deleted without the permission.
		assert!(check(edit(31)).is_err());
		assert!(check(delete(31)).is_err());
		// The same ID in another server reveals nothing.
		assert!(state.check_agent_change(Id(7), &delete(30)).is_err());
		// A filter could reach a channel the user did not open to the agent.
		let search = |query: &str| {
			act(Messages::Search {
				channel: CHANNEL,
				query: query.into(),
				before: None,
			})
		};
		assert_eq!(check(search("hello")), Ok(()));
		assert!(check(search("hello in:21")).is_err());
		let send = |content: &str, ping| {
			act(Messages::Send {
				channel: CHANNEL,
				content: content.into(),
				reply: Some(Id(31)),
				ping,
				image: None,
			})
		};
		for (change, asks) in [
			(send("hello", false), false),
			(send("hello", true), true),
			(send("hello <@50>", false), true),
			(send("hello <@&4>", false), true),
			(send("@everyone", false), true),
			(delete(30), true),
			(act(Messages::DeleteThread(Id(40))), true),
		] {
			assert_eq!(state.agent_change_needs_approval(GUILD, &change), asks);
		}
	}
}

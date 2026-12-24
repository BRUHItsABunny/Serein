//! Server changes a paired agent asks for: what they are, whether this account may make them,
//! and which ones always need the user's approval. One runs at a time, apart from the settings
//! screens' own requests, and none is ever repeated automatically.
use crate::{
	Command, State,
	auth::{AuthState, Failure},
	channel_actions::valid_name,
	server_actions::InviteOptions,
};
use model::{
	Id, Patch,
	agent_access::Area,
	permissions::{self as p, Overwrite},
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

#[derive(Clone, Debug, PartialEq, Eq)]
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
	/// Reads that need Discord; they follow the same access setting as changes.
	LoadServer,
	LoadInvites,
}
impl Change {
	/// Every area whose setting must admit this change.
	pub fn areas(&self) -> &'static [Area] {
		match self {
			Self::CreateChannel { overwrites, .. } if !overwrites.is_empty() => {
				&[Area::Channels, Area::Roles]
			}
			Self::CreateChannel { .. } | Self::EditChannel { .. } | Self::DeleteChannel(_) => {
				&[Area::Channels]
			}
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
		}
	}
	pub fn write(&self) -> bool {
		!matches!(self, Self::LoadServer | Self::LoadInvites)
	}
}

/// Text the user may be asked to approve must look like what is sent.
fn plain(text: &str) -> bool {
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
			Self::ChannelDeleted(_) => 0,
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

#[derive(Default)]
pub struct Tracker {
	sequence: u64,
	pending: Option<(u64, Id)>,
	finished: Option<(u64, Result<Outcome, Failure>)>,
}

const MISSING_CHANNEL: &str = "No such channel in this server, or the user cannot see it.";
const NO_PERMISSION: &str = "The user's own Discord permissions do not allow this.";
const INVALID: &str = "A value is out of range or does not apply to this kind of channel.";

impl State {
	pub fn agent_change_pending(&self) -> bool {
		self.agent_changes.pending.is_some()
	}
	/// Why this account cannot make the change now. Discord stays authoritative.
	pub fn check_agent_change(&self, guild: Id, change: &Change) -> Result<(), &'static str> {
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
			Change::LoadServer | Change::LoadInvites => permitted(self.can_manage_guild(guild)),
		}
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
			Change::CreatePost { content, .. } => ["@everyone", "@here", "<@"]
				.iter()
				.any(|mention| content.contains(mention)),
			Change::EditChannel { .. }
			| Change::CreateInvite { .. }
			| Change::LoadServer
			| Change::LoadInvites => false,
		}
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
		change: Change,
	) -> Result<(u64, Command), &'static str> {
		if !self.demo && (self.auth != AuthState::Authenticated || !self.gateway_connected) {
			return Err("Serein is not connected to Discord. Try again shortly.");
		}
		if self.agent_change_pending() {
			return Err("Another change is running.");
		}
		self.check_agent_change(guild, &change)?;
		self.agent_changes.sequence += 1;
		let request = self.agent_changes.sequence;
		self.agent_changes.pending = Some((request, guild));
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
	}
	/// Shows the confirmed change at once, so the agent can build on it before the Gateway
	/// repeats it.
	pub(crate) fn apply_agent_change(&mut self, event: Event) -> Result<(), &'static str> {
		let Event {
			guild,
			request,
			result,
		} = event;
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
		match &result {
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
				// Without room for it here the post still exists; the forum's list loads it.
				if let Some(parent) = post.parent_id {
					let _ = self.insert_post(parent, post);
				}
			}
			Ok(Outcome::InviteCreated(_) | Outcome::Invites(_)) => {}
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
			}],
			channels: vec![model::Channel {
				icon: None,
				last_message: None,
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
}

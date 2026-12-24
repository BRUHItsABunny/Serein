//! What paired agents do for the account itself rather than inside one server: the user's
//! profile, status, server list and notifications.
use crate::{
	State,
	agent_changes::plain,
	channel_actions::{Action as ChannelAction, Mute},
	server_actions::NotificationOptions,
};
use model::{
	Id, PresenceStatus, ProfileEdit, ServerProfileEdit, UserProfile,
	agent_access::Area,
	guild_folders::{Folder, Settings},
	permissions as p,
};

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
		!matches!(self, Self::LoadProfile { .. })
	}
	pub fn areas(&self) -> &'static [Area] {
		&[Area::Profile]
	}
	/// Whether it takes a server (`true`), belongs to the whole account, or can do either.
	pub fn on_server(&self) -> Option<bool> {
		match self {
			Self::LoadProfile { .. } => None,
			Self::EditProfile { .. } | Self::SetStatus { .. } | Self::ArrangeServers { .. } => {
				Some(false)
			}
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
	Done,
}
impl Answer {
	pub fn bytes(&self) -> usize {
		match self {
			Self::Profile(profile) => profile.bytes(),
			Self::Folders(settings) => settings.heap_bytes(),
			_ => 0,
		}
	}
}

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
			Action::MarkRead => self
				.can_mark_guild_read(guild)
				.then_some(())
				.ok_or("Nothing here is unread."),
			// Handled above.
			Action::ChannelNotifications { .. } | Action::MuteChannel { .. } => Err(OUT_OF_RANGE),
		}
	}
	/// Whether the user must approve it however much the agent may do alone.
	pub(crate) fn agent_account_needs_approval(_action: &Action) -> bool {
		false
	}
	pub(crate) fn complete_agent_account(&self, action: &mut Action) {
		if let Action::LoadProfile { user }
		| Action::EditProfile { user, .. }
		| Action::EditServerProfile { user, .. } = action
			&& let Some(own) = &self.user
		{
			*user = own.id;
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

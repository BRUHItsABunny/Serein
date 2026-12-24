//! What a paired agent does for the user's own account, over the same requests as the app's own
//! profile, server list and notification screens. Every write is sent once.
use crate::{DiscordApi, Failure};
use client_core::{
	agent_account::{Action, Answer},
	channel_actions::Outcome as ChannelOutcome,
	server_actions::Action as ServerAction,
};
use model::{Id, guild_folders::Settings};

impl DiscordApi {
	pub(super) async fn agent_account(
		&self,
		guild: Id,
		action: &Action,
	) -> Result<Answer, Failure> {
		if let Some((channel, change)) = action.channel_action() {
			return match self.channel_action(guild, channel, &change).await? {
				ChannelOutcome::Preferences {
					muted,
					level,
					mute_until,
				} => Ok(Answer::Channel {
					muted,
					level,
					mute_until,
				}),
				_ => Err(Failure::Ambiguous),
			};
		}
		match action {
			Action::LoadProfile { user } if guild.0 == 0 => {
				self.edit_profile(*user, None).await.map(Answer::Profile)
			}
			Action::LoadProfile { user } => self
				.edit_server_profile(*user, guild, None)
				.await
				.map(Answer::Profile),
			Action::EditProfile { user, edit } => self
				.edit_profile(*user, Some((**edit).clone()))
				.await
				.map(Answer::Profile),
			Action::EditServerProfile { user, edit } => self
				.edit_server_profile(*user, guild, Some((**edit).clone()))
				.await
				.map(Answer::Profile),
			// The app's own connection sends it once this is confirmed.
			Action::SetStatus { .. } => Ok(Answer::Done),
			Action::ArrangeServers { base, folders } => {
				let settings = Settings {
					folders: folders.clone(),
					version: base.version,
				};
				self.save_guild_folders(base.clone(), settings)
					.await
					.map(Answer::Folders)
			}
			Action::ServerNotifications(options) => {
				let options = *options;
				self.server_action(ServerAction::Notifications { guild, options })
					.await
					.map(|_| Answer::Done)
			}
			Action::MarkRead => self.mark_guild_read(guild).await.map(|()| Answer::Done),
			Action::ChannelNotifications { .. } | Action::MuteChannel { .. } => {
				Err(Failure::Protocol)
			}
		}
	}
}

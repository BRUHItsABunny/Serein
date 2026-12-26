//! What a paired agent does for the user's own account, over the same requests as the app's own
//! profile, server list and notification screens. Every write is sent once.
use crate::{DiscordApi, Failure};
use client_core::{
	Event,
	agent_account::{Action, Answer},
	agent_messages::nonce,
	channel_actions::Outcome as ChannelOutcome,
	interactions::{Data, Request},
	server_actions::Action as ServerAction,
	user_actions::Action as Person,
};
use model::{Id, guild_folders::Settings};

/// Only a person may answer one, so the agent has to leave this to the user.
const CAPTCHA: Failure = Failure::ProtocolAt(
	"Discord asks for a captcha, which only the user can solve. They have to do this in Serein themselves.",
);

impl DiscordApi {
	pub(super) async fn agent_account(
		&self,
		guild: Id,
		request: u64,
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
			Action::Person(action) => self.agent_person(action).await,
			Action::Group { channel, edit } => self
				.group_action(edit.action(*channel))
				.await
				.map(|_| Answer::Done),
			Action::LoadInvite(code) => self
				.invite(code)
				.await
				.map(|preview| Answer::Invite(Box::new(preview))),
			Action::JoinServer(code) => match self.join_invite(code, request, None).await {
				Event::JoinInvite { result, .. } => result.map(Answer::Joined),
				Event::InviteChallenge { .. } => Err(CAPTCHA),
				_ => Err(Failure::Ambiguous),
			},
			Action::LeaveServer => self
				.server_action(ServerAction::Leave(guild))
				.await
				.map(|_| Answer::Done),
			Action::DeleteServer => self
				.server_action(ServerAction::Delete(guild))
				.await
				.map(|_| Answer::Done),
			Action::LoadCommands { channel, .. } => self
				.application_commands(*channel, Some(guild), true)
				.await
				// A partial guild catalog is not clean, so agents get no commands from it.
				.and_then(|(commands, partial)| match partial {
					Some(failure) => Err(failure),
					None => Ok(Answer::Commands(commands.into())),
				}),
			Action::RunCommand {
				channel,
				invocation,
				..
			} => {
				let invocation = invocation.clone().ok_or(Failure::Protocol)?;
				let application = invocation.command.application_id;
				let data = Data::ApplicationCommand { invocation };
				self.agent_interaction(guild, request, *channel, application, None, data)
					.await
			}
			Action::PressButton {
				channel,
				message,
				button,
				target,
			} => {
				let (application, flags) = target.ok_or(Failure::Protocol)?;
				let data = Data::Component {
					custom_id: button.clone(),
					component_type: 2,
					values: Vec::new(),
				};
				let message = Some((*message, flags));
				self.agent_interaction(guild, request, *channel, application, message, data)
					.await
			}
			Action::ChannelNotifications { .. } | Action::MuteChannel { .. } => {
				Err(Failure::Protocol)
			}
		}
	}
	async fn agent_person(&self, action: &Person) -> Result<Answer, Failure> {
		let mut challenge = None;
		let result = match action {
			Person::LoadNote(user) => self.user_note(*user).await.map(Answer::Note),
			Person::OpenDm(user) => self
				.open_dm(*user, None, Some(&mut challenge))
				.await
				.map(|channel| Answer::Conversation(Box::new(channel))),
			Person::CreateGroup { recipients } => self
				.create_group(recipients)
				.await
				.map(|channel| Answer::Conversation(Box::new(channel))),
			action => self
				.user_action(action, None, Some(&mut challenge))
				.await
				.map(|()| Answer::Done),
		};
		if challenge.is_some() {
			return Err(CAPTCHA);
		}
		result
	}
	/// The app answers later, as a message that arrives over the Gateway.
	async fn agent_interaction(
		&self,
		guild: Id,
		request: u64,
		channel_id: Id,
		application_id: Id,
		message: Option<(Id, u64)>,
		data: Data,
	) -> Result<Answer, Failure> {
		let request = Request {
			request,
			nonce: nonce(request),
			application_id,
			channel_id,
			guild_id: Some(guild),
			message_id: message.map(|(id, _)| id),
			message_flags: message.map_or(0, |(_, flags)| flags),
			data,
		};
		self.interaction(&request, None)
			.await
			.map(|()| Answer::Done)
	}
}

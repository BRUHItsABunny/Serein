//! Reads and writes messages and threads for a paired agent. Message routes are documented for
//! bots; search and thread lists are unofficial normal-user routes. Every write is sent once.
use crate::{DiscordApi, Failure, MessageDto, allowed_mentions, decode, upload};
use client_core::{
	Command, Event, Reply,
	agent_messages::{Action, Answer, TOO_LARGE, ThreadEdit, nonce},
	channel_actions::{Action as ChannelAction, Outcome as ChannelOutcome},
	polls,
	search::Outcome as Search,
};
use model::{Id, Message, archives, forum::PAGE_SIZE};
use wreq::Method;

const PAGE: usize = 50;

impl DiscordApi {
	pub(super) async fn agent_message(
		&self,
		guild: Id,
		request: u64,
		action: &Action,
	) -> Result<Answer, Failure> {
		let search = |result: Search| match result {
			Search::Page(page) => Answer::Found(page),
			Search::Pins(page) => Answer::Pins(page),
			Search::Indexing => Answer::Indexing,
		};
		match action {
			Action::Read { channel, before } => {
				match self.history(*channel, *before, None, request).await {
					Event::History { messages, .. } => Ok(Answer::Messages {
						more: messages.len() == PAGE,
						messages,
					}),
					Event::Unavailable(_) => Err(Failure::Forbidden),
					Event::Failure(Failure::Capacity) => Err(TOO_LARGE),
					Event::Failure(failure) => Err(failure),
					_ => Err(Failure::Protocol),
				}
			}
			Action::Search {
				channel,
				query,
				before,
			} => {
				// A private conversation has its own search, with no channel to filter by.
				let server = Some(guild).filter(|guild| guild.0 != 0);
				let query = match server {
					Some(_) => format!("{query} in:{channel}"),
					None => query.clone(),
				};
				let answer = search(
					self.search(*channel, server, &query, *before, 0, false)
						.await?,
				);
				match answer {
					// Discord applies the channel filter; nothing else may slip through.
					Answer::Found(page) if page.hits.iter().any(|hit| hit.channel != *channel) => {
						Err(Failure::Protocol)
					}
					answer => Ok(answer),
				}
			}
			Action::Pins { channel, before } => self.pins(*channel, *before).await.map(search),
			Action::Threads {
				channel,
				archived: false,
				page,
			} => {
				let offset = page
					.map_or(Ok(0), usize::try_from)
					.map_err(|_| Failure::Protocol)?;
				let page = self.forum_posts(*channel, guild, offset).await?;
				Ok(Answer::Threads {
					threads: page.threads,
					next: page
						.more
						.then(|| i128::try_from(offset + PAGE_SIZE).ok())
						.flatten(),
				})
			}
			Action::Threads {
				channel,
				archived: true,
				page,
			} => {
				let before = page.map(archives::Cursor::Time);
				let page = self
					.archives(*channel, guild, archives::Kind::Public, before)
					.await?;
				Ok(Answer::Threads {
					threads: page.threads,
					next: match page.next {
						Some(archives::Cursor::Time(at)) => Some(at),
						_ => None,
					},
				})
			}
			Action::Send {
				channel,
				content,
				reply,
				ping,
				image,
			} => {
				let reply = reply.map(|id| {
					let mut reply = Reply::to(id);
					reply.mention = *ping;
					reply
				});
				let nonce = nonce(request);
				let message = match image {
					None => {
						self.send_message(*channel, content, &nonce, reply, None, None)
							.await?
					}
					Some(png) => {
						let mut source =
							upload::Source::pasted_png(png.clone()).map_err(Failure::ProtocolAt)?;
						// The folder's file name stays private.
						source.anonymise("image");
						let (progress, _) = tokio::sync::watch::channel(upload::Status::Preparing);
						let (_cancel, cancelled) = tokio::sync::watch::channel(false);
						let command = Command::Send {
							sticker: None,
							channel: *channel,
							content: content.clone(),
							nonce,
							reply,
						};
						match self
							.upload_message(command, source, progress, cancelled)
							.await
						{
							Event::SendResult { result, .. } => result?,
							Event::Failure(failure) => return Err(failure),
							_ => return Err(Failure::Ambiguous),
						}
					}
				};
				in_channel(message, *channel)
			}
			Action::Poll { channel, poll } => {
				let request = polls::Request {
					channel: *channel,
					message: None,
					request,
					nonce: nonce(request),
					action: polls::Action::Create(poll.clone()),
				};
				in_channel(self.poll(request).await?, *channel)
			}
			Action::Edit {
				channel,
				message,
				content,
			} => {
				let body = serde_json::json!({
					"content": content,
					"allowed_mentions": allowed_mentions(content, None),
				});
				let bytes = self
					.request(
						Method::PATCH,
						&format!("/channels/{channel}/messages/{message}"),
						Some(body),
					)
					.await?;
				let saved = decode::<MessageDto>(&bytes)
					.map_err(|_| Failure::Ambiguous)?
					.into_model();
				if saved.id != *message {
					return Err(Failure::Ambiguous);
				}
				in_channel(saved, *channel)
			}
			Action::Delete { channel, message } => {
				let path = format!("/channels/{channel}/messages/{message}");
				self.request(Method::DELETE, &path, None).await?;
				Ok(Answer::Done)
			}
			Action::React {
				channel,
				message,
				emoji,
				add,
			} => {
				let path =
					crate::reaction_path(*channel, *message, emoji).ok_or(Failure::Protocol)?;
				let method = if *add { Method::PUT } else { Method::DELETE };
				self.request(method, &path, None).await?;
				Ok(Answer::Done)
			}
			Action::Pin {
				channel,
				message,
				pinned,
			} => {
				let path = format!("/channels/{channel}/messages/pins/{message}");
				let method = if *pinned { Method::PUT } else { Method::DELETE };
				self.request(method, &path, None).await?;
				Ok(Answer::Done)
			}
			Action::StartThread {
				channel,
				message,
				name,
			} => {
				let action = ChannelAction::CreateThread {
					name: name.trim().to_owned(),
					message: *message,
				};
				self.agent_thread(guild, *channel, action).await
			}
			Action::EditThread { thread, edit } => {
				let action = match edit {
					ThreadEdit::Rename(name) => ChannelAction::PostRename(name.trim().to_owned()),
					ThreadEdit::Archive(on) => ChannelAction::PostArchive(*on),
					ThreadEdit::Lock(on) => ChannelAction::PostLock(*on),
					ThreadEdit::Pin(on) => ChannelAction::PostPin(*on),
				};
				self.agent_thread(guild, *thread, action).await
			}
			Action::DeleteThread(thread) => {
				self.agent_thread(guild, *thread, ChannelAction::Delete)
					.await
			}
		}
	}
	async fn agent_thread(
		&self,
		guild: Id,
		channel: Id,
		action: ChannelAction,
	) -> Result<Answer, Failure> {
		match self.channel_action(guild, channel, &action).await? {
			ChannelOutcome::Post { channel, .. } | ChannelOutcome::Channel { channel, .. } => {
				Ok(Answer::Thread(channel))
			}
			ChannelOutcome::Deleted => Ok(Answer::Done),
			_ => Err(Failure::Ambiguous),
		}
	}
}

fn in_channel(message: Message, channel: Id) -> Result<Answer, Failure> {
	if message.channel == channel {
		Ok(Answer::Message(Box::new(message)))
	} else {
		Err(Failure::Ambiguous)
	}
}

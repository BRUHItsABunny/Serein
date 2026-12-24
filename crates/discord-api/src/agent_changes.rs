//! Sends one agent-requested change over documented routes and confirms what Discord answers.
//! Normal-user interoperability is unverified. A write is attempted once.
use crate::{DiscordApi, Failure, channel_actions::channel_result};
use client_core::{
	agent_changes::{Change, ChannelEdit, Event, Outcome},
	channel_actions::{Action as ChannelAction, Outcome as ChannelOutcome},
	guild_creation,
	server_actions::Action as ServerAction,
};
use model::{
	Id, Patch, permissions::Overwrite, server_invites::Action as InviteAction, server_roles,
};
use serde_json::{Value, json};
use wreq::Method;

const MAX_CHANNEL_BYTES: usize = 64 * 1024;
const REJECTED: Failure = Failure::ProtocolAt(
	"Discord rejected the request or answered unexpectedly. Read the server again before retrying.",
);

impl DiscordApi {
	pub(super) async fn agent_change(&self, guild: Id, request: u64, change: &Change) -> Event {
		let result = self.run_agent_change(guild, request, change).await;
		Event {
			guild,
			request,
			result: result.map_err(|failure| match failure {
				Failure::Protocol => REJECTED,
				// An oversized answer to one agent must not end the user's session.
				Failure::Capacity if change.write() => Failure::Ambiguous,
				Failure::Capacity => Failure::ProtocolAt("Discord's answer was too large."),
				failure => failure,
			}),
		}
	}
	async fn run_agent_change(
		&self,
		guild: Id,
		request: u64,
		change: &Change,
	) -> Result<Outcome, Failure> {
		if !change.fits(guild) {
			return Err(Failure::Protocol);
		}
		match change {
			Change::CreateChannel {
				kind,
				edit,
				overwrites,
			} => {
				let mut body = channel_body(edit);
				body["type"] = kind.wire_kind().into();
				let mut rows = Vec::new();
				if let Patch::Value(category) = edit.category {
					// Discord does not copy a category's permissions to a channel created in it.
					let (parent, inherited) = self.agent_channel(guild, category).await?;
					rows = inherited
						.filter(|_| parent.kind == 4)
						.ok_or(Failure::Protocol)?;
				}
				rows.retain(|row| !overwrites.iter().any(|new| new.id == row.id));
				rows.extend(overwrites);
				if !rows.is_empty() {
					body["permission_overwrites"] = rows.iter().map(overwrite_body).collect();
				}
				let bytes = self
					.request_limited(
						Method::POST,
						&format!("/guilds/{guild}/channels"),
						Some(body),
						MAX_CHANNEL_BYTES,
					)
					.await?;
				confirmed(&bytes, guild, None)
					.filter(|(channel, _)| channel.kind == kind.wire_kind())
					.map(outcome)
					.ok_or(Failure::Ambiguous)
			}
			Change::EditChannel { channel, edit } => {
				let bytes = self
					.request_limited(
						Method::PATCH,
						&format!("/channels/{channel}"),
						Some(channel_body(edit)),
						MAX_CHANNEL_BYTES,
					)
					.await?;
				confirmed(&bytes, guild, Some(*channel))
					.map(outcome)
					.ok_or(Failure::Ambiguous)
			}
			Change::DeleteChannel(channel) => {
				let bytes = self
					.request_limited(
						Method::DELETE,
						&format!("/channels/{channel}"),
						None,
						MAX_CHANNEL_BYTES,
					)
					.await?;
				confirmed(&bytes, guild, Some(*channel))
					.map(|_| Outcome::ChannelDeleted(*channel))
					.ok_or(Failure::Ambiguous)
			}
			Change::SetOverwrite { channel, row } => {
				let mut body = overwrite_body(row);
				body.as_object_mut().map(|body| body.remove("id"));
				self.write_overwrite(guild, *channel, row.id, Some(body), |saved| {
					saved.is_some_and(|saved| (saved.allow, saved.deny) == (row.allow, row.deny))
				})
				.await
			}
			Change::ClearOverwrite { channel, target } => {
				self.write_overwrite(guild, *channel, *target, None, |saved| saved.is_none())
					.await
			}
			Change::CreateRole(edit) => {
				self.agent_role(guild, server_roles::Action::Create(edit.clone()))
					.await
			}
			Change::EditRole { role, edit } => {
				let edit = edit.clone();
				self.agent_role(guild, server_roles::Action::Edit { id: *role, edit })
					.await
			}
			Change::MoveRole { role, position } => {
				let (id, position) = (*role, *position);
				self.agent_role(guild, server_roles::Action::Move { id, position })
					.await
			}
			Change::DeleteRole(role) => {
				self.agent_role(guild, server_roles::Action::Delete(*role))
					.await
			}
			Change::EditServer(edit) => self
				.update_server_settings(guild, Some(edit))
				.await
				.map(Outcome::Server),
			Change::LoadServer => self
				.update_server_settings(guild, None)
				.await
				.map(Outcome::Server),
			Change::CreateInvite { channel, options } => self
				.server_action(ServerAction::CreateInvite {
					guild,
					channel: *channel,
					options: *options,
				})
				.await?
				.map(Outcome::InviteCreated)
				.ok_or(Failure::Ambiguous),
			Change::RevokeInvite(code) => self
				.server_invite_action(guild, &InviteAction::Revoke { code: code.clone() })
				.await
				.map(Outcome::Invites),
			Change::CreatePost {
				channel,
				title,
				content,
				tags,
			} => self
				.create_post(
					*channel,
					guild,
					(title, tags),
					model::message_options::starter(content),
					None,
				)
				.await
				.map(|post| Outcome::Post(Box::new(post))),
			Change::EditForum { channel, edit } => {
				let ChannelOutcome::Details(before) = self
					.channel_action(guild, *channel, &ChannelAction::Load)
					.await?
				else {
					return Err(Failure::Protocol);
				};
				let mut after = before.clone();
				let forum = after.forum.as_mut().ok_or(Failure::Protocol)?;
				edit.apply(forum).map_err(Failure::ProtocolAt)?;
				self.channel_action(guild, *channel, &ChannelAction::Edit { before, after })
					.await
					.and_then(channel_outcome)
			}
			Change::DuplicateChannel { channel, name } => {
				let name = name.trim().to_owned();
				self.channel_action(guild, *channel, &ChannelAction::Duplicate { name })
					.await
					.and_then(channel_outcome)
			}
			Change::Admin(action) => self
				.server_admin_action(guild, action)
				.await
				.map(|result| Outcome::Admin(Box::new(result))),
			Change::Messages(action) => {
				self.agent_message(guild, request, action)
					.await
					.map(|answer| Outcome::Messages {
						action: action.clone(),
						answer,
					})
			}
			Change::Account(action) => {
				self.agent_account(guild, request, action)
					.await
					.map(|answer| Outcome::Account {
						action: action.clone(),
						answer,
					})
			}
			Change::CreateServer { name, icon } => {
				let request = guild_creation::Request::new(name.clone(), icon.clone())
					.ok_or(Failure::Protocol)?;
				self.create_guild(&request)
					.await
					.map(Outcome::ServerCreated)
			}
			Change::LoadInvites => self
				.server_invite_action(guild, &InviteAction::Load)
				.await
				.map(Outcome::Invites),
		}
	}
	async fn agent_role(
		&self,
		guild: Id,
		action: server_roles::Action,
	) -> Result<Outcome, Failure> {
		match self.server_role_action(guild, &action).await? {
			server_roles::Result::Catalog { catalog, selected } => {
				Ok(Outcome::Roles { catalog, selected })
			}
			server_roles::Result::Members { .. } => Err(Failure::Protocol),
		}
	}
	async fn agent_channel(
		&self,
		guild: Id,
		channel: Id,
	) -> Result<(Box<model::Channel>, Option<Vec<Overwrite>>), Failure> {
		let bytes = self
			.request_limited(
				Method::GET,
				&format!("/channels/{channel}"),
				None,
				MAX_CHANNEL_BYTES,
			)
			.await?;
		confirmed(&bytes, guild, Some(channel)).ok_or(Failure::Protocol)
	}
	/// Writes one entry only, so a change made meanwhile to another entry survives. The routes
	/// answer without content; a read confirms the result.
	async fn write_overwrite(
		&self,
		guild: Id,
		channel: Id,
		target: Id,
		body: Option<Value>,
		saved: impl Fn(Option<&Overwrite>) -> bool,
	) -> Result<Outcome, Failure> {
		let method = if body.is_some() {
			Method::PUT
		} else {
			Method::DELETE
		};
		self.request_limited(
			method,
			&format!("/channels/{channel}/permissions/{target}"),
			body,
			4096,
		)
		.await?;
		let current = self
			.agent_channel(guild, channel)
			.await
			.map_err(|failure| {
				if failure.ends_session() {
					failure
				} else {
					Failure::Ambiguous
				}
			})?;
		let row = current
			.1
			.as_ref()
			.and_then(|rows| rows.iter().find(|row| row.id == target));
		if current.1.is_none() || !saved(row) {
			return Err(Failure::Ambiguous);
		}
		Ok(outcome(current))
	}
}

fn outcome((channel, overwrites): (Box<model::Channel>, Option<Vec<Overwrite>>)) -> Outcome {
	Outcome::Channel {
		channel,
		overwrites,
	}
}

fn channel_outcome(outcome: ChannelOutcome) -> Result<Outcome, Failure> {
	match outcome {
		ChannelOutcome::Channel {
			channel,
			permissions,
		} => Ok(Outcome::Channel {
			channel,
			overwrites: permissions.and_then(|known| known.overwrites),
		}),
		_ => Err(Failure::Ambiguous),
	}
}

fn confirmed(
	bytes: &[u8],
	guild: Id,
	channel: Option<Id>,
) -> Option<(Box<model::Channel>, Option<Vec<Overwrite>>)> {
	match channel_outcome(channel_result(bytes, guild, channel).ok()?).ok()? {
		Outcome::Channel {
			channel,
			overwrites,
		} => Some((channel, overwrites)),
		_ => None,
	}
}

fn overwrite_body(row: &Overwrite) -> Value {
	json!({
		"id": row.id.to_string(),
		"type": row.kind,
		"allow": row.allow.to_string(),
		"deny": row.deny.to_string(),
	})
}

fn channel_body(edit: &ChannelEdit) -> Value {
	let mut body = json!({});
	if let Some(name) = &edit.name {
		body["name"] = name.trim().into();
	}
	if let Some(topic) = &edit.topic {
		body["topic"] = topic.as_str().into();
	}
	if let Some(seconds) = edit.slowmode {
		body["rate_limit_per_user"] = seconds.into();
	}
	if let Some(nsfw) = edit.nsfw {
		body["nsfw"] = nsfw.into();
	}
	if let Some(limit) = edit.user_limit {
		body["user_limit"] = limit.into();
	}
	match edit.category {
		Patch::Value(id) => body["parent_id"] = id.to_string().into(),
		Patch::Null => body["parent_id"] = Value::Null,
		Patch::Absent => {}
	}
	if let Some(position) = edit.position {
		body["position"] = position.into();
	}
	body
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::SessionSecret;
	use client_core::agent_changes::{ChannelKind, ForumChange, TagEdit};
	use model::permissions::{SEND_MESSAGES, VIEW_CHANNEL};
	use std::sync::Arc;
	use tokio::{
		io::{AsyncReadExt, AsyncWriteExt},
		net::TcpListener,
	};

	/// Runs one change against answers given in order; returns what was sent.
	async fn run(
		change: Change,
		answers: Vec<(u16, String)>,
	) -> (Result<Outcome, Failure>, Vec<(String, Value)>) {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let mut api = DiscordApi::new(Arc::new(
			SessionSecret::from_owner_input("SYNTHETIC_AGENT_TOKEN".into()).unwrap(),
		))
		.unwrap();
		api.base = format!("http://{}", listener.local_addr().unwrap());
		let server = async {
			let mut sent = Vec::new();
			for (status, answer) in answers {
				let (mut stream, _) = listener.accept().await.unwrap();
				let mut bytes = Vec::new();
				let (line, body) = loop {
					let mut chunk = [0; 4096];
					let n = stream.read(&mut chunk).await.unwrap();
					assert!(n > 0);
					bytes.extend_from_slice(&chunk[..n]);
					let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
						continue;
					};
					let head = std::str::from_utf8(&bytes[..end]).unwrap();
					let length = head
						.lines()
						.find_map(|line| {
							let (name, value) = line.split_once(':')?;
							name.eq_ignore_ascii_case("content-length")
								.then(|| value.trim().parse::<usize>().unwrap())
						})
						.unwrap_or(0);
					if bytes.len() >= end + 4 + length {
						let line = head.lines().next().unwrap().replace(" HTTP/1.1", "");
						break (
							line,
							serde_json::from_slice(&bytes[end + 4..end + 4 + length])
								.unwrap_or(Value::Null),
						);
					}
				};
				sent.push((line, body));
				stream
					.write_all(
						format!(
							"HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
							answer.len()
						)
						.as_bytes(),
					)
					.await
					.unwrap();
			}
			sent
		};
		let (event, sent) = tokio::join!(api.agent_change(Id(2), 1, &change), server);
		(event.result, sent)
	}
	fn row(id: u64, allow: u128, deny: u128) -> Overwrite {
		Overwrite {
			id: Id(id),
			kind: 0,
			allow,
			deny,
		}
	}
	fn channel(id: u64, kind: u8, rows: &[Overwrite]) -> String {
		json!({
			"id": id.to_string(), "guild_id": "2", "type": kind, "name": "rules", "position": 1,
			"permission_overwrites": rows.iter().map(overwrite_body).collect::<Vec<_>>(),
		})
		.to_string()
	}

	#[tokio::test]
	async fn a_channel_in_a_private_category_starts_private() {
		let change = Change::CreateChannel {
			kind: ChannelKind::Text,
			edit: ChannelEdit {
				name: Some("rules".into()),
				category: Patch::Value(Id(20)),
				..Default::default()
			},
			overwrites: vec![row(5, SEND_MESSAGES, 0)],
		};
		let private = [row(2, 0, VIEW_CHANNEL), row(5, VIEW_CHANNEL, 0)];
		let expected = [row(2, 0, VIEW_CHANNEL), row(5, SEND_MESSAGES, 0)];
		let (result, sent) = run(
			change.clone(),
			vec![
				(200, channel(20, 4, &private)),
				(201, channel(30, 0, &expected)),
			],
		)
		.await;
		assert!(matches!(result, Ok(Outcome::Channel { channel, .. }) if channel.id == Id(30)));
		assert_eq!(sent[1].0, "POST /guilds/2/channels");
		assert_eq!(sent[1].1["parent_id"], "20");
		assert_eq!(
			sent[1].1["permission_overwrites"],
			expected.iter().map(overwrite_body).collect::<Value>()
		);
		// Without the category's permissions nothing is created: the channel might be public.
		let bare = json!({"id": "20", "guild_id": "2", "type": 4, "name": "staff", "position": 1});
		let (result, sent) = run(change, vec![(200, bare.to_string())]).await;
		assert!(result.is_err());
		assert_eq!(sent.len(), 1);
	}

	#[tokio::test]
	async fn a_forum_edit_keeps_tags_the_agent_did_not_name() {
		let forum = |tags: Value| {
			let mut value: Value = serde_json::from_str(&channel(20, 15, &[])).unwrap();
			value["available_tags"] = tags;
			value.to_string()
		};
		let tag = |id: &str, name: &str| json!({"id": id, "name": name, "moderated": false, "emoji_id": null, "emoji_name": null});
		// Someone else added tag 8 after the agent looked.
		let current = forum(json!([
			tag("7", "Old"),
			tag("8", "Theirs"),
			tag("9", "Gone")
		]));
		let named = |name: &str| TagEdit {
			name: Some(name.into()),
			..Default::default()
		};
		let change = |remove| Change::EditForum {
			channel: Id(20),
			edit: Box::new(ForumChange {
				add_tags: vec![named("New")],
				edit_tags: vec![(Id(7), named("Renamed"))],
				remove_tags: vec![remove],
				..Default::default()
			}),
		};
		let answers = vec![
			(200, current.clone()),
			(200, current.clone()),
			(200, current.clone()),
		];
		let (result, sent) = run(change(Id(9)), answers).await;
		assert!(matches!(result, Ok(Outcome::Channel { .. })));
		assert_eq!(sent[2].0, "PATCH /channels/20");
		let tags: Vec<_> = sent[2].1["available_tags"]
			.as_array()
			.unwrap()
			.iter()
			.map(|tag| (tag["id"].as_str(), tag["name"].as_str().unwrap()))
			.collect();
		assert_eq!(
			tags,
			[(Some("7"), "Renamed"), (Some("8"), "Theirs"), (None, "New")]
		);
		// A tag that is already gone stops the edit before anything is written.
		let (result, sent) = run(change(Id(5)), vec![(200, current)]).await;
		assert!(result.is_err());
		assert_eq!(sent.len(), 1);
	}

	#[tokio::test]
	async fn permission_writes_are_confirmed_and_failures_stay_distinct() {
		let change = Change::SetOverwrite {
			channel: Id(20),
			row: row(5, 0, SEND_MESSAGES),
		};
		let saved = channel(20, 0, &[row(5, 0, SEND_MESSAGES)]);
		let (result, sent) = run(change.clone(), vec![(200, String::new()), (200, saved)]).await;
		assert!(result.is_ok());
		assert_eq!(
			sent[0],
			(
				"PUT /channels/20/permissions/5".into(),
				json!({"type": 0, "allow": "0", "deny": SEND_MESSAGES.to_string()})
			)
		);
		let unchanged = channel(20, 0, &[]);
		let (result, _) = run(change.clone(), vec![(200, String::new()), (200, unchanged)]).await;
		assert!(matches!(result, Err(Failure::Ambiguous)));
		// A refusal certainly changed nothing; a server error may have.
		let refused = json!({"code": 50035, "message": "Invalid Form Body"}).to_string();
		let (result, _) = run(change.clone(), vec![(400, refused)]).await;
		assert!(matches!(result, Err(failure) if failure == REJECTED));
		let (result, _) = run(change, vec![(500, "{}".into())]).await;
		assert!(matches!(result, Err(Failure::Ambiguous)));
	}

	#[tokio::test]
	async fn messages_ping_only_when_asked_and_searches_stay_in_their_channel() {
		use client_core::agent_messages::{Action, Answer};
		let act = |action| Change::Messages(Box::new(action));
		let sent = |id: &str, channel: &str| {
			json!({
				"id": id, "channel_id": channel, "content": "hello",
				"author": {"id": "1", "username": "synthetic"},
			})
			.to_string()
		};
		let send = |ping| {
			act(Action::Send {
				channel: Id(20),
				content: "hello".into(),
				reply: Some(Id(30)),
				ping,
				image: None,
			})
		};
		for ping in [false, true] {
			let (result, requests) = run(send(ping), vec![(200, sent("31", "20"))]).await;
			assert!(matches!(
				result,
				Ok(Outcome::Messages {
					answer: Answer::Message(_),
					..
				})
			));
			let (line, body) = &requests[0];
			assert_eq!(line, "POST /channels/20/messages");
			assert_eq!(body["message_reference"]["message_id"], "30");
			assert_eq!(body["allowed_mentions"]["replied_user"], ping);
		}
		let search = act(Action::Search {
			channel: Id(20),
			query: "hello".into(),
			before: None,
		});
		let found = |channel| {
			let hit: Value = serde_json::from_str(&sent("31", channel)).unwrap();
			json!({"messages": [[hit]], "total_results": 1}).to_string()
		};
		let (result, requests) = run(search.clone(), vec![(200, found("20"))]).await;
		assert!(result.is_ok());
		assert!(requests[0].0.contains("&channel_id=%32%30"));
		// A hit from a channel the user did not open to the agent is not passed on.
		let (result, _) = run(search, vec![(200, found("21"))]).await;
		assert!(result.is_err());
	}
}

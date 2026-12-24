//! Messages, reactions, pins and threads for paired agents, written as the user, in servers
//! (`guild`) and in private conversations (`Id(0)`). An existing
//! message has to be read before an agent can touch it, so the user can be shown what it says.
use crate::{State, agent_changes::plain, auth::Failure, channel_actions::valid_name, polls};
use model::{
	Channel, Id, Message, ReactionEmoji, SearchPage,
	permissions::{self as p},
	polls::Create,
};

/// Messages and threads agents came across lately, so the user can be told what a change is
/// about; the oldest give way.
const MAX_KNOWN: usize = 300;
/// Characters kept of each known message.
const EXCERPT: usize = 300;
/// Prepared picture sent with a message.
pub const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadEdit {
	Rename(String),
	Archive(bool),
	Lock(bool),
	/// Forum posts only.
	Pin(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
	Read {
		channel: Id,
		before: Option<Id>,
	},
	Search {
		channel: Id,
		query: String,
		before: Option<Id>,
	},
	Pins {
		channel: Id,
		/// Nanoseconds, from the page before.
		before: Option<i128>,
	},
	/// Active threads by offset, or archived ones older than a time in nanoseconds.
	Threads {
		channel: Id,
		archived: bool,
		page: Option<i128>,
	},
	Send {
		channel: Id,
		content: String,
		reply: Option<Id>,
		/// Notifies the author of the message replied to.
		ping: bool,
		/// The picture slot exists; the bytes are filled in once it is prepared.
		image: Option<Vec<u8>>,
	},
	Poll {
		channel: Id,
		poll: Box<Create>,
	},
	Edit {
		channel: Id,
		message: Id,
		content: String,
	},
	Delete {
		channel: Id,
		message: Id,
	},
	React {
		channel: Id,
		message: Id,
		emoji: ReactionEmoji,
		add: bool,
	},
	Pin {
		channel: Id,
		message: Id,
		pinned: bool,
	},
	StartThread {
		channel: Id,
		message: Option<Id>,
		name: String,
	},
	EditThread {
		thread: Id,
		edit: ThreadEdit,
	},
	DeleteThread(Id),
}
impl Action {
	pub fn write(&self) -> bool {
		!matches!(
			self,
			Self::Read { .. } | Self::Search { .. } | Self::Pins { .. } | Self::Threads { .. }
		)
	}
	pub fn channel(&self) -> Id {
		match self {
			Self::Read { channel, .. }
			| Self::Search { channel, .. }
			| Self::Pins { channel, .. }
			| Self::Threads { channel, .. }
			| Self::Send { channel, .. }
			| Self::Poll { channel, .. }
			| Self::Edit { channel, .. }
			| Self::Delete { channel, .. }
			| Self::React { channel, .. }
			| Self::Pin { channel, .. }
			| Self::StartThread { channel, .. } => *channel,
			Self::EditThread { thread, .. } | Self::DeleteThread(thread) => *thread,
		}
	}
}

pub enum Answer {
	/// Newest first; `more` when older ones exist.
	Messages {
		messages: Vec<Message>,
		more: bool,
	},
	Found(SearchPage),
	/// Discord is still building the search index.
	Indexing,
	Pins(SearchPage),
	Threads {
		threads: Vec<Channel>,
		next: Option<i128>,
	},
	Message(Box<Message>),
	Thread(Box<Channel>),
	Done,
}
impl Answer {
	pub fn bytes(&self) -> usize {
		match self {
			Self::Messages { messages, .. } => messages.iter().map(Message::bytes).sum(),
			Self::Found(page) | Self::Pins(page) => page.bytes(),
			Self::Threads { threads, .. } => threads.iter().map(Channel::bytes).sum(),
			Self::Message(message) => message.bytes(),
			Self::Thread(thread) => thread.bytes(),
			Self::Indexing | Self::Done => 0,
		}
	}
}

#[derive(Clone, Debug)]
pub struct KnownMessage {
	pub id: Id,
	pub channel: Id,
	pub author: Id,
	/// Display name with the username, which nobody else can take.
	pub author_name: String,
	pub excerpt: String,
	/// The app that answers this message's buttons.
	pub application: Option<Id>,
	pub buttons: Vec<Button>,
	pub flags: u64,
	/// Written by a person or bot rather than by Discord itself; unknown for search results.
	ordinary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
	pub id: String,
	pub label: String,
}

#[derive(Clone, Debug)]
pub struct KnownThread {
	pub id: Id,
	pub parent: Id,
	guild: Id,
	pub name: String,
	/// An agent started it as the user, who may therefore rename and close it.
	own: bool,
}

#[derive(Default)]
pub struct Known {
	messages: Vec<KnownMessage>,
	threads: Vec<KnownThread>,
}
impl Known {
	pub(crate) fn author(&self, user: Id) -> Option<String> {
		let message = self.messages.iter().rev().find(|m| m.author == user)?;
		Some(message.author_name.clone())
	}
	fn message(&mut self, message: KnownMessage) {
		self.messages.retain(|known| known.id != message.id);
		if self.messages.len() >= MAX_KNOWN {
			self.messages.remove(0);
		}
		self.messages.push(message);
	}
	pub(crate) fn thread(&mut self, thread: &Channel, own: bool) {
		let (Some(parent), Some(guild), 10 | 11) = (thread.parent_id, thread.guild, thread.kind)
		else {
			return;
		};
		let own = own
			|| self
				.threads
				.iter()
				.any(|known| known.id == thread.id && known.own);
		self.threads.retain(|known| known.id != thread.id);
		if self.threads.len() >= MAX_KNOWN {
			self.threads.remove(0);
		}
		self.threads.push(KnownThread {
			id: thread.id,
			parent,
			guild,
			name: thread.name.clone(),
			own,
		});
	}
	pub(crate) fn remember(&mut self, action: &Action, answer: &Answer) {
		match answer {
			Answer::Messages { messages, .. } => {
				messages.iter().rev().for_each(|m| self.message(known(m)));
			}
			Answer::Message(message) => self.message(known(message)),
			Answer::Found(page) | Answer::Pins(page) => {
				for hit in &page.hits {
					self.message(KnownMessage {
						id: hit.id,
						channel: hit.channel,
						author: hit.author.id,
						author_name: person(&hit.author),
						excerpt: hit.excerpt.chars().take(EXCERPT).collect(),
						application: None,
						buttons: Vec::new(),
						flags: 0,
						ordinary: true,
					});
				}
			}
			Answer::Threads { threads, .. } => {
				threads.iter().for_each(|thread| self.thread(thread, false));
			}
			Answer::Thread(thread) => {
				self.thread(thread, matches!(action, Action::StartThread { .. }));
			}
			Answer::Done => match action {
				Action::Delete { message, .. } => {
					self.messages.retain(|known| known.id != *message);
				}
				Action::DeleteThread(thread) => self.threads.retain(|known| known.id != *thread),
				_ => {}
			},
			Answer::Indexing => {}
		}
	}
}

fn known(message: &Message) -> KnownMessage {
	let mut excerpt: String = message
		.system_summary()
		.unwrap_or_else(|| message.content.clone())
		.chars()
		.take(EXCERPT)
		.collect();
	// A picture or an app's card has no text of its own to show.
	if excerpt.trim().is_empty() {
		excerpt = message
			.attachments
			.iter()
			.map(|file| file.filename.as_str())
			.chain(
				message
					.embeds
					.iter()
					.filter_map(|embed| embed.title.as_deref()),
			)
			.chain(message.poll.iter().map(|poll| poll.question.as_str()))
			.collect::<Vec<_>>()
			.join(", ")
			.chars()
			.take(EXCERPT)
			.collect();
	}
	KnownMessage {
		id: message.id,
		channel: message.channel,
		author: message.author.id,
		author_name: person(&message.author),
		excerpt,
		application: application(message),
		buttons: buttons(message),
		flags: message.flags,
		ordinary: matches!(message.kind, 0 | 19..=21 | 23),
	}
}

/// Buttons that act through their app; links are left out, as they only open a page.
pub fn buttons(message: &Message) -> Vec<Button> {
	fn collect(component: &model::Component, found: &mut Vec<Button>) {
		if component.kind == 2
			&& !component.disabled
			&& matches!(component.style, Some(1..=4))
			&& let Some(id) = &component.custom_id
			&& found.len() < 25
		{
			let emoji = component
				.emoji
				.as_ref()
				.and_then(|emoji| emoji.name.clone());
			let label = component.label.clone().filter(|label| !label.is_empty());
			found.push(Button {
				id: id.clone(),
				label: label.or(emoji).unwrap_or_default(),
			});
		}
		for inner in component
			.components
			.iter()
			.chain(component.accessory.as_deref())
			.chain(component.component.as_deref())
		{
			collect(inner, found);
		}
	}
	let mut found = Vec::new();
	if !message.forwarded && !message.ephemeral && application(message).is_some() {
		for component in &message.components {
			collect(component, &mut found);
		}
	}
	found
}
fn application(message: &Message) -> Option<Id> {
	use model::AccountKind::{App, Bot, VerifiedBot};
	message.application_id.or_else(|| {
		(!message.author.webhook && matches!(message.author.kind, Bot | App | VerifiedBot))
			.then_some(message.author.id)
	})
}

/// The username always shows: anyone can take the display name of someone else.
pub fn person(user: &model::User) -> String {
	match &user.username {
		Some(username) => format!("{} (@{username})", user.name),
		None => format!("{} ({})", user.name, user.id),
	}
}

/// Whether the text could notify someone.
pub fn mentions(content: &str) -> bool {
	["@everyone", "@here", "<@"]
		.iter()
		.any(|mention| content.contains(mention))
}

const NO_CHANNEL: &str = "No such channel or thread in this server, or the user cannot see it. Find threads with list_threads first.";
const NO_MESSAGE: &str = "Unknown message. Read it with list_messages first.";
const DENIED: &str = "The user's own Discord permissions do not allow this.";

/// Where a message goes, and the channel whose permissions and reading rule apply.
struct Place {
	home: Id,
	kind: u8,
	/// The thread is not in the user's own lists, so its parent's permissions stand in.
	thread: bool,
}

impl State {
	fn agent_place(&self, guild: Id, id: Id) -> Option<Place> {
		if guild.0 == 0 {
			self.agent_correspondent(id)?;
			return Some(Place {
				home: id,
				kind: self.channel(id)?.kind,
				thread: false,
			});
		}
		if let Some(channel) = self.channel(id) {
			let thread = matches!(channel.kind, 10 | 11);
			// Private threads were not shared with everyone who sees the parent.
			return (channel.guild == Some(guild) && channel.kind != 12 && self.can_view(id))
				.then(|| {
					Some(Place {
						home: if thread { channel.parent_id? } else { id },
						kind: channel.kind,
						thread,
					})
				})?;
		}
		let thread = self.agent_known().threads.iter().find(|t| t.id == id)?;
		(thread.guild == guild
			&& self
				.channel(thread.parent)
				.is_some_and(|parent| parent.guild == Some(guild))
			&& self.can_view(thread.parent))
		.then_some(Place {
			home: thread.parent,
			kind: 11,
			thread: true,
		})
	}
	/// The channel whose reading rule covers this channel or thread.
	pub fn agent_home(&self, guild: Id, channel: Id) -> Option<Id> {
		self.agent_place(guild, channel).map(|place| place.home)
	}
	pub fn agent_known_message(&self, channel: Id, message: Id) -> Option<&KnownMessage> {
		self.agent_known()
			.messages
			.iter()
			.find(|known| (known.channel, known.id) == (channel, message))
	}
	pub fn agent_known_thread(&self, id: Id) -> Option<&KnownThread> {
		self.agent_known().threads.iter().find(|t| t.id == id)
	}
	fn agent_owns_message(&self, message: &KnownMessage) -> bool {
		self.user
			.as_ref()
			.is_some_and(|user| user.id == message.author)
	}
	pub(crate) fn check_agent_message(
		&self,
		guild: Id,
		action: &Action,
	) -> Result<(), &'static str> {
		let place = self
			.agent_place(guild, action.channel())
			.ok_or(if guild.0 == 0 {
				"No such conversation. Use list_conversations, or give server_id for a channel."
			} else {
				NO_CHANNEL
			})?;
		let direct = guild.0 == 0;
		if direct && action.write() {
			let channel = action.channel();
			let blocked = self
				.agent_correspondent(channel)
				.is_none_or(|user| user != channel && !self.dm_target_allowed(user, false));
			if blocked || self.message_request(channel) {
				return Err("The user has blocked this person or not accepted their messages.");
			}
		}
		let allowed = |bits| {
			// Nobody moderates a private conversation.
			if direct && bits & (p::MANAGE_MESSAGES | p::MANAGE_THREADS) != 0 {
				return Err(DENIED);
			}
			(self.permission(place.home, p::VIEW_CHANNEL | bits) == Some(true))
				.then_some(())
				.ok_or(DENIED)
		};
		let text = |channel: Id, content: &str, optional| {
			if !matches!(place.kind, 0..=3 | 5 | 10 | 11 | 13) {
				return Err(
					"Messages cannot be sent here. Use create_forum_post for a forum, or name a post in it.",
				);
			}
			if !model::message_options::valid(content, self.content_limit(), optional)
				|| !plain(content)
			{
				return Err("content is empty, too long or has hidden characters.");
			}
			if self.channel(channel).is_some() && !self.can_compose(channel) {
				return Err(DENIED);
			}
			allowed(if place.thread {
				p::SEND_MESSAGES_IN_THREADS
			} else {
				p::SEND_MESSAGES
			})
		};
		let message = |id: Id| {
			self.agent_known_message(action.channel(), id)
				.ok_or(NO_MESSAGE)
		};
		let thread = || {
			place
				.thread
				.then_some(())
				.ok_or("This is not a thread or forum post.")
		};
		match action {
			Action::Read { .. } | Action::Pins { .. } => {
				if matches!(place.kind, 4 | 15 | 16) {
					return Err("This channel has threads, not messages. Use list_threads.");
				}
				allowed(p::READ_MESSAGE_HISTORY)
			}
			Action::Search { query, .. } => {
				// Filters could reach past the channel the user allowed.
				if query.chars().count() > 200
					|| !model::valid_search_query(query)
					|| !model::search_terms(query).is_ok_and(|(_, filters)| filters.is_empty())
				{
					return Err(
						"query must be up to 200 characters of plain words, without filters such as in: or from:.",
					);
				}
				allowed(p::READ_MESSAGE_HISTORY)
			}
			Action::Threads { .. } => {
				if place.thread || !matches!(place.kind, 0 | 5 | 15 | 16) {
					return Err("This channel has no threads.");
				}
				allowed(p::READ_MESSAGE_HISTORY)
			}
			Action::Send {
				channel,
				content,
				reply,
				ping,
				image,
			} => {
				if let Some(reply) = reply {
					message(*reply)?;
				} else if *ping {
					return Err("ping_author needs reply_to.");
				}
				if image.is_some() {
					allowed(p::ATTACH_FILES)?;
				}
				text(*channel, content, image.is_some())
			}
			Action::Poll { channel, poll } => {
				if !poll.valid()
					|| !plain(&poll.question)
					|| !poll.answers.iter().all(|answer| plain(&answer.text))
				{
					return Err(
						"A poll needs a question of up to 300 characters, 2 to 10 answers of up to 55, and 1 to 768 hours.",
					);
				}
				allowed(p::SEND_POLLS)?;
				text(*channel, "poll", false)
			}
			Action::Edit {
				channel,
				message: id,
				content,
			} => {
				if !self.agent_owns_message(message(*id)?) {
					return Err("Only the user's own messages can be edited.");
				}
				text(*channel, content, false)
			}
			Action::Delete { message: id, .. } => {
				if self.agent_owns_message(message(*id)?) {
					Ok(())
				} else {
					allowed(p::MANAGE_MESSAGES)
				}
			}
			Action::React {
				message: id,
				emoji,
				add,
				..
			} => {
				message(*id)?;
				if !emoji.valid()
					|| !emoji.name.as_deref().is_none_or(plain)
					|| emoji.id.is_some_and(|id| self.custom_emoji(id).is_none())
				{
					return Err("No such emoji. Use one like 👍, or a custom emoji's ID.");
				}
				allowed(if *add {
					p::READ_MESSAGE_HISTORY | p::ADD_REACTIONS
				} else {
					p::READ_MESSAGE_HISTORY
				})
			}
			Action::Pin { message: id, .. } => {
				if !message(*id)?.ordinary {
					return Err("Discord's own messages cannot be pinned.");
				}
				allowed(p::PIN_MESSAGES)
			}
			Action::StartThread {
				message: from,
				name,
				..
			} => {
				if place.thread || !matches!(place.kind, 0 | 5) {
					return Err("Threads start in text and announcement channels only.");
				}
				if let Some(from) = from {
					message(*from)?;
				}
				if !valid_name(name) || !plain(name) {
					return Err("name must be 1 to 100 characters on one line.");
				}
				allowed(p::CREATE_PUBLIC_THREADS)
			}
			Action::EditThread { thread: id, edit } => {
				thread()?;
				if let ThreadEdit::Rename(name) = edit
					&& (!valid_name(name) || !plain(name))
				{
					return Err("name must be 1 to 100 characters on one line.");
				}
				if matches!(edit, ThreadEdit::Pin(_))
					&& self
						.channel(place.home)
						.is_none_or(|parent| !matches!(parent.kind, 15 | 16))
				{
					return Err("Only forum posts can be pinned; use pin_message for a message.");
				}
				let own = self.agent_known_thread(*id).is_some_and(|known| known.own);
				if own && matches!(edit, ThreadEdit::Rename(_) | ThreadEdit::Archive(_)) {
					Ok(())
				} else {
					allowed(p::MANAGE_THREADS)
				}
			}
			Action::DeleteThread(_) => {
				thread()?;
				allowed(p::MANAGE_THREADS)
			}
		}
	}
	/// Anything that could notify people or takes something away for good, and the first message
	/// of a private conversation.
	pub(crate) fn agent_message_needs_approval(&self, guild: Id, action: &Action) -> bool {
		let first = guild.0 == 0
			&& self
				.channel(action.channel())
				.is_none_or(|channel| channel.last_message.is_none());
		match action {
			Action::Send { .. } | Action::Poll { .. } if first => true,
			Action::Send { content, ping, .. } => *ping || mentions(content),
			Action::Edit { content, .. } => mentions(content),
			Action::Delete { .. } | Action::DeleteThread(_) => true,
			_ => false,
		}
	}
	/// Discord addresses a custom emoji by its name and ID; agents only give the ID.
	pub(crate) fn complete_agent_message(&self, action: &mut Action) {
		if let Action::React { emoji, .. } = action
			&& let Some(id) = emoji.id
			&& let Some((_, known)) = self.custom_emoji(id)
		{
			emoji.name = Some(known.name.clone());
		}
	}
}

/// A number Discord can match a repeated send by.
pub fn nonce(request: u64) -> String {
	crate::fingerprint::nonce(
		u128::try_from(polls::now_ms()).unwrap_or_default(),
		// Kept clear of the numbers the user's own messages count up from.
		request.wrapping_add(1 << 21),
	)
}

pub const TOO_LARGE: Failure = Failure::ProtocolAt("Discord's answer was too large.");

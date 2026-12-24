//! Agent access: which local AI agents may use the signed-in account through Serein's
//! loopback MCP server, and what they did. Rules belong to one account and never carry over.
use crate::Id;
use serde::{Deserialize, Serialize};

/// Below every platform's ephemeral range, so an outgoing connection never holds it.
pub const DEFAULT_PORT: u16 = 28765;
pub const MIN_PORT: u16 = 1024;
pub const MAX_ACCOUNTS: usize = 8;
pub const MAX_AGENTS: usize = 8;
/// Discord's own limit on joined servers.
pub const MAX_GUILDS: usize = 200;
/// Channels one agent may read.
pub const MAX_READABLE: usize = 200;
/// People and groups one agent may write to.
pub const MAX_PEOPLE: usize = 100;
pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_LOG: usize = 100;
/// Longest stored path of the upload folder.
pub const MAX_FOLDER_BYTES: usize = 4096;
const MAX_TOOL_BYTES: usize = 32;

/// What an agent may change, set separately for each area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Area {
	Channels,
	/// Roles, and who may do what in a channel.
	Roles,
	Settings,
	Invites,
	/// New forum posts, written as the user.
	Posts,
	/// Who the members are, and which roles they hold.
	Members,
	/// Custom emoji and stickers.
	Expressions,
	/// Webhooks and connected apps.
	Integrations,
	/// Creating new servers, which belongs to the account rather than to one server.
	Servers,
	/// Messages, reactions, pins and threads, written as the user. Reading is set per channel.
	Messages,
	/// Acting on other members, and the audit log.
	Moderation,
	/// The user's profile, status, server list and notifications.
	Profile,
	/// Friend requests, blocking and notes.
	Friends,
	/// Private conversations, only with the people and groups the user picked.
	Direct,
	/// Bot commands and buttons in shared servers.
	Bots,
	/// Joining, leaving and deleting servers.
	Memberships,
}
impl Area {
	pub const ALL: [Self; 16] = [
		Self::Channels,
		Self::Roles,
		Self::Settings,
		Self::Invites,
		Self::Posts,
		Self::Messages,
		Self::Members,
		Self::Moderation,
		Self::Expressions,
		Self::Integrations,
		Self::Servers,
		Self::Profile,
		Self::Friends,
		Self::Direct,
		Self::Bots,
		Self::Memberships,
	];
}

/// Ordered from least to most trusting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
	#[default]
	Off,
	/// The user approves each change in Serein.
	Ask,
	/// Runs without asking, except for changes that always need approval.
	Allow,
}

/// Off unless stored, so an agent gains nothing from an area added after it was paired.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
	pub channels: Access,
	pub roles: Access,
	pub settings: Access,
	pub invites: Access,
	pub posts: Access,
	pub members: Access,
	pub expressions: Access,
	pub integrations: Access,
	pub servers: Access,
	pub messages: Access,
	pub moderation: Access,
	pub profile: Access,
	pub friends: Access,
	pub direct: Access,
	pub bots: Access,
	pub memberships: Access,
}
impl Permissions {
	/// Where a new agent starts: it may ask about the servers it is given, but nothing that
	/// reaches beyond them.
	pub const ASK: Self = Self {
		channels: Access::Ask,
		roles: Access::Ask,
		settings: Access::Ask,
		invites: Access::Ask,
		posts: Access::Ask,
		members: Access::Ask,
		expressions: Access::Ask,
		integrations: Access::Ask,
		servers: Access::Ask,
		messages: Access::Ask,
		moderation: Access::Ask,
		profile: Access::Off,
		friends: Access::Off,
		direct: Access::Off,
		bots: Access::Off,
		memberships: Access::Off,
	};
	pub fn get(self, area: Area) -> Access {
		match area {
			Area::Channels => self.channels,
			Area::Roles => self.roles,
			Area::Settings => self.settings,
			Area::Invites => self.invites,
			Area::Posts => self.posts,
			Area::Members => self.members,
			Area::Expressions => self.expressions,
			Area::Integrations => self.integrations,
			Area::Servers => self.servers,
			Area::Messages => self.messages,
			Area::Moderation => self.moderation,
			Area::Profile => self.profile,
			Area::Friends => self.friends,
			Area::Direct => self.direct,
			Area::Bots => self.bots,
			Area::Memberships => self.memberships,
		}
	}
	pub fn set(&mut self, area: Area, access: Access) {
		*match area {
			Area::Channels => &mut self.channels,
			Area::Roles => &mut self.roles,
			Area::Settings => &mut self.settings,
			Area::Invites => &mut self.invites,
			Area::Posts => &mut self.posts,
			Area::Members => &mut self.members,
			Area::Expressions => &mut self.expressions,
			Area::Integrations => &mut self.integrations,
			Area::Servers => &mut self.servers,
			Area::Messages => &mut self.messages,
			Area::Moderation => &mut self.moderation,
			Area::Profile => &mut self.profile,
			Area::Friends => &mut self.friends,
			Area::Direct => &mut self.direct,
			Area::Bots => &mut self.bots,
			Area::Memberships => &mut self.memberships,
		} = access;
	}
}

/// One paired agent. Its token is shown once; only the SHA-256 digest is kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
	pub id: u64,
	pub name: String,
	pub token_hash: [u8; 32],
	/// Servers this agent may use. Empty until the user picks some.
	#[serde(default)]
	pub guilds: Vec<Id>,
	#[serde(default)]
	pub permissions: Permissions,
	/// Channels whose messages, threads included, this agent may read. None until the user
	/// picks some, whatever `permissions` says.
	#[serde(default)]
	pub readable: Vec<Id>,
	/// Users, and channel IDs of group conversations, this agent may write to and read from
	/// once [`Area::Direct`] is on.
	#[serde(default)]
	pub people: Vec<Id>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	Allowed,
	/// Refused by the user or their rules.
	Denied,
	/// Permitted, but it failed or its outcome is unknown.
	Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
	/// Unix milliseconds.
	pub at: u64,
	pub agent: String,
	pub tool: String,
	#[serde(default)]
	pub guild: Option<Id>,
	pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rules {
	pub account: Id,
	#[serde(default)]
	pub agents: Vec<Agent>,
	/// Oldest first.
	#[serde(default)]
	pub log: Vec<LogEntry>,
	/// The only folder agents may upload pictures from. None until the user picks one.
	#[serde(default)]
	pub folder: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
	#[serde(default)]
	pub enabled: bool,
	pub port: u16,
	#[serde(default)]
	pub accounts: Vec<Rules>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			enabled: false,
			port: DEFAULT_PORT,
			accounts: Vec::new(),
		}
	}
}

impl Config {
	pub fn rules(&self, account: Id) -> Option<&Rules> {
		self.accounts.iter().find(|rules| rules.account == account)
	}
	/// This account's rules, created on first use. The account unused longest gives way.
	pub fn rules_mut(&mut self, account: Id) -> &mut Rules {
		let index = self
			.accounts
			.iter()
			.position(|rules| rules.account == account)
			.unwrap_or_else(|| {
				if self.accounts.len() >= MAX_ACCOUNTS {
					self.accounts.remove(0);
				}
				self.accounts.push(Rules {
					account,
					agents: Vec::new(),
					log: Vec::new(),
					folder: None,
				});
				self.accounts.len() - 1
			});
		&mut self.accounts[index]
	}
	pub fn forget(&mut self, account: Id) {
		self.accounts.retain(|rules| rules.account != account);
	}
	/// Drops entries a damaged or edited file could smuggle past the limits.
	pub fn sanitize(&mut self) {
		if self.port < MIN_PORT {
			self.port = DEFAULT_PORT;
			self.enabled = false;
		}
		let mut accounts = std::collections::BTreeSet::new();
		self.accounts
			.retain(|rules| rules.account.0 != 0 && accounts.insert(rules.account));
		self.accounts.truncate(MAX_ACCOUNTS);
		for rules in &mut self.accounts {
			rules.folder.take_if(|folder| !valid_folder(folder));
			let mut ids = std::collections::BTreeSet::new();
			rules
				.agents
				.retain(|agent| valid_name(&agent.name) && ids.insert(agent.id));
			rules.agents.truncate(MAX_AGENTS);
			for agent in &mut rules.agents {
				agent.guilds.sort_unstable();
				agent.guilds.dedup();
				agent.guilds.truncate(MAX_GUILDS);
				agent.readable.sort_unstable();
				agent.readable.dedup();
				agent.readable.truncate(MAX_READABLE);
				agent.people.sort_unstable();
				agent.people.dedup();
				agent.people.truncate(MAX_PEOPLE);
			}
			rules
				.log
				.retain(|entry| valid_name(&entry.agent) && entry.tool.len() <= MAX_TOOL_BYTES);
			let excess = rules.log.len().saturating_sub(MAX_LOG);
			rules.log.drain(..excess);
		}
	}
}

impl Rules {
	pub fn agent(&self, id: u64) -> Option<&Agent> {
		self.agents.iter().find(|agent| agent.id == id)
	}
	pub fn record(&mut self, entry: LogEntry) {
		if self.log.len() >= MAX_LOG {
			self.log.remove(0);
		}
		self.log.push(entry);
	}
}

pub fn valid_folder(folder: &str) -> bool {
	folder.len() <= MAX_FOLDER_BYTES && std::path::Path::new(folder).is_absolute()
}

pub fn valid_name(name: &str) -> bool {
	!name.trim().is_empty()
		&& name.chars().count() <= MAX_NAME_CHARS
		&& !name.chars().any(char::is_control)
}

/// What the listener is doing, for the settings page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
	#[default]
	Off,
	Starting,
	Listening(u16),
	/// The port could not be opened; another program may hold it.
	Failed(u16),
}

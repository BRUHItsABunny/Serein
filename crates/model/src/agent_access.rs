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
pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_LOG: usize = 100;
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
}
impl Area {
	pub const ALL: [Self; 5] = [
		Self::Channels,
		Self::Roles,
		Self::Settings,
		Self::Invites,
		Self::Posts,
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

/// Off unless stored, so an agent paired before changes existed stays read-only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
	pub channels: Access,
	pub roles: Access,
	pub settings: Access,
	pub invites: Access,
	pub posts: Access,
}
impl Permissions {
	pub const ASK: Self = Self {
		channels: Access::Ask,
		roles: Access::Ask,
		settings: Access::Ask,
		invites: Access::Ask,
		posts: Access::Ask,
	};
	pub fn get(self, area: Area) -> Access {
		match area {
			Area::Channels => self.channels,
			Area::Roles => self.roles,
			Area::Settings => self.settings,
			Area::Invites => self.invites,
			Area::Posts => self.posts,
		}
	}
	pub fn set(&mut self, area: Area, access: Access) {
		*match area {
			Area::Channels => &mut self.channels,
			Area::Roles => &mut self.roles,
			Area::Settings => &mut self.settings,
			Area::Invites => &mut self.invites,
			Area::Posts => &mut self.posts,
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
			let mut ids = std::collections::BTreeSet::new();
			rules
				.agents
				.retain(|agent| valid_name(&agent.name) && ids.insert(agent.id));
			rules.agents.truncate(MAX_AGENTS);
			for agent in &mut rules.agents {
				agent.guilds.sort_unstable();
				agent.guilds.dedup();
				agent.guilds.truncate(MAX_GUILDS);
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

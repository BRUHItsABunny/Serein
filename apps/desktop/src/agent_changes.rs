//! Changes agents asked for, from request to result. Nothing here outlives the listener. The
//! user's rules are read again right before each change is sent, and one is sent at a time.
use agent_host::{
	MAX_WAIT,
	tools::{Refusal, Reply},
};
use client_core::{
	Command, State, agent_account::Action as Account, agent_changes::Change, auth::Failure,
};
use model::{
	Id,
	agent_access::{Access, Agent, Area, LogEntry, MAX_GUILDS, MAX_PEOPLE, Outcome, Rules},
};
use serde_json::json;
use std::{
	collections::HashMap,
	time::{Duration, Instant},
};
use tokio::sync::oneshot;

/// Unfinished changes per agent; more are refused.
const MAX_UNFINISHED: usize = 8;
/// Results kept for an agent to read later.
const MAX_FINISHED: usize = 32;
/// Unfinished changes of all agents that hold a picture of up to about 700 KB.
const MAX_PICTURES: usize = 8;
/// An older question no longer describes what the user sees.
const APPROVAL_LIFETIME: Duration = Duration::from_secs(600);
/// Space between requests to Discord, reads included, shared by all agents.
const PACE: Duration = Duration::from_secs(5);
/// Changes an agent makes unasked within [`QUOTA_WINDOW`]; past them the user is asked again.
const QUOTA: usize = 60;
const QUOTA_WINDOW: Duration = Duration::from_secs(3600);

/// The part of [`QUOTA`] one area may use. Anything that reaches people is kept well below what
/// Discord could take for spam.
fn area_quota(area: Area) -> usize {
	match area {
		Area::Posts
		| Area::Integrations
		| Area::Servers
		| Area::Friends
		| Area::Bots
		| Area::Memberships => 10,
		Area::Messages | Area::Direct => 20,
		Area::Members | Area::Expressions | Area::Moderation | Area::Profile => 30,
		Area::Channels | Area::Roles | Area::Settings | Area::Invites => QUOTA,
	}
}

#[derive(Clone, PartialEq)]
enum Stage {
	Queued,
	Waiting,
	Running(u64),
	Finished(Reply),
}

struct Job {
	id: u64,
	agent: u64,
	guild: Id,
	change: Change,
	upload: Option<ui::AgentUpload>,
	stage: Stage,
	/// The user approved exactly this change.
	approved: bool,
	created: Instant,
	/// The open request to answer, and when to answer it even if unfinished.
	caller: Option<(oneshot::Sender<Reply>, Instant)>,
}

/// A change as an agent sent it, with its picture already in place.
pub struct Submission {
	pub guild: Id,
	pub change: Change,
	pub upload: Option<ui::AgentUpload>,
	pub reply: oneshot::Sender<Reply>,
}

/// What the user is asked to approve.
pub struct Asked<'a> {
	pub id: u64,
	pub agent: u64,
	pub guild: Id,
	pub change: &'a Change,
	pub upload: Option<&'a ui::AgentUpload>,
	/// Further changes waiting behind this one.
	pub more: usize,
}

type Unasked = HashMap<u64, Vec<(Instant, Area)>>;

#[derive(Default)]
pub struct Changes {
	jobs: Vec<Job>,
	sequence: u64,
	next_send: Option<Instant>,
	unasked: Unasked,
	/// A status to publish over the app's own connection.
	pub status: Option<Account>,
}

impl Changes {
	/// Returns the outcome to log when the change is refused at once.
	pub fn submit(
		&mut self,
		state: &State,
		agent: &Agent,
		submission: Submission,
		now: Instant,
	) -> Option<Outcome> {
		let Submission {
			guild,
			change,
			upload,
			reply,
		} = submission;
		let caller = Some((reply, now + MAX_WAIT));
		// An agent that lost its answer may ask again; that must not repeat the change.
		if let Some(job) = self.jobs.iter_mut().find(|job| {
			job.unfinished() && (job.agent, job.guild) == (agent.id, guild) && job.change == change
		}) {
			job.caller = caller;
			return None;
		}
		let unfinished = self
			.jobs
			.iter()
			.filter(|job| job.agent == agent.id && job.unfinished())
			.count();
		// A finished change has dropped its picture.
		let pictures = self.jobs.iter().filter(|job| job.upload.is_some()).count();
		let refusal = match admitted(state, agent, guild, &change) {
			Err(refusal) => Some(refusal),
			Ok(_)
				if unfinished >= MAX_UNFINISHED || upload.is_some() && pictures >= MAX_PICTURES =>
			{
				Some(Refusal::TooMany)
			}
			Ok(_) => state
				.check_agent_change(guild, &change)
				.err()
				.map(Refusal::Invalid),
		};
		if let Some(refusal) = refusal {
			if let Some((reply, _)) = caller {
				let _ = reply.send(Err(refusal));
			}
			return Some(refusal.outcome());
		}
		self.sequence += 1;
		self.jobs.push(Job {
			id: self.sequence,
			agent: agent.id,
			guild,
			change,
			upload,
			stage: Stage::Queued,
			approved: false,
			created: now,
			caller,
		});
		None
	}

	/// Answers with an earlier change of the same agent, waiting for it if need be.
	pub fn watch(&mut self, agent: u64, id: u64, reply: oneshot::Sender<Reply>, now: Instant) {
		match self
			.jobs
			.iter_mut()
			.find(|job| job.id == id && job.agent == agent)
		{
			Some(job) => job.caller = Some((reply, now + MAX_WAIT)),
			None => {
				let _ = reply.send(Err(Refusal::NoSuchChange));
			}
		}
	}

	/// Moves every change along. `decision` is the user's answer to [`Self::question`].
	pub fn advance(
		&mut self,
		state: &mut State,
		rules: &mut Rules,
		decision: Option<(u64, bool)>,
		now: Instant,
	) -> Option<Command> {
		for job in &mut self.jobs {
			let next = match job.stage {
				Stage::Finished(_) => continue,
				Stage::Running(request) => match state.take_agent_change(request) {
					Some(Ok(outcome)) => {
						if let client_core::agent_changes::Outcome::ServerCreated(guild) = outcome
							&& let Some(agent) =
								rules.agents.iter_mut().find(|agent| agent.id == job.agent)
							&& agent.guilds.len() < MAX_GUILDS
							&& !agent.guilds.contains(&guild)
						{
							agent.guilds.push(guild);
						}
						// A group the agent made is one it may write to.
						if let client_core::agent_changes::Outcome::Account {
							answer: client_core::agent_account::Answer::Conversation(channel),
							..
						} = &outcome
							&& channel.kind == 3
							&& let Some(agent) =
								rules.agents.iter_mut().find(|agent| agent.id == job.agent)
							&& agent.people.len() < MAX_PEOPLE
							&& !agent.people.contains(&channel.id)
						{
							agent.people.push(channel.id);
						}
						if let client_core::agent_changes::Outcome::Account { action, .. } =
							&outcome
							&& matches!(**action, Account::SetStatus { .. })
						{
							self.status = Some((**action).clone());
						}
						Some(Ok(agent_host::changes::result(&job.change, &outcome)))
					}
					Some(Err(failure)) => Some(Err(Refusal::Failed(explain(failure)))),
					None if !state.agent_change_pending() => {
						Some(Err(Refusal::Failed(explain(Failure::Ambiguous))))
					}
					None => None,
				},
				Stage::Queued | Stage::Waiting => {
					let admitted = rules
						.agent(job.agent)
						.ok_or(Refusal::Stopped)
						.and_then(|agent| admitted(state, agent, job.guild, &job.change));
					match admitted {
						Err(refusal) => Some(Err(refusal)),
						Ok(access) => {
							if job.stage == Stage::Waiting
								&& let Some((id, approve)) = decision
								&& id == job.id
							{
								if approve {
									job.approved = true;
								} else {
									job.finish(rules, Err(Refusal::Declined));
									continue;
								}
							}
							let ask = job.change.write()
								&& !job.approved
								&& (access == Access::Ask
									|| state.agent_change_needs_approval(job.guild, &job.change)
									|| quota_spent(
										&mut self.unasked,
										job.agent,
										job.guild,
										&job.change,
										now,
									));
							job.stage = if ask { Stage::Waiting } else { Stage::Queued };
							(ask && now >= job.created + APPROVAL_LIFETIME)
								.then_some(Err(Refusal::Unanswered))
						}
					}
				}
			};
			if let Some(reply) = next {
				job.finish(rules, reply);
			}
		}
		let command = self.start_next(state, rules, now);
		for job in &mut self.jobs {
			job.answer(now);
		}
		let mut excess = self
			.jobs
			.iter()
			.filter(|job| !job.unfinished())
			.count()
			.saturating_sub(MAX_FINISHED);
		self.jobs.retain(|job| {
			let drop = excess > 0 && !job.unfinished();
			excess -= usize::from(drop);
			!drop
		});
		command
	}

	fn start_next(
		&mut self,
		state: &mut State,
		rules: &mut Rules,
		now: Instant,
	) -> Option<Command> {
		if state.agent_change_pending()
			|| self.next_send.is_some_and(|at| now < at)
			|| self
				.jobs
				.iter()
				.any(|job| matches!(job.stage, Stage::Running(_)))
		{
			return None;
		}
		for job in &mut self.jobs {
			if job.stage != Stage::Queued {
				continue;
			}
			match state.request_agent_change(job.guild, job.change.clone()) {
				Ok((request, command)) => {
					job.stage = Stage::Running(request);
					self.next_send = Some(now + PACE);
					if job.change.write() && !job.approved {
						let times = self.unasked.entry(job.agent).or_default();
						times.extend(
							job.change
								.areas(job.guild)
								.iter()
								.take(1)
								.map(|area| (now, *area)),
						);
					}
					return Some(command);
				}
				Err(reason) => job.finish(rules, Err(Refusal::Invalid(reason))),
			}
		}
		None
	}

	/// The change the user is asked about, oldest first.
	pub fn question(&self) -> Option<Asked<'_>> {
		let mut waiting = self.jobs.iter().filter(|job| job.stage == Stage::Waiting);
		let job = waiting.next()?;
		Some(Asked {
			id: job.id,
			agent: job.agent,
			guild: job.guild,
			change: &job.change,
			upload: job.upload.as_ref(),
			more: waiting.count(),
		})
	}

	/// When [`Self::advance`] next has something to do without being woken.
	pub fn wake_after(&self, now: Instant) -> Option<Duration> {
		self.jobs
			.iter()
			.filter(|job| job.unfinished())
			.flat_map(|job| {
				[
					job.caller.as_ref().map(|(_, deadline)| *deadline),
					(job.stage == Stage::Queued)
						.then_some(self.next_send)
						.flatten(),
					(job.stage == Stage::Waiting).then_some(job.created + APPROVAL_LIFETIME),
				]
			})
			.flatten()
			.min()
			.map(|at| at.saturating_duration_since(now))
	}

	/// Drops everything. A change already sent may still take effect, which the log records.
	pub fn stop(&mut self, rules: &mut Rules) {
		for job in &mut self.jobs {
			if matches!(job.stage, Stage::Running(_)) {
				job.finish(rules, Err(Refusal::Stopped));
			}
		}
		self.jobs.clear();
	}
}

impl Job {
	fn unfinished(&self) -> bool {
		!matches!(self.stage, Stage::Finished(_))
	}
	fn finish(&mut self, rules: &mut Rules, reply: Reply) {
		if let Some(agent) = rules.agent(self.agent).map(|agent| agent.name.clone()) {
			rules.record(LogEntry {
				at: super::agent_access::now_ms(),
				agent,
				tool: agent_host::changes::name(&self.change).to_owned(),
				guild: Some(self.guild).filter(|guild| guild.0 != 0),
				outcome: reply
					.as_ref()
					.map_or_else(|refusal| refusal.outcome(), |_| Outcome::Allowed),
			});
		}
		self.stage = Stage::Finished(reply);
		// Results are kept for a while; pictures need not be.
		self.upload = None;
		match &self.change {
			Change::CreateServer { .. }
			| Change::EditServer(_)
			| Change::Admin(_)
			| Change::Account(_)
			| Change::Messages(_) => {
				self.change = Change::LoadServer;
			}
			_ => {}
		}
	}
	fn answer(&mut self, now: Instant) {
		let reply = match &self.stage {
			Stage::Finished(Ok(result)) => {
				Ok(json!({"change_id": self.id, "status": "done", "result": result}))
			}
			Stage::Finished(Err(refusal)) => Err(*refusal),
			_ if self
				.caller
				.as_ref()
				.is_none_or(|(_, deadline)| now < *deadline) =>
			{
				return;
			}
			Stage::Waiting => Ok(json!({"change_id": self.id, "status": "waiting_for_approval"})),
			_ => Ok(json!({"change_id": self.id, "status": "running"})),
		};
		if let Some((caller, _)) = self.caller.take() {
			let _ = caller.send(reply);
		}
	}
}

/// The least access among the areas a change touches, unless one of them is off.
pub fn admitted(
	state: &State,
	agent: &Agent,
	guild: Id,
	change: &Change,
) -> Result<Access, Refusal> {
	// What belongs to the account rather than to a server is up to its own area.
	if !change.fits(guild)
		|| guild.0 != 0 && (!agent.guilds.contains(&guild) || state.guild(guild).is_none())
	{
		return Err(Refusal::Server);
	}
	// Reading is granted channel by channel; an unknown one is refused by the check that follows.
	if let Some(channel) = change.reads().filter(|_| guild.0 != 0) {
		return match state.agent_home(guild, channel) {
			Some(home) if !agent.readable.contains(&home) => Err(Refusal::Reading),
			_ => Ok(Access::Allow),
		};
	}
	let access = change
		.areas(guild)
		.iter()
		.map(|area| agent.permissions.get(*area))
		.min()
		.filter(|access| *access != Access::Off)
		.ok_or(Refusal::Area)?;
	if guild.0 == 0
		&& !state
			.agent_people(change)
			.iter()
			.all(|person| agent.people.contains(person))
	{
		return Err(Refusal::Person);
	}
	Ok(access)
}

fn quota_spent(
	unasked: &mut Unasked,
	agent: u64,
	guild: Id,
	change: &Change,
	now: Instant,
) -> bool {
	unasked.get_mut(&agent).is_some_and(|times| {
		times.retain(|(at, _)| now.duration_since(*at) < QUOTA_WINDOW);
		times.len() >= QUOTA
			|| change.areas(guild).first().is_some_and(|area| {
				times.iter().filter(|(_, used)| used == area).count() >= area_quota(*area)
			})
	})
}

fn explain(failure: Failure) -> &'static str {
	match failure {
		Failure::Ambiguous => {
			"The outcome is unknown: the change may have been made. Read the server before retrying."
		}
		failure => failure.label(),
	}
}

#[cfg(all(test, feature = "demo"))]
mod tests {
	use super::*;
	use client_core::agent_changes::ChannelEdit;
	use model::agent_access::Permissions;

	struct Desk {
		state: State,
		rules: Rules,
		changes: Changes,
		guild: Id,
		channel: Id,
		now: Instant,
	}
	fn desk(access: Access) -> Desk {
		let mut state = test_support::chat_demo_state();
		let mut permissions = test_support::permission_snapshot(&state);
		for guild in &mut permissions.guilds {
			guild.owner = state.user.as_ref().map(|user| user.id);
		}
		state.permissions.replace(permissions).unwrap();
		let guild = state.guilds[0].id;
		let channel = state
			.channels
			.iter()
			.find(|channel| channel.guild == Some(guild) && channel.kind == 0)
			.unwrap()
			.id;
		let mut permissions = Permissions::default();
		permissions.set(Area::Channels, access);
		Desk {
			state,
			rules: Rules {
				account: Id(1),
				agents: vec![Agent {
					id: 7,
					name: "Agent".into(),
					token_hash: [0; 32],
					guilds: vec![guild],
					permissions,
					readable: Vec::new(),
					people: Vec::new(),
				}],
				log: Vec::new(),
				folder: None,
			},
			changes: Changes::default(),
			guild,
			channel,
			now: Instant::now(),
		}
	}
	impl Desk {
		fn rename(&self, name: &str) -> Change {
			Change::EditChannel {
				channel: self.channel,
				edit: ChannelEdit {
					name: Some(name.into()),
					..Default::default()
				},
			}
		}
		fn submit(&mut self, change: Change) -> oneshot::Receiver<Reply> {
			let (reply, answer) = oneshot::channel();
			let agent = &self.rules.agents[0];
			let submission = Submission {
				guild: self.guild,
				change,
				upload: None,
				reply,
			};
			self.changes
				.submit(&self.state, agent, submission, self.now);
			answer
		}
		fn advance(&mut self, decision: Option<(u64, bool)>) -> Option<Command> {
			self.changes
				.advance(&mut self.state, &mut self.rules, decision, self.now)
		}
		/// Answers the sent change the way the offline demo does.
		fn complete(&mut self, command: Command) {
			let Command::AgentChange {
				guild,
				request,
				change,
			} = command
			else {
				panic!("agents send only agent changes");
			};
			let event =
				crate::agent_demo::execute(&mut self.state, guild, request, *change, &mut 900_000);
			let generation = self.state.generation;
			self.state
				.apply(client_core::Envelope { generation, event });
			self.advance(None);
		}
	}

	#[test]
	fn nothing_is_sent_before_approval_and_a_declined_change_never_is() {
		let mut desk = desk(Access::Ask);
		let mut declined = desk.submit(desk.rename("one"));
		assert!(desk.advance(None).is_none());
		let id = desk.changes.question().unwrap().id;
		assert_eq!(desk.changes.question().unwrap().more, 0);
		// An answer to another question decides nothing.
		assert!(desk.advance(Some((id + 1, true))).is_none());
		assert!(desk.advance(Some((id, false))).is_none());
		assert_eq!(declined.try_recv().unwrap(), Err(Refusal::Declined));

		let mut approved = desk.submit(desk.rename("two"));
		desk.advance(None);
		let id = desk.changes.question().unwrap().id;
		let command = desk.advance(Some((id, true))).unwrap();
		desk.complete(command);
		assert_eq!(approved.try_recv().unwrap().unwrap()["status"], "done");
		assert_eq!(desk.state.channel(desk.channel).unwrap().name, "two");
		let outcomes: Vec<_> = desk.rules.log.iter().map(|entry| entry.outcome).collect();
		assert_eq!(outcomes, [Outcome::Denied, Outcome::Allowed]);
	}

	#[test]
	fn allow_still_asks_before_deleting_and_after_many_changes() {
		let mut desk = desk(Access::Allow);
		let _delete = desk.submit(Change::DeleteChannel(desk.channel));
		assert!(desk.advance(None).is_none());
		assert!(desk.changes.question().is_some());
		desk.changes.stop(&mut desk.rules);
		for index in 0..QUOTA {
			let _answer = desk.submit(desk.rename(&format!("name-{index}")));
			let command = desk.advance(None).unwrap();
			desk.complete(command);
			desk.now += PACE;
		}
		let _next = desk.submit(desk.rename("one-more"));
		assert!(desk.advance(None).is_none());
		assert!(desk.changes.question().is_some());
	}

	#[test]
	fn requests_are_spaced_out_even_across_turning_access_off_and_on() {
		let mut desk = desk(Access::Allow);
		desk.rules.agents[0]
			.permissions
			.set(Area::Invites, Access::Allow);
		let _first = desk.submit(desk.rename("first"));
		let command = desk.advance(None).unwrap();
		desk.complete(command);
		desk.changes.stop(&mut desk.rules);
		let _second = desk.submit(Change::LoadInvites);
		let _third = desk.submit(desk.rename("third"));
		assert!(desk.advance(None).is_none());
		assert_eq!(desk.changes.wake_after(desk.now), Some(PACE));
		desk.now += PACE;
		let command = desk.advance(None).unwrap();
		desk.complete(command);
		assert!(desk.advance(None).is_none());
		desk.now += PACE;
		assert!(desk.advance(None).is_some());
	}

	#[test]
	fn a_new_server_always_asks_and_is_shared_only_with_the_agent_that_made_it() {
		let mut desk = desk(Access::Allow);
		desk.guild = Id(0);
		let mut other = desk.rules.agents[0].clone();
		other.id = 8;
		desk.rules.agents.push(other);
		let create = || Change::CreateServer {
			name: "New home".into(),
			icon: None,
		};
		// Its own area has to be on, whatever else the agent may do.
		assert_eq!(
			desk.submit(create()).try_recv().unwrap(),
			Err(Refusal::Area)
		);
		desk.rules.agents[0]
			.permissions
			.set(Area::Servers, Access::Allow);
		let mut answer = desk.submit(create());
		assert!(desk.advance(None).is_none());
		let id = desk.changes.question().unwrap().id;
		let command = desk.advance(Some((id, true))).unwrap();
		desk.complete(command);
		let reply = answer.try_recv().unwrap().unwrap();
		let created = Id(reply["result"]["server_id"]
			.as_str()
			.unwrap()
			.parse()
			.unwrap());
		assert!(desk.rules.agents[0].guilds.contains(&created));
		assert!(!desk.rules.agents[1].guilds.contains(&created));
		assert!(desk.state.guild(created).is_some());
	}

	#[test]
	fn account_changes_need_their_own_area_even_without_a_server() {
		let mut desk = desk(Access::Allow);
		desk.guild = Id(0);
		let status = || {
			Change::Account(Box::new(Account::SetStatus {
				presence: None,
				text: Some("Away".into()),
				clear_after_minutes: None,
			}))
		};
		let mut refused = desk.submit(status());
		assert_eq!(refused.try_recv(), Ok(Err(Refusal::Area)));
		desk.rules.agents[0]
			.permissions
			.set(Area::Profile, Access::Allow);
		let mut answer = desk.submit(status());
		let command = desk.advance(None).unwrap();
		desk.complete(command);
		assert!(matches!(answer.try_recv(), Ok(Ok(_))));
		assert!(matches!(
			desk.changes.status,
			Some(Account::SetStatus { .. })
		));
	}

	#[test]
	fn private_messages_reach_only_people_the_user_picked_and_the_first_one_asks() {
		let mut desk = desk(Access::Allow);
		desk.guild = Id(0);
		let conversation = desk
			.state
			.channels
			.iter_mut()
			.find(|channel| channel.guild.is_none() && channel.kind == 1)
			.unwrap();
		conversation.last_message = None;
		let (channel, person) = (conversation.id, conversation.recipients[0].id);
		let send = || {
			Change::Messages(Box::new(client_core::agent_messages::Action::Send {
				channel,
				content: "Hello".into(),
				reply: None,
				ping: false,
				image: None,
			}))
		};
		// Writing in servers does not open private conversations.
		desk.rules.agents[0]
			.permissions
			.set(Area::Messages, Access::Allow);
		assert_eq!(desk.submit(send()).try_recv(), Ok(Err(Refusal::Area)));
		desk.rules.agents[0]
			.permissions
			.set(Area::Direct, Access::Allow);
		assert_eq!(desk.submit(send()).try_recv(), Ok(Err(Refusal::Person)));
		desk.rules.agents[0].people.push(person);
		let _first = desk.submit(send());
		assert!(desk.advance(None).is_none());
		assert!(desk.changes.question().is_some());
		desk.changes.stop(&mut desk.rules);
		desk.state
			.channels
			.iter_mut()
			.find(|known| known.id == channel)
			.unwrap()
			.last_message = Some(Id(5));
		let _next = desk.submit(send());
		assert!(desk.advance(None).is_some());
	}

	#[test]
	fn posting_is_asked_about_long_before_other_changes() {
		let mut desk = desk(Access::Allow);
		let agent = desk.rules.agents[0].id;
		let used = (0..area_quota(Area::Posts)).map(|_| (desk.now, Area::Posts));
		desk.changes.unasked.insert(agent, used.collect());
		let post = Change::CreatePost {
			channel: desk.channel,
			title: "t".into(),
			content: "c".into(),
			tags: Vec::new(),
		};
		let rename = desk.rename("name");
		assert!(quota_spent(
			&mut desk.changes.unasked,
			agent,
			desk.guild,
			&post,
			desk.now
		));
		assert!(!quota_spent(
			&mut desk.changes.unasked,
			agent,
			desk.guild,
			&rename,
			desk.now
		));
	}

	#[test]
	fn withdrawn_access_applies_to_changes_already_waiting() {
		for withdraw in [
			(|rules: &mut Rules| rules.agents.clear()) as fn(&mut Rules),
			|rules| rules.agents[0].guilds.clear(),
			|rules| rules.agents[0].permissions = Permissions::default(),
		] {
			let mut desk = desk(Access::Ask);
			let mut answer = desk.submit(desk.rename("late"));
			desk.advance(None);
			let id = desk.changes.question().unwrap().id;
			withdraw(&mut desk.rules);
			assert!(desk.advance(Some((id, true))).is_none());
			assert!(answer.try_recv().unwrap().is_err());
		}
	}

	#[test]
	fn a_repeated_request_joins_the_first_and_a_long_wait_returns_its_id() {
		let mut desk = desk(Access::Ask);
		let _lost = desk.submit(desk.rename("same"));
		let mut again = desk.submit(desk.rename("same"));
		desk.advance(None);
		assert_eq!(desk.changes.question().unwrap().more, 0);
		desk.now += MAX_WAIT;
		desk.advance(None);
		let status = again.try_recv().unwrap().unwrap();
		assert_eq!(status["status"], "waiting_for_approval");
		let id = status["change_id"].as_u64().unwrap();
		// Another agent cannot follow it.
		let (reply, mut answer) = oneshot::channel();
		desk.changes.watch(8, id, reply, desk.now);
		assert_eq!(answer.try_recv().unwrap(), Err(Refusal::NoSuchChange));
		desk.now += APPROVAL_LIFETIME;
		let (reply, mut answer) = oneshot::channel();
		desk.changes.watch(7, id, reply, desk.now);
		desk.advance(None);
		assert_eq!(answer.try_recv().unwrap(), Err(Refusal::Unanswered));
	}

	#[test]
	fn only_the_channels_the_user_picked_can_be_read() {
		let mut desk = desk(Access::Allow);
		desk.rules.agents[0]
			.permissions
			.set(Area::Messages, Access::Allow);
		let read = Change::Messages(Box::new(client_core::agent_messages::Action::Read {
			channel: desk.channel,
			before: None,
		}));
		// Being allowed to write does not open a channel for reading.
		let mut refused = desk.submit(read.clone());
		assert_eq!(refused.try_recv(), Ok(Err(Refusal::Reading)));
		desk.rules.agents[0].readable.push(desk.channel);
		let mut pending = desk.submit(read.clone());
		// Taking it back also stops a request that is still waiting.
		desk.rules.agents[0].readable.clear();
		assert!(desk.advance(None).is_none());
		assert_eq!(pending.try_recv(), Ok(Err(Refusal::Reading)));
	}
}

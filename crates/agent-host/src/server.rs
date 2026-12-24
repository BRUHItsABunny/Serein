//! Loopback listener: bounded connections, token checks and hand-off to the state owner.
use crate::{
	http::{self, Refusal},
	rpc::{self, Step},
	tools::{self, Tool},
};
use model::agent_access::Permissions;
use std::{
	collections::HashMap,
	net::Ipv4Addr,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	sync::{Semaphore, mpsc, oneshot, watch},
	task::JoinSet,
};

const MAX_CONNECTIONS: usize = 16;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The state owner answers reads within a frame; past this it is stuck or shutting down.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Changes wait for Discord or the user. The state owner answers at [`MAX_WAIT`] regardless.
const CHANGE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a change may keep its caller waiting before it answers that it is unfinished.
pub const MAX_WAIT: Duration = Duration::from_secs(45);
const RATE_WINDOW: Duration = Duration::from_secs(60);
const RATE_LIMIT: u32 = 120;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Credential {
	pub agent: u64,
	pub hash: [u8; 32],
	/// Decides only which tools are listed; the state owner checks every call itself.
	pub permissions: Permissions,
}

/// One authenticated tool call. The receiver looks the agent up again: it may have been
/// revoked, or lost a server, since the token was checked.
pub struct Call {
	pub agent: u64,
	pub tool: Tool,
	pub reply: oneshot::Sender<tools::Reply>,
}

struct Shared {
	port: u16,
	credentials: watch::Receiver<Vec<Credential>>,
	calls: mpsc::Sender<Call>,
	wake: Box<dyn Fn() + Send + Sync>,
	/// Window start and request count per agent.
	rates: Mutex<HashMap<u64, (Instant, u32)>>,
}

/// Opens the loopback port, waiting briefly for a listener that is just being replaced.
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
	let mut attempts = 0;
	loop {
		match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
			Err(_) if attempts < 5 => {
				attempts += 1;
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			result => return result,
		}
	}
}

/// Serves until dropped, which also closes every connection.
pub async fn serve(
	listener: TcpListener,
	credentials: watch::Receiver<Vec<Credential>>,
	calls: mpsc::Sender<Call>,
	wake: impl Fn() + Send + Sync + 'static,
) {
	let Ok(address) = listener.local_addr() else {
		return;
	};
	let shared = Arc::new(Shared {
		port: address.port(),
		credentials,
		calls,
		wake: Box::new(wake),
		rates: Mutex::default(),
	});
	let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
	let mut connections = JoinSet::new();
	loop {
		let Ok(slot) = slots.clone().acquire_owned().await else {
			return;
		};
		while connections.try_join_next().is_some() {}
		match listener.accept().await {
			Ok((stream, _)) => {
				let shared = shared.clone();
				connections.spawn(async move {
					connection(stream, &shared).await;
					drop(slot);
				});
			}
			// Out of sockets, or the peer gave up first; never spin on it.
			Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
		}
	}
}

async fn connection(mut stream: TcpStream, shared: &Shared) {
	let request = tokio::time::timeout(
		READ_TIMEOUT,
		http::read(&mut stream, shared.port, |hash| {
			shared.agent(hash).is_some()
		}),
	)
	.await
	.unwrap_or(Err(Refusal(408)));
	let (status, body) = match request {
		Ok(request) => shared.answer(request).await,
		Err(Refusal(status)) => (status, Vec::new()),
	};
	let _ = tokio::time::timeout(WRITE_TIMEOUT, async {
		stream.write_all(&http::response(status, &body)).await?;
		stream.shutdown().await?;
		// Closing with unread input resets the connection and can discard the answer.
		let mut rest = [0_u8; 4096];
		for _ in 0..32 {
			if stream.read(&mut rest).await? == 0 {
				break;
			}
		}
		std::io::Result::Ok(())
	})
	.await;
}

impl Shared {
	fn agent(&self, hash: &[u8; 32]) -> Option<(u64, Permissions)> {
		self.credentials
			.borrow()
			.iter()
			.find(|credential| credential.hash == *hash)
			.map(|credential| (credential.agent, credential.permissions))
	}
	fn admit(&self, agent: u64) -> bool {
		let Ok(mut rates) = self.rates.lock() else {
			return false;
		};
		let now = Instant::now();
		rates.retain(|_, (start, _)| now.duration_since(*start) < RATE_WINDOW);
		let (_, count) = rates.entry(agent).or_insert((now, 0));
		*count += 1;
		*count <= RATE_LIMIT
	}
	async fn answer(&self, request: http::Request) -> (u16, Vec<u8>) {
		let Some((agent, permissions)) = self.agent(&request.token) else {
			return (401, Vec::new());
		};
		if !self.admit(agent) {
			return (429, Vec::new());
		}
		let value = match rpc::handle(&request.body, permissions) {
			Step::Accepted => return (202, Vec::new()),
			Step::Reply(value) => value,
			Step::Call { id, tool } => {
				let limit = if tool.waits() {
					CHANGE_TIMEOUT
				} else {
					CALL_TIMEOUT
				};
				let (reply, answer) = oneshot::channel();
				if self.calls.try_send(Call { agent, tool, reply }).is_err() {
					return (503, Vec::new());
				}
				(self.wake)();
				let reply = match tokio::time::timeout(limit, answer).await {
					Ok(Ok(reply)) => reply,
					Ok(Err(_)) => Err(tools::Refusal::Stopped),
					Err(_) => Err(tools::Refusal::Unavailable),
				};
				rpc::tool_result(id, reply)
			}
		};
		(200, value.to_string().into_bytes())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::{Value, json};

	struct Host {
		port: u16,
		token: String,
		credentials: watch::Sender<Vec<Credential>>,
		calls: mpsc::Receiver<Call>,
		server: tokio::task::JoinHandle<()>,
	}
	async fn host() -> Host {
		let (token, hash) = crate::new_token().unwrap();
		let (credentials, receive) = watch::channel(vec![Credential {
			agent: 7,
			hash,
			permissions: Permissions::ASK,
		}]);
		let (send, calls) = mpsc::channel(4);
		let listener = bind(0).await.unwrap();
		let port = listener.local_addr().unwrap().port();
		Host {
			port,
			token: token.to_string(),
			credentials,
			calls,
			server: tokio::spawn(serve(listener, receive, send, || {})),
		}
	}
	async fn exchange(port: u16, request: String) -> (u16, Value) {
		let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
			.await
			.unwrap();
		stream.write_all(request.as_bytes()).await.unwrap();
		let mut answer = String::new();
		stream.read_to_string(&mut answer).await.unwrap();
		let (head, body) = answer.split_once("\r\n\r\n").unwrap();
		let status = head.split(' ').nth(1).unwrap().parse().unwrap();
		(status, serde_json::from_str(body).unwrap_or(Value::Null))
	}
	fn post(host: &Host, extra: &str, body: &Value) -> String {
		let body = body.to_string();
		format!(
			"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\n\r\n{body}",
			host.port,
			host.token,
			body.len()
		)
	}

	#[tokio::test]
	async fn refuses_browsers_strangers_and_malformed_requests() {
		let host = host().await;
		let ping = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
		let good = post(&host, "", &ping);
		assert_eq!(exchange(host.port, good.clone()).await.0, 200);
		let rebound = format!("Host: attacker.example:{}", host.port);
		let local = format!("Host: 127.0.0.1:{}", host.port);
		for (request, status) in [
			(good.replace(&local, &rebound), 403),
			(post(&host, "Origin: http://127.0.0.1\r\n", &ping), 403),
			(good.replace(&host.token, "serein_00"), 401),
			(good.replace("Authorization", "X-Other"), 401),
			(good.replace("POST /mcp", "GET /mcp"), 405),
			(good.replace("POST /mcp", "POST /other"), 404),
			(good.replace("application/json", "text/plain"), 415),
			(post(&host, "Transfer-Encoding: chunked\r\n", &ping), 411),
			(post(&host, "Content-Length: 1\r\n", &ping), 400),
			(
				post(&host, "MCP-Protocol-Version: 1999-01-01\r\n", &ping),
				400,
			),
			(
				good.replace("Content-Length: ", "Content-Length: 9999999"),
				413,
			),
			(
				post(&host, &format!("X: {}\r\n", "a".repeat(20_000)), &ping),
				431,
			),
		] {
			assert_eq!(
				exchange(host.port, request.clone()).await.0,
				status,
				"{request:.200}"
			);
		}
		// Revoking an agent takes effect on its next request.
		host.credentials.send_replace(Vec::new());
		assert_eq!(exchange(host.port, good).await.0, 401);
	}

	#[tokio::test]
	async fn negotiates_and_hands_tool_calls_to_the_state_owner() {
		let mut host = host().await;
		let initialize = |version: &str| json!({"jsonrpc": "2.0", "id": "a", "method": "initialize", "params": {"protocolVersion": version}});
		for (asked, offered) in [
			("2025-06-18", "2025-06-18"),
			("2099-01-01", rpc::VERSIONS[0]),
		] {
			let (_, value) = exchange(host.port, post(&host, "", &initialize(asked))).await;
			assert_eq!(value["result"]["protocolVersion"], offered);
			assert_eq!(value["id"], "a");
		}
		let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
		assert_eq!(
			exchange(host.port, post(&host, "", &initialized)).await.0,
			202
		);
		let call = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_servers"}});
		let request = tokio::spawn(exchange(host.port, post(&host, "", &call)));
		let received = host.calls.recv().await.unwrap();
		assert_eq!(
			(received.agent, received.tool),
			(7, Tool::Read(tools::Read::ListServers))
		);
		received.reply.send(Ok(json!({"servers": []}))).unwrap();
		let (_, value) = request.await.unwrap();
		assert_eq!(value["result"]["content"][0]["text"], r#"{"servers":[]}"#);
		assert_eq!(value["result"]["isError"], false);
		// Turning access off closes the port.
		host.server.abort();
		let _ = host.server.await;
		assert!(
			TcpStream::connect((Ipv4Addr::LOCALHOST, host.port))
				.await
				.is_err()
		);
	}

	#[tokio::test]
	async fn limits_each_agent_and_rejects_batches() {
		let host = host().await;
		let batch = json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]);
		let (_, value) = exchange(host.port, post(&host, "", &batch)).await;
		assert_eq!(value["error"]["code"], -32600);
		let ping = post(
			&host,
			"",
			&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
		);
		for _ in 1..RATE_LIMIT {
			assert_eq!(exchange(host.port, ping.clone()).await.0, 200);
		}
		assert_eq!(exchange(host.port, ping).await.0, 429);
	}
}

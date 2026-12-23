//! The small part of HTTP/1.1 MCP needs: one bounded JSON POST per connection.
use crate::digest;
use tokio::io::{AsyncRead, AsyncReadExt};

const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY: usize = 64 * 1024;

pub(crate) struct Request {
	/// Digest of the presented bearer token.
	pub token: [u8; 32],
	pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refusal(pub u16);

struct Head {
	token: [u8; 32],
	length: usize,
	expects_continue: bool,
}

/// Reads one request. `authorize` runs before any body byte is accepted.
pub(crate) async fn read<S: AsyncRead + tokio::io::AsyncWrite + Unpin>(
	stream: &mut S,
	port: u16,
	authorize: impl Fn(&[u8; 32]) -> bool,
) -> Result<Request, Refusal> {
	let mut bytes = Vec::with_capacity(2048);
	let (head, start) = loop {
		if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
			break (parse(&bytes[..end + 4], port)?, end + 4);
		}
		if bytes.len() >= MAX_HEAD {
			return Err(Refusal(431));
		}
		let mut chunk = [0_u8; 2048];
		match stream.read(&mut chunk).await {
			Ok(0) | Err(_) => return Err(Refusal(400)),
			Ok(read) => bytes.extend_from_slice(&chunk[..read]),
		}
	};
	if !authorize(&head.token) {
		return Err(Refusal(401));
	}
	let mut body = bytes.split_off(start);
	if body.len() > head.length {
		return Err(Refusal(400));
	}
	if head.expects_continue && body.is_empty() {
		use tokio::io::AsyncWriteExt;
		stream
			.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
			.await
			.map_err(|_| Refusal(400))?;
	}
	let received = body.len();
	body.resize(head.length, 0);
	stream
		.read_exact(&mut body[received..])
		.await
		.map_err(|_| Refusal(400))?;
	Ok(Request {
		token: head.token,
		body,
	})
}

fn parse(bytes: &[u8], port: u16) -> Result<Head, Refusal> {
	let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
	let mut request = httparse::Request::new(&mut headers);
	match request.parse(bytes) {
		Ok(httparse::Status::Complete(_)) => {}
		Err(httparse::Error::TooManyHeaders) => return Err(Refusal(431)),
		_ => return Err(Refusal(400)),
	}
	// A repeated header could be read differently by whoever checked it before us.
	let one = |name: &str| -> Result<Option<&str>, Refusal> {
		let mut found = request
			.headers
			.iter()
			.filter(|header| header.name.eq_ignore_ascii_case(name));
		let value = found.next();
		if found.next().is_some() {
			return Err(Refusal(400));
		}
		value
			.map(|header| {
				std::str::from_utf8(header.value)
					.map(str::trim)
					.map_err(|_| Refusal(400))
			})
			.transpose()
	};
	// A web page can reach loopback through a hostname it controls (DNS rebinding), and
	// browsers name the page in Origin. Agents are not browsers, so any Origin is refused.
	let local = one("host")?.is_some_and(|host| {
		host.strip_suffix(&format!(":{port}"))
			.is_some_and(|name| name == "127.0.0.1" || name.eq_ignore_ascii_case("localhost"))
	});
	if !local || one("origin")?.is_some() {
		return Err(Refusal(403));
	}
	if request.path.and_then(|path| path.split('?').next()) != Some("/mcp") {
		return Err(Refusal(404));
	}
	let token = one("authorization")?
		.and_then(|value| value.split_once(' '))
		.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
		.map(|(_, token)| digest(token.trim().as_bytes()))
		.ok_or(Refusal(401))?;
	// GET would open a server-to-client stream and DELETE would end a session; this server
	// has neither, and MCP defines 405 as the answer.
	if request.method != Some("POST") {
		return Err(Refusal(405));
	}
	if !one("content-type")?.is_some_and(|value| {
		value
			.split(';')
			.next()
			.is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
	}) {
		return Err(Refusal(415));
	}
	if one("mcp-protocol-version")?.is_some_and(|value| !crate::rpc::VERSIONS.contains(&value)) {
		return Err(Refusal(400));
	}
	if one("transfer-encoding")?.is_some() {
		return Err(Refusal(411));
	}
	let length = one("content-length")?.ok_or(Refusal(411))?;
	if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_digit()) {
		return Err(Refusal(400));
	}
	let length = length
		.parse()
		.ok()
		.filter(|length| *length <= MAX_BODY)
		.ok_or(Refusal(413))?;
	Ok(Head {
		token,
		length,
		expects_continue: one("expect")?
			.is_some_and(|value| value.eq_ignore_ascii_case("100-continue")),
	})
}

pub(crate) fn response(status: u16, body: &[u8]) -> Vec<u8> {
	let reason = match status {
		200 => "OK",
		202 => "Accepted",
		400 => "Bad Request",
		401 => "Unauthorized",
		403 => "Forbidden",
		404 => "Not Found",
		405 => "Method Not Allowed",
		408 => "Request Timeout",
		411 => "Length Required",
		413 => "Content Too Large",
		415 => "Unsupported Media Type",
		429 => "Too Many Requests",
		431 => "Request Header Fields Too Large",
		_ => "Service Unavailable",
	};
	let extra = match status {
		401 => "WWW-Authenticate: Bearer\r\n",
		405 => "Allow: POST\r\n",
		429 => "Retry-After: 60\r\n",
		_ => "",
	};
	let mut out = format!(
		"HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{extra}\r\n",
		body.len()
	)
	.into_bytes();
	out.extend_from_slice(body);
	out
}

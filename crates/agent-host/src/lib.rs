//! Serein's MCP server for local agents. It listens on loopback only, speaks MCP's Streamable
//! HTTP transport and knows nothing about Discord transports or credentials: every tool call
//! goes to the thread that owns [`client_core::State`], which checks the user's rules again and
//! has the user approve changes where those rules say so.
mod account;
mod audit;
pub mod changes;
mod http;
mod messages;
mod people;
mod rpc;
mod server;
pub mod tools;

pub use server::{Call, Credential, MAX_WAIT, bind, serve};

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const TOKEN_PREFIX: &str = "serein_";

/// A new agent token with 256 bits of randomness, and the digest to keep.
pub fn new_token() -> Option<(Zeroizing<String>, [u8; 32])> {
	let mut secret = Zeroizing::new([0_u8; 32]);
	getrandom::fill(&mut *secret).ok()?;
	let mut token = Zeroizing::new(String::with_capacity(TOKEN_PREFIX.len() + 64));
	token.push_str(TOKEN_PREFIX);
	for byte in *secret {
		for digit in [byte >> 4, byte & 15] {
			token.push(char::from_digit(digit.into(), 16)?);
		}
	}
	let hash = digest(token.as_bytes());
	Some((token, hash))
}

/// Tokens are random, so a plain digest is enough, and comparing digests reveals nothing
/// useful about a token through timing.
fn digest(token: &[u8]) -> [u8; 32] {
	Sha256::digest(token).into()
}

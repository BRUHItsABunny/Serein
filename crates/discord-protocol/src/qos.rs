//! `QosToken` protobuf carried by Identify (`discord_protos.qos_token.v1.QosToken`).
//!
//! ```proto
//! message QosToken {
//!   ClientProvidedQosData client_provided = 1; // { bool is_active = 1; }
//!   DerivedQosData derived = 2;                // raw bytes copied from READY
//! }
//! ```
//!
//! Wire value is standard base64. Serein only interprets the two field envelopes; the
//! server-issued derived message is copied verbatim so future fields survive a round trip.

const MAX_TOKEN_BYTES: usize = 2048;

#[derive(Debug, PartialEq, Eq)]
pub struct Token {
	pub active: bool,
	/// Raw encoded `DerivedQosData` (field 2 payload from READY).
	pub derived: Option<Vec<u8>>,
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
	if input.is_empty() || input.len() > MAX_TOKEN_BYTES || !input.len().is_multiple_of(4) {
		return None;
	}
	let mut out = Vec::with_capacity(input.len() / 4 * 3);
	let mut chunk = [0u8; 4];
	for (index, part) in input.as_bytes().as_chunks::<4>().0.iter().enumerate() {
		let last = index == input.len() / 4 - 1;
		let mut padding = 0;
		for (i, byte) in part.iter().copied().enumerate() {
			chunk[i] = match byte {
				b'A'..=b'Z' => byte - b'A',
				b'a'..=b'z' => byte - b'a' + 26,
				b'0'..=b'9' => byte - b'0' + 52,
				b'+' => 62,
				b'/' => 63,
				b'=' if last && i >= 2 => {
					padding += 1;
					0
				}
				_ => return None,
			};
		}
		if padding == 1 && part[3] != b'=' || padding == 2 && (part[2] != b'=' || part[3] != b'=') {
			return None;
		}
		let word = u32::from(chunk[0]) << 18
			| u32::from(chunk[1]) << 12
			| u32::from(chunk[2]) << 6
			| u32::from(chunk[3]);
		out.push((word >> 16) as u8);
		if padding < 2 {
			out.push((word >> 8) as u8);
		}
		if padding == 0 {
			out.push(word as u8);
		}
	}
	Some(out)
}

fn base64_encode(input: &[u8]) -> String {
	const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
	let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
	for chunk in input.chunks(3) {
		let bytes = [
			chunk[0],
			*chunk.get(1).unwrap_or(&0),
			*chunk.get(2).unwrap_or(&0),
		];
		let word = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]);
		for i in 0..4 {
			if i <= chunk.len() {
				out.push(TABLE[((word >> (18 - 6 * i)) & 63) as usize] as char);
			} else {
				out.push('=');
			}
		}
	}
	out
}

fn varint(data: &[u8], at: &mut usize) -> Option<u64> {
	let mut value = 0u64;
	for shift in (0..64).step_by(7) {
		let byte = *data.get(*at)?;
		*at += 1;
		value |= u64::from(byte & 0x7f) << shift;
		if byte & 0x80 == 0 {
			return Some(value);
		}
	}
	None
}

fn field<'a>(data: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
	let len = usize::try_from(varint(data, at)?).ok()?;
	let start = *at;
	let end = start.checked_add(len)?;
	if end > data.len() {
		return None;
	}
	*at = end;
	Some(&data[start..end])
}

/// READY carries the base64 raw `DerivedQosData` message itself (not wrapped in QosToken).
/// Identify field 2 copies those bytes verbatim.
pub fn derived_bytes(input: &str) -> Option<Vec<u8>> {
	let bytes = base64_decode(input)?;
	(!bytes.is_empty()).then_some(bytes)
}

/// Decode a READY/Identify token. Malformed input is treated as absent.
pub fn decode(input: &str) -> Option<Token> {
	let bytes = base64_decode(input)?;
	let mut at = 0;
	let mut active = false;
	let mut derived = None;
	while at < bytes.len() {
		let tag = varint(&bytes, &mut at)?;
		match tag >> 3 {
			1 => {
				let inner = field(&bytes, &mut at)?;
				let mut pos = 0;
				while pos < inner.len() {
					let tag = varint(inner, &mut pos)?;
					if tag >> 3 == 1 {
						if tag & 7 == 0 {
							active = varint(inner, &mut pos)? != 0;
						} else if tag & 7 == 2 {
							field(inner, &mut pos)?;
						} else {
							return None;
						}
					} else {
						skip(inner, &mut pos, tag & 7)?;
					}
				}
			}
			2 => {
				let inner = field(&bytes, &mut at)?;
				if !inner.is_empty() {
					derived = Some(inner.to_vec());
				}
			}
			_ => skip(&bytes, &mut at, tag & 7)?,
		}
	}
	Some(Token { active, derived })
}

fn skip(data: &[u8], at: &mut usize, wire: u64) -> Option<()> {
	match wire {
		0 => {
			varint(data, at)?;
		}
		1 => *at = at.checked_add(8).filter(|end| *end <= data.len())?,
		2 => {
			field(data, at)?;
		}
		5 => *at = at.checked_add(4).filter(|end| *end <= data.len())?,
		_ => return None,
	}
	Some(())
}

pub fn encode(active: bool, derived: Option<&[u8]>) -> String {
	let mut out = Vec::with_capacity(8 + derived.map_or(0, <[u8]>::len));
	if active {
		out.extend_from_slice(&[0x0a, 0x02, 0x08, 0x01]);
	} else {
		out.extend_from_slice(&[0x0a, 0x00]);
	}
	if let Some(derived) = derived.filter(|d| !d.is_empty() && d.len() < 1800) {
		out.push(0x12);
		if derived.len() < 128 {
			out.push(derived.len() as u8);
		} else {
			// Two-byte varint length; derived tokens here are far below 16 KiB.
			out.push((derived.len() as u8 & 0x7f) | 0x80);
			out.push((derived.len() >> 7) as u8);
		}
		out.extend_from_slice(derived);
	}
	base64_encode(&out)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn official_inactive_and_active_vectors_and_derived_round_trip() {
		assert_eq!(
			decode("CgIIAQ==").unwrap(),
			Token {
				active: true,
				derived: None
			}
		);
		assert_eq!(
			decode("CgA=").unwrap(),
			Token {
				active: false,
				derived: None
			}
		);
		assert_eq!(encode(true, None), "CgIIAQ==");
		assert_eq!(encode(false, None), "CgA=");
		// READY carries base64(DerivedQosData) directly; Identify wraps it as field 2.
		let raw = [0x0a, 0x03, 1, 2, 3, 0x18, 7];
		let b64 = base64_encode(&raw);
		assert_eq!(derived_bytes(&b64).as_deref(), Some(raw.as_slice()));
		let wrapped = encode(true, derived_bytes(&b64).as_deref());
		assert_eq!(
			decode(&wrapped).unwrap().derived.as_deref(),
			Some(raw.as_slice())
		);
		let derived = vec![0x08, 0x07, 0x12, 0x03, 1, 2, 3];
		let token = encode(true, Some(&derived));
		let decoded = decode(&token).unwrap();
		assert!(decoded.active);
		assert_eq!(decoded.derived.as_deref(), Some(derived.as_slice()));
		assert!(decode("not base64!").is_none());
		assert!(decode("CgIIAQ").is_none());
		assert!(encode(false, Some(&derived)).len() < MAX_TOKEN_BYTES);
	}
}

//! Normalized wire-trace lines for comparing Serein against the official client.
//!
//! Off unless `SEREIN_PARITY_LOG` names a file. Lines are redacted, bounded and append-only;
//! nothing is read back or sent anywhere.
use std::io::Write;

const MAX_LINE: usize = 4096;

pub fn enabled() -> bool {
	std::env::var_os("SEREIN_PARITY_LOG").is_some_and(|path| !path.is_empty())
}

pub fn event(kind: &str, data: serde_json::Value) {
	let Some(path) = std::env::var_os("SEREIN_PARITY_LOG").filter(|p| !p.is_empty()) else {
		return;
	};
	let mut line = format!(
		"{{\"t\":{},\"kind\":\"{}\",\"data\":{}}}\n",
		std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.map_or(0, |d| d.as_millis()),
		kind,
		data
	);
	if line.len() > MAX_LINE {
		line.truncate(MAX_LINE);
		line.push('\n');
	}
	static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
	let _guard = LOCK.lock();
	if let Ok(mut file) = std::fs::OpenOptions::new()
		.create(true)
		.append(true)
		.open(path)
	{
		let _ = file.write_all(line.as_bytes());
	}
}

//! Speech recognition (preview): a plugin hands clips of call audio to the host's offline
//! recognizer and collects the text later, so its media worker never waits for a model.
//! The host owns the models: a plugin can ask for one to be downloaded or removed, never
//! supply its own.
use serde::{Deserialize, Serialize};

/// Largest `speech_request` request and `speech_submit` header, in bytes.
pub const MAX_SPEECH_REQUEST_BYTES: u32 = 1024;
/// Samples per second of a clip: 16-bit mono, as `media_audio` delivers.
pub const SPEECH_SAMPLE_RATE: u32 = 16_000;
/// Longest clip: 30 seconds of samples.
pub const MAX_SPEECH_CLIP_BYTES: u32 = 30 * SPEECH_SAMPLE_RATE * 2;
/// Results kept for one media worker until it polls; older ones are dropped first.
pub const MAX_SPEECH_RESULTS: usize = 16;
/// Largest text of one result, in UTF-8 bytes.
pub const MAX_SPEECH_TEXT_BYTES: usize = 4096;

/// One `speech_request`, as JSON tagged by `op`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpeechRequest {
	/// The models the host offers and whether each is on this device.
	Status,
	/// Start downloading a model; `status` reports its progress.
	Download { model: String },
	/// Stop a model's download and delete its file.
	Remove { model: String },
	/// The results of this media worker's finished clips. Media workers only.
	Poll,
}

/// The JSON header of one `speech_submit`; the clip's samples follow as raw bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSubmit {
	/// The plugin's own number for the clip, returned with its result.
	pub id: u64,
	/// A model id from `status` that is `ready`.
	pub model: String,
	/// The spoken language as a two- or three-letter code such as `de`; left out, the
	/// model detects it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub language: Option<String>,
	/// Write the text in English instead of the spoken language.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub translate: bool,
}

impl SpeechSubmit {
	/// Whether the language, when given, is a plain two- or three-letter code.
	pub fn valid(&self) -> bool {
		self.model.len() <= 32
			&& self.language.as_deref().is_none_or(|language| {
				(2..=3).contains(&language.len())
					&& language.bytes().all(|byte| byte.is_ascii_lowercase())
			})
	}
}

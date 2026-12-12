//! Live Captions (preview): captions what other people say in a call and can translate it.
//!
//! The media worker cuts each speaker's 16 kHz audio into clips at pauses, hands them to
//! Serein's offline speech recognizer and shows the text above the call controls. Audio
//! stays in memory and never leaves the device. Translation is optional: either the
//! recognizer writes English itself, or the caption text (never audio) goes to Google
//! Translate's keyless web endpoint, which is unofficial and may stop working.
use serde::{Deserialize, Serialize};
use serein_extension_sdk::host::{https, media, speech, topics};
use serein_extension_sdk::serde_json::{self, Value, json};
use serein_extension_sdk::{
	CallEvent, Caption, Element, Invocation, MediaBatch, MediaItem, Output,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

const TOPIC: &str = "serein.captions/1";
/// Bytes of one millisecond of 16 kHz mono 16-bit audio.
const MS: usize = 32;
/// A chunk louder than this root mean square counts as speech.
const VOICED_RMS: u64 = 250;
/// Quiet audio kept from before a clip's first loud chunk, so soft word starts survive.
const LEAD_BYTES: usize = 200 * MS;
/// Speech a clip needs before it is worth transcribing.
const MIN_VOICED_BYTES: usize = 300 * MS;
/// A pause this long ends a clip.
const PAUSE_US: u64 = 700_000;
/// A clip this long ends at the next short pause, and at [`MAX_CLIP_BYTES`] regardless.
const LONG_CLIP_BYTES: usize = 10_000 * MS;
const MAX_CLIP_BYTES: usize = 14_000 * MS;
const SHORT_PAUSE_US: u64 = 200_000;
/// How much new audio a clip gathers between two interim transcriptions.
const INTERIM_BYTES: usize = 2_000 * MS;
/// Speakers followed at once; a larger call's extra speakers are not captioned.
const MAX_STREAMS: usize = 24;
/// Finished clips kept while the recognizer's queue is full.
const MAX_WAITING: usize = 4;
const MAX_LINES: usize = 4;
const MAX_LINE_BYTES: usize = 512;
/// How long a finished line stays without an update.
const LINE_US: u64 = 8_000_000;
/// Finished lines waiting for a translation.
const MAX_TRANSLATIONS: usize = 8;
/// After the recognizer refuses a clip, such as for a missing model, audio is not
/// gathered for this long.
const REFUSED_US: u64 = 10_000_000;

/// Whisper's language codes with their names, the ones offered in the settings.
const LANGUAGES: &[(&str, &str)] = &[
	("ar", "Arabic"),
	("zh", "Chinese"),
	("cs", "Czech"),
	("da", "Danish"),
	("nl", "Dutch"),
	("en", "English"),
	("fi", "Finnish"),
	("fr", "French"),
	("de", "German"),
	("el", "Greek"),
	("he", "Hebrew"),
	("hi", "Hindi"),
	("hu", "Hungarian"),
	("id", "Indonesian"),
	("it", "Italian"),
	("ja", "Japanese"),
	("ko", "Korean"),
	("no", "Norwegian"),
	("pl", "Polish"),
	("pt", "Portuguese"),
	("ro", "Romanian"),
	("ru", "Russian"),
	("es", "Spanish"),
	("sv", "Swedish"),
	("th", "Thai"),
	("tr", "Turkish"),
	("uk", "Ukrainian"),
	("vi", "Vietnamese"),
];
const DETECT: &str = "Detect automatically";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Translate {
	Off,
	/// Caption text goes to Google Translate; the original stays available.
	#[default]
	Online,
	/// The recognizer writes English instead of the spoken language.
	Device,
}

const TRANSLATE_OPTIONS: [(Translate, &str); 3] = [
	(Translate::Off, "Off"),
	(Translate::Online, "Google Translate (sends caption text)"),
	(Translate::Device, "On this device (English only)"),
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
	enabled: bool,
	model: String,
	/// A language code, or empty to detect it.
	language: String,
	translate: Translate,
	/// The language Google Translate writes.
	target: String,
	/// Show what was said beside its translation.
	original: bool,
	/// Show text while someone is still talking.
	interim: bool,
}

impl Default for Settings {
	fn default() -> Self {
		Self {
			enabled: true,
			model: "base".into(),
			language: String::new(),
			translate: Translate::default(),
			target: "en".into(),
			original: true,
			interim: true,
		}
	}
}

fn language_name(code: &str) -> &'static str {
	LANGUAGES
		.iter()
		.find(|(known, _)| *known == code)
		.map_or(DETECT, |(_, name)| name)
}

fn language_code(name: &str) -> &'static str {
	LANGUAGES
		.iter()
		.find(|(_, known)| *known == name)
		.map_or("", |(code, _)| code)
}

/// What the worker needs from the host, so its logic runs in native tests.
trait Backend {
	fn submit(
		&mut self,
		id: u64,
		settings: &Settings,
		samples: &[u8],
	) -> Result<(), speech::SpeechError>;
	fn poll(&mut self) -> Vec<speech::Transcript>;
	/// The text in `target`, or `None` when it could not be translated.
	fn translate(&mut self, text: &str, source: Option<&str>, target: &str) -> Option<String>;
	fn publish(&mut self, payload: &Value);
}

struct Host;
impl Backend for Host {
	fn submit(
		&mut self,
		id: u64,
		settings: &Settings,
		samples: &[u8],
	) -> Result<(), speech::SpeechError> {
		speech::submit(
			id,
			&settings.model,
			Some(settings.language.as_str()).filter(|language| !language.is_empty()),
			settings.translate == Translate::Device,
			samples,
		)
	}
	fn poll(&mut self) -> Vec<speech::Transcript> {
		speech::poll().unwrap_or_default()
	}
	fn translate(&mut self, text: &str, source: Option<&str>, target: &str) -> Option<String> {
		let mut request = https::Request::get(translate_url(text, source, target));
		// The worker waits for the answer, so a slow one is given up on.
		request.timeout_ms = Some(2_500);
		let response = https::send(&request)
			.ok()
			.filter(|response| response.status == 200)?;
		translated(&response.json::<Value>()?)
	}
	fn publish(&mut self, payload: &Value) {
		if topics::has_subscribers(TOPIC) {
			let _ = topics::broadcast(TOPIC, payload);
		}
	}
}

fn translate_url(text: &str, source: Option<&str>, target: &str) -> String {
	let mut url = format!(
		"https://translate.googleapis.com/translate_a/single?client=gtx&dt=t&sl={}&tl={target}&q=",
		source.unwrap_or("auto")
	);
	for byte in text.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
			url.push(byte as char);
		} else {
			url.push_str(&format!("%{byte:02X}"));
		}
	}
	url
}

/// Reads the endpoint's reply, `[[["translated","original",...],...],...]`: the first
/// string of each sentence, joined.
fn translated(reply: &Value) -> Option<String> {
	let text: String = reply
		.get(0)?
		.as_array()?
		.iter()
		.filter_map(|sentence| sentence.get(0)?.as_str())
		.collect();
	let text = text.trim();
	(!text.is_empty()).then(|| text.to_owned())
}

/// The audio of one speaker that has not become a clip yet.
#[derive(Default)]
struct Stream {
	pcm: Vec<u8>,
	/// Quiet audio before any speech, at most [`LEAD_BYTES`].
	lead: Vec<u8>,
	start_us: u64,
	end_us: u64,
	/// When audio last arrived, speech or not.
	heard_us: u64,
	voiced: usize,
	quiet_us: u64,
	/// `pcm`'s length when an interim transcription was last asked for.
	interim_at: usize,
	interim_pending: bool,
	revision: u32,
}

/// A clip handed to the recognizer.
struct Sent {
	user: String,
	start_us: u64,
	end_us: u64,
	done: bool,
	revision: u32,
}

/// A finished clip the recognizer had no room for yet.
struct Waiting {
	sent: Sent,
	pcm: Vec<u8>,
}

struct Line {
	user: String,
	start_us: u64,
	end_us: u64,
	text: String,
	language: Option<String>,
	translation: Option<String>,
	done: bool,
	revision: u32,
	updated_us: u64,
}

#[derive(Default)]
struct Worker {
	settings: Settings,
	call: String,
	now_us: u64,
	streams: BTreeMap<String, Stream>,
	sent: BTreeMap<u64, Sent>,
	waiting: VecDeque<Waiting>,
	next_id: u64,
	lines: VecDeque<Line>,
	/// Finished lines to translate, by speaker and start.
	translations: VecDeque<(String, u64)>,
	/// A message from the plugin itself, such as a missing model, and when it was set.
	notice: Option<(String, u64)>,
	refused_until: u64,
	/// Whether the host was last told to send audio.
	listening: Option<bool>,
	changed: bool,
}

fn loud(samples: &[u8]) -> bool {
	let (mut sum, mut count) = (0_u64, 0_u64);
	for sample in samples.as_chunks::<2>().0 {
		let value = i64::from(i16::from_le_bytes(*sample));
		sum += (value * value) as u64;
		count += 1;
	}
	count > 0 && sum / count > VOICED_RMS * VOICED_RMS
}

impl Worker {
	fn batch(
		&mut self,
		batch: &MediaBatch,
		read: &mut dyn FnMut(u32, u32) -> Option<Vec<u8>>,
		host: &mut dyn Backend,
	) -> Out {
		for item in &batch.items {
			match item {
				MediaItem::Event { time_us, event } => {
					self.now_us = self.now_us.max(*time_us);
					match event {
						CallEvent::Started { channel_id, .. } => {
							self.call.clone_from(channel_id);
						}
						CallEvent::Left { user_id } => self.end_clip(user_id, host),
						CallEvent::Ended => {
							let users: Vec<_> = self.streams.keys().cloned().collect();
							for user in users {
								self.end_clip(&user, host);
							}
						}
						_ => {}
					}
				}
				MediaItem::State { time_us, state } => {
					self.now_us = self.now_us.max(*time_us);
					self.settings = serde_json::from_value(state.clone()).unwrap_or_default();
				}
				MediaItem::Chunk {
					stream,
					codec,
					time_us,
					offset,
					length,
					..
				} => {
					self.now_us = self.now_us.max(*time_us);
					let Some(user) = stream.strip_prefix("voice:") else {
						continue;
					};
					if codec != "pcm_s16le"
						|| !self.settings.enabled
						|| self.now_us < self.refused_until
					{
						continue;
					}
					if let Some(samples) = read(*offset, *length) {
						self.hear(user, *time_us, &samples);
					}
				}
				MediaItem::Gap { time_us, .. } | MediaItem::Tick { time_us } => {
					self.now_us = self.now_us.max(*time_us);
				}
				MediaItem::Other => {}
			}
		}
		let mut out = Out::default();
		if self.listening != Some(self.settings.enabled) {
			self.listening = Some(self.settings.enabled);
			out.media_chunks = Some(self.settings.enabled);
			if !self.settings.enabled {
				self.streams.clear();
				self.waiting.clear();
				self.translations.clear();
				self.changed |= !self.lines.is_empty() || self.notice.is_some();
				self.lines.clear();
				self.notice = None;
			}
		}
		self.cut_clips(host);
		self.collect(host);
		self.translate_one(host);
		self.expire();
		if std::mem::take(&mut self.changed) {
			out.captions = Some(self.captions());
		}
		out
	}

	fn hear(&mut self, user: &str, time_us: u64, samples: &[u8]) {
		if !self.streams.contains_key(user) && self.streams.len() >= MAX_STREAMS {
			return;
		}
		let stream = self.streams.entry(user.to_owned()).or_default();
		stream.heard_us = time_us;
		let voiced = loud(samples);
		let duration_us = (samples.len() / MS) as u64 * 1_000;
		if stream.pcm.is_empty() {
			if !voiced {
				stream.lead.extend_from_slice(samples);
				let extra = stream.lead.len().saturating_sub(LEAD_BYTES);
				stream.lead.drain(..extra - extra % 2);
				return;
			}
			let lead_us = (stream.lead.len() / MS) as u64 * 1_000;
			stream.start_us = time_us.saturating_sub(lead_us);
			stream.pcm = std::mem::take(&mut stream.lead);
		}
		stream.pcm.extend_from_slice(samples);
		stream.end_us = time_us + duration_us;
		if voiced {
			stream.voiced += samples.len();
			stream.quiet_us = 0;
		} else {
			stream.quiet_us += duration_us;
		}
	}

	/// Ends clips at pauses and length limits, and asks for interim text of the others.
	fn cut_clips(&mut self, host: &mut dyn Backend) {
		let now = self.now_us;
		let ended: Vec<String> = self
			.streams
			.iter()
			.filter(|(_, stream)| {
				!stream.pcm.is_empty()
					&& (stream.quiet_us >= PAUSE_US
						|| now.saturating_sub(stream.end_us) >= PAUSE_US
						|| stream.pcm.len() >= MAX_CLIP_BYTES
						|| stream.pcm.len() >= LONG_CLIP_BYTES && stream.quiet_us >= SHORT_PAUSE_US)
			})
			.map(|(user, _)| user.clone())
			.collect();
		for user in ended {
			self.end_clip(&user, host);
		}
		// Speakers not heard for a minute are forgotten.
		self.streams.retain(|_, stream| {
			!stream.pcm.is_empty() || now.saturating_sub(stream.heard_us) < 60_000_000
		});
		self.retry_waiting(host);
		if !self.settings.interim || !self.sent.is_empty() || !self.waiting.is_empty() {
			return;
		}
		// One interim clip at a time, so finished clips never wait behind them.
		let Some((user, stream)) = self.streams.iter_mut().find(|(_, stream)| {
			!stream.interim_pending
				&& stream.voiced >= MIN_VOICED_BYTES
				&& stream.pcm.len() >= stream.interim_at + INTERIM_BYTES
		}) else {
			return;
		};
		let id = self.next_id;
		if host.submit(id, &self.settings, &stream.pcm).is_ok() {
			self.next_id += 1;
			stream.interim_at = stream.pcm.len();
			stream.interim_pending = true;
			stream.revision += 1;
			self.sent.insert(
				id,
				Sent {
					user: user.clone(),
					start_us: stream.start_us,
					end_us: stream.end_us,
					done: false,
					revision: stream.revision,
				},
			);
		}
	}

	/// Turns a speaker's gathered audio into a finished clip, or drops it when it holds
	/// too little speech.
	fn end_clip(&mut self, user: &str, host: &mut dyn Backend) {
		let Some(stream) = self.streams.get_mut(user) else {
			return;
		};
		let finished = std::mem::take(stream);
		if finished.pcm.is_empty() {
			return;
		}
		stream.heard_us = finished.heard_us;
		if finished.voiced < MIN_VOICED_BYTES {
			// An interim line of a clip that turned out to be noise goes away.
			self.remove_line(user, finished.start_us);
			return;
		}
		let waiting = Waiting {
			sent: Sent {
				user: user.to_owned(),
				start_us: finished.start_us,
				end_us: finished.end_us,
				done: true,
				revision: finished.revision + 1,
			},
			pcm: finished.pcm,
		};
		if self.waiting.len() >= MAX_WAITING {
			self.waiting.pop_front();
		}
		self.waiting.push_back(waiting);
		self.retry_waiting(host);
	}

	fn retry_waiting(&mut self, host: &mut dyn Backend) {
		while let Some(waiting) = self.waiting.front() {
			match host.submit(self.next_id, &self.settings, &waiting.pcm) {
				Ok(()) => {
					let waiting = self.waiting.pop_front().expect("checked above");
					self.sent.insert(self.next_id, waiting.sent);
					self.next_id += 1;
				}
				// The recognizer's queue is full; the clip waits for a later batch.
				Err(speech::SpeechError::Host(_)) => return,
				Err(speech::SpeechError::Failed(reason)) => {
					self.refuse(reason);
					return;
				}
				Err(speech::SpeechError::Reply) => {
					self.waiting.pop_front();
				}
			}
		}
	}

	/// The recognizer cannot work right now, such as without its model: say so once and
	/// stop gathering audio for a while.
	fn refuse(&mut self, reason: String) {
		self.waiting.clear();
		self.streams.clear();
		self.refused_until = self.now_us + REFUSED_US;
		self.notice = Some((
			format!("{reason}. Open Live Captions in the plugin list to set it up."),
			self.now_us,
		));
		self.changed = true;
	}

	fn collect(&mut self, host: &mut dyn Backend) {
		if self.sent.is_empty() {
			return;
		}
		for result in host.poll() {
			let Some(sent) = self.sent.remove(&result.id) else {
				continue;
			};
			if !sent.done {
				match self.streams.get_mut(&sent.user) {
					Some(stream) if !stream.pcm.is_empty() && stream.start_us == sent.start_us => {
						stream.interim_pending = false;
					}
					// The clip ended meanwhile; its finished text replaces this one.
					_ => continue,
				}
			}
			if let Some(error) = result.error {
				if sent.done {
					self.notice = Some((error, self.now_us));
					self.changed = true;
				}
				continue;
			}
			let text = result.text.trim();
			if text.is_empty() {
				if sent.done {
					self.remove_line(&sent.user, sent.start_us);
				}
				continue;
			}
			self.show(sent, text, result.language, host);
		}
	}

	fn show(&mut self, sent: Sent, text: &str, language: Option<String>, host: &mut dyn Backend) {
		let index = self
			.lines
			.iter()
			.position(|line| line.user == sent.user && line.start_us == sent.start_us);
		if let Some(index) = index
			&& self.lines[index].revision > sent.revision
		{
			// A later transcription of the same clip already arrived.
			return;
		}
		let line = Line {
			user: sent.user,
			start_us: sent.start_us,
			end_us: sent.end_us,
			text: text.to_owned(),
			language,
			translation: None,
			done: sent.done,
			revision: sent.revision,
			updated_us: self.now_us,
		};
		host.publish(&self.payload(&line));
		if line.done
			&& self.settings.translate == Translate::Online
			&& line.language.as_deref() != Some(self.settings.target.as_str())
		{
			if self.translations.len() >= MAX_TRANSLATIONS {
				self.translations.pop_front();
			}
			self.translations
				.push_back((line.user.clone(), line.start_us));
		}
		match index {
			Some(index) => self.lines[index] = line,
			None => {
				if self.lines.len() >= MAX_LINES {
					self.lines.pop_front();
				}
				self.lines.push_back(line);
			}
		}
		self.changed = true;
	}

	/// Translates at most one finished line per batch: the worker waits for the answer.
	fn translate_one(&mut self, host: &mut dyn Backend) {
		let Some((user, start_us)) = self.translations.pop_front() else {
			return;
		};
		let Some(index) = self
			.lines
			.iter()
			.position(|line| line.user == user && line.start_us == start_us)
		else {
			return;
		};
		let (text, language) = (
			self.lines[index].text.clone(),
			self.lines[index].language.clone(),
		);
		let Some(translation) = host.translate(&text, language.as_deref(), &self.settings.target)
		else {
			return;
		};
		if translation != text {
			let line = &mut self.lines[index];
			line.translation = Some(translation);
			line.revision += 1;
			line.updated_us = self.now_us;
			let payload = self.payload(&self.lines[index]);
			host.publish(&payload);
			self.changed = true;
		}
	}

	fn remove_line(&mut self, user: &str, start_us: u64) {
		let before = self.lines.len();
		self.lines
			.retain(|line| line.user != user || line.start_us != start_us);
		self.changed |= self.lines.len() != before;
	}

	fn expire(&mut self) {
		let now = self.now_us;
		let before = self.lines.len();
		// A line still being spoken stays as long as its speaker keeps talking.
		self.lines.retain(|line| {
			now.saturating_sub(line.updated_us) < if line.done { LINE_US } else { 3 * LINE_US }
		});
		self.changed |= self.lines.len() != before;
		if self
			.notice
			.as_ref()
			.is_some_and(|(_, since)| now.saturating_sub(*since) >= LINE_US)
		{
			self.notice = None;
			self.changed = true;
		}
	}

	fn captions(&self) -> Vec<Caption> {
		let notice = self.notice.iter().map(|(text, _)| Caption {
			speaker_id: None,
			text: clip_text(text),
			done: true,
		});
		let skipped = (self.lines.len() + notice.len()).saturating_sub(MAX_LINES);
		self.lines
			.iter()
			.skip(skipped)
			.map(|line| Caption {
				speaker_id: Some(line.user.clone()),
				text: clip_text(&match &line.translation {
					Some(translation) if self.settings.original => {
						format!("{translation} ({})", line.text)
					}
					Some(translation) => translation.clone(),
					None => line.text.clone(),
				}),
				done: line.done,
			})
			.chain(notice)
			.collect()
	}

	/// A line as a `serein.captions/1` message.
	fn payload(&self, line: &Line) -> Value {
		let mut payload = json!({
			"call": self.call,
			"user": line.user,
			"stream": format!("audio:{}", line.user),
			"start_us": line.start_us,
			"end_us": line.end_us,
			"text": line.text,
			"final": line.done,
			"revision": line.revision,
		});
		if self.settings.translate == Translate::Device {
			// The recognizer wrote English whatever was spoken.
			payload["translations"] = json!([{"lang": "en", "text": line.text}]);
		} else {
			if let Some(language) = &line.language {
				payload["source_lang"] = json!(language);
			}
			if let Some(translation) = &line.translation {
				payload["translations"] =
					json!([{"lang": self.settings.target, "text": translation}]);
			}
		}
		payload
	}
}

/// A caption line within the host's limits: no control characters, at most 512 bytes,
/// keeping the end, which is the newest speech.
fn clip_text(text: &str) -> String {
	let text: String = text
		.chars()
		.map(|character| {
			if character.is_control() {
				' '
			} else {
				character
			}
		})
		.collect();
	if text.len() <= MAX_LINE_BYTES {
		return text;
	}
	let mut start = text.len() - (MAX_LINE_BYTES - '…'.len_utf8());
	while !text.is_char_boundary(start) {
		start += 1;
	}
	format!("…{}", &text[start..])
}

#[derive(Default, Deserialize)]
struct In {
	#[serde(flatten)]
	invocation: Invocation,
	#[serde(default)]
	media: Option<MediaBatch>,
}

#[derive(Default, Serialize)]
struct Out {
	#[serde(flatten)]
	output: Output,
	#[serde(skip_serializing_if = "Option::is_none")]
	captions: Option<Vec<Caption>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	media_chunks: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	media_state: Option<Value>,
}

thread_local! {
	/// The media worker's instance stays loaded for the call, so this carries over.
	static WORKER: RefCell<Worker> = RefCell::new(Worker::default());
}

fn megabytes(bytes: u64) -> u64 {
	bytes.div_ceil(1_000_000)
}

fn panel(settings: &Settings, note: Option<&str>) -> Vec<Element> {
	let mut panel = vec![Element::Heading {
		text: "Live Captions".into(),
	}];
	if let Some(note) = note {
		panel.push(Element::Text { text: note.into() });
	}
	let status = speech::status().unwrap_or_default();
	if !status.supported {
		panel.push(Element::Text {
			text: "Speech recognition is not available: this version of Serein or this processor does not support it.".into(),
		});
		return panel;
	}
	panel.push(Element::Checkbox {
		id: "enabled".into(),
		label: "Caption what others say in calls".into(),
		checked: settings.enabled,
	});
	panel.push(Element::Checkbox {
		id: "interim".into(),
		label: "Show text while someone is still talking (uses more processor)".into(),
		checked: settings.interim,
	});
	let names: Vec<String> = status
		.models
		.iter()
		.map(|model| model.name.clone())
		.collect();
	let chosen = status
		.models
		.iter()
		.find(|model| model.id == settings.model)
		.or(status.models.first());
	if let Some(chosen) = chosen {
		panel.push(Element::Select {
			id: "model".into(),
			label: "Speech model".into(),
			options: names,
			value: chosen.name.clone(),
		});
		let state = match chosen.state {
			speech::ModelState::Ready => "Downloaded and ready.".into(),
			speech::ModelState::Downloading => format!(
				"Downloading: {} of {} MB. Open these settings again to see progress.",
				megabytes(chosen.received),
				megabytes(chosen.bytes)
			),
			speech::ModelState::Failed => format!(
				"The download failed: {}",
				chosen.error.as_deref().unwrap_or("unknown error")
			),
			_ => format!(
				"Not downloaded yet. Captions need this model once ({} MB, from huggingface.co).",
				megabytes(chosen.bytes)
			),
		};
		panel.push(Element::Text {
			text: format!("{}: {state}", chosen.name),
		});
		panel.push(Element::Row {
			children: vec![
				Element::Button {
					id: "download".into(),
					label: "Download model".into(),
				},
				Element::Button {
					id: "remove".into(),
					label: "Delete model".into(),
				},
				Element::Button {
					id: "settings".into(),
					label: "Refresh".into(),
				},
			],
		});
	}
	panel.push(Element::Separator);
	let mut spoken = vec![DETECT.to_owned()];
	spoken.extend(LANGUAGES.iter().map(|(_, name)| (*name).to_owned()));
	panel.push(Element::Select {
		id: "language".into(),
		label: "Spoken language".into(),
		options: spoken,
		value: language_name(&settings.language).into(),
	});
	panel.push(Element::Select {
		id: "translate".into(),
		label: "Translation".into(),
		options: TRANSLATE_OPTIONS
			.iter()
			.map(|(_, name)| (*name).to_owned())
			.collect(),
		value: TRANSLATE_OPTIONS
			.iter()
			.find(|(mode, _)| *mode == settings.translate)
			.map_or("Off", |(_, name)| name)
			.into(),
	});
	panel.push(Element::Select {
		id: "target".into(),
		label: "Translate into (Google Translate)".into(),
		options: LANGUAGES
			.iter()
			.map(|(_, name)| (*name).to_owned())
			.collect(),
		value: LANGUAGES
			.iter()
			.find(|(code, _)| *code == settings.target)
			.map_or("English", |(_, name)| name)
			.into(),
	});
	panel.push(Element::Checkbox {
		id: "original".into(),
		label: "Show the original beside its translation".into(),
		checked: settings.original,
	});
	panel.push(Element::Text {
		text: "Audio is transcribed on this device and never saved or sent anywhere. With Google Translate, the caption text of speech in other languages is sent to translate.googleapis.com, an unofficial free service that may stop working. Your own voice is not captioned.".into(),
	});
	panel.push(Element::Button {
		id: "save".into(),
		label: "Save".into(),
	});
	panel
}

/// The settings a panel's form values describe; values it lacks keep `current`'s.
fn from_form(invocation: &Invocation, current: &Settings) -> Settings {
	let flag = |id: &str, current: bool| {
		invocation
			.value(id)
			.map_or(current, |value| value == "true")
	};
	let status = speech::status().unwrap_or_default();
	Settings {
		enabled: flag("enabled", current.enabled),
		interim: flag("interim", current.interim),
		original: flag("original", current.original),
		model: invocation
			.value("model")
			.and_then(|name| status.models.iter().find(|model| model.name == name))
			.map_or_else(|| current.model.clone(), |model| model.id.clone()),
		language: invocation.value("language").map_or_else(
			|| current.language.clone(),
			|name| language_code(name).into(),
		),
		translate: invocation
			.value("translate")
			.and_then(|name| TRANSLATE_OPTIONS.iter().find(|(_, known)| *known == name))
			.map_or(current.translate, |(mode, _)| *mode),
		target: invocation
			.value("target")
			.map(language_code)
			.filter(|code| !code.is_empty())
			.map_or_else(|| current.target.clone(), Into::into),
	}
}

fn handle(input: In) -> Out {
	let action = input.invocation.action.as_str();
	if action == "media" {
		let Some(batch) = input.media else {
			return Out::default();
		};
		return WORKER.with_borrow_mut(|worker| {
			worker.batch(
				&batch,
				&mut |offset, length| media::read(offset, length).ok(),
				&mut Host,
			)
		});
	}
	let saved: Settings = input
		.invocation
		.storage_json()
		.ok()
		.flatten()
		.unwrap_or_default();
	let mut out = Out::default();
	if action == "activate" {
		out.media_state = serde_json::to_value(&saved).ok();
		return out;
	}
	// Every panel button keeps what the form shows, so a download does not lose edits.
	let settings = if action == "settings" && input.invocation.values.is_empty() {
		saved
	} else {
		from_form(&input.invocation, &saved)
	};
	let note = match action {
		"download" => Some(match speech::download(&settings.model) {
			Ok(()) => "The download started. Captions begin once it is ready.".to_owned(),
			Err(speech::SpeechError::Failed(reason)) => reason,
			Err(_) => "The download could not start.".into(),
		}),
		"remove" => Some(match speech::remove(&settings.model) {
			Ok(()) => "The model was deleted.".to_owned(),
			Err(speech::SpeechError::Failed(reason)) => reason,
			Err(_) => "The model could not be deleted.".into(),
		}),
		"save" => Some("Saved.".to_owned()),
		_ => None,
	};
	if action != "settings" && out.output.set_storage_json(&settings).is_ok() {
		out.media_state = serde_json::to_value(&settings).ok();
	}
	out.output.panel = panel(&settings, note.as_deref());
	out
}
serein_extension_sdk::export!(handle);

#[cfg(test)]
mod tests {
	use super::*;

	#[derive(Default)]
	struct Fake {
		clips: Vec<(u64, usize)>,
		results: Vec<speech::Transcript>,
		full: bool,
		refuse: Option<String>,
		published: Vec<Value>,
		asked: Vec<String>,
	}
	impl Backend for Fake {
		fn submit(
			&mut self,
			id: u64,
			_: &Settings,
			samples: &[u8],
		) -> Result<(), speech::SpeechError> {
			if let Some(reason) = &self.refuse {
				return Err(speech::SpeechError::Failed(reason.clone()));
			}
			if self.full {
				return Err(speech::SpeechError::Host(
					serein_extension_sdk::host::HostError::Unavailable,
				));
			}
			self.clips.push((id, samples.len()));
			Ok(())
		}
		fn poll(&mut self) -> Vec<speech::Transcript> {
			std::mem::take(&mut self.results)
		}
		fn translate(&mut self, text: &str, source: Option<&str>, target: &str) -> Option<String> {
			self.asked
				.push(format!("{}>{target}:{text}", source.unwrap_or("auto")));
			Some(format!("[{target}] {text}"))
		}
		fn publish(&mut self, payload: &Value) {
			self.published.push(payload.clone());
		}
	}

	/// 20 ms of a square wave at `level`, as one chunk carries.
	fn chunk(level: i16) -> Vec<u8> {
		(0_u32..320)
			.flat_map(|index| {
				(if index.is_multiple_of(2) {
					level
				} else {
					-level
				})
				.to_le_bytes()
			})
			.collect()
	}

	/// Feeds `chunks` 20 ms chunks of `user` at `level` starting at `at_ms`, one batch
	/// each, and returns the last batch's output.
	fn speak(
		worker: &mut Worker,
		host: &mut Fake,
		user: &str,
		at_ms: u64,
		chunks: u64,
		level: i16,
	) -> Out {
		let data = chunk(level);
		let mut out = Out::default();
		for index in 0..chunks {
			let batch = MediaBatch {
				seq: 0,
				dropped: 0,
				data_bytes: data.len() as u32,
				items: vec![MediaItem::Chunk {
					stream: format!("voice:{user}"),
					codec: "pcm_s16le".into(),
					time_us: (at_ms + index * 20) * 1_000,
					offset: 0,
					length: data.len() as u32,
					rtp_timestamp: None,
					sequence: None,
					keyframe: false,
				}],
			};
			let next = worker.batch(&batch, &mut |_, _| Some(data.clone()), host);
			if next.captions.is_some() {
				out.captions = next.captions;
			}
		}
		out
	}

	fn tick(worker: &mut Worker, host: &mut Fake, at_ms: u64) -> Out {
		let batch = MediaBatch {
			seq: 0,
			dropped: 0,
			data_bytes: 0,
			items: vec![MediaItem::Tick {
				time_us: at_ms * 1_000,
			}],
		};
		worker.batch(&batch, &mut |_, _| None, host)
	}

	fn result(id: u64, text: &str, language: &str) -> speech::Transcript {
		speech::Transcript {
			id,
			text: text.into(),
			language: Some(language.into()),
			error: None,
		}
	}

	/// Speech becomes one clip per pause: interim text first, then the finished line with
	/// its translation, published on the captions topic; noise without enough speech is
	/// never transcribed.
	#[test]
	fn speech_is_cut_at_pauses_captioned_and_translated() {
		let (mut worker, mut host) = (Worker::default(), Fake::default());
		// A click: 100 ms loud, then silence.
		speak(&mut worker, &mut host, "7", 0, 5, 4_000);
		tick(&mut worker, &mut host, 2_000);
		assert!(host.clips.is_empty(), "too little speech to transcribe");
		// 2.5 s of speech with 200 ms of quiet lead-in, kept as the clip's start.
		speak(&mut worker, &mut host, "7", 3_000, 10, 20);
		speak(&mut worker, &mut host, "7", 3_200, 125, 4_000);
		let interim = host.clips.clone();
		assert_eq!(interim.len(), 1, "one interim clip while they talk");
		host.results = vec![result(interim[0].0, "Hallo", "de")];
		let out = speak(&mut worker, &mut host, "7", 5_700, 1, 4_000);
		let captions = out.captions.expect("interim text shows");
		assert_eq!(
			(captions[0].text.as_str(), captions[0].done),
			("Hallo", false)
		);
		assert_eq!(captions[0].speaker_id.as_deref(), Some("7"));
		assert!(
			host.asked.is_empty(),
			"interim text is not sent for translation"
		);
		// Silence: ticks end the clip after the pause.
		tick(&mut worker, &mut host, 6_000);
		assert_eq!(host.clips.len(), 1);
		tick(&mut worker, &mut host, 6_500);
		assert_eq!(host.clips.len(), 2, "the pause ended the clip");
		let (done, bytes) = host.clips[1];
		assert_eq!(
			bytes,
			(200 + 2_500 + 20) * MS,
			"lead-in, speech, no trailing ticks"
		);
		// The finished text replaces the interim line.
		host.results = vec![result(done, "Hallo zusammen", "de")];
		let out = tick(&mut worker, &mut host, 6_600);
		let captions = out.captions.expect("the finished line shows");
		assert_eq!(captions.len(), 1);
		assert_eq!(captions[0].text, "[en] Hallo zusammen (Hallo zusammen)");
		assert!(captions[0].done);
		assert_eq!(host.asked, ["de>en:Hallo zusammen"]);
		let last = host.published.last().unwrap();
		assert_eq!(last["stream"], "audio:7");
		assert_eq!(last["start_us"], 3_000_000);
		assert_eq!(last["final"], true);
		assert_eq!(last["source_lang"], "de");
		assert_eq!(last["translations"][0]["text"], "[en] Hallo zusammen");
		assert!(last["revision"].as_u64() > host.published[0]["revision"].as_u64());
		// English speech needs no translation, and lines fade once nothing updates them.
		speak(&mut worker, &mut host, "9", 7_000, 50, 4_000);
		tick(&mut worker, &mut host, 9_000);
		host.results = vec![result(host.clips.last().unwrap().0, "Hi", "en")];
		let captions = tick(&mut worker, &mut host, 9_100).captions.unwrap();
		assert_eq!(captions.len(), 2);
		assert_eq!(captions[1].text, "Hi");
		assert_eq!(host.asked.len(), 1);
		let captions = tick(&mut worker, &mut host, 30_000).captions.unwrap();
		assert!(captions.is_empty());
	}

	/// A full recognizer queue holds finished clips back, at most four, and a refusal such
	/// as a missing model is shown once and stops audio gathering for a while.
	#[test]
	fn clips_wait_for_a_full_queue_and_a_refusal_is_shown() {
		let (mut worker, mut host) = (Worker::default(), Fake::default());
		worker.settings.interim = false;
		host.full = true;
		for turn in 0..6 {
			speak(&mut worker, &mut host, "7", turn * 2_000, 25, 4_000);
			tick(&mut worker, &mut host, turn * 2_000 + 1_500);
		}
		assert_eq!(worker.waiting.len(), MAX_WAITING);
		host.full = false;
		tick(&mut worker, &mut host, 12_000);
		assert_eq!(
			host.clips.len(),
			MAX_WAITING,
			"waiting clips go out once there is room"
		);
		host.refuse = Some("The speech model is not downloaded".into());
		speak(&mut worker, &mut host, "7", 13_000, 25, 4_000);
		let captions = tick(&mut worker, &mut host, 14_500).captions.unwrap();
		assert!(
			captions[0]
				.text
				.starts_with("The speech model is not downloaded")
		);
		assert_eq!(captions[0].speaker_id, None);
		host.refuse = None;
		speak(&mut worker, &mut host, "7", 15_000, 25, 4_000);
		tick(&mut worker, &mut host, 16_500);
		assert_eq!(
			host.clips.len(),
			MAX_WAITING,
			"no audio is gathered right after a refusal"
		);
	}

	/// Switching captions off tells the host to stop sending audio and clears the lines.
	#[test]
	fn disabling_stops_audio_and_clears_captions() {
		let (mut worker, mut host) = (Worker::default(), Fake::default());
		let first = tick(&mut worker, &mut host, 0);
		assert_eq!(first.media_chunks, Some(true));
		let state = |enabled: bool| MediaBatch {
			seq: 0,
			dropped: 0,
			data_bytes: 0,
			items: vec![MediaItem::State {
				time_us: 1,
				state: json!({"enabled": enabled, "translate": "device"}),
			}],
		};
		let off = worker.batch(&state(false), &mut |_, _| None, &mut host);
		assert_eq!(off.media_chunks, Some(false));
		assert_eq!(worker.settings.translate, Translate::Device);
		assert_eq!(tick(&mut worker, &mut host, 10).media_chunks, None);
		let on = worker.batch(&state(true), &mut |_, _| None, &mut host);
		assert_eq!(on.media_chunks, Some(true));
	}

	#[test]
	fn translation_replies_and_urls_follow_the_endpoint() {
		let reply: Value = serde_json::from_str(
			r#"[[["Hi everyone. ","Hallo zusammen. ",null,null,10],["How are you?","Wie geht's?",null,null,3]],null,"de"]"#,
		)
		.unwrap();
		assert_eq!(
			translated(&reply).as_deref(),
			Some("Hi everyone. How are you?")
		);
		for malformed in [
			json!(null),
			json!([]),
			json!([[]]),
			json!([[[null]]]),
			json!({"error": 1}),
		] {
			assert_eq!(translated(&malformed), None, "{malformed}");
		}
		assert_eq!(
			translate_url("Wie geht's? ä", Some("de"), "en"),
			"https://translate.googleapis.com/translate_a/single?client=gtx&dt=t&sl=de&tl=en&q=Wie%20geht%27s%3F%20%C3%A4"
		);
	}

	#[test]
	fn caption_lines_fit_the_host_limit_and_keep_the_newest_words() {
		let long = format!("start {} ünd\tend", "wörter ".repeat(100));
		let line = clip_text(&long);
		assert!(line.len() <= MAX_LINE_BYTES && line.starts_with('…') && line.ends_with("ünd end"));
	}
}

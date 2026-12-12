//! Speech recognition for `speech_recognition` plugins: the host's fixed list of speech
//! models, their download and removal, and a session per media worker that queues clips on
//! the offline recognizer and keeps a bounded list of finished results until the worker
//! polls. A model is fetched only when a granted plugin asks, from the pinned address in
//! the list, written under a temporary name and kept only when its size and SHA-256 match.
//! Clips and their text stay in memory.
use extensions::Reply;
use extensions::speech::{MAX_SPEECH_RESULTS, MAX_SPEECH_TEXT_BYTES, SpeechRequest, SpeechSubmit};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The folder under the extensions root that holds downloaded models.
pub const MODELS_FOLDER: &str = "speech-models";
/// The whisper.cpp model repository's commit the downloads are pinned to.
const REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";

/// One model the host offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
	pub id: String,
	pub name: String,
	/// Its file name in [`MODELS_FOLDER`].
	pub file: String,
	pub url: String,
	pub bytes: u64,
	/// Lowercase hex SHA-256 of the file.
	pub sha256: String,
}

/// The multilingual whisper.cpp models, 5-bit quantized.
pub fn models() -> Vec<Model> {
	[
		(
			"base",
			"Base (faster, 60 MB)",
			"ggml-base-q5_1.bin",
			59_707_625,
			"422f1ae452ade6f30a004d7e5c6a43195e4433bc370bf23fac9cc591f01a8898",
		),
		(
			"small",
			"Small (more accurate, 190 MB)",
			"ggml-small-q5_1.bin",
			190_085_487,
			"ae85e4a935d7a567bd102fe55afc16bb595bdb618e11b2fc7591bc08120411bb",
		),
	]
	.into_iter()
	.map(|(id, name, file, bytes, sha256)| Model {
		id: id.into(),
		name: name.into(),
		file: file.into(),
		url: format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/{REVISION}/{file}"),
		bytes,
		sha256: sha256.into(),
	})
	.collect()
}

/// Fetches a model's bytes in order into `sink`, which fails once they exceed the model's
/// size or the download is cancelled.
pub type Fetcher = Arc<
	dyn Fn(&Model, &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> + Send + Sync,
>;

#[derive(Default)]
struct Transfer {
	received: AtomicU64,
	cancelled: AtomicBool,
	/// Set once the transfer ended: `None` when the model is in place.
	ended: Mutex<Option<Option<String>>>,
}

struct Inner {
	dir: PathBuf,
	engine: speech::Engine,
	models: Vec<Model>,
	fetch: Fetcher,
	supported: bool,
	transfers: Mutex<BTreeMap<String, Arc<Transfer>>>,
	next_owner: AtomicU64,
}

/// The host's speech service; the default one offers nothing.
#[derive(Clone, Default)]
pub struct Speech(Option<Arc<Inner>>);

impl Speech {
	/// The service keeping its models under the extensions `root`.
	pub fn new(root: &Path) -> Self {
		Self::with_parts(
			root,
			speech::Engine::default(),
			models(),
			Arc::new(fetch),
			speech::supported(),
		)
	}

	pub fn with_parts(
		root: &Path,
		engine: speech::Engine,
		models: Vec<Model>,
		fetch: Fetcher,
		supported: bool,
	) -> Self {
		Self(Some(Arc::new(Inner {
			dir: root.join(MODELS_FOLDER),
			engine,
			models,
			fetch,
			supported,
			transfers: Mutex::default(),
			next_owner: AtomicU64::new(1),
		})))
	}

	/// A plugin invocation's access. Only a media worker's session may queue clips and
	/// poll results; its waiting clips are dropped with it.
	pub fn session(&self, worker: bool) -> Option<SpeechSession> {
		let inner = Arc::clone(self.0.as_ref()?);
		let owner = inner.next_owner.fetch_add(1, Ordering::Relaxed);
		Some(SpeechSession {
			inner,
			owner,
			results: worker.then(Arc::default),
		})
	}
}

impl Inner {
	fn model(&self, id: &str) -> Result<&Model, String> {
		self.models
			.iter()
			.find(|model| model.id == id)
			.ok_or_else(|| "Unknown speech model".into())
	}

	/// The model's file when it is complete.
	fn ready(&self, model: &Model) -> Option<PathBuf> {
		let path = self.dir.join(&model.file);
		std::fs::metadata(&path)
			.is_ok_and(|file| file.is_file() && file.len() == model.bytes)
			.then_some(path)
	}

	fn status(&self) -> serde_json::Value {
		let transfers = self.transfers.lock().ok();
		let models: Vec<_> = self
			.models
			.iter()
			.map(|model| {
				let transfer = transfers.as_ref().and_then(|all| all.get(&model.id));
				let ended = transfer.and_then(|transfer| transfer.ended.lock().ok()?.clone());
				let (state, error) = match (self.ready(model), transfer, ended) {
					(_, Some(_), None) => ("downloading", None),
					(Some(_), _, _) => ("ready", None),
					(None, Some(_), Some(Some(error))) => ("failed", Some(error)),
					(None, _, _) => ("missing", None),
				};
				serde_json::json!({
					"id": model.id,
					"name": model.name,
					"bytes": model.bytes,
					"state": state,
					"received": transfer
						.filter(|_| state == "downloading")
						.map_or(0, |transfer| transfer.received.load(Ordering::Relaxed)),
					"error": error,
				})
			})
			.collect();
		serde_json::json!({
			"supported": self.supported,
			"queued": self.engine.queued(),
			"models": models,
		})
	}

	fn download(self: &Arc<Self>, id: &str) -> Result<(), String> {
		if !self.supported {
			return Err("This processor cannot run speech recognition".into());
		}
		let model = self.model(id)?.clone();
		let mut transfers = self.transfers.lock().map_err(|_| "Speech is unavailable")?;
		if transfers
			.values()
			.any(|transfer| transfer.ended.lock().is_ok_and(|ended| ended.is_none()))
		{
			return match transfers.get(id) {
				Some(transfer) if transfer.ended.lock().is_ok_and(|ended| ended.is_none()) => {
					Ok(())
				}
				_ => Err("Another speech model is downloading".into()),
			};
		}
		if self.ready(&model).is_some() {
			return Ok(());
		}
		let transfer = Arc::new(Transfer::default());
		transfers.insert(model.id.clone(), Arc::clone(&transfer));
		let inner = Arc::clone(self);
		let spawned = std::thread::Builder::new()
			.name("serein-speech-model".into())
			.spawn(move || {
				let outcome = inner.transfer(&model, &transfer).err();
				if let Ok(mut ended) = transfer.ended.lock() {
					*ended = Some(outcome);
				}
			});
		if spawned.is_err() {
			transfers.remove(id);
			return Err("The download could not start".into());
		}
		Ok(())
	}

	/// Downloads `model` under a temporary name and moves it into place once its size and
	/// hash match.
	fn transfer(&self, model: &Model, transfer: &Transfer) -> Result<(), String> {
		std::fs::create_dir_all(&self.dir).map_err(|_| "Cannot create the speech model folder")?;
		let partial = self.dir.join(format!("{}.part", model.file));
		let result = (|| {
			let mut file =
				std::fs::File::create(&partial).map_err(|_| "Cannot create the model file")?;
			let mut hash = Sha256::new();
			let mut received = 0_u64;
			(self.fetch)(model, &mut |chunk| {
				if transfer.cancelled.load(Ordering::Acquire) {
					return Err("Cancelled".into());
				}
				received += chunk.len() as u64;
				if received > model.bytes {
					return Err("The speech model's size changed".into());
				}
				hash.update(chunk);
				file.write_all(chunk)
					.map_err(|_| "Cannot write the model file; the disk may be full")?;
				transfer.received.store(received, Ordering::Relaxed);
				Ok(())
			})?;
			file.sync_all().map_err(|_| "Cannot write the model file")?;
			drop(file);
			let digest: String = hash
				.finalize()
				.iter()
				.map(|byte| format!("{byte:02x}"))
				.collect();
			if received != model.bytes || digest != model.sha256 {
				return Err("The downloaded speech model is not the expected file".to_string());
			}
			if transfer.cancelled.load(Ordering::Acquire) {
				return Err("Cancelled".into());
			}
			std::fs::rename(&partial, self.dir.join(&model.file))
				.map_err(|_| "Cannot save the model file".to_string())
		})();
		if result.is_err() {
			let _ = std::fs::remove_file(&partial);
		}
		result
	}

	fn remove(&self, id: &str) -> Result<(), String> {
		let model = self.model(id)?;
		if let Some(transfer) = self
			.transfers
			.lock()
			.map_err(|_| "Speech is unavailable")?
			.remove(id)
		{
			transfer.cancelled.store(true, Ordering::Release);
		}
		// The recognizer read the file into memory; free that too.
		self.engine.unload();
		match std::fs::remove_file(self.dir.join(&model.file)) {
			Ok(()) => Ok(()),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
			Err(_) => Err("Cannot delete the model file".into()),
		}
	}
}

type Results = Arc<Mutex<VecDeque<serde_json::Value>>>;

pub struct SpeechSession {
	inner: Arc<Inner>,
	owner: u64,
	/// Finished clips of a media worker, until it polls.
	results: Option<Results>,
}

impl SpeechSession {
	/// Runs one [`SpeechRequest`].
	pub fn request(&mut self, request: &[u8]) -> Reply {
		let Ok(request) = serde_json::from_slice::<SpeechRequest>(request) else {
			return Reply::Failed("Invalid speech request".into());
		};
		let reply = match request {
			SpeechRequest::Status => Ok(self.inner.status()),
			SpeechRequest::Download { model } => {
				self.inner.download(&model).map(|()| serde_json::json!({}))
			}
			SpeechRequest::Remove { model } => {
				self.inner.remove(&model).map(|()| serde_json::json!({}))
			}
			SpeechRequest::Poll => {
				let Some(results) = &self.results else {
					return Reply::Unavailable;
				};
				let results: Vec<_> = results
					.lock()
					.map(|mut results| results.drain(..).collect())
					.unwrap_or_default();
				Ok(serde_json::json!({ "results": results }))
			}
		};
		match reply.map(|reply| serde_json::to_vec(&reply)) {
			Ok(Ok(bytes)) => Reply::Ok(bytes),
			Ok(Err(_)) => Reply::Failed("Cannot encode the reply".into()),
			Err(error) => Reply::Failed(error),
		}
	}

	/// Queues one clip of 16-bit little-endian samples; an empty reply once queued, and
	/// [`Reply::Unavailable`] while the recognizer's queue is full.
	pub fn submit(&mut self, header: &[u8], samples: &[u8]) -> Reply {
		let Some(results) = &self.results else {
			return Reply::Unavailable;
		};
		let Some(header) = serde_json::from_slice::<SpeechSubmit>(header)
			.ok()
			.filter(SpeechSubmit::valid)
		else {
			return Reply::Failed("Invalid speech clip".into());
		};
		if samples.is_empty() || !samples.len().is_multiple_of(2) {
			return Reply::Failed("A clip is whole 16-bit samples".into());
		}
		if !self.inner.supported {
			return Reply::Failed("This processor cannot run speech recognition".into());
		}
		let model = match self.inner.model(&header.model) {
			Ok(model) => model,
			Err(error) => return Reply::Failed(error),
		};
		let Some(path) = self.inner.ready(model) else {
			return Reply::Failed("The speech model is not downloaded".into());
		};
		let (id, results) = (header.id, Arc::clone(results));
		let job = speech::Job {
			owner: self.owner,
			model: path,
			samples: samples
				.as_chunks::<2>()
				.0
				.iter()
				.map(|sample| i16::from_le_bytes(*sample))
				.collect(),
			language: header.language,
			translate: header.translate,
			done: Box::new(move |outcome| {
				let result = match outcome {
					Ok(transcript) => {
						let mut text = transcript.text;
						let mut end = text.len().min(MAX_SPEECH_TEXT_BYTES);
						while !text.is_char_boundary(end) {
							end -= 1;
						}
						text.truncate(end);
						serde_json::json!({"id": id, "text": text, "language": transcript.language})
					}
					Err(error) => serde_json::json!({"id": id, "error": error}),
				};
				if let Ok(mut results) = results.lock() {
					if results.len() >= MAX_SPEECH_RESULTS {
						results.pop_front();
					}
					results.push_back(result);
				}
			}),
		};
		match self.inner.engine.submit(job) {
			Ok(()) => Reply::Ok(Vec::new()),
			Err(speech::SubmitError::Busy) => Reply::Unavailable,
			Err(speech::SubmitError::Invalid) => {
				Reply::Failed("A clip is at most 30 seconds".into())
			}
		}
	}
}

impl Drop for SpeechSession {
	fn drop(&mut self) {
		if self.results.is_some() {
			self.inner.engine.cancel(self.owner);
		}
	}
}

/// Downloads a model from its pinned address, following redirects to the file host.
fn fetch(model: &Model, sink: &mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String> {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.map_err(|_| "Downloads are unavailable")?
		.block_on(async {
			let client = wreq::Client::builder()
				.no_proxy()
				.https_only(true)
				.redirect(wreq::redirect::Policy::limited(5))
				.connect_timeout(std::time::Duration::from_secs(15))
				.read_timeout(std::time::Duration::from_secs(30))
				.timeout(std::time::Duration::from_secs(3600))
				.build()
				.map_err(|_| "Downloads are unavailable")?;
			let response = client
				.get(model.url.as_str())
				.header(wreq::header::USER_AGENT, "Serein")
				.header(wreq::header::ACCEPT_ENCODING, "identity")
				.send()
				.await
				.map_err(|_| "The speech model download failed; check the connection")?;
			if response.status() != wreq::StatusCode::OK {
				return Err("The speech model is unavailable".into());
			}
			if response
				.content_length()
				.is_some_and(|length| length != model.bytes)
			{
				return Err("The speech model's size changed".into());
			}
			let mut body = std::pin::pin!(response.bytes_stream());
			while let Some(chunk) = futures_util::StreamExt::next(&mut body)
				.await
				.transpose()
				.map_err(|_| "The speech model download was interrupted")?
			{
				sink(&chunk)?;
			}
			Ok(())
		})
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;

	/// A folder under the system's temporary one, removed again when dropped.
	struct Temp(PathBuf);
	impl Temp {
		fn new() -> Self {
			let mut nonce = [0_u8; 8];
			getrandom::fill(&mut nonce).unwrap();
			let name: String = nonce.iter().map(|byte| format!("{byte:02x}")).collect();
			let path = std::env::temp_dir().join(format!("serein-speech-test-{name}"));
			std::fs::create_dir(&path).unwrap();
			Self(path)
		}
		fn path(&self) -> &Path {
			&self.0
		}
	}
	impl Drop for Temp {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	struct Echo;
	impl speech::Recognizer for Echo {
		fn transcribe(
			&mut self,
			samples: &[i16],
			language: Option<&str>,
			translate: bool,
		) -> Result<speech::Transcript, String> {
			Ok(speech::Transcript {
				text: format!(
					"{} samples, first {}, translate {translate}",
					samples.len(),
					samples[0]
				),
				language: language.map(str::to_owned),
			})
		}
	}

	fn service(root: &Path, payload: &'static [u8], claimed: &[u8]) -> Speech {
		let digest: String = Sha256::digest(claimed)
			.iter()
			.map(|byte| format!("{byte:02x}"))
			.collect();
		Speech::with_parts(
			root,
			speech::Engine::with_loader(
				Arc::new(|_: &Path| Ok(Box::new(Echo) as _)),
				Duration::from_secs(5),
			),
			vec![Model {
				id: "tiny".into(),
				name: "Tiny".into(),
				file: "tiny.bin".into(),
				url: "https://models.example/tiny.bin".into(),
				bytes: claimed.len() as u64,
				sha256: digest,
			}],
			Arc::new(move |_, sink| payload.chunks(3).try_for_each(sink)),
			true,
		)
	}

	fn ask(session: &mut SpeechSession, request: &str) -> serde_json::Value {
		match session.request(request.as_bytes()) {
			Reply::Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
			other => panic!("{request}: {other:?}"),
		}
	}

	/// Waits for the model's download to end and returns its state.
	fn settled(session: &mut SpeechSession) -> serde_json::Value {
		loop {
			let model = ask(session, r#"{"op":"status"}"#)["models"][0].take();
			if model["state"] != "downloading" {
				return model;
			}
			std::thread::yield_now();
		}
	}

	/// A download is kept only when its size and hash match the pinned ones; anything else,
	/// including a file that grows past its size, leaves no file behind.
	#[test]
	fn only_the_pinned_model_file_is_kept() {
		let profile = Temp::new();
		for (payload, claimed) in [
			(&b"tampered!"[..], &b"expected!"[..]),
			(b"too long by far", b"too long"),
			(b"short", b"shorter than claimed"),
		] {
			let speech = service(profile.path(), payload, claimed);
			let mut session = speech.session(false).unwrap();
			ask(&mut session, r#"{"op":"download","model":"tiny"}"#);
			let model = settled(&mut session);
			assert_eq!(model["state"], "failed", "{model}");
			let folder = profile.path().join(MODELS_FOLDER);
			assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
		}
		let speech = service(profile.path(), b"expected!", b"expected!");
		let mut session = speech.session(false).unwrap();
		assert!(matches!(
			session.request(br#"{"op":"download","model":"other"}"#),
			Reply::Failed(_)
		));
		ask(&mut session, r#"{"op":"download","model":"tiny"}"#);
		assert_eq!(settled(&mut session)["state"], "ready");
		let file = profile.path().join(MODELS_FOLDER).join("tiny.bin");
		assert_eq!(std::fs::read(&file).unwrap(), b"expected!");
		ask(&mut session, r#"{"op":"remove","model":"tiny"}"#);
		assert!(!file.exists());
		assert_eq!(settled(&mut session)["state"], "missing");
	}

	/// Only a media worker's session queues clips, only for a model that is on the device,
	/// and its results come back once, by clip id.
	#[test]
	fn a_workers_clips_come_back_by_id_and_other_sessions_cannot_queue() {
		let profile = Temp::new();
		let speech = service(profile.path(), b"model", b"model");
		let mut panel = speech.session(false).unwrap();
		let mut worker = speech.session(true).unwrap();
		let clip = [1_u8, 0, 2, 0];
		assert_eq!(
			worker.submit(br#"{"id":1,"model":"tiny"}"#, &clip),
			Reply::Failed("The speech model is not downloaded".into())
		);
		ask(&mut panel, r#"{"op":"download","model":"tiny"}"#);
		assert_eq!(settled(&mut panel)["state"], "ready");
		assert_eq!(
			panel.submit(br#"{"id":1,"model":"tiny"}"#, &clip),
			Reply::Unavailable
		);
		assert_eq!(panel.request(br#"{"op":"poll"}"#), Reply::Unavailable);
		for (header, samples) in [
			(
				&br#"{"id":1,"model":"tiny","language":"German"}"#[..],
				&clip[..],
			),
			(br#"{"id":1,"model":"tiny"}"#, &clip[..3]),
			(
				br#"{"id":1,"model":"tiny","path":"C:/model.bin"}"#,
				&clip[..],
			),
		] {
			assert!(matches!(worker.submit(header, samples), Reply::Failed(_)));
		}
		assert_eq!(
			worker.submit(
				br#"{"id":7,"model":"tiny","language":"de","translate":true}"#,
				&clip
			),
			Reply::Ok(Vec::new())
		);
		let results = loop {
			let mut reply = ask(&mut worker, r#"{"op":"poll"}"#);
			if reply["results"]
				.as_array()
				.is_some_and(|results| !results.is_empty())
			{
				break reply["results"].take();
			}
			std::thread::yield_now();
		};
		assert_eq!(
			results,
			serde_json::json!([{"id": 7, "text": "2 samples, first 1, translate true", "language": "de"}])
		);
		assert_eq!(
			ask(&mut worker, r#"{"op":"poll"}"#)["results"],
			serde_json::json!([])
		);
	}
}

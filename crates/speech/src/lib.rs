//! Offline speech recognition for call captions, on whisper.cpp. One worker thread exists
//! only while clips wait or a model was used in the last minute; it loads the model a clip
//! names, transcribes one clip at a time and hands the text to the clip's callback. The
//! queue is bounded by clips and samples, audio is held in memory only, and nothing here
//! touches the network: the caller supplies the model file.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Samples per second of every clip: mono, 16-bit.
pub const SAMPLE_RATE: usize = 16_000;
/// Longest clip, the model's window of 30 seconds.
pub const MAX_SAMPLES: usize = 30 * SAMPLE_RATE;
/// Clips waiting across every owner.
pub const MAX_QUEUED_JOBS: usize = 8;
/// Samples waiting across every owner: one minute, about 2 MiB.
pub const MAX_QUEUED_SAMPLES: usize = 60 * SAMPLE_RATE;
/// How long the worker keeps a model loaded with nothing to do.
const IDLE: Duration = Duration::from_secs(60);
/// Clips shorter than this are padded with silence; the model rejects very short input.
#[cfg_attr(all(windows, target_arch = "aarch64"), allow(dead_code))]
const MIN_SAMPLES: usize = SAMPLE_RATE + SAMPLE_RATE / 10;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transcript {
	/// Empty when the clip held no speech.
	pub text: String,
	/// The spoken language's code, such as `de`, when the model reported one.
	pub language: Option<String>,
}

/// Receives a clip's outcome on the worker thread.
pub type Done = Box<dyn FnOnce(Result<Transcript, String>) + Send>;

pub struct Job {
	/// Who queued the clip, for [`Engine::cancel`].
	pub owner: u64,
	pub model: PathBuf,
	pub samples: Vec<i16>,
	/// The spoken language's code; `None` lets the model detect it.
	pub language: Option<String>,
	/// Write the text in English instead of the spoken language.
	pub translate: bool,
	pub done: Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitError {
	/// The clip is empty or longer than [`MAX_SAMPLES`].
	Invalid,
	/// The queue is full; try again once earlier clips are done.
	Busy,
}

/// A loaded model.
pub trait Recognizer {
	fn transcribe(
		&mut self,
		samples: &[i16],
		language: Option<&str>,
		translate: bool,
	) -> Result<Transcript, String>;
}

/// Loads the model at a path, on the worker thread.
pub type Loader = Arc<dyn Fn(&Path) -> Result<Box<dyn Recognizer>, String> + Send + Sync>;

#[derive(Default)]
struct State {
	queue: VecDeque<Job>,
	samples: usize,
	running: bool,
	/// Drop the loaded model before the next clip, such as when its file is removed.
	unload: bool,
}

struct Shared {
	state: Mutex<State>,
	ready: Condvar,
	loader: Loader,
	idle: Duration,
}

#[derive(Clone)]
pub struct Engine(Arc<Shared>);

impl Default for Engine {
	fn default() -> Self {
		Self::with_loader(Arc::new(whisper::load), IDLE)
	}
}

impl Engine {
	/// An engine that loads models with `loader` and lets its thread end after `idle`.
	pub fn with_loader(loader: Loader, idle: Duration) -> Self {
		Self(Arc::new(Shared {
			state: Mutex::default(),
			ready: Condvar::new(),
			loader,
			idle,
		}))
	}

	/// Queues a clip. On an error the job's callback is dropped without being called.
	pub fn submit(&self, job: Job) -> Result<(), SubmitError> {
		if job.samples.is_empty() || job.samples.len() > MAX_SAMPLES {
			return Err(SubmitError::Invalid);
		}
		let mut state = self.0.state.lock().map_err(|_| SubmitError::Busy)?;
		if state.queue.len() >= MAX_QUEUED_JOBS
			|| state.samples + job.samples.len() > MAX_QUEUED_SAMPLES
		{
			return Err(SubmitError::Busy);
		}
		if !state.running {
			let shared = Arc::clone(&self.0);
			std::thread::Builder::new()
				.name("serein-speech".into())
				.spawn(move || run(&shared))
				.map_err(|_| SubmitError::Busy)?;
			state.running = true;
		}
		state.samples += job.samples.len();
		state.queue.push_back(job);
		self.0.ready.notify_one();
		Ok(())
	}

	/// Drops `owner`'s waiting clips without calling their callbacks. A clip already being
	/// transcribed finishes.
	pub fn cancel(&self, owner: u64) {
		if let Ok(mut state) = self.0.state.lock() {
			state.queue.retain(|job| job.owner != owner);
			state.samples = state.queue.iter().map(|job| job.samples.len()).sum();
		}
	}

	/// Frees the loaded model once the clip being transcribed is done.
	pub fn unload(&self) {
		if let Ok(mut state) = self.0.state.lock() {
			state.unload = state.running;
		}
		self.0.ready.notify_one();
	}

	/// Clips waiting, not counting one being transcribed.
	pub fn queued(&self) -> usize {
		self.0.state.lock().map_or(0, |state| state.queue.len())
	}
}

fn run(shared: &Shared) {
	let mut loaded: Option<(PathBuf, Box<dyn Recognizer>)> = None;
	loop {
		let job = {
			let Ok(mut state) = shared.state.lock() else {
				return;
			};
			loop {
				if std::mem::take(&mut state.unload) {
					loaded = None;
				}
				if let Some(job) = state.queue.pop_front() {
					state.samples -= job.samples.len();
					break job;
				}
				let Ok((next, timeout)) = shared.ready.wait_timeout(state, shared.idle) else {
					return;
				};
				state = next;
				if timeout.timed_out() && state.queue.is_empty() && !state.unload {
					state.running = false;
					return;
				}
			}
		};
		if loaded.as_ref().is_none_or(|(path, _)| *path != job.model) {
			// Free the previous model before loading another.
			loaded = None;
			match (shared.loader)(&job.model) {
				Ok(recognizer) => loaded = Some((job.model.clone(), recognizer)),
				Err(error) => {
					(job.done)(Err(error));
					continue;
				}
			}
		}
		let Some((_, recognizer)) = &mut loaded else {
			continue;
		};
		let result = recognizer.transcribe(&job.samples, job.language.as_deref(), job.translate);
		(job.done)(result);
	}
}

/// Whether this processor can run the recognizer. The x86-64 build of whisper.cpp uses
/// AVX2, FMA, F16C and BMI2, which processors from before about 2013 lack.
pub fn supported() -> bool {
	#[cfg(target_arch = "x86_64")]
	{
		std::arch::is_x86_feature_detected!("avx2")
			&& std::arch::is_x86_feature_detected!("fma")
			&& std::arch::is_x86_feature_detected!("f16c")
			&& std::arch::is_x86_feature_detected!("bmi2")
	}
	#[cfg(not(target_arch = "x86_64"))]
	{
		// Windows ARM64 builds carry no recognizer; see the whisper-rs dependency.
		cfg!(all(target_arch = "aarch64", not(windows)))
	}
}

/// What the model writes for sounds that are not speech, such as `[BLANK_AUDIO]`,
/// `(music)` or `*laughs*`: drop a transcript that is nothing else.
#[cfg_attr(all(windows, target_arch = "aarch64"), allow(dead_code))]
fn spoken(text: &str) -> &str {
	let text = text.trim();
	let wrapped = |open: char, close: char| {
		text.strip_prefix(open)
			.and_then(|rest| rest.strip_suffix(close))
			.is_some_and(|inner| !inner.contains([open, close]))
	};
	if wrapped('[', ']')
		|| wrapped('(', ')')
		|| wrapped('*', '*')
		|| !text.chars().any(char::is_alphanumeric)
	{
		""
	} else {
		text
	}
}

#[cfg(all(windows, target_arch = "aarch64"))]
mod whisper {
	pub fn load(_: &std::path::Path) -> Result<Box<dyn super::Recognizer>, String> {
		Err("This build cannot run speech recognition".into())
	}
}

#[cfg(not(all(windows, target_arch = "aarch64")))]
mod whisper {
	use super::{MIN_SAMPLES, Recognizer, SAMPLE_RATE, Transcript, spoken};
	use std::path::Path;
	use whisper_rs::{
		FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
	};

	/// A segment the model itself thinks is probably not speech is left out.
	const NO_SPEECH: f32 = 0.8;

	struct Whisper {
		state: WhisperState,
		threads: i32,
		/// Encoder positions of the whole 30 second window.
		audio_ctx: i32,
	}

	pub fn load(path: &Path) -> Result<Box<dyn Recognizer>, String> {
		if !super::supported() {
			return Err("This processor cannot run speech recognition".into());
		}
		// whisper.cpp otherwise writes its progress to the process's standard error.
		static QUIET: std::sync::Once = std::sync::Once::new();
		QUIET.call_once(whisper_rs::install_logging_hooks);
		let mut parameters = WhisperContextParameters::default();
		parameters.use_gpu(false);
		let context = WhisperContext::new_with_params(path, parameters)
			.map_err(|_| "The speech model could not be loaded")?;
		let audio_ctx = context.n_audio_ctx();
		let state = context
			.create_state()
			.map_err(|_| "The speech model could not be started")?;
		let threads = std::thread::available_parallelism()
			.map_or(1, |cores| (cores.get() / 2).clamp(1, 4)) as i32;
		Ok(Box::new(Whisper {
			state,
			threads,
			audio_ctx,
		}))
	}

	impl Recognizer for Whisper {
		fn transcribe(
			&mut self,
			samples: &[i16],
			language: Option<&str>,
			translate: bool,
		) -> Result<Transcript, String> {
			let mut audio: Vec<f32> = samples
				.iter()
				.map(|sample| f32::from(*sample) / 32768.0)
				.collect();
			if audio.len() < MIN_SAMPLES {
				audio.resize(MIN_SAMPLES, 0.0);
			}
			let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
			params.set_n_threads(self.threads);
			params.set_language(Some(language.unwrap_or("auto")));
			params.set_translate(translate);
			// Each clip stands alone: earlier text must not steer or repeat into this one.
			params.set_no_context(true);
			params.set_no_timestamps(true);
			params.set_single_segment(true);
			params.set_suppress_blank(true);
			params.set_suppress_nst(true);
			// One decoding pass, so a clip's cost is bounded by its length.
			params.set_temperature_inc(0.0);
			params.set_print_special(false);
			params.set_print_progress(false);
			params.set_print_realtime(false);
			params.set_print_timestamps(false);
			// The encoder's cost follows the window, so a short clip gets a short one: 50
			// positions a second plus a margin, never under about five seconds.
			let positions = (audio.len() * 50).div_ceil(SAMPLE_RATE) as i32 + 64;
			params.set_audio_ctx(positions.clamp(256, self.audio_ctx.max(256)));
			self.state
				.full(params, &audio)
				.map_err(|_| "Speech recognition failed")?;
			let mut text = String::new();
			for segment in self.state.as_iter() {
				if segment.no_speech_probability() > NO_SPEECH {
					continue;
				}
				if let Ok(part) = segment.to_str_lossy() {
					text.push_str(&part);
				}
			}
			let language = language.map(str::to_owned).or_else(|| {
				whisper_rs::get_lang_str(self.state.full_lang_id_from_state()).map(str::to_owned)
			});
			Ok(Transcript {
				text: spoken(&text).to_owned(),
				language,
			})
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::mpsc;

	struct Echo(String);
	impl Recognizer for Echo {
		fn transcribe(
			&mut self,
			samples: &[i16],
			language: Option<&str>,
			_: bool,
		) -> Result<Transcript, String> {
			Ok(Transcript {
				text: format!("{}:{}", self.0, samples.len()),
				language: language.map(str::to_owned),
			})
		}
	}

	fn job(owner: u64, model: &str, samples: usize, done: Done) -> Job {
		Job {
			owner,
			model: model.into(),
			samples: vec![0; samples],
			language: None,
			translate: false,
			done,
		}
	}

	/// The queue holds a bounded number of clips and samples, a cancelled owner's clips
	/// leave it without an answer, and the worker loads the model each clip names, reports
	/// one that cannot be loaded and ends once idle.
	#[test]
	fn clips_are_bounded_cancellable_and_answered_in_order() {
		// The loader blocks until told to go on, so clips pile up behind the first.
		let (release, gate) = mpsc::channel::<()>();
		let gate = Mutex::new(gate);
		let engine = Engine::with_loader(
			Arc::new(move |path: &Path| {
				let _ = gate.lock().unwrap().recv();
				match path.to_str() {
					Some("missing") => Err("no model".into()),
					name => Ok(Box::new(Echo(name.unwrap_or_default().to_owned())) as _),
				}
			}),
			Duration::from_millis(50),
		);
		let (send, results) = mpsc::channel();
		let done = |tag: &'static str| -> Done {
			let send = send.clone();
			Box::new(move |result| {
				let _ = send.send((tag, result.map(|transcript| transcript.text)));
			})
		};
		assert_eq!(
			engine.submit(job(1, "a", 0, done("empty"))),
			Err(SubmitError::Invalid)
		);
		assert_eq!(
			engine.submit(job(1, "a", MAX_SAMPLES + 1, done("long"))),
			Err(SubmitError::Invalid)
		);
		engine.submit(job(1, "a", 10, done("first"))).unwrap();
		// Wait until the worker took the first clip and sits in the loader.
		while engine.queued() > 0 {
			std::thread::yield_now();
		}
		engine
			.submit(job(2, "a", MAX_SAMPLES, done("drop")))
			.unwrap();
		engine
			.submit(job(1, "missing", MAX_SAMPLES, done("second")))
			.unwrap();
		assert_eq!(
			engine.submit(job(1, "a", 1, done("samples"))),
			Err(SubmitError::Busy),
			"a minute of audio is already waiting"
		);
		engine.cancel(2);
		for _ in 0..MAX_QUEUED_JOBS - 1 {
			engine.submit(job(3, "b", 1, done("third"))).unwrap();
		}
		assert_eq!(
			engine.submit(job(3, "b", 1, done("count"))),
			Err(SubmitError::Busy)
		);
		// One load each for "a", "missing" and "b".
		for _ in 0..3 {
			release.send(()).unwrap();
		}
		let mut seen = Vec::new();
		for _ in 0..MAX_QUEUED_JOBS + 1 {
			seen.push(results.recv_timeout(Duration::from_secs(5)).unwrap());
		}
		assert_eq!(seen[0], ("first", Ok("a:10".into())));
		assert_eq!(seen[1], ("second", Err("no model".into())));
		assert!(
			seen[2..]
				.iter()
				.all(|seen| *seen == ("third", Ok("b:1".into())))
		);
		assert!(
			results.try_recv().is_err(),
			"cancelled clips are not answered"
		);
		// The idle worker ends, and a later clip starts a new one.
		while engine.0.state.lock().unwrap().running {
			std::thread::yield_now();
		}
		engine.submit(job(1, "c", 2, done("again"))).unwrap();
		release.send(()).unwrap();
		assert_eq!(
			results.recv_timeout(Duration::from_secs(5)).unwrap(),
			("again", Ok("c:2".into()))
		);
	}

	#[test]
	fn sound_descriptions_are_not_speech() {
		for text in [" [BLANK_AUDIO] ", "(music)", "*laughs*", "...", "♪", ""] {
			assert_eq!(spoken(text), "", "{text}");
		}
		assert_eq!(spoken(" Hello (I think) "), "Hello (I think)");
		assert_eq!(spoken("[one] and [two]"), "[one] and [two]");
	}
}

//! Transcribes a 16 kHz mono 16-bit WAV or raw sample file with a local model, as the
//! captions path does, and prints the text and how long it took.
//! `cargo run --release -p speech --example transcribe -- <model.bin> <audio> [language] [translate]`
use std::sync::mpsc;
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
	let mut args = std::env::args().skip(1);
	let (Some(model), Some(audio)) = (args.next(), args.next()) else {
		return Err("usage: transcribe <model.bin> <audio> [language] [translate]".into());
	};
	let language = args.next().filter(|language| language != "auto");
	let translate = args.next().is_some();
	let bytes = std::fs::read(audio)?;
	// A canonical WAV header is 44 bytes; anything else is taken as raw samples.
	let body = if bytes.starts_with(b"RIFF") {
		&bytes[44.min(bytes.len())..]
	} else {
		&bytes[..]
	};
	let samples: Vec<i16> = body
		.as_chunks::<2>()
		.0
		.iter()
		.map(|sample| i16::from_le_bytes(*sample))
		.collect();
	let engine = speech::Engine::default();
	// The first clip pays for loading the model; the second shows the steady cost.
	for round in ["with model load", "loaded"] {
		for clip in samples.chunks(speech::MAX_SAMPLES) {
			let (send, done) = mpsc::channel();
			let started = Instant::now();
			engine
				.submit(speech::Job {
					owner: 1,
					model: model.clone().into(),
					samples: clip.to_vec(),
					language: language.clone(),
					translate,
					done: Box::new(move |result| {
						let _ = send.send(result);
					}),
				})
				.map_err(|error| format!("{error:?}"))?;
			let transcript = done.recv()??;
			println!(
				"{round}: {:.1} s of audio in {:.2} s [{}] {}",
				clip.len() as f64 / speech::SAMPLE_RATE as f64,
				started.elapsed().as_secs_f64(),
				transcript.language.as_deref().unwrap_or("?"),
				transcript.text
			);
		}
	}
	Ok(())
}

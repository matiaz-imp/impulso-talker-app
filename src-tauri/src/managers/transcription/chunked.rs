//! Long-form chunked decoding, shared by a live recording and a batch clip:
//! both cut the same audio at the same pauses and decode it the same way.

use std::time::Instant;

use log::info;
use transcribe_cpp::Transcript;

use super::{RunSetup, TranscriptionManager};
use crate::audio_toolkit::chunking::{Chunker, Cutting};
use crate::engine_supervisor::{CancelMark, EngineError, LoadedInfo};
use crate::language_detection::Plan;
use crate::managers::audio::create_detector;
use crate::settings::{AppSettings, VadBackend};

/// 1 s of 16 kHz audio.
const WARM_UP_SAMPLES: usize = 16_000;

/// How a chunked decode's runs are set up: known up front (a whole clip), or
/// once the first chunk's audio can pick the language (a live recording).
pub(super) enum ChunkSetup {
    Ready(Box<RunSetup>),
    Pending(Box<PendingSetup>),
}

/// What a chunked decode's setup is resolved from.
pub(super) struct PendingSetup {
    pub plan: Plan,
    pub info: LoadedInfo,
    pub settings: AppSettings,
}

impl ChunkSetup {
    /// The setup, resolving a pending one with `audio`.
    fn resolve(&mut self, tm: &TranscriptionManager, audio: &[f32]) -> &RunSetup {
        if let Self::Pending(pending) = self {
            let setup = tm.setup_for(&pending.info, &pending.settings, &pending.plan, audio);
            *self = Self::Ready(Box::new(setup));
        }
        match self {
            Self::Ready(setup) => setup,
            Self::Pending(_) => unreachable!("resolved above"),
        }
    }
}

/// Cuts audio at pauses as it arrives and decodes each chunk once its cut is
/// certain, so a recording has only its last chunk left when it stops.
pub(super) struct ChunkedDecode<'a> {
    tm: &'a TranscriptionManager,
    /// Every chunk's run stops with one cancel.
    mark: CancelMark,
    setup: ChunkSetup,
    model_id: String,
    chunker: Chunker,
    transcripts: Vec<Transcript>,
    /// The first run that failed or was cancelled; nothing more is decoded
    /// after it.
    failure: Option<EngineError>,
}

impl<'a> ChunkedDecode<'a> {
    pub(super) fn new(
        tm: &'a TranscriptionManager,
        mark: CancelMark,
        setup: ChunkSetup,
        model_id: &str,
        backend: VadBackend,
        cutting: Cutting,
    ) -> Self {
        // The VAD is only loaded if the audio turns out long enough to cut.
        let app_handle = tm.app_handle.clone();
        Self {
            tm,
            mark,
            setup,
            model_id: model_id.to_string(),
            chunker: Chunker::new(
                Box::new(move || create_detector(backend, &app_handle)),
                cutting,
            ),
            transcripts: Vec::new(),
            failure: None,
        }
    }

    /// A whole clip's chunks, decoded in order, and the setup they ran with.
    pub(super) fn decode_clip(
        tm: &'a TranscriptionManager,
        mark: CancelMark,
        setup: ChunkSetup,
        audio: Vec<f32>,
        model_id: &str,
        backend: VadBackend,
    ) -> Result<(Vec<Transcript>, RunSetup), EngineError> {
        let mut decode = Self::new(tm, mark, setup, model_id, backend, Cutting::Planned);
        decode.push(audio);
        decode.finish()
    }

    /// Runs the model on a moment of silence, so that its memory is paged in
    /// before the first chunk needs it: after minutes unused, macOS may have
    /// swapped it out, and reading it back took up to 35 s.
    pub(super) fn warm_up(&self) {
        let started = Instant::now();
        let silence = vec![0.0; WARM_UP_SAMPLES];
        match self
            .tm
            .run_batch(self.mark, silence, &Default::default(), &self.model_id)
        {
            Ok(_) => info!("Model warmed up in {:.2}s", started.elapsed().as_secs_f64()),
            Err(e) => info!("Model warm-up failed: {}", e),
        }
    }

    /// Samples pushed so far.
    pub(super) fn samples(&self) -> usize {
        self.chunker.samples()
    }

    /// Chunks decoded so far.
    pub(super) fn decoded(&self) -> usize {
        self.transcripts.len()
    }

    /// Whether a failure already ended the decode; [`finish`](Self::finish)
    /// reports it.
    pub(super) fn failed(&self) -> bool {
        self.failure.is_some()
    }

    /// Adds audio, decoding each chunk it makes certain.
    pub(super) fn push(&mut self, pcm: Vec<f32>) {
        if self.failure.is_some() {
            return;
        }
        let chunks = self.chunker.push(pcm);
        self.decode(chunks);
    }

    /// Decodes what is left. Every chunk's transcript in order and the setup
    /// they ran with, or the run that failed or was cancelled.
    pub(super) fn finish(mut self) -> Result<(Vec<Transcript>, RunSetup), EngineError> {
        if self.failure.is_none() {
            let chunks = self.chunker.finish();
            self.decode(chunks);
        }
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if self.transcripts.len() > 1 {
            info!(
                "Decoded {:.1}s of audio in {} chunks",
                self.samples() as f64 / 16_000.0,
                self.transcripts.len()
            );
        }
        // No chunk at all (no audio) still needs a setup to finish with.
        self.setup.resolve(self.tm, &[]);
        let ChunkSetup::Ready(setup) = self.setup else {
            unreachable!("resolved above")
        };
        Ok((self.transcripts, *setup))
    }

    fn decode(&mut self, chunks: Vec<Vec<f32>>) {
        for chunk in chunks {
            if self.failure.is_some() {
                return;
            }
            // The first chunk picks the language for every chunk.
            let run_options = self.setup.resolve(self.tm, &chunk).run_options.clone();
            let audio_secs = chunk.len() as f64 / 16_000.0;
            let started = Instant::now();
            match self
                .tm
                .run_batch(self.mark, chunk, &run_options, &self.model_id)
            {
                Ok(transcript) => {
                    self.transcripts.push(transcript);
                    // Real-time factor: audio seconds decoded per second of
                    // wall clock. Floored so a near-instant decode reports a
                    // large factor instead of infinity.
                    let elapsed_secs = started.elapsed().as_secs_f64().max(1e-6);
                    info!(
                        "Decoded long-form chunk {} ({:.1}s of audio) in {:.2}s ({:.0}x real time)",
                        self.transcripts.len(),
                        audio_secs,
                        elapsed_secs,
                        audio_secs / elapsed_secs
                    );
                }
                Err(e) => {
                    info!("Chunk decoding stopped: {}", e);
                    self.failure = Some(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_toolkit::chunking::join_transcripts;
    use crate::audio_toolkit::read_wav_samples;
    use crate::audio_toolkit::vad::SileroVad;
    use transcribe_cpp::{Backend, Model, ModelOptions, RunOptions};

    /// Words that differ between two texts (edit distance), ignoring case and
    /// punctuation, and how many words `a` has.
    fn word_changes(a: &str, b: &str) -> (usize, usize) {
        let words = |text: &str| -> Vec<String> {
            text.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|word| !word.is_empty())
                .map(str::to_string)
                .collect()
        };
        let (a, b) = (words(a), words(b));
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.iter().enumerate() {
            let mut diagonal = row[0];
            row[0] = i + 1;
            for (j, y) in b.iter().enumerate() {
                let substituted = diagonal + usize::from(x != y);
                diagonal = row[j + 1];
                row[j + 1] = substituted.min(diagonal + 1).min(row[j] + 1);
            }
        }
        (row[b.len()], a.len())
    }

    fn sentence_ends(text: &str) -> usize {
        text.matches(['.', '?', '!']).count()
    }

    /// How long a dictation waits after it stops, decoding everything then or
    /// early chunks while recording, on real recordings and a real model.
    /// Prints only numbers, never the text. Recording time is simulated.
    /// Run with: `HANDY_TEST_MODEL=<parakeet gguf> HANDY_TEST_WAVS=<dir>
    /// cargo test --lib wait_after_stopping -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a model and recordings"]
    fn wait_after_stopping() {
        // Before the model loads: loading it registers the backends its own way,
        // and then the VAD can't start and nothing is ever cut early.
        crate::audio_toolkit::cpu_engine::init_cpu_backends().expect("register the CPU backends");
        let path = |name: &str| {
            std::path::PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")))
        };
        let model = Model::load_with(
            path("HANDY_TEST_MODEL"),
            &ModelOptions {
                backend: Backend::Auto,
                device: None,
            },
        )
        .expect("load the model");
        let mut session = model.session().expect("open a session");
        let mut run = |pcm: &[f32]| {
            let started = Instant::now();
            let transcript = session
                .run(pcm, &RunOptions::default())
                .expect("transcribe");
            (transcript.text, started.elapsed().as_secs_f64())
        };
        run(&vec![0.0; WARM_UP_SAMPLES]);

        let mut wavs: Vec<_> = std::fs::read_dir(path("HANDY_TEST_WAVS"))
            .expect("read the folder")
            .map(|entry| entry.expect("read an entry").path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "wav"))
            .collect();
        wavs.sort();
        println!("audio_s  batch_wait_s  early_wait_s  chunks  words_changed  sentence_ends");
        for wav in wavs {
            let pcm = read_wav_samples(&wav).expect("read the recording");
            let audio = pcm.len() as f64 / 16_000.0;
            let (whole, batch_wait) = run(&pcm);

            let vad = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/resources/models/silero-vad-v6.2-F32.gguf"
            );
            let mut chunker = Chunker::new(
                Box::new(move || Ok(Box::new(SileroVad::new(vad, 0.3)?))),
                Cutting::Early,
            );
            let mut texts = Vec::new();
            // When the engine is free again, on the recording's clock.
            let mut free_at = 0.0_f64;
            for frame in pcm.chunks(512) {
                let chunks = chunker.push(frame);
                let now = chunker.samples() as f64 / 16_000.0;
                for chunk in chunks {
                    let (text, elapsed) = run(&chunk);
                    texts.push(text);
                    free_at = free_at.max(now) + elapsed;
                }
            }
            for chunk in chunker.finish() {
                let (text, elapsed) = run(&chunk);
                texts.push(text);
                free_at = free_at.max(audio) + elapsed;
            }
            let early = join_transcripts(&texts);
            let (changed, words) = word_changes(&whole, &early);
            println!(
                "{audio:7.1}  {batch_wait:12.2}  {:12.2}  {:6}  {changed:6}/{words:<6}  {:3} -> {}",
                (free_at - audio).max(0.0),
                texts.len(),
                sentence_ends(&whole),
                sentence_ends(&early),
            );
        }
    }
}

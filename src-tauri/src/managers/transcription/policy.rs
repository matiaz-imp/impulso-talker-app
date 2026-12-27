//! How audio is decoded: the one place the model's traits and the settings
//! choose between streaming, long-form chunking and a single run.

use crate::engine_supervisor::LoadedInfo;

/// What a model can do that decides how its audio is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelTraits {
    /// Decodes audio incrementally as it is recorded.
    pub streaming: bool,
    /// Keeps its accuracy on audio longer than its native window in one run
    /// (whisper and Parakeet Ultra today).
    pub long_form: bool,
    /// A run costs in proportion to its audio, so decoding in short chunks
    /// while recording adds no work. Not true of whisper, which encodes a
    /// full 30 s window however short the audio.
    pub short_runs: bool,
}

impl ModelTraits {
    /// The loaded model's own traits: the authority once a model is loaded.
    pub fn of(info: &LoadedInfo) -> Self {
        Self {
            streaming: info.capabilities.supports_streaming,
            long_form: info.supports_long_form,
            short_runs: info.arch == "parakeet",
        }
    }
}

/// How a recording is decoded while it is still going.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveDecode {
    /// The model decodes the audio as it arrives.
    Stream,
    /// Long audio is cut at pauses and each chunk decoded once its cut is
    /// certain.
    Chunked,
    /// Cut at the first good pause and decoded right away, so only the last
    /// seconds are left when the recording stops.
    Early,
    /// Nothing until the recording stops; then it is decoded in batch.
    None,
}

/// How a whole clip is decoded: a recording without a live result, a
/// re-transcribed history entry, or a file from the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchDecode {
    /// Cut at pauses into chunks of about 30 s, each decoded in turn; a clip
    /// of 40 s or less is one chunk.
    Chunked,
    /// One run.
    Whole,
}

/// Streaming wins: a streaming model handles long audio itself. Otherwise
/// audio is chunked as early as the model allows, unless the model keeps its
/// accuracy on long audio and short chunks would only cost more.
pub fn live_decode(model: ModelTraits, long_form_chunking: bool) -> LiveDecode {
    if model.streaming {
        LiveDecode::Stream
    } else if long_form_chunking && model.short_runs {
        LiveDecode::Early
    } else if long_form_chunking && !model.long_form {
        LiveDecode::Chunked
    } else {
        LiveDecode::None
    }
}

/// As live, except that a streaming model takes a whole clip in one run, as
/// it did before long-form chunking existed.
pub fn batch_decode(model: ModelTraits, long_form_chunking: bool) -> BatchDecode {
    if long_form_chunking && !model.long_form && !model.streaming {
        BatchDecode::Chunked
    } else {
        BatchDecode::Whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(streaming: bool, long_form: bool, short_runs: bool) -> ModelTraits {
        ModelTraits {
            streaming,
            long_form,
            short_runs,
        }
    }

    #[test]
    fn live_decode_starts_as_early_as_the_model_allows() {
        assert_eq!(
            live_decode(model(true, false, true), true),
            LiveDecode::Stream
        );
        // Parakeet, with or without its own long-form segmenter.
        assert_eq!(
            live_decode(model(false, true, true), true),
            LiveDecode::Early
        );
        assert_eq!(
            live_decode(model(false, false, true), true),
            LiveDecode::Early
        );
        assert_eq!(
            live_decode(model(false, false, false), true),
            LiveDecode::Chunked
        );
        // Whisper.
        assert_eq!(
            live_decode(model(false, true, false), true),
            LiveDecode::None
        );
        // Turned off in Settings.
        assert_eq!(
            live_decode(model(false, true, true), false),
            LiveDecode::None
        );
    }
}

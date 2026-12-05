//! The in-process sherpa-onnx streaming engine: PCM in, committed/tentative
//! snapshots with word timings out.
//!
//! One `SherpaEngine` per streaming session. Ownership IS the lifetime: the
//! engine owns the recognizer + stream, and dropping it (e.g. the session's
//! engine slot being cleared) frees the native decoder — that drop is the
//! cancel path. `finalize` consumes the engine.
//!
//! Decode loop — the exact ordering verified by `tests/sherpa_spike.rs` and
//! `research/sherpa-onnx-api-and-models.md` §2.3:
//! `accept_waveform` → drain `is_ready`/`decode` → `get_result` → endpoint →
//! harvest THEN `recognizer.reset(&stream)`. There is no `is_final()` on the
//! transducer path; endpoints come from the rule engine only.
//!
//! M3 stub — periodic full-context re-decode pass (not implemented here):
//! the tentative tail can be upgraded by re-decoding a buffer of the open
//! segment's samples on a fresh `OnlineStream` from the same recognizer
//! (official `streaming_zipformer.rs` pattern). VERIFIED GOTCHA: the window
//! must be padded with ~0.3–0.8 s of silence on the tail before
//! `input_finished()`, or the final words are lost (spike + C++ CLI pads
//! 0.5/0.8 s). Timestamps from the re-decode sit on the window's own
//! timeline and must be rebased onto the recording timeline; and a mutex
//! around `decode` is required if live + re-decode streams ever decode
//! concurrently (the official examples always serialize).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use sherpa_onnx::{
    OnlineModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig,
};

use super::protocol::{poll, SegmentResult, SegmentSource, StreamProtocol, StreamSnapshot};

/// The router's fixed PCM rate (`audio_toolkit::constants::WHISPER_SAMPLE_RATE`).
const SAMPLE_RATE: usize = 16_000;

/// Tail padding (seconds of silence) before `input_finished()` on the final
/// flush. Without ≥0.3 s the trailing words are lost (verified empirically,
/// research doc §2.5); the C++ CLI pads 0.8 s. 0.5 s is mid-window.
const TAIL_PAD_SECONDS: f32 = 0.5;

/// Minimum audio (samples) between two emitted snapshots when only the
/// tentative text changed. Committed changes bypass the throttle. ~100 ms
/// keeps the live captions responsive without flooding the event channel.
const EMIT_MIN_INTERVAL_SAMPLES: usize = 1_600;

/// Model files a sherpa bundle directory must contain.
const ENCODER_FILE: &str = "encoder.onnx";
const DECODER_FILE: &str = "decoder.onnx";
const JOINER_FILE: &str = "joiner.onnx";
const TOKENS_FILE: &str = "tokens.txt";

/// Borrowed decoder view implementing [`SegmentSource`], so the shared
/// [`poll`] ordering runs against the real recognizer.
struct SherpaSource<'a> {
    recognizer: &'a OnlineRecognizer,
    stream: &'a OnlineStream,
}

impl SegmentSource for SherpaSource<'_> {
    fn segment(&self) -> Option<SegmentResult> {
        let result = self.recognizer.get_result(self.stream)?;
        Some(SegmentResult {
            tokens: result.tokens,
            timestamps: result.timestamps,
        })
    }

    fn is_endpoint(&self) -> bool {
        self.recognizer.is_endpoint(self.stream)
    }

    fn reset(&mut self) {
        // NOT `stream.reset()` — the recognizer owns the reset (research doc
        // §2.2). Clears the hypothesis, carries trailing context, increments
        // the segment counter.
        self.recognizer.reset(self.stream);
    }
}

pub struct SherpaEngine {
    recognizer: OnlineRecognizer,
    stream: OnlineStream,
    protocol: StreamProtocol,
    /// Audio fed since the last emitted snapshot, for the emit throttle.
    samples_since_emit: usize,
    last_emitted: Option<(String, String)>,
}

impl SherpaEngine {
    /// Build a recognizer from a bundle directory holding `encoder.onnx`,
    /// `decoder.onnx`, `joiner.onnx`, and `tokens.txt` (the layout
    /// `ModelManager` downloads for bundle models). Greedy decoding with
    /// endpoint rules at the C-API defaults (2.4/1.2/20 s — Rust-side 0.0
    /// values are substituted via `SHERPA_ONNX_OR`, verified safe).
    pub fn new(model_dir: &Path) -> Result<Self> {
        let resolve = |name: &str| -> Result<PathBuf> {
            let path = model_dir.join(name);
            if path.is_file() {
                Ok(path)
            } else {
                Err(anyhow!(
                    "sherpa model bundle missing {} at {}",
                    name,
                    path.display()
                ))
            }
        };
        let encoder = resolve(ENCODER_FILE)?;
        let decoder = resolve(DECODER_FILE)?;
        let joiner = resolve(JOINER_FILE)?;
        let tokens = resolve(TOKENS_FILE)?;

        let config = OnlineRecognizerConfig {
            model_config: OnlineModelConfig {
                transducer: OnlineTransducerModelConfig {
                    encoder: Some(encoder.display().to_string()),
                    decoder: Some(decoder.display().to_string()),
                    joiner: Some(joiner.display().to_string()),
                },
                tokens: Some(tokens.display().to_string()),
                num_threads: 1,
                ..Default::default()
            },
            decoding_method: Some("greedy_search".into()),
            enable_endpoint: true,
            ..Default::default()
        };
        let recognizer = OnlineRecognizer::create(&config).ok_or_else(|| {
            anyhow!(
                "sherpa recognizer failed to load from {}",
                model_dir.display()
            )
        })?;
        let stream = recognizer.create_stream();

        Ok(Self {
            recognizer,
            stream,
            protocol: StreamProtocol::new(),
            samples_since_emit: 0,
            last_emitted: None,
        })
    }

    /// Feed one 16 kHz mono PCM chunk and drain the decoder. Returns a
    /// snapshot when there is something new to show: any committed growth
    /// always emits; tentative-only changes emit at most once per ~100 ms of
    /// audio so the event channel stays light.
    pub fn feed(&mut self, pcm: &[f32]) -> Option<StreamSnapshot> {
        self.stream.accept_waveform(SAMPLE_RATE as i32, pcm);
        self.protocol.on_audio(pcm.len());
        while self.recognizer.is_ready(&self.stream) {
            self.recognizer.decode(&self.stream);
        }

        let mut source = SherpaSource {
            recognizer: &self.recognizer,
            stream: &self.stream,
        };
        let snapshot = poll(&mut self.protocol, &mut source)?;
        self.samples_since_emit += pcm.len();

        let (committed_changed, tentative_changed) = match &self.last_emitted {
            Some((c, t)) => (&snapshot.committed != c, &snapshot.tentative != t),
            None => (true, true),
        };
        let throttled = self.samples_since_emit < EMIT_MIN_INTERVAL_SAMPLES;
        if !committed_changed && (!tentative_changed || throttled) {
            return None;
        }
        self.samples_since_emit = 0;
        self.last_emitted = Some((snapshot.committed.clone(), snapshot.tentative.clone()));
        Some(snapshot)
    }

    /// Flush and finish the stream: pad trailing silence (without it the
    /// last words are lost — spike-verified), signal EOF, drain the decoder,
    /// and fold the open segment into the committed prefix. Consumes the
    /// engine (the recognizer drops with it — the model reload runs through
    /// the normal `load_model` path before the next session).
    pub fn finalize(mut self) -> StreamSnapshot {
        let pad = (SAMPLE_RATE as f32 * TAIL_PAD_SECONDS) as usize;
        self.stream
            .accept_waveform(SAMPLE_RATE as i32, &vec![0.0; pad]);
        self.protocol.on_audio(pad);
        self.stream.input_finished();
        while self.recognizer.is_ready(&self.stream) {
            self.recognizer.decode(&self.stream);
        }
        let source = SherpaSource {
            recognizer: &self.recognizer,
            stream: &self.stream,
        };
        self.protocol.ingest(source.segment().as_ref());
        self.protocol.drain_open_into_committed();
        self.protocol.snapshot()
    }
}

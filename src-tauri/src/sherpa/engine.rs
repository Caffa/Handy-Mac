//! The in-process sherpa-onnx streaming engine: PCM in, committed/tentative
//! snapshots with word timings out.
//!
//! One `SherpaEngine` per streaming session. Ownership IS the lifetime: the
//! engine owns the recognizer + stream, and dropping it (e.g. the session's
//! engine slot being cleared) frees the native decoder — that drop is the
//! cancel path. `finalize` recycles the engine IN PLACE (fresh stream +
//! zeroed protocol state) so the model stays warm for the next session.
//!
//! Decode loop — the exact ordering verified by `tests/sherpa_spike.rs` and
//! `research/sherpa-onnx-api-and-models.md` §2.3:
//! `accept_waveform` → drain `is_ready`/`decode` → `get_result` → endpoint →
//! harvest THEN `recognizer.reset(&stream)`. There is no `is_final()` on the
//! transducer path; endpoints come from the rule engine only.
//!
//! M3 re-decode pass (implemented in [`SherpaEngine::feed`]/[`SherpaEngine::
//! run_redecode_pass`]): every 300 ms of fed audio the ROLLING ≤15 s scratch
//! window (drop-oldest, spanning sentence boundaries) is re-decoded on a
//! fresh stream with 0.5 s tail padding and fed to
//! `protocol::revise_window`: the tentative is replaced authoritatively and
//! committed words INSIDE the window (the revision horizon — the last ~15 s
//! of fed audio, frozen beyond) may be rewritten under the hysteresis policy
//! (see `sherpa::revise`). A pass slower than its 300 ms budget skips the
//! next slot; passes never overlap (single worker thread).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use sherpa_onnx::{
    OnlineModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig,
};

use super::protocol::{
    poll, ReviseOutcome, SegmentResult, SegmentSource, StreamProtocol, StreamSnapshot,
    ENDPOINT_RULE1_MIN_TRAILING_SILENCE, ENDPOINT_RULE2_MIN_TRAILING_SILENCE,
    ENDPOINT_RULE3_MIN_UTTERANCE_LENGTH,
};

/// The router's fixed PCM rate (`audio_toolkit::constants::WHISPER_SAMPLE_RATE`).
const SAMPLE_RATE: usize = 16_000;

/// ORT intra-op thread pool size for the streaming recognizer. Sized for
/// Apple Silicon performance cores: 4 threads keep the live engine responsive
/// while the main batch model may be decoding concurrently on the same
/// machine. The pool is shared by every stream created from this recognizer
/// — live decode AND re-decode passes.
const SHERPA_NUM_THREADS: i32 = 4;

/// Tail padding (seconds of silence) before `input_finished()` on the final
/// flush. Without ≥0.3 s the trailing words are lost (verified empirically,
/// research doc §2.5); the C++ CLI pads 0.8 s. 0.5 s is mid-window.
const TAIL_PAD_SECONDS: f32 = 0.5;

/// Minimum audio (samples) between two emitted snapshots when only the
/// tentative text changed. Committed changes bypass the throttle. ~100 ms
/// keeps the live captions responsive without flooding the event channel.
const EMIT_MIN_INTERVAL_SAMPLES: usize = 1_600;

/// Re-decode cadence: run an authoritative full-context pass after this much
/// newly fed audio (300 ms @ 16 kHz).
const REDECODE_INTERVAL_SAMPLES: usize = 4_800;
/// Wall-clock budget for one re-decode pass; a pass slower than this skips
/// the next scheduled slot (backoff — passes never overlap, the single
/// worker thread serializes them).
const REDECODE_INTERVAL_MS: u64 = 300;
/// Rolling re-decode window cap (samples @ 16 kHz): keep at most 15 s of
/// fed audio for re-decode, dropping the oldest beyond the cap. This is the
/// revision horizon: the protocol may revise committed words whose audio
/// still sits inside the window and freezes everything older. Matches
/// ENDPOINT_RULE3_MIN_UTTERTANCE_LENGTH so a rule3-cut sentence always fits.
const SCRATCH_CAP_SAMPLES: usize = 15 * SAMPLE_RATE;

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
    /// Audio fed since stream start (16 kHz samples) — the absolute clock
    /// anchor for scratch-window re-decode timings.
    fed_samples: u64,
    /// Audio fed since the last emitted snapshot, for the emit throttle.
    samples_since_emit: usize,
    last_emitted: Option<(String, String)>,
    /// Raw samples of the ROLLING re-decode window, drop-oldest at
    /// [`SCRATCH_CAP_SAMPLES`]. NOT cleared at harvest: it keeps the last
    /// ~15 s of audio across sentence boundaries, so previously committed
    /// words stay inside the re-decode's revision horizon while they remain
    /// in the window and freeze once the front trims past them.
    scratch: Vec<f32>,
    /// Absolute sample index (16 kHz timeline) of `scratch[0]` — advances
    /// when the cap trims the oldest audio, so re-decoded token times map
    /// back onto the recording timeline exactly (samples → ms: ×1000/16000).
    scratch_start_sample: u64,
    /// Audio fed since the last re-decode pass, for the cadence.
    samples_since_redecode: usize,
    /// Set when a pass overran its budget; skips the next scheduled pass.
    skip_next_redecode: bool,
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
                num_threads: SHERPA_NUM_THREADS,
                ..Default::default()
            },
            decoding_method: Some("greedy_search".into()),
            enable_endpoint: true,
            // Telegram-protocol endpoint tuning (protocol.rs consts; the
            // C-API defaults are 2.4/1.2/20).
            rule1_min_trailing_silence: ENDPOINT_RULE1_MIN_TRAILING_SILENCE,
            rule2_min_trailing_silence: ENDPOINT_RULE2_MIN_TRAILING_SILENCE,
            rule3_min_utterance_length: ENDPOINT_RULE3_MIN_UTTERANCE_LENGTH,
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
            fed_samples: 0,
            samples_since_emit: 0,
            last_emitted: None,
            scratch: Vec::new(),
            scratch_start_sample: 0,
            samples_since_redecode: 0,
            skip_next_redecode: false,
        })
    }

    /// Feed one 16 kHz mono PCM chunk, decode the live stream, run the
    /// periodic authoritative re-decode pass, and drain the protocol. The
    /// cycle order matches [`poll`]'s documented ordering (ingest live →
    /// endpoint harvest → snapshot) with the re-decode slot between the live
    /// decode drain and the poll. Returns a snapshot when there is something
    /// new to show: any committed growth always emits; tentative-only
    /// changes emit at most once per ~100 ms of audio so the event channel
    /// stays light.
    pub fn feed(&mut self, pcm: &[f32]) -> Option<StreamSnapshot> {
        self.stream.accept_waveform(SAMPLE_RATE as i32, pcm);
        self.protocol.on_audio(pcm.len());
        self.fed_samples += pcm.len() as u64;

        // Rolling scratch window (re-decode source), drop-oldest at the
        // cap. scratch_start_sample tracks the trim so re-decoded times
        // stay absolute; the window is never cleared at harvest — it holds
        // the last ~15 s of audio, the revision horizon.
        self.scratch.extend_from_slice(pcm);
        if self.scratch.len() > SCRATCH_CAP_SAMPLES {
            let dropped = self.scratch.len() - SCRATCH_CAP_SAMPLES;
            self.scratch.drain(..dropped);
            self.scratch_start_sample += dropped as u64;
        }

        while self.recognizer.is_ready(&self.stream) {
            self.recognizer.decode(&self.stream);
        }

        // Periodic authoritative re-decode of the rolling window (M3): a
        // full-context pass replaces the tentative and may revise the
        // committed tail under the hysteresis policy. Backoff: a pass that
        // overran its budget skips the next slot (passes never overlap —
        // this single-worker thread runs them strictly sequentially).
        self.samples_since_redecode += pcm.len();
        let mut changed = false;
        if self.samples_since_redecode >= REDECODE_INTERVAL_SAMPLES {
            if self.skip_next_redecode {
                self.skip_next_redecode = false;
            } else {
                changed = self.run_redecode_pass();
            }
            self.samples_since_redecode = 0;
        }

        let mut source = SherpaSource {
            recognizer: &self.recognizer,
            stream: &self.stream,
        };
        let outcome = poll(&mut self.protocol, &mut source);
        if outcome.harvested {
            // New sentence: the rolling window is NOT cleared (the committed
            // tail must stay revisable); only the re-decode cadence resets.
            self.samples_since_redecode = 0;
            self.skip_next_redecode = false;
        }
        // A re-decode pass mutates the protocol OUTSIDE poll's live-ingest
        // path (it also retires the ingest cursor), so poll alone can miss
        // it — synthesize the snapshot in that case.
        let mut snapshot_opt = outcome.snapshot;
        if changed && snapshot_opt.is_none() {
            snapshot_opt = Some(self.protocol.snapshot());
        }
        let snapshot = snapshot_opt?;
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

    /// One authoritative re-decode pass over the rolling scratch window,
    /// on a fresh `OnlineStream` from the same recognizer (official
    /// `streaming_zipformer.rs` pattern). The pass feeds the window plus
    /// [`TAIL_PAD_SECONDS`] of silence before `input_finished()` — without
    /// ≥0.3 s of tail padding the final words are lost (spike-verified;
    /// same reason finalize pads). Never overlaps the live stream: the
    /// single worker thread runs passes strictly sequentially, and the
    /// scratch stream is dropped before any protocol mutation. Returns true
    /// when `revise_window` changed anything (outcome != [`ReviseOutcome::
    /// NoChange`]) — the snapshot synthesis must fire for out-of-band
    /// protocol mutations.
    fn run_redecode_pass(&mut self) -> bool {
        if self.scratch.is_empty() {
            return false;
        }
        let started = Instant::now();
        let scratch_stream = self.recognizer.create_stream();
        scratch_stream.accept_waveform(SAMPLE_RATE as i32, &self.scratch);
        let pad = vec![0.0f32; (SAMPLE_RATE as f32 * TAIL_PAD_SECONDS) as usize];
        scratch_stream.accept_waveform(SAMPLE_RATE as i32, &pad);
        scratch_stream.input_finished();
        while self.recognizer.is_ready(&scratch_stream) {
            self.recognizer.decode(&scratch_stream);
        }
        let segment = self
            .recognizer
            .get_result(&scratch_stream)
            .map(|result| SegmentResult {
                tokens: result.tokens,
                timestamps: result.timestamps,
            });
        drop(scratch_stream);

        let mut changed = false;
        if let Some(segment) = segment {
            // Window samples → ms: ×1000/16000 (scratch is on the 16 kHz
            // router timeline; scratch_start_sample makes it absolute).
            let window_start_ms = self.scratch_start_sample * 1000 / SAMPLE_RATE as u64;
            changed =
                self.protocol.revise_window(&segment, window_start_ms) != ReviseOutcome::NoChange;
        }
        self.skip_next_redecode = started.elapsed() >= Duration::from_millis(REDECODE_INTERVAL_MS);
        changed
    }

    /// Flush and finish the stream: pad trailing silence (without it the
    /// last words are lost — spike-verified), signal EOF, drain the decoder,
    /// and fold the open segment into the committed prefix. Returns the
    /// final snapshot and then recycles the engine IN PLACE — a fresh
    /// `OnlineStream` from the still-loaded recognizer plus zeroed protocol
    /// and bookkeeping state, so the next session starts exactly like a
    /// freshly constructed engine but skips the ~1 s model reload.
    pub fn finalize(&mut self) -> StreamSnapshot {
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
        let snapshot = self.protocol.snapshot();
        self.recycle();
        snapshot
    }

    /// Reset the engine for its next streaming session without dropping the
    /// recognizer (keep-warm): new stream, new protocol, zeroed state. The
    /// recognizer owns the model; nothing here frees it.
    fn recycle(&mut self) {
        self.stream = self.recognizer.create_stream();
        self.protocol = StreamProtocol::new();
        self.fed_samples = 0;
        self.samples_since_emit = 0;
        self.last_emitted = None;
        self.scratch = Vec::new();
        self.scratch_start_sample = 0;
        self.samples_since_redecode = 0;
        self.skip_next_redecode = false;
    }
}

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
//! M3 re-decode pass (implemented in [`SherpaEngine::feed`] +
//! `sherpa::redecode`): every 300 ms of fed audio the ROLLING ≤15 s scratch
//! window (drop-oldest, spanning sentence boundaries) is snapshotted and
//! re-decoded OFF the feed path on a fresh stream with a 1.5 s tail pad
//! ([`PASS_TAIL_PAD_SECONDS`]) so each pass decodes THROUGH the live edge.
//! The reading is applied at a later feed under the gates of
//! `redecode::pass_decision` and fed to `protocol::revise_window` as a
//! REVISER ONLY: the live stream owns the open segment (display cadence =
//! model chunk cadence), while a pass may rewrite committed words INSIDE
//! the window (the revision horizon — the last ~15 s of fed audio, frozen
//! beyond) under the hysteresis policy (see `sherpa::revise`).
//!
//! Pass-serialization invariant: ONE session-lifetime pass thread processes
//! jobs strictly sequentially, and the engine launches at most one pass per
//! instant (`pass_in_flight`) — passes never overlap each other or the live
//! decode. `StreamProtocol` is only mutated on the feed caller's thread. A
//! completed pass applies only when it is the in-flight seq, its window is
//! still fresh (`PASS_STALENESS_TOLERANCE_MS`), and no harvest happened
//! since launch — everything else drops by design (stale application would
//! delete live words).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use log::debug;
use sherpa_onnx::{
    OnlineModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig,
};

use super::protocol::{
    poll, ReviseOutcome, SegmentResult, SegmentSource, StreamProtocol, StreamSnapshot, WordTiming,
    ENDPOINT_RULE1_MIN_TRAILING_SILENCE, ENDPOINT_RULE2_MIN_TRAILING_SILENCE,
    ENDPOINT_RULE3_MIN_UTTERANCE_LENGTH,
};

use super::redecode::{pass_decision, PassDecision, PassJob, PassResult, RedecodeRunner};

/// The router's fixed PCM rate (`audio_toolkit::constants::WHISPER_SAMPLE_RATE`).
pub(crate) const SAMPLE_RATE: usize = 16_000;

/// ORT intra-op thread pool size for the streaming recognizer. Sized for
/// Apple Silicon performance cores: 4 threads keep the live engine responsive
/// while the main batch model may be decoding concurrently on the same
/// machine. The pool is shared by every stream created from this recognizer
/// — live decode AND re-decode passes.
const SHERPA_NUM_THREADS: i32 = 4;

/// Tail padding (seconds of silence) before `input_finished()` on the final
/// flush. Without ≥0.3 s the trailing words are lost (verified empirically,
/// research doc §2.5); the C++ CLI pads 0.8 s. 0.5 s is mid-window.
pub(crate) const TAIL_PAD_SECONDS: f32 = 0.5;

/// Tail padding (seconds of silence) appended to every re-decode pass's
/// window before `input_finished()` — the finalize pad
/// ([`TAIL_PAD_SECONDS`]) is separate and stays 0.5 s. A pass can only
/// decode through the live edge while one more encoder chunk still fits
/// past the last full decode block: the transducer fires a decode while
/// `frames_ready > last_block_start + ChunkSize`, and at the worst
/// mod-128 block alignment that requires the pad to exceed the full
/// encoder chunk (Kroko T = 141 frames ≈ 1410 ms @ 10 ms/frame) plus the
/// feature-window margin. The old 0.5 s pad satisfied that for only ~29%
/// of alignments, so most pass readings still ended at the live decoder's
/// last chunk — display cadence stayed quantized to the encoder's
/// 1.28 s steps (display only advanced when the LIVE decode fired).
/// 1.5 s covers every alignment, so the ~300 ms pass cadence drives
/// display cadence instead.
pub(crate) const PASS_TAIL_PAD_SECONDS: f32 = 1.5;

/// Minimum audio (samples) between two emitted snapshots when only the
/// tentative text changed. Committed changes bypass the throttle. ~100 ms
/// keeps the live captions responsive without flooding the event channel.
const EMIT_MIN_INTERVAL_SAMPLES: usize = 1_600;
/// Wall-clock floor between tentative-only emits, ON TOP of the
/// sample-space floor above (both must pass; committed changes bypass
/// both). Off-thread re-decode passes land whenever their decode finishes —
/// without a wall-clock term, a burst of completed passes could emit
/// repeatedly for the same fed audio.
const EMIT_MIN_WALL_INTERVAL_MS: u64 = 80;

/// Re-decode cadence: run an authoritative full-context pass after this much
/// newly fed audio (300 ms @ 16 kHz).
const REDECODE_INTERVAL_SAMPLES: usize = 4_800;
/// Wall-clock budget for one re-decode pass; a pass slower than this skips
/// the next scheduled slot (backoff — passes never overlap, the single
/// worker thread serializes them).
pub(crate) const REDECODE_INTERVAL_MS: u64 = 300;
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

/// Resolve one model-bundle file inside `model_dir`: the canonical name
/// first, else a UNIQUE `<stem>*<ext>` prefix match in the directory.
///
/// The fallback exists because HF repos may ship long epoch-named files
/// (e.g. `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` has
/// `encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx`, no canonical
/// `encoder.onnx`), while `ModelManager::get_model_path` hands the engine
/// the HF-cache DIRECTORY holding whatever files that repo declares. Only
/// `.onnx` files get the fallback — `tokens.txt` is exact in every
/// supported repo, and a prefix match on it could grab a tokenizer
/// variant. A match must be unique: 0 or ≥2 candidates is a load error,
/// never a guess (the wrong encoder variant would silently mis-decode).
fn resolve_model_file(model_dir: &Path, canonical: &str) -> Result<PathBuf> {
    let missing = || {
        anyhow!(
            "sherpa model bundle missing {} at {}",
            canonical,
            model_dir.display()
        )
    };
    let canonical_path = model_dir.join(canonical);
    if canonical_path.is_file() {
        return Ok(canonical_path);
    }
    let Some(ext) = canonical.rsplit_once('.').map(|(_, ext)| ext) else {
        return Err(missing());
    };
    if ext != "onnx" {
        // No fallback for non-model files (tokens.txt et al).
        return Err(missing());
    }
    let stem = &canonical[..canonical.len() - ext.len() - 1];
    let mut matches: Vec<PathBuf> = Vec::new();
    let entries = model_dir.read_dir().map_err(|_| missing())?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(stem) && name.ends_with(ext) {
            matches.push(entry.path());
        }
    }
    match matches.as_slice() {
        [path] => Ok(path.clone()),
        _ => Err(anyhow!(
            "sherpa model bundle missing {} (no unique {}*.{} match, \
             found {} candidates) at {}",
            canonical,
            stem,
            ext,
            matches.len(),
            model_dir.display()
        )),
    }
}

/// Borrowed decoder view implementing [`SegmentSource`], so the shared
/// [`poll`] ordering runs against the real recognizer.
struct SherpaSource<'a> {
    recognizer: &'a OnlineRecognizer,
    stream: &'a OnlineStream,
}

/// Identity fragment for the per-pass instrumentation (grep tag
/// [PASS-DIAG]): the last two word texts — open-segment tail first, topped
/// up from the committed tail when the open segment is short — joined and
/// truncated to ~40 chars, so log lines stay scannable while still
/// exposing whether consecutive passes produced the same words.
fn pass_tail_text(committed: &[WordTiming], open: &[WordTiming]) -> String {
    let mut tail: Vec<&str> = open.iter().rev().take(2).map(|w| w.text.as_str()).collect();
    if tail.len() < 2 {
        tail.extend(
            committed
                .iter()
                .rev()
                .take(2 - tail.len())
                .map(|w| w.text.as_str()),
        );
    }
    tail.reverse();
    let joined = tail.join(" ");
    match joined.char_indices().nth(40) {
        Some((byte, _)) => joined[..byte].to_string(),
        None => joined,
    }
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
    recognizer: Arc<OnlineRecognizer>,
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
    /// Off-thread re-decode runner (pass thread + channels); see
    /// [`RedecodeRunner`] / `sherpa::redecode`.
    redecode: RedecodeRunner,
    /// Monotonic launch counter for re-decode passes; NEVER reset across
    /// recycles — late results from a pre-recycle pass must fail the seq
    /// gate against the next session's launches.
    pass_seq: u64,
    /// Seq of the single pass currently decoding off-thread; `None` frees
    /// the launch slot. One pass in flight at a time.
    pass_in_flight: Option<u64>,
    /// Last seq whose reading was applied to the protocol — the defensive
    /// monotonic floor for [`pass_decision`].
    last_applied_seq: u64,
    /// An endpoint harvest happened since the in-flight pass launched: its
    /// window no longer aligns with the rebased segment clock, so its
    /// reading is dropped at completion (harvest gate).
    harvested_since_launch: bool,
    /// Wall-clock anchor for the tentative-only emit throttle.
    last_emit_instant: Option<Instant>,
}

impl SherpaEngine {
    /// Build a recognizer from a bundle directory holding `encoder.onnx`,
    /// `decoder.onnx`, `joiner.onnx`, and `tokens.txt` — canonical names
    /// first, else a unique `<stem>*.onnx` prefix match
    /// ([`resolve_model_file`]; HF repos with long epoch-named files). This
    /// is the layout `ModelManager` downloads for bundle models. Greedy
    /// decoding with endpoint rules at the C-API defaults (2.4/1.2/20 s —
    /// Rust-side 0.0 values are substituted via `SHERPA_ONNX_OR`, verified
    /// safe).
    pub fn new(model_dir: &Path) -> Result<Self> {
        let encoder = resolve_model_file(model_dir, ENCODER_FILE)?;
        let decoder = resolve_model_file(model_dir, DECODER_FILE)?;
        let joiner = resolve_model_file(model_dir, JOINER_FILE)?;
        let tokens = resolve_model_file(model_dir, TOKENS_FILE)?;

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
        let recognizer = Arc::new(OnlineRecognizer::create(&config).ok_or_else(|| {
            anyhow!(
                "sherpa recognizer failed to load from {}",
                model_dir.display()
            )
        })?);
        let stream = recognizer.create_stream();
        let redecode = RedecodeRunner::spawn(Arc::clone(&recognizer));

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
            redecode,
            pass_seq: 0,
            pass_in_flight: None,
            last_applied_seq: 0,
            harvested_since_launch: false,
            last_emit_instant: None,
        })
    }

    /// Feed one 16 kHz mono PCM chunk, decode the live stream, schedule the
    /// periodic authoritative re-decode pass, and drain the protocol. Cycle
    /// order: harvest completed off-thread passes → ingest live → endpoint
    /// harvest → snapshot, with the pass LAUNCH slot between the live decode
    /// drain and the poll. Returns a snapshot when there is something new to
    /// show: any committed growth always emits; tentative-only changes emit
    /// at most once per ~100 ms of audio AND ~80 ms of wall clock so the
    /// event channel stays light.
    pub fn feed(&mut self, pcm: &[f32]) -> Option<StreamSnapshot> {
        // Completed off-thread passes apply BEFORE this chunk's live decode
        // (redecode gates): revision and fresh live tokens land ordered.
        let mut changed = self.poll_pass_results();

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

        // Periodic authoritative re-decode of the rolling window (M3), now
        // OFF the feed path: a window snapshot (~60 KB memcpy) is handed to
        // the pass thread and its reading is applied at a later feed. One
        // pass in flight at a time: a slot due while one runs resets the
        // cadence and waits for its result. Pass-thread gone → sync
        // fallback.
        self.samples_since_redecode += pcm.len();
        if self.samples_since_redecode >= REDECODE_INTERVAL_SAMPLES {
            if self.pass_in_flight.is_none() && !self.scratch.is_empty() {
                self.pass_seq += 1;
                let job = PassJob {
                    seq: self.pass_seq,
                    window: self.scratch.clone(),
                    window_start_sample: self.scratch_start_sample,
                };
                if self.redecode.launch(job) {
                    self.pass_in_flight = Some(self.pass_seq);
                    self.harvested_since_launch = false;
                } else {
                    // Pass thread unavailable (spawn refused at engine
                    // construction): degrade to the synchronous pass so
                    // re-decodes still happen.
                    changed = self.run_redecode_pass();
                }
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
            if self.pass_in_flight.is_some() {
                // The harvest rebased the segment clock the in-flight
                // pass's window was aligned against — drop its reading at
                // completion (harvest gate).
                self.harvested_since_launch = true;
            }
        }
        // A re-decode pass mutates the protocol OUTSIDE poll's live-ingest
        // path (a committed revision never fires ingest/harvest), so poll
        // alone can miss it — synthesize the snapshot in that case.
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
        // Tentative-only emissions need audio-space AND wall-clock room;
        // committed changes bypass both throttles.
        let sample_throttled = self.samples_since_emit < EMIT_MIN_INTERVAL_SAMPLES;
        let wall_throttled = self
            .last_emit_instant
            .is_some_and(|t| t.elapsed() < Duration::from_millis(EMIT_MIN_WALL_INTERVAL_MS));
        if !committed_changed && (!tentative_changed || sample_throttled || wall_throttled) {
            return None;
        }
        self.samples_since_emit = 0;
        self.last_emit_instant = Some(Instant::now());
        self.last_emitted = Some((snapshot.committed.clone(), snapshot.tentative.clone()));
        Some(snapshot)
    }

    /// Poll for completed off-thread passes and apply/drop their readings
    /// per [`pass_decision`]'s gates (feed caller's thread only — the pass
    /// thread never touches [`StreamProtocol`]). Returns true when any
    /// applied reading changed the protocol (snapshot synthesis must fire).
    fn poll_pass_results(&mut self) -> bool {
        let mut changed = false;
        while let Some(result) = self.redecode.try_recv_result() {
            let window_end_sample = result.window_start_sample + result.window_len as u64;
            let decision = pass_decision(
                result.seq,
                self.pass_in_flight,
                self.last_applied_seq,
                window_end_sample,
                self.fed_samples,
                self.harvested_since_launch,
            );
            match decision {
                PassDecision::Apply => {
                    debug!(
                        "sherpa re-decode pass {} applied: {} ms (window {} samples) t=+{}ms",
                        result.seq,
                        result.decode_ms,
                        result.window_len,
                        crate::logging::mono_ms()
                    );
                    changed |= self.apply_pass_result(&result);
                    self.pass_in_flight = None;
                    self.last_applied_seq = result.seq;
                }
                PassDecision::Drop(reason) => {
                    debug!(
                        "sherpa re-decode pass {} dropped: {} t=+{}ms",
                        result.seq,
                        reason,
                        crate::logging::mono_ms()
                    );
                    // Free the launch slot when the dropped result WAS the
                    // in-flight one, so future passes can still start.
                    if Some(result.seq) == self.pass_in_flight {
                        self.pass_in_flight = None;
                    }
                }
            }
        }
        changed
    }

    /// Apply one completed pass's reading: `revise_window`, mirroring the
    /// synchronous pass's tail. Returns true when the protocol changed.
    fn apply_pass_result(&mut self, result: &PassResult) -> bool {
        let Some(segment) = result.segment.as_ref() else {
            return false;
        };
        // Window samples → ms: ×1000/16000 (window_start_sample is absolute).
        let window_start_ms = result.window_start_sample * 1000 / SAMPLE_RATE as u64;
        let outcome = self.protocol.revise_window(segment, window_start_ms);
        let changed = outcome != ReviseOutcome::NoChange;
        // Caption-cadence instrumentation (debug only, no control flow):
        // WHAT the pass produced and WHETHER it differs from the last
        // emitted text — correlates with the [D4-TRACE] emit lines in
        // `managers/transcription.rs` to locate the stage swallowing pass
        // growth. Grep tag: [PASS-DIAG].
        let snapshot = self.protocol.snapshot();
        let committed_count = snapshot.committed_words.len();
        let open_count = snapshot.tentative_words.len();
        let tail = pass_tail_text(&snapshot.committed_words, &snapshot.tentative_words);
        debug!(
            "sherpa pass applied: seq={} words={} tail={:?} committed={} open={} changed={} outcome={:?} t=+{}ms",
            result.seq,
            committed_count + open_count,
            tail,
            committed_count,
            open_count,
            changed,
            outcome,
            crate::logging::mono_ms()
        );
        // The pre-fix stall signal (kept as a post-fix regression alarm):
        // the pass changed the protocol but the synthesized snapshot equals
        // what was already emitted. With live-primary passes a NoChange
        // pass never reaches this line (changed=false); any sustained run
        // of these after the fix points at live-ingest suppression or emit
        // gating.
        if changed
            && matches!(
                &self.last_emitted,
                Some((last_committed, last_tentative)) if
                    *last_committed == snapshot.committed && *last_tentative == snapshot.tentative
            )
        {
            debug!(
                "sherpa pass produced identical snapshot (no emit) seq={} tail={:?} t=+{}ms",
                result.seq,
                tail,
                crate::logging::mono_ms()
            );
        }
        changed
    }

    /// One authoritative re-decode pass over the rolling scratch window,
    /// on a fresh `OnlineStream` from the same recognizer (official
    /// `streaming_zipformer.rs` pattern). SYNCHRONOUS FALLBACK ONLY: the
    /// normal path hands this work to the off-thread pass runner
    /// (`redecode::RedecodeRunner`) and applies its result at a later
    /// feed; this in-feed variant remains for the case where the pass
    /// thread is unavailable (spawn refused) so re-decodes still happen.
    /// The pass feeds the window plus [`PASS_TAIL_PAD_SECONDS`] of silence
    /// before `input_finished()` so the decode reaches the live edge (see
    /// the constant's doc — a pad shorter than the encoder chunk T leaves
    /// the trailing words to the encoder's 1.28 s chunk boundaries).
    /// It runs inline on the feed caller's thread, so it can never overlap
    /// a pass or the live decode. Returns true when `revise_window`
    /// changed anything (outcome != [`ReviseOutcome::NoChange`]) — the
    /// snapshot synthesis must fire for out-of-band protocol mutations.
    fn run_redecode_pass(&mut self) -> bool {
        if self.scratch.is_empty() {
            return false;
        }
        let scratch_stream = self.recognizer.create_stream();
        scratch_stream.accept_waveform(SAMPLE_RATE as i32, &self.scratch);
        let pad = vec![0.0f32; (SAMPLE_RATE as f32 * PASS_TAIL_PAD_SECONDS) as usize];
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
        // Deliberately NO overrun backoff here: this fallback only runs
        // when the pass thread died, where skipping the next slot would
        // just further starve an already-degraded session.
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
    /// recognizer owns the model; nothing here frees it. Pass bookkeeping
    /// is partially cleared: the launch slot and harvest flag reset (any
    /// late pre-recycle pass result fails the seq gate), while `pass_seq`
    /// and `last_applied_seq` stay monotonic across sessions.
    fn recycle(&mut self) {
        self.stream = self.recognizer.create_stream();
        self.protocol = StreamProtocol::new();
        self.fed_samples = 0;
        self.samples_since_emit = 0;
        self.last_emitted = None;
        self.scratch = Vec::new();
        self.scratch_start_sample = 0;
        self.samples_since_redecode = 0;
        self.pass_in_flight = None;
        self.harvested_since_launch = false;
        self.last_emit_instant = None;
    }
}

// Resolver tests are in a separate file to keep this module lean (repo
// precedent: `include!`-style test modules). Pure path logic — no ONNX.
#[cfg(test)]
mod tests {
    include!("engine_resolve_tests.rs");
}

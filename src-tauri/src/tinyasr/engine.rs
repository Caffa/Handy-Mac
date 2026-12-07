//! tinyasr model loading (gz model packs) plus the pure display state machine
//! mapping tinyasr's event stream onto the shared [`StreamSnapshot`].

use std::io::Read;
use std::path::Path;

use log::debug;

use crate::sherpa::protocol::{StreamSnapshot, WordTiming};

/// tinyasr's internal thread-pool size (`tinyasr::Models::set_threads`).
/// Sherpa's ORT pool runs 4 threads (`SHERPA_NUM_THREADS`) for one streaming
/// recognizer; tinyasr splits fewer, chunkier steps, so start conservatively
/// at 2 and measure on Handy's tagged data (EXPERIMENTS.md flow) before
/// changing this.
pub(crate) const TINYASR_NUM_THREADS: usize = 2;

/// Loaded tinyasr models (ASR pack + Silero VAD), wrapped so the transcription
/// manager can hold them in its slot alongside the sherpa engine. `tinyasr`
/// takes the models as UNCOMPRESSED bytes; Handy downloads `.tzf.gz` bundles,
/// so the load path gunzips into memory.
pub struct TinyasrModels {
    models: tinyasr::Models,
}

impl TinyasrModels {
    /// Load the ASR pack (`.tzf.gz`) and Silero VAD (`.onnx.gz`): read both
    /// files, gunzip in memory, hand raw bytes to tinyasr, then size its
    /// thread pool. Never stores the decoded buffers — tinyasr parses them
    /// into its own compact structures.
    pub fn load(asr_gz: &Path, vad_gz: &Path) -> anyhow::Result<Self> {
        let asr = read_gz(asr_gz)?;
        let vad = read_gz(vad_gz)?;
        let mut models = tinyasr::Models::load(tinyasr::Files {
            asr: &asr,
            vad: &vad,
        })
        .map_err(|error| {
            anyhow::anyhow!(
                "Failed to load tinyasr models (asr {}, vad {}): {}",
                asr_gz.display(),
                vad_gz.display(),
                error
            )
        })?;
        models.set_threads(TINYASR_NUM_THREADS);
        Ok(Self { models })
    }

    /// Streaming chunk of the recognizer, in ms (worker-profiler passthrough).
    pub fn chunk_ms(&self) -> u32 {
        self.models.chunk_ms()
    }

    /// Borrow the underlying tinyasr models for building a worker-local
    /// `Session`. `tinyasr::Session<'m>` borrows `&'m Models`, so the session
    /// lives only inside the stream worker and is NEVER stored in the
    /// manager slot — the slot holds these `TinyasrModels` instead. Public
    /// so the `tinyasr_spike` integration test can drive the raw API too.
    pub fn models(&self) -> &tinyasr::Models {
        &self.models
    }
}

/// Read a `.gz` file and unpack it to the raw bytes tinyasr expects.
fn read_gz(path: &Path) -> anyhow::Result<Vec<u8>> {
    let raw = std::fs::read(path)
        .map_err(|error| anyhow::anyhow!("Failed to read {}: {}", path.display(), error))?;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(&raw[..])
        .read_to_end(&mut out)
        .map_err(|error| anyhow::anyhow!("Failed to gunzip {}: {}", path.display(), error))?;
    Ok(out)
}

/// Pure display state machine over tinyasr's [`tinyasr::Event`] stream.
///
/// tinyasr never resets its word timeline (no `recognizer.reset` like
/// sherpa), so times flow straight through; the only bookkeeping is which
/// words are committed vs still tentative. The transcription manager holds
/// one tracker per recorded stream and reuses the MODELS across streams,
/// so fresh tracker = fresh state — nothing carries over.
#[derive(Debug, Default)]
pub struct TinyasrTracker {
    committed_words: Vec<tinyasr::Word>,
    committed_text: String,
    tentative: Vec<tinyasr::Word>,
    /// Last (committed, tentative) display pair the stream helper emitted —
    /// the change-gate state (twin of `SherpaStreamEngine::last_emitted`).
    /// Fresh per session (`new()`), and the finalize fold never passes
    /// through the gate, so it cannot skew the comparison.
    last_emitted: Option<(String, String)>,
}

impl TinyasrTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one batch of tinyasr events in, then return the display snapshot
    /// the preview pipeline consumes (same shape the sherpa worker emits).
    pub fn on_events(&mut self, events: impl Iterator<Item = tinyasr::Event>) -> StreamSnapshot {
        for event in events {
            match event {
                tinyasr::Event::Commit(words) => {
                    for word in words {
                        if !self.committed_text.is_empty() && !word.join {
                            self.committed_text.push(' ');
                        }
                        self.committed_text.push_str(&word.text);
                        self.committed_words.push(word);
                    }
                    // Frozen words displace anything still tentative.
                    self.tentative.clear();
                }
                tinyasr::Event::Partial { open, tail } => {
                    // The open-sentence hypothesis REPLACES the previous
                    // tentative display wholesale (newest re-decode wins;
                    // `tail` is the streaming pass's freshest extension).
                    self.tentative = open;
                    self.tentative.extend(tail);
                }
                tinyasr::Event::Replace(words) => {
                    // Only possible when a tinypar paragraph model is bound
                    // (`Session::finish` re-formats the committed words).
                    // There is no tinypar in this experiment; map it
                    // defensively anyway so a surprise can't desync.
                    debug!(
                        "tinyasr: Replace event rewrite{} words (unreachable without tinypar)",
                        words.len()
                    );
                    self.committed_text = join_word_text(&words);
                    self.committed_words = words;
                }
                tinyasr::Event::Language(code) => {
                    debug!("tinyasr: language switch to '{}'", code);
                }
                tinyasr::Event::Eou { at, p } => {
                    debug!("tinyasr: end-of-turn at {:.2}s (p={:.2})", at, p);
                }
            }
        }
        self.snapshot()
    }

    /// Sherpa's change gate (see `SherpaStreamEngine::feed`'s `last_emitted`
    /// check): a snapshot whose committed+tentative pair is identical to the
    /// last recorded emission carries nothing new to display, so the stream
    /// helper must skip its `emit_stream_text` call. Returns the snapshot
    /// when it is new — recording it as the last emission — or `None` when
    /// it is an identical repeat. Unlike sherpa there is no sample/wall-clock
    /// throttle pair here: tinyasr pushes are whole decode steps, so
    /// per-feed gating needs no pacing.
    pub fn snapshot_if_changed(&mut self, snapshot: StreamSnapshot) -> Option<StreamSnapshot> {
        let (committed_changed, tentative_changed) = match &self.last_emitted {
            Some((committed, tentative)) => (
                &snapshot.committed != committed,
                &snapshot.tentative != tentative,
            ),
            None => (true, true),
        };
        if !committed_changed && !tentative_changed {
            return None;
        }
        self.last_emitted = Some((snapshot.committed.clone(), snapshot.tentative.clone()));
        Some(snapshot)
    }

    /// The frozen prefix, for the finalize path (`finish`'s Commit events
    /// have been folded in by then; `finish` fires its re-decode after).
    pub fn committed_text(&self) -> &str {
        &self.committed_text
    }

    /// Snapshot in the shared protocol shape: committed tier (frozen words,
    /// definite ends) plus tentative tier (`end_ms: None` on the still-open
    /// last word only — sherpa's "last open word keeps None" rule).
    fn snapshot(&self) -> StreamSnapshot {
        let committed_words = self
            .committed_words
            .iter()
            .map(|word| word_timing(word, Some((word.end * 1000.0) as u64)))
            .collect();
        let mut tentative_words: Vec<WordTiming> = self
            .tentative
            .iter()
            .map(|word| word_timing(word, Some((word.end * 1000.0) as u64)))
            .collect();
        if let Some(last) = tentative_words.last_mut() {
            last.end_ms = None;
        }
        StreamSnapshot {
            committed: self.committed_text.clone(),
            tentative: join_word_text(&self.tentative),
            committed_words,
            tentative_words,
        }
    }
}

/// Space before each word unless `join` says it glues to the previous one,
/// within one tier's text (committed and tentative are displayed
/// adjacently).
fn join_word_text(words: &[tinyasr::Word]) -> String {
    let mut text = String::new();
    for word in words {
        if !text.is_empty() && !word.join {
            text.push(' ');
        }
        text.push_str(&word.text);
    }
    text
}

/// Seconds (tinyasr) → milliseconds (Handy's display timeline).
fn word_timing(word: &tinyasr::Word, end_ms: Option<u64>) -> WordTiming {
    WordTiming {
        text: word.text.clone(),
        start_ms: (word.start * 1000.0) as u64,
        end_ms,
    }
}

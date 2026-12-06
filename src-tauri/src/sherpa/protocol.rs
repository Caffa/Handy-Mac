//! Pure committed/tentative state machine for the sherpa streaming engine.
//!
//! No ONNX, no threads, no I/O: the decoder-facing surface is the
//! [`SegmentSource`] trait, so the endpoint-harvest-reset bookkeeping is
//! unit-testable with scripted doubles (see the `tests` module). The ONNX
//! implementation lives in [`crate::sherpa::engine`].
//!
//! Clock model (spike-verified, `tests/sherpa_spike.rs`): after
//! `recognizer.reset(&stream)` the segment-local timestamps restart, so
//! absolute word times come from an app-side sample clock. Every harvest
//! rebases the open segment's offset onto the audio timeline
//! (samples fed − encoder chunk latency, clamped so time never runs
//! backwards), and token times within the segment are
//! `offset + timestamps[i] * 1000`.
//!
//! Token → word grouping (verified against the Kroko `tokens.txt`): a token
//! starting with `▁` (sentencepiece) or a literal space starts a new word;
//! every other token (bare continuations like `s`, punctuation like `.`)
//! appends to the current word. A standalone `▁`/space marker carries no
//! word itself but records a pending start: the bare pieces that follow
//! belong to a NEW word starting there (the Kroko vocab lacks word-initial
//! pieces for many words, so "a jewelry" tiles as `▁a` + `▁` + bare
//! pieces — the revision pass applies the same rule, see
//! `revise::parse_candidates`). Word `end_ms` is the next word's start; the
//! last open word keeps `None`.

// Window-scoped revision machinery for the re-decode pass (committed-word
// revision with hysteresis, replacing `replace_tentative`). Child module so
// it can access the protocol's private fields; see `revise_window`.
#[path = "revise.rs"]
pub(crate) mod revise;

// The revision surface is part of the protocol's public API surface.
pub use revise::{ReviseOutcome, REVISION_LIVE_EDGE_GUARD_MS, REVISION_STABLE_PASSES};

/// One timed word in a streaming snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordTiming {
    pub text: String,
    /// Absolute milliseconds on the recording timeline.
    pub start_ms: u64,
    /// Next word's start; `None` for the still-open last word.
    pub end_ms: Option<u64>,
}

/// A display snapshot of the streaming state: the committed prefix (frozen
/// beyond the re-decode window, revisable within it) plus the volatile open
/// segment, with word timings for each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StreamSnapshot {
    pub committed: String,
    pub tentative: String,
    pub committed_words: Vec<WordTiming>,
    pub tentative_words: Vec<WordTiming>,
}

/// One decoder reading of the open segment. In production this mirrors
/// `sherpa_onnx::RecognizerResult` (minus the fields the protocol ignores);
/// tests script it directly.
#[derive(Clone, Debug, Default)]
pub struct SegmentResult {
    /// BPE pieces of the open segment's cumulative hypothesis, in order.
    /// `<unk>` is expected to be absent (sherpa's symbol-table decode skips
    /// it).
    pub tokens: Vec<String>,
    /// Per-token offsets within the segment, in SECONDS. Parallel to
    /// `tokens`; `None` (or a length mismatch) disables word timings for
    /// this reading.
    pub timestamps: Option<Vec<f32>>,
}

/// The decoder-facing surface the protocol drives. Implemented by the ONNX
/// recognizer/stream pair in the engine and by scripted mocks in tests.
pub trait SegmentSource {
    /// Cumulative hypothesis of the open segment (empty → nothing decoded
    /// yet).
    fn segment(&self) -> Option<SegmentResult>;
    /// Whether an endpoint rule fired for the open segment.
    fn is_endpoint(&self) -> bool;
    /// Harvest-then-reset: clears the hypothesis (the caller has already
    /// harvested), restarts the segment clock, and carries trailing context.
    fn reset(&mut self);
}

/// Endpoint rule tuning (seconds) for the Telegram-style committed/tentative
/// protocol — the deliberately set knobs on [`crate::sherpa::engine`]'s
/// recognizer config. Documented tunable: rule2 tightened from the C default
/// 1.2 s so sentences commit a touch sooner after speech; rule3 shortened
/// from 20 s so an utterance cuts before the 15 s re-decode scratch cap
/// matters; rule1 stays at its default.
pub const ENDPOINT_RULE1_MIN_TRAILING_SILENCE: f32 = 2.4;
pub const ENDPOINT_RULE2_MIN_TRAILING_SILENCE: f32 = 1.0;
pub const ENDPOINT_RULE3_MIN_UTTERANCE_LENGTH: f32 = 15.0;

/// Encoder chunk latency (ms) subtracted from the fed-sample clock when
/// rebasing a segment at harvest. Streaming zipformer2 chunk-16 variants
/// commit a frame after ~0.64 s of right context, so a segment's ts=0 lands
/// roughly that far before the audio that triggered the endpoint reached us.
/// Approximate by design; the clamp below keeps monotonicity even if the
/// approximation undershoots.
const CHUNK_LATENCY_MS: u64 = 640;

/// Committed/tentative bookkeeping for one streaming session.
///
/// Owns no decoder state: the engine calls [`StreamProtocol::on_audio`] per
/// feed, [`StreamProtocol::ingest`] after each decode drain,
/// [`StreamProtocol::harvest`] when the source reports an endpoint, and reads
/// display state via [`StreamProtocol::snapshot`].
#[derive(Debug, Default)]
pub struct StreamProtocol {
    committed_words: Vec<WordTiming>,
    /// Words of the open (un-harvested) segment. Owned by the LIVE stream
    /// (`ingest` folds new tokens as the decoder emits them) — revise
    /// passes never read or write it (live-stream-primary display; see
    /// `revise`).
    open_words: Vec<WordTiming>,
    /// Absolute-ms offset of the open segment on the audio timeline.
    segment_offset_ms: u64,
    /// Audio fed so far, in 16 kHz samples (the router's fixed rate).
    fed_samples: u64,
    /// Tokens of the open segment already folded into `open_words`.
    /// `get_result` returns the cumulative hypothesis, so re-reading without
    /// this cursor would duplicate words.
    tokens_consumed: usize,
    /// Start (ms) of the most recent word known — the monotonicity floor.
    last_word_ms: u64,
    /// Start recorded at a standalone `▁`/space marker; the bare pieces
    /// that follow belong to a NEW word starting there (Kroko vocab lacks
    /// word-initial pieces for many words, so "a jewelry" tiles as `▁a` +
    /// standalone `▁` (marker, token id 13) + bare pieces). Cleared on
    /// materialization, on a word-initial piece, and at harvest.
    pending_word_start_ms: Option<u64>,
    /// The previous re-decode pass's proposal, for the revision hysteresis:
    /// a committed rewrite applies only when two consecutive passes propose
    /// the same COMMITTED region. Cleared on apply and at harvest (see
    /// `revise`).
    pending_candidates: Option<revise::PendingProposal>,
}

impl StreamProtocol {
    pub fn new() -> Self {
        Self::default()
    }

    /// Account for a fed PCM chunk (16 kHz mono samples).
    pub fn on_audio(&mut self, samples: usize) {
        self.fed_samples += samples as u64;
    }

    /// Fold any not-yet-seen tokens of the open segment into `open_words`.
    /// Returns true when new words appeared.
    pub fn ingest(&mut self, segment: Option<&SegmentResult>) -> bool {
        let Some(segment) = segment else {
            return false;
        };
        let Some(timestamps) = &segment.timestamps else {
            // No timings this reading: nothing safe to fold (words without
            // times would corrupt the timing invariants).
            return false;
        };
        if segment.tokens.len() > timestamps.len() {
            // Parallel-array invariant violated; skip this reading.
            return false;
        }

        let mut changed = false;
        for (token, ts) in segment
            .tokens
            .iter()
            .zip(timestamps.iter())
            .skip(self.tokens_consumed)
        {
            let word_start_ms = self.word_start_ms(*ts);
            match token.strip_prefix('▁').or_else(|| token.strip_prefix(' ')) {
                // Word-initial piece: it supersedes any pending standalone
                // marker, closes the previous open word (its end is this
                // word's start), and starts a new one.
                Some(rest) if !rest.is_empty() => {
                    self.pending_word_start_ms = None;
                    self.close_open_word(word_start_ms);
                    self.open_words.push(WordTiming {
                        text: rest.to_string(),
                        start_ms: word_start_ms,
                        end_ms: None,
                    });
                    self.last_word_ms = self.last_word_ms.max(word_start_ms);
                    changed = true;
                }
                Some(_) => {
                    // A standalone `▁`/space marker carries no word itself,
                    // but the bare pieces that follow belong to a NEW word
                    // starting here (the Kroko vocab lacks word-initial
                    // pieces for many words). `get_or_insert` keeps the
                    // EARLIEST marker on a double marker.
                    self.pending_word_start_ms.get_or_insert(word_start_ms);
                }
                None => {
                    // Continuation piece (bare letters, punctuation):
                    // materialize the pending marker's word, append to the
                    // current word, or start one if this is the stream's
                    // very first token.
                    if let Some(start) = self.pending_word_start_ms.take() {
                        // A standalone marker preceded: this piece opens a
                        // NEW word at the marker's start, not a continuation
                        // of the previous one.
                        self.close_open_word(start);
                        self.open_words.push(WordTiming {
                            text: token.clone(),
                            start_ms: start,
                            end_ms: None,
                        });
                        self.last_word_ms = self.last_word_ms.max(start);
                        changed = true;
                    } else if let Some(word) = self.open_words.last_mut() {
                        word.text.push_str(token);
                        self.last_word_ms = self.last_word_ms.max(word_start_ms);
                        changed = true;
                    } else {
                        self.open_words.push(WordTiming {
                            text: token.clone(),
                            start_ms: word_start_ms,
                            end_ms: None,
                        });
                        self.last_word_ms = self.last_word_ms.max(word_start_ms);
                        changed = true;
                    }
                }
            }
            self.tokens_consumed += 1;
        }
        changed
    }

    /// Absolute-ms start for a segment-relative token offset (seconds).
    fn word_start_ms(&self, ts_seconds: f32) -> u64 {
        let within = (ts_seconds * 1000.0).round().max(0.0) as u64;
        self.segment_offset_ms.saturating_add(within)
    }

    /// Give the still-open word an end time (the next word's start). Falls
    /// back to the last committed word so a word harvested at an endpoint
    /// gets closed by the next segment's first word.
    fn close_open_word(&mut self, end_ms: u64) {
        if let Some(last) = self.open_words.last_mut() {
            if last.end_ms.is_none() {
                last.end_ms = Some(end_ms);
            }
            return;
        }
        if let Some(last) = self.committed_words.last_mut() {
            if last.end_ms.is_none() {
                last.end_ms = Some(end_ms);
            }
        }
    }

    /// Whether the open segment holds any words worth committing.
    pub fn has_open_words(&self) -> bool {
        !self.open_words.is_empty()
    }

    /// Commit the open segment: endpoint fired, the source is about to
    /// reset. Rebases the segment clock onto the audio timeline so the next
    /// segment's token times stay absolute and monotonic. A committed-word
    /// revision pending from the re-decode passes is dropped with the
    /// sentence.
    pub fn harvest(&mut self) {
        let fed_ms = self.fed_samples * 1000 / 16_000;
        self.segment_offset_ms = fed_ms
            .saturating_sub(CHUNK_LATENCY_MS)
            .max(self.last_word_ms);
        self.committed_words.append(&mut self.open_words);
        self.tokens_consumed = 0;
        self.pending_candidates = None;
        // Segment boundary: a pending marker must not leak into the next
        // segment.
        self.pending_word_start_ms = None;
    }

    /// Current display state. `committed` holds the frozen prefix plus the
    /// committed part of the revisable window; `tentative` is the open
    /// segment's volatile text (words joined with spaces — the same rule
    /// that built them, so text and timings can never drift apart).
    pub fn snapshot(&self) -> StreamSnapshot {
        let join = |words: &[WordTiming]| -> String {
            words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };
        StreamSnapshot {
            committed: join(&self.committed_words),
            tentative: join(&self.open_words),
            committed_words: self.committed_words.clone(),
            tentative_words: self.open_words.clone(),
        }
    }

    /// Final flush: fold the open segment into the committed prefix. Used at
    /// finalize so the returned text holds everything the stream decoded.
    pub fn drain_open_into_committed(&mut self) {
        self.committed_words.append(&mut self.open_words);
    }
}

/// One protocol cycle's result.
pub struct PollOutcome {
    /// Display snapshot when anything changed (new tokens, a harvest, or a
    /// replacement).
    pub snapshot: Option<StreamSnapshot>,
    /// True when this cycle harvested the open segment into committed (an
    /// endpoint fired and the source was reset).
    pub harvested: bool,
}

/// One protocol cycle: fold new tokens, honor an endpoint (harvest THEN the
/// source reset — resetting first would lose the hypothesis), and return a
/// snapshot when anything changed. Engine and tests share this exact
/// ordering.
pub fn poll<S: SegmentSource>(protocol: &mut StreamProtocol, source: &mut S) -> PollOutcome {
    let changed = protocol.ingest(source.segment().as_ref());
    let mut harvested = false;
    if source.is_endpoint() {
        protocol.harvest();
        source.reset();
        harvested = true;
    }
    let snapshot = if changed || harvested {
        Some(protocol.snapshot())
    } else {
        None
    };
    PollOutcome {
        snapshot,
        harvested,
    }
}

// Tests are in a separate file to keep this module under 500 lines.
// The test module exercises the pure state-machine logic with scripted
// `SegmentSource` doubles (no ONNX model needed).
#[cfg(test)]
mod tests {
    include!("protocol_tests.rs");
}

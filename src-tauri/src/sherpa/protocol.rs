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
//! appends to the current word. Word `end_ms` is the next word's start; the
//! last open word keeps `None`.

/// One timed word in a streaming snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WordTiming {
    pub text: String,
    /// Absolute milliseconds on the recording timeline.
    pub start_ms: u64,
    /// Next word's start; `None` for the still-open last word.
    pub end_ms: Option<u64>,
}

/// A display snapshot of the streaming state: append-only committed prefix
/// plus the volatile open segment, with word timings for each.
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
    /// Words of the open (un-harvested) segment.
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
                // Word-initial piece: close the previous open word (its end
                // is this word's start) and start a new one.
                Some(rest) => {
                    if !rest.is_empty() {
                        self.close_open_word(word_start_ms);
                        self.open_words.push(WordTiming {
                            text: rest.to_string(),
                            start_ms: word_start_ms,
                            end_ms: None,
                        });
                        self.last_word_ms = self.last_word_ms.max(word_start_ms);
                        changed = true;
                    }
                    // A bare `▁`/space marker carries no word.
                }
                None => {
                    // Continuation piece (bare letters, punctuation):
                    // append to the current word, or start one if this is
                    // the stream's very first token.
                    if let Some(word) = self.open_words.last_mut() {
                        word.text.push_str(token);
                    } else {
                        self.open_words.push(WordTiming {
                            text: token.clone(),
                            start_ms: word_start_ms,
                            end_ms: None,
                        });
                    }
                    self.last_word_ms = self.last_word_ms.max(word_start_ms);
                    changed = true;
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
    /// segment's token times stay absolute and monotonic.
    pub fn harvest(&mut self) {
        let fed_ms = self.fed_samples * 1000 / 16_000;
        self.segment_offset_ms = fed_ms
            .saturating_sub(CHUNK_LATENCY_MS)
            .max(self.last_word_ms);
        self.committed_words.append(&mut self.open_words);
        self.tokens_consumed = 0;
    }

    /// Replace the open segment's tentative words wholesale with a re-decode
    /// pass result (M3: the periodic full-context re-decode is AUTHORITATIVE
    /// — its words win over the incrementally decoded live tokens).
    ///
    /// `window_start_ms` is the absolute-ms timestamp of the buffered
    /// window's first sample (buffer samples → ms: ×1000/16000, window
    /// tracked drop-oldest by the engine), so the pass's segment-local
    /// seconds map back onto the recording timeline. Committed words are
    /// never touched.
    ///
    /// After a replace, the live stream's ingest cursor is retired for this
    /// segment: further live-segment readings contribute nothing until the
    /// next harvest, so live tokens can never fold on top of the
    /// authoritative words. Returns true when replacement happened.
    pub fn replace_tentative(&mut self, segment: &SegmentResult, window_start_ms: u64) -> bool {
        let Some(timestamps) = &segment.timestamps else {
            return false;
        };
        if segment.tokens.len() > timestamps.len() {
            return false;
        }
        // The window starts at or after the sentence's beginning, so its
        // first word cannot precede committed text; clamp against the last
        // COMMITTED word only — the live tentative being replaced is not a
        // floor, or a correction that revises timings backwards could never
        // land. Within-window monotonicity comes from ascending timestamps.
        let committed_floor = self
            .committed_words
            .last()
            .map(|word| word.start_ms)
            .unwrap_or(0);
        let base = window_start_ms.max(committed_floor);

        let mut words: Vec<WordTiming> = Vec::with_capacity(segment.tokens.len());
        for (token, ts) in segment.tokens.iter().zip(timestamps.iter()) {
            let start_ms = base.saturating_add((*ts * 1000.0).round().max(0.0) as u64);
            match token.strip_prefix('▁').or_else(|| token.strip_prefix(' ')) {
                Some(rest) => {
                    if rest.is_empty() {
                        continue;
                    }
                    if let Some(previous) = words.last_mut() {
                        if previous.end_ms.is_none() {
                            previous.end_ms = Some(start_ms);
                        }
                    }
                    words.push(WordTiming {
                        text: rest.to_string(),
                        start_ms,
                        end_ms: None,
                    });
                }
                // Continuation piece: append to the word being built (or
                // open one if the pass somehow starts mid-word).
                None => {
                    if let Some(word) = words.last_mut() {
                        word.text.push_str(token);
                    } else {
                        words.push(WordTiming {
                            text: token.clone(),
                            start_ms,
                            end_ms: None,
                        });
                    }
                }
            }
        }
        if let Some(last) = words.last() {
            self.last_word_ms = self.last_word_ms.max(last.start_ms);
        }
        self.open_words = words;
        // Retire the live ingest cursor for this segment.
        self.tokens_consumed = usize::MAX;
        true
    }

    /// Current display state. `committed` is the append-only prefix;
    /// `tentative` is the open segment's volatile text (words joined with
    /// spaces — the same rule that built them, so text and timings can
    /// never drift apart).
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

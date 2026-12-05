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

/// One protocol cycle: fold new tokens, honor an endpoint (harvest THEN the
/// source reset — resetting first would lose the hypothesis), and return a
/// snapshot when anything changed. Engine and tests share this exact
/// ordering.
pub fn poll<S: SegmentSource>(
    protocol: &mut StreamProtocol,
    source: &mut S,
) -> Option<StreamSnapshot> {
    let changed = protocol.ingest(source.segment().as_ref());
    let mut harvested = false;
    if source.is_endpoint() {
        protocol.harvest();
        source.reset();
        harvested = true;
    }
    if changed || harvested {
        Some(protocol.snapshot())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scripted double: a queue of (cumulative segment, endpoint) steps.
    /// `reset()` advances to the next step, mirroring production ordering
    /// where the recognizer's hypothesis only changes at decode/reset.
    /// `bump()` simulates decode progress between polls (a re-decode of the
    /// open segment produced a longer cumulative hypothesis).
    struct MockSource {
        steps: Vec<(SegmentResult, bool)>,
        step: usize,
    }

    impl MockSource {
        fn new(steps: Vec<(SegmentResult, bool)>) -> Self {
            Self { steps, step: 0 }
        }

        fn bump(&mut self) {
            self.step = (self.step + 1).min(self.steps.len() - 1);
        }
    }

    impl SegmentSource for MockSource {
        fn segment(&self) -> Option<SegmentResult> {
            self.steps.get(self.step).map(|(s, _)| s.clone())
        }
        fn is_endpoint(&self) -> bool {
            self.steps.get(self.step).is_some_and(|(_, e)| *e)
        }
        fn reset(&mut self) {
            self.step += 1;
        }
    }

    fn seg(tokens: &[&str], timestamps: &[f32]) -> SegmentResult {
        SegmentResult {
            tokens: tokens.iter().map(|t| t.to_string()).collect(),
            timestamps: Some(timestamps.to_vec()),
        }
    }

    fn word(text: &str, start: u64, end: Option<u64>) -> WordTiming {
        WordTiming {
            text: text.to_string(),
            start_ms: start,
            end_ms: end,
        }
    }

    /// Word starts across the whole snapshot must never go backwards.
    fn assert_monotonic(snapshot: &StreamSnapshot) {
        let starts = snapshot
            .committed_words
            .iter()
            .chain(snapshot.tentative_words.iter())
            .map(|w| w.start_ms)
            .collect::<Vec<_>>();
        for pair in starts.windows(2) {
            assert!(
                pair[1] >= pair[0],
                "word times went backwards: {:?} in {snapshot:?}",
                pair
            );
        }
    }

    #[test]
    fn tokens_group_into_words_with_space_convention() {
        // Kroko tokens.txt convention (verified against the fetched asset):
        // `▁`-initial pieces start words, bare pieces continue them.
        let mut protocol = StreamProtocol::new();
        protocol.ingest(Some(&seg(
            &["▁ask", "s", "▁not", "▁you", "."],
            &[0.1, 0.14, 0.3, 0.5, 0.62],
        )));

        let snapshot = protocol.snapshot();
        assert_eq!(snapshot.committed, "");
        assert_eq!(snapshot.tentative, "asks not you.");
        assert_eq!(
            snapshot.tentative_words,
            vec![
                word("asks", 100, Some(300)),
                word("not", 300, Some(500)),
                // Final open word has no end yet.
                word("you.", 500, None),
            ]
        );
    }

    #[test]
    fn word_end_is_next_word_start_across_committed_boundary() {
        // The last committed word's end must be closed by the next
        // segment's first word, not left dangling.
        let mut protocol = StreamProtocol::new();
        protocol.on_audio(16_000 * 3); // 3 s fed when the endpoint fires
        protocol.ingest(Some(&seg(&["▁hello", "▁world"], &[0.2, 0.5])));
        protocol.harvest();
        protocol.ingest(Some(&seg(&["▁again"], &[0.4])));

        let snapshot = protocol.snapshot();
        assert_eq!(snapshot.committed_words.len(), 2);
        assert_eq!(
            snapshot.committed_words[1].end_ms,
            Some(snapshot.tentative_words[0].start_ms)
        );
        assert_eq!(snapshot.tentative_words[0].end_ms, None);
        assert_monotonic(&snapshot);
    }

    #[test]
    fn absolute_times_stay_monotonic_across_reset_boundary() {
        // Segment A: tokens at 100..300 ms. Endpoint harvest at 3 s fed.
        // Segment B (post-reset): timestamps restart at ~0.4 s segment-local.
        // Rebase must keep B's words after A's on the absolute timeline.
        let mut protocol = StreamProtocol::new();
        let mut source = MockSource::new(vec![
            (seg(&["▁ask", "▁not"], &[0.1, 0.2]), false),
            (seg(&["▁ask", "▁not", "▁what"], &[0.1, 0.2, 0.3]), true),
            (seg(&["▁more"], &[0.4]), false),
        ]);

        protocol.on_audio(16_000 * 3); // feed up to the endpoint
        let first = poll(&mut protocol, &mut source).expect("partial snapshot");
        assert_eq!(first.tentative_words.len(), 2);
        assert!(first.committed_words.is_empty());

        // More audio decodes: the cumulative hypothesis grows and the
        // endpoint rule now fires.
        source.bump();

        // The endpoint poll: harvest + reset.
        let harvested = poll(&mut protocol, &mut source).expect("harvest snapshot");
        assert_eq!(harvested.committed_words.len(), 3);
        assert!(harvested.tentative_words.is_empty());
        // bump (endpoint step) + reset (into segment B's step).
        assert_eq!(source.step, 2, "reset advanced the mock to segment B");

        // New segment arrives with restarted timestamps.
        let after = poll(&mut protocol, &mut source).expect("post-reset snapshot");
        let last_committed_end = harvested.committed_words[2].start_ms;
        assert!(
            after.tentative_words[0].start_ms >= last_committed_end,
            "post-reset word {:?} at {} ms precedes committed word at {} ms",
            after.tentative_words[0].text,
            after.tentative_words[0].start_ms,
            last_committed_end
        );
        assert_monotonic(&after);
    }

    #[test]
    fn cumulative_reads_do_not_duplicate_words() {
        // get_result returns the whole hypothesis every time; ingesting the
        // same reading twice must not duplicate words.
        let mut protocol = StreamProtocol::new();
        let reading = seg(&["▁steady"], &[0.2]);
        assert!(protocol.ingest(Some(&reading)));
        assert!(!protocol.ingest(Some(&reading)), "re-read must be a no-op");
        assert_eq!(protocol.snapshot().tentative_words.len(), 1);

        // A longer reading appends only the new token.
        let extended = seg(&["▁steady", "▁growth"], &[0.2, 0.6]);
        assert!(protocol.ingest(Some(&extended)));
        let snapshot = protocol.snapshot();
        assert_eq!(
            snapshot.tentative_words,
            vec![word("steady", 200, Some(600)), word("growth", 600, None)]
        );
    }

    #[test]
    fn missing_or_mismatched_timestamps_are_ignored() {
        let mut protocol = StreamProtocol::new();
        // No timings at all: nothing folded, no panic.
        let no_times = SegmentResult {
            tokens: vec!["▁lost".to_string()],
            timestamps: None,
        };
        assert!(!protocol.ingest(Some(&no_times)));
        // More tokens than timestamps: reading skipped.
        let mismatched = SegmentResult {
            tokens: vec!["▁a".to_string(), "▁b".to_string()],
            timestamps: Some(vec![0.1]),
        };
        assert!(!protocol.ingest(Some(&mismatched)));
        assert!(protocol.snapshot().tentative_words.is_empty());
        // No segment yet (decoder warm-up): no-op.
        assert!(!protocol.ingest(None));
    }

    #[test]
    fn finalize_folds_open_segment_into_committed() {
        let mut protocol = StreamProtocol::new();
        protocol.ingest(Some(&seg(&["▁end", "▁of", "▁line"], &[0.1, 0.3, 0.5])));
        protocol.drain_open_into_committed();
        let snapshot = protocol.snapshot();
        assert_eq!(snapshot.committed, "end of line");
        assert_eq!(snapshot.tentative, "");
        assert_eq!(snapshot.committed_words.len(), 3);
        assert_eq!(snapshot.committed_words[2].end_ms, None);
    }

    #[test]
    fn leading_continuation_token_starts_a_word() {
        // Defensive: a first token without the ▁ marker (e.g. a bare
        // punctuation piece from an unusual tokenizer) must still produce a
        // word rather than being dropped.
        let mut protocol = StreamProtocol::new();
        protocol.ingest(Some(&seg(&[".", "▁then"], &[0.05, 0.3])));
        let snapshot = protocol.snapshot();
        assert_eq!(snapshot.tentative, ". then");
        assert_eq!(snapshot.tentative_words[0].text, ".");
    }
}

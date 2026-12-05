// Unit tests for the sherpa streaming protocol state machine.
//
// Split from protocol.rs to keep that module under 500 lines (repo
// precedent: `include!`-style test modules, see
// transcription_coordinator_tests.rs). These tests exercise the pure
// committed/tentative bookkeeping with scripted `SegmentSource` doubles —
// no ONNX model needed, they run in plain `cargo test --lib`.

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
    let first = poll(&mut protocol, &mut source)
        .snapshot
        .expect("partial snapshot");
    assert_eq!(first.tentative_words.len(), 2);
    assert!(first.committed_words.is_empty());

    // More audio decodes: the cumulative hypothesis grows and the
    // endpoint rule now fires.
    source.bump();

    // The endpoint poll: harvest + reset.
    let harvest_outcome = poll(&mut protocol, &mut source);
    assert!(harvest_outcome.harvested, "endpoint poll must report harvest");
    let harvested = harvest_outcome.snapshot.expect("harvest snapshot");
    assert_eq!(harvested.committed_words.len(), 3);
    assert!(harvested.tentative_words.is_empty());
    // bump (endpoint step) + reset (into segment B's step).
    assert_eq!(source.step, 2, "reset advanced the mock to segment B");

    // New segment arrives with restarted timestamps.
    let after = poll(&mut protocol, &mut source)
        .snapshot
        .expect("post-reset snapshot");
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

#[test]
fn redecode_replaces_tentative_wholesale() {
    // The re-decode pass is authoritative: its words replace the live
    // tentative (text AND timings), committed stays empty.
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(4_800); // 300 ms fed
    protocol.ingest(Some(&seg(&["▁stedy", "▁groth"], &[0.1, 0.5])));
    assert_eq!(protocol.snapshot().tentative, "stedy groth");

    let replaced = protocol.replace_tentative(
        &seg(&["▁steady", "▁growth"], &[0.2, 0.6]),
        0, // window starts at the sentence's first sample
    );
    assert!(replaced);
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "");
    assert_eq!(snapshot.tentative, "steady growth");
    assert_eq!(
        snapshot.tentative_words,
        vec![word("steady", 200, Some(600)), word("growth", 600, None)]
    );
    assert_monotonic(&snapshot);
}

#[test]
fn redecode_leaves_committed_untouched() {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 3);
    protocol.ingest(Some(&seg(&["▁first", "▁sentence"], &[0.1, 0.5])));
    protocol.harvest();
    let committed_before = protocol.snapshot().committed_words.clone();
    assert_eq!(committed_before.len(), 2);

    protocol.replace_tentative(&seg(&["▁new", "▁words"], &[0.3, 0.7]), 3_000);
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed_words, committed_before);
    assert_eq!(snapshot.committed, "first sentence");
    assert_eq!(snapshot.tentative, "new words");
    assert_monotonic(&snapshot);
}

#[test]
fn redecode_then_harvest_commits_redecoded_words() {
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁stedy"], &[0.1])));
    // The re-decode corrects the live hypothesis, then the endpoint
    // harvests: committed must receive the CORRECTED words.
    protocol.replace_tentative(&seg(&["▁steady", "▁hand"], &[0.1, 0.5]), 0);
    protocol.harvest();
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady hand");
    assert_eq!(
        snapshot
            .committed_words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>(),
        vec!["steady", "hand"]
    );
}

#[test]
fn redecode_retires_live_ingest_for_the_segment() {
    // After a replace, the live stream's cumulative hypothesis must not
    // fold on top of the authoritative words (it would duplicate them).
    let mut protocol = StreamProtocol::new();
    let live = seg(&["▁stedy", "▁groth"], &[0.1, 0.5]);
    protocol.ingest(Some(&live));
    protocol.replace_tentative(&seg(&["▁steady", "▁growth"], &[0.2, 0.6]), 0);
    assert!(
        !protocol.ingest(Some(&live)),
        "stale live reading must be ignored"
    );
    // A longer live reading is retired too, until the next harvest.
    let longer_live = seg(&["▁stedy", "▁groth", "▁more"], &[0.1, 0.5, 0.9]);
    assert!(!protocol.ingest(Some(&longer_live)));
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "steady growth");
    assert_eq!(snapshot.tentative_words.len(), 2);
}

#[test]
fn redecode_window_start_is_clamped_monotonic() {
    // Defensive: a window anchor below the newest committed word (bad
    // math, cap-trim off-by-one) must clamp, never move time backwards.
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 3);
    protocol.ingest(Some(&seg(&["▁earlier"], &[0.2])));
    protocol.harvest();
    let last_committed_start = protocol.snapshot().committed_words[0].start_ms;

    protocol.replace_tentative(
        &seg(&["▁later"], &[0.1]),
        last_committed_start.saturating_sub(1_000),
    );
    let snapshot = protocol.snapshot();
    assert!(
        snapshot.tentative_words[0].start_ms >= last_committed_start,
        "replaced word {} precedes committed word at {}",
        snapshot.tentative_words[0].start_ms,
        last_committed_start
    );
    assert_monotonic(&snapshot);
}

#[test]
fn redecode_without_timestamps_is_ignored() {
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁live"], &[0.1])));
    let before = protocol.snapshot();
    let no_times = SegmentResult {
        tokens: vec!["▁redecoded".to_string()],
        timestamps: None,
    };
    assert!(!protocol.replace_tentative(&no_times, 0));
    assert_eq!(protocol.snapshot(), before);
}

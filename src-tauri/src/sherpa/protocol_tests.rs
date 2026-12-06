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
    assert!(
        harvest_outcome.harvested,
        "endpoint poll must report harvest"
    );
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
fn standalone_marker_pieces_start_new_word() {
    // The Kroko vocab lacks word-initial pieces for many words: "a
    // jewelry" tiles as `▁a` + a standalone `▁` marker + bare pieces.
    // The bare pieces must open a NEW word at the marker's start, not
    // glue onto the previous word ("ajewelry").
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &[
            "▁We",
            "▁passed",
            "▁by",
            "▁a",
            "▁",
            "j",
            "e",
            "w",
            "el",
            "ry",
            "▁shop",
        ],
        &[
            0.10, 0.30, 0.45, 0.60, 0.65, 0.66, 0.68, 0.70, 0.72, 0.74, 0.90,
        ],
    )));

    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "We passed by a jewelry shop");
    assert_eq!(
        snapshot.tentative_words,
        vec![
            word("We", 100, Some(300)),
            word("passed", 300, Some(450)),
            word("by", 450, Some(600)),
            word("a", 600, Some(650)),
            word("jewelry", 650, Some(900)),
            word("shop", 900, None),
        ]
    );
    assert_monotonic(&snapshot);
}

#[test]
fn marker_pending_survives_across_ingest_readings() {
    // The pending marker lives on the protocol (a field), not a local:
    // the bare pieces arrive in a LATER cumulative reading, after the
    // ingest of the marker-bearing reading has already returned.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁a", "▁"], &[0.60, 0.65])));
    assert_eq!(protocol.snapshot().tentative, "a");

    let extended = seg(
        &["▁a", "▁", "j", "e", "w", "el", "ry"],
        &[0.60, 0.65, 0.66, 0.68, 0.70, 0.72, 0.74],
    );
    assert!(protocol.ingest(Some(&extended)));
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "a jewelry");
    assert_eq!(
        snapshot.tentative_words,
        vec![word("a", 600, Some(650)), word("jewelry", 650, None)]
    );
    assert_monotonic(&snapshot);
}

#[test]
fn marker_superseded_by_word_initial_piece() {
    // A word-initial piece right after a standalone marker supersedes
    // the pending marker (the marker must not produce a phantom word).
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁a", "▁", "▁shop"], &[0.60, 0.65, 0.70])));
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "a shop");
    assert_eq!(
        snapshot.tentative_words,
        vec![word("a", 600, Some(700)), word("shop", 700, None)]
    );
    assert_monotonic(&snapshot);
}

// The re-decode/revision protocol tests live in revise_tests.rs (included
// from revise.rs): they exercise `revise_window`, which subsumed the old
// `replace_tentative`.

// Unit tests for the window-scoped revision protocol (`revise_window`),
// which subsumed the old `replace_tentative` and adds committed-word
// revision with hysteresis inside the re-decode window.
//
// Included from revise.rs (repo precedent: `include!`-style test modules).
// No ONNX model needed: protocol state is built behaviorally through the
// public ingest/harvest methods, and the first committed word of each
// scenario is exercised with scripted `SegmentResult` readings.

use super::super::StreamSnapshot;
use super::*;

/// A scripted `SegmentResult`: `▁`-initial pieces start words (Kroko
/// tokens.txt convention), timestamps are segment-local seconds.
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

/// The join invariant: committed + " " + tentative reproduces the word
/// list (each half joins its own words with spaces).
fn assert_join_invariant(snapshot: &StreamSnapshot) {
    let join = |words: &[WordTiming]| -> String {
        words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let committed = join(&snapshot.committed_words);
    let tentative = join(&snapshot.tentative_words);
    assert_eq!(snapshot.committed, committed);
    assert_eq!(snapshot.tentative, tentative);
    let mut parts = vec![committed.trim(), tentative.trim()];
    parts.retain(|part| !part.is_empty());
    let combined = parts.join(" ");
    let joined_words = join(
        &snapshot
            .committed_words
            .iter()
            .chain(snapshot.tentative_words.iter())
            .cloned()
            .collect::<Vec<_>>(),
    );
    assert_eq!(combined, joined_words.trim());
}

/// A protocol holding one committed misspelling at 100 ms, with 2 s fed
/// (so revision candidates clear the 1.5 s live-edge guard).
fn committed_misspelling() -> StreamProtocol {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 2);
    protocol.ingest(Some(&seg(&["▁stedy"], &[0.1])));
    protocol.harvest();
    assert_eq!(protocol.snapshot().committed, "stedy");
    protocol
}

// ── Ported replace_tentative tests (revise_window subsumes it) ──────────

#[test]
fn revise_replaces_tentative_wholesale_when_committed_empty() {
    // No committed words: the pass is byte-identical to the old
    // replace_tentative (authoritative text AND timings).
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(4_800); // 300 ms fed
    protocol.ingest(Some(&seg(&["▁stedy", "▁groth"], &[0.1, 0.5])));
    assert_eq!(protocol.snapshot().tentative, "stedy groth");

    let outcome = protocol.revise_window(
        &seg(&["▁steady", "▁growth"], &[0.2, 0.6]),
        0, // window starts at the sentence's first sample
    );
    assert_eq!(outcome, ReviseOutcome::TentativeReplaced);
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "");
    assert_eq!(snapshot.tentative, "steady growth");
    assert_eq!(
        snapshot.tentative_words,
        vec![word("steady", 200, Some(600)), word("growth", 600, None)]
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn revise_leaves_frozen_committed_untouched() {
    // Every committed word is outside the window (frozen): committed words
    // are byte-identical, the tentative is replaced.
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 3);
    protocol.ingest(Some(&seg(&["▁first", "▁sentence"], &[0.1, 0.5])));
    protocol.harvest();
    let committed_before = protocol.snapshot().committed_words.clone();
    assert_eq!(committed_before.len(), 2);

    protocol.revise_window(&seg(&["▁new", "▁words"], &[0.3, 0.7]), 3_000);
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed_words, committed_before);
    assert_eq!(snapshot.committed, "first sentence");
    assert_eq!(snapshot.tentative, "new words");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn revise_then_harvest_commits_revised_words() {
    // The re-decode correction lands in committed after the endpoint
    // harvest: committed must receive the CORRECTED words.
    let mut protocol = committed_misspelling();
    let correction = seg(&["▁steady", "▁hand"], &[0.1, 0.5]);
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::TentativeReplaced,
        "first agreeing pass cannot apply yet"
    );
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::CommittedRevised
    );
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
fn revise_retires_live_ingest_for_the_segment() {
    // After a pass, the live stream's cumulative hypothesis must not fold
    // on top of the pass's words (it would duplicate them).
    let mut protocol = StreamProtocol::new();
    let live = seg(&["▁stedy", "▁groth"], &[0.1, 0.5]);
    protocol.ingest(Some(&live));
    protocol.revise_window(&seg(&["▁steady", "▁growth"], &[0.2, 0.6]), 0);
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
fn revise_candidates_never_precede_the_frozen_floor() {
    // Defensive: a window anchor that lands mid-list (bad trim math, or a
    // genuine straddle) must clamp candidate times to at least the last
    // frozen word's start — never move time backwards.
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 3);
    protocol.ingest(Some(&seg(&["▁first", "▁second"], &[0.1, 0.3])));
    protocol.harvest(); // first@100, second@300
    let floor = protocol.snapshot().committed_words[0].start_ms;

    // Window front at 150 ms: "first" frozen, "second" revisable; the
    // proposal rewrites the revisable word.
    let proposal = seg(&["▁later"], &[0.1]); // 150 + 100 = 250 ms
    assert_eq!(
        protocol.revise_window(&proposal, 150),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&proposal, 150),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "first later");
    assert!(
        snapshot.committed_words[1].start_ms >= floor,
        "revised word {} precedes the frozen floor {}",
        snapshot.committed_words[1].start_ms,
        floor
    );
    assert_monotonic(&snapshot);
}

#[test]
fn revise_without_timestamps_is_ignored() {
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁live"], &[0.1])));
    let before = protocol.snapshot();
    let no_times = SegmentResult {
        tokens: vec!["▁redecoded".to_string()],
        timestamps: None,
    };
    assert_eq!(
        protocol.revise_window(&no_times, 0),
        ReviseOutcome::NoChange
    );
    assert_eq!(protocol.snapshot(), before);
}

#[test]
fn revise_folds_standalone_marker_pieces() {
    // The revision pass parses candidates with the same standalone-marker
    // rule as the live ingest: bare pieces after a `▁` marker open a NEW
    // word ("a jewelry", not "ajewelry").
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(4_800); // 300 ms fed
    let pass = seg(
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
    );
    assert_eq!(
        protocol.revise_window(&pass, 0),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "");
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
    // A second identical pass proposes the same split words again.
    assert_eq!(
        protocol.revise_window(&pass, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn revise_with_committed_applies_marker_split_words() {
    // A committed misspelling plus a marker-split correction: the second
    // pass revises committed, and the bare pieces fold into "jib" —
    // never "steadyjib" glue.
    let mut protocol = committed_misspelling();
    let correction = seg(
        &["▁steady", "▁", "j", "i", "b"],
        &[0.1, 0.5, 0.55, 0.57, 0.59],
    );
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::TentativeReplaced,
        "first pass cannot apply yet (hysteresis)"
    );
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    // Key assertion: the marker-split words stay separate words.
    assert_eq!(snapshot.committed, "steady jib");
    assert_eq!(
        snapshot.committed_words,
        vec![word("steady", 100, Some(500)), word("jib", 500, None)]
    );
    // Candidates before the segment offset (1360 ms) classified as
    // committed, so the tentative half is empty.
    assert_eq!(snapshot.tentative, "");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

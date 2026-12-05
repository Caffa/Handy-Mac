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

// ── Revision policy tests ───────────────────────────────────────────────

#[test]
fn wrong_committed_word_rewrites_on_second_agreeing_pass() {
    let mut protocol = committed_misspelling();
    let correction = seg(&["▁steady"], &[0.1]);

    // Pass 1: the proposal is only remembered.
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(protocol.snapshot().committed, "stedy");

    // Pass 2: same proposal again → the committed word is rewritten.
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady");
    assert_eq!(snapshot.committed_words[0].start_ms, 100);
    assert_eq!(snapshot.committed_words[0].end_ms, None);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn single_disagreement_is_pending_only() {
    let mut protocol = committed_misspelling();
    assert_eq!(
        protocol.revise_window(&seg(&["▁steady"], &[0.1]), 0),
        ReviseOutcome::TentativeReplaced
    );
    // Committed is untouched after one pass; a fresh proposal never lands
    // on its first appearance.
    assert_eq!(protocol.snapshot().committed, "stedy");
    assert_eq!(
        protocol.revise_window(&seg(&["▁firm"], &[0.1]), 0),
        ReviseOutcome::TentativeReplaced,
        "a different proposal restarts the hysteresis"
    );
    assert_eq!(protocol.snapshot().committed, "stedy");
}

#[test]
fn alternating_candidates_never_apply() {
    let mut protocol = committed_misspelling();
    let proposals = [
        seg(&["▁alpha"], &[0.1]),
        seg(&["▁beta"], &[0.1]),
        seg(&["▁alpha"], &[0.1]),
        seg(&["▁beta"], &[0.1]),
        seg(&["▁alpha"], &[0.1]),
    ];
    for proposal in &proposals {
        assert_eq!(
            protocol.revise_window(proposal, 0),
            ReviseOutcome::TentativeReplaced
        );
        assert_eq!(protocol.snapshot().committed, "stedy");
    }
}

#[test]
fn empty_candidates_are_nochange() {
    let mut protocol = committed_misspelling();
    // A bare ▁ marker decodes to no words: nothing is touched (a silent
    // window must not wipe live words or retire the ingest).
    let before = protocol.snapshot();
    assert_eq!(
        protocol.revise_window(&seg(&["▁"], &[0.2]), 0),
        ReviseOutcome::NoChange
    );
    assert_eq!(protocol.snapshot(), before);
    // The live ingest cursor was not retired either.
    assert!(protocol.ingest(Some(&seg(&["▁next"], &[0.2]))));
}

#[test]
fn live_edge_guard_defers_young_divergence() {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000); // 1 s fed
    protocol.ingest(Some(&seg(&["▁miss"], &[0.2]))); // word at 200 ms
    protocol.harvest();

    let proposal = seg(&["▁fixed"], &[0.2]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    // Second agreeing pass while the word is only 800 ms behind the live
    // edge: deferred.
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(protocol.snapshot().committed, "miss");

    // More audio passes; once the region is ≥1.5 s behind fed audio the
    // same proposal applies (candidate ts 0.2 maps to base+200).
    protocol.on_audio(16_000);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "fixed");
    assert_eq!(snapshot.committed_words[0].start_ms, 200);
    assert_monotonic(&snapshot);
}

#[test]
fn straddler_realigns_by_skipping_first_candidate() {
    // A frozen word whose span crosses the window front ("hello") — the
    // re-decode hears its clipped audio as a garbled leading candidate.
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 2);
    protocol.ingest(Some(&seg(&["▁hello", "▁world"], &[0.1, 0.3])));
    protocol.harvest();
    assert_eq!(protocol.snapshot().committed, "hello world");

    // window_start 200 ms: hello (100..300) is frozen and straddles the
    // front; world (300) is revisable. The garble is skipped once and the
    // tail agrees on the corrected reading.
    let garbled = seg(&["▁lo", "▁world"], &[0.0, 0.2]);
    let outcome = protocol.revise_window(&garbled, 200);
    assert_eq!(
        outcome,
        ReviseOutcome::TentativeReplaced,
        "the tail agrees after skipping the garbled candidate"
    );
    let snapshot = protocol.snapshot();
    assert_eq!(
        snapshot.committed, "hello world",
        "the garble must not enter committed"
    );
    assert_eq!(
        snapshot.committed_words,
        vec![word("hello", 100, Some(300)), word("world", 300, None)],
        "revisable words keep old text and timings on agreement"
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn monotonic_starts_and_end_rebuild_across_revised_boundary() {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 2);
    protocol.ingest(Some(&seg(&["▁hello", "▁world"], &[0.1, 0.3])));
    protocol.harvest();
    // Open segment: "again" at offset(2s)+300 = 1360+300 (live clock).
    protocol.ingest(Some(&seg(&["▁again"], &[0.3])));
    let offset_ms = 2_000 - 640;
    assert_eq!(
        protocol.snapshot().tentative_words[0].start_ms,
        offset_ms + 300
    );

    // Window 200 ms: hello frozen; [world(committed), again(open)]
    // revisable. The proposal rewrites "world" → "now" (committed part)
    // and reapplies the open part; the frozen word stays untouched and the
    // ends are rebuilt across the revised boundary.
    protocol.on_audio(16_000 * 2);
    let proposal = seg(&["▁now", "▁again"], &[0.4, 0.6]);
    assert_eq!(
        protocol.revise_window(&proposal, 200),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&proposal, 200),
        ReviseOutcome::CommittedRevised
    );

    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "hello now");
    assert_eq!(
        snapshot.committed_words,
        vec![word("hello", 100, Some(600)), word("now", 600, Some(800))]
    );
    assert_eq!(snapshot.tentative_words, vec![word("again", 800, None)]);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn following_words_keep_coherent_timings_after_revision() {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 3);
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁bravo", "▁charlie"],
        &[0.1, 0.3, 0.5],
    )));
    protocol.harvest(); // alpha@100, bravo@300, charlie@500

    // Only the middle word is rewritten (pass re-aligned around it); the
    // words after it must survive with sane ascending timings.
    let proposal = seg(&["▁alpha", "▁borvo", "▁charlie"], &[0.1, 0.3, 0.5]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "alpha borvo charlie");
    assert_eq!(snapshot.committed_words[1].text, "borvo");
    assert!(
        snapshot.committed_words[2].start_ms >= snapshot.committed_words[1].start_ms,
        "the word after the revision stays after it"
    );
    assert_eq!(
        snapshot.committed_words[2].end_ms, None,
        "the merged tail's last word keeps no end"
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn revision_harvest_second_revision_across_sentence_boundary() {
    let mut protocol = committed_misspelling();
    let correction = seg(&["▁steady"], &[0.1]);
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&correction, 0),
        ReviseOutcome::CommittedRevised
    );
    assert_eq!(protocol.snapshot().committed, "steady");

    // Next sentence: the next reading pass rewrites the open half with the
    // authoritative reading (live ingest stays retired), then the endpoint
    // commits it; the window still contains the first sentence.
    protocol.on_audio(16_000 / 2);
    let reading = seg(&["▁steady", "▁more"], &[0.1, 1.56]);
    assert_eq!(
        protocol.revise_window(&reading, 0),
        ReviseOutcome::TentativeReplaced
    );
    protocol.harvest();
    protocol.on_audio(16_000 * 2);
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady more");
    assert_monotonic(&snapshot);

    // A second revision reaches back across the boundary into the first
    // sentence: two agreeing passes on the same reading.
    let proposal = seg(&["▁steadier", "▁moor"], &[0.1, 2.2]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steadier moor");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn harvest_clears_pending_revision_state() {
    let mut protocol = committed_misspelling();
    let proposal = seg(&["▁steady"], &[0.1]);
    // One pass stores the pending proposal.
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    // A harvest drops it: even the same reading next needs two passes.
    protocol.harvest();
    assert_eq!(protocol.snapshot().committed, "stedy");

    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced,
        "pending state was cleared by the harvest"
    );
    assert_eq!(protocol.snapshot().committed, "stedy");
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn revision_updates_last_word_ms_for_rebase() {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 2); // 2 s fed
    protocol.ingest(Some(&seg(&["▁start"], &[0.1])));
    protocol.harvest(); // start@100, segment offset 1360

    // The correction moves the word later: candidate ts 1.8 s → 1800 ms
    // (within the window; base 0).
    let proposal = seg(&["▁started"], &[1.8]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    assert_eq!(protocol.snapshot().committed_words[0].start_ms, 1_800);

    // The next segment's words must sit at/after the revised word, even
    // though fed − 640 = 1297 < 1800: the rebase clamp consumes the
    // recomputed `last_word_ms`.
    protocol.on_audio(1_000);
    protocol.harvest();
    protocol.ingest(Some(&seg(&["▁next"], &[0.1])));
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "started");
    assert_eq!(snapshot.tentative_words[0].start_ms, 1_800 + 100);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn deletion_of_committed_word_is_silent_after_hysteresis() {
    let mut protocol = StreamProtocol::new();
    protocol.on_audio(16_000 * 2);
    protocol.ingest(Some(&seg(&["▁ghost", "▁real"], &[0.1, 0.4])));
    protocol.harvest(); // ghost@100, real@400 (the live pass hallucinated "ghost")

    // The re-decode (authoritative) concludes "ghost" never existed.
    let proposal = seg(&["▁real"], &[0.4]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "real");
    assert_eq!(snapshot.committed_words, vec![word("real", 400, None)]);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

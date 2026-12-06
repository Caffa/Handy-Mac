// Unit tests for the window-scoped revision POLICY (hysteresis, guards,
// straddler realignment, deletion, harvest clears). Included from revise.rs
// together with revise_tests.rs; no ONNX model needed. The shared helpers
// (seg/word/assertions, committed_misspelling) live in revise_tests.rs,
// spliced into the same module scope first — its `use super::*;` glob
// covers this file too, so none is repeated here.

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
    // ends are rebuilt across the revised boundary. "again" is re-timed to
    // 200 + 1460 = 1660 ms — agreeing with the live clock (1360 + 300) —
    // because the reach-bounded install only replaces open words INSIDE
    // the reading's coverage: the old artificial cross-clock disagreement
    // (800 ms) would now sit beyond the reading's reach and be retained.
    protocol.on_audio(16_000 * 2);
    let proposal = seg(&["▁now", "▁again"], &[0.4, 1.46]);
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
        vec![word("hello", 100, Some(600)), word("now", 600, Some(1_660))]
    );
    assert_eq!(snapshot.tentative_words, vec![word("again", 1_660, None)]);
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
fn open_tail_growth_does_not_reset_revision_hysteresis() {
    // With the 1.5 s pass pad every pass's open tail grows into freshly
    // fed audio; the hysteresis streak must measure the COMMITTED
    // region's stability, so a longer open tail on the second pass must
    // not reset it. Pre-fix (whole-window comparison) pass B landed as
    // TentativeReplaced — the correction starved forever mid-speech.
    let mut protocol = committed_misspelling();
    // Pass A: the committed correction plus a SHORT open tail ("and" at
    // 1800 ms is inside the open segment: ≥ offset 1360 ms).
    let pass_a = seg(&["▁steady", "▁and"], &[0.1, 1.8]);
    assert_eq!(
        protocol.revise_window(&pass_a, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(protocol.snapshot().committed, "stedy");
    // Feed advances between passes (mirrors the real ~300 ms pass
    // cadence, compressed): 2.2 s more audio so pass B's added tail word
    // sits far enough behind the live edge for the revision guard.
    protocol.on_audio(16_000 * 22 / 10); // fed 2000 → 4200 ms
    // Pass B: the SAME committed correction, now with a LONGER open tail.
    let pass_b = seg(&["▁steady", "▁and", "▁more"], &[0.1, 1.8, 2.2]);
    assert_eq!(
        protocol.revise_window(&pass_b, 0),
        ReviseOutcome::CommittedRevised,
        "open-tail growth must not reset the hysteresis streak"
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady");
    assert_eq!(snapshot.tentative, "and more");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn committed_region_change_still_resets_hysteresis() {
    // A DIFFERENT committed-region proposal must still restart the
    // streak: committed corrections need two consecutive passes agreeing
    // on the region (open tails matching or not does not matter).
    let mut protocol = committed_misspelling();
    let pass_a = seg(&["▁steady", "▁and"], &[0.1, 1.8]);
    assert_eq!(
        protocol.revise_window(&pass_a, 0),
        ReviseOutcome::TentativeReplaced
    );
    let pass_b = seg(&["▁sturdy", "▁and"], &[0.1, 1.8]);
    assert_eq!(
        protocol.revise_window(&pass_b, 0),
        ReviseOutcome::TentativeReplaced,
        "a changed committed region restarts the streak"
    );
    assert_eq!(protocol.snapshot().committed, "stedy");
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

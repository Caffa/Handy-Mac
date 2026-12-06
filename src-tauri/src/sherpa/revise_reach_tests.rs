// Unit tests for the REACH-BOUNDED open-word replacement: a pass reading
// replaces open words only inside its coverage `[base, reach + tolerance]`;
// open words beyond the reading's reach are retained for a later covering
// pass instead of being deleted by the install. Included from revise.rs
// together with revise_tests.rs and revise_policy_tests.rs; the shared
// helpers (seg/word/assertions, committed_misspelling) live in
// revise_tests.rs, spliced into the same module scope first — its
// `use super::*;` glob covers this file too, so none is repeated here.

#[test]
fn short_reading_retains_open_words_beyond_reach() {
    // Live ingest at offset 0: alpha@100, beta@500, gamma@900.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁beta", "▁gamma"],
        &[0.1, 0.5, 0.9],
    )));

    // A short pass reading: reach 400 + 250 tolerance → limit 650.
    // alpha/beta sit inside the coverage and are replaced; gamma@900 is
    // beyond the pass's decode reach and must be RETAINED, not deleted.
    let pass = seg(&["▁one", "▁two"], &[0.2, 0.4]);
    assert_eq!(
        protocol.revise_window(&pass, 0),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "one two gamma");
    assert_eq!(
        snapshot.tentative_words,
        vec![
            word("one", 200, Some(400)),
            word("two", 400, Some(900)),
            word("gamma", 900, None),
        ]
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);

    // The live ingest cursor stays retired for the segment: a further
    // live reading must not fold on top of the pass's words.
    let longer_live = seg(
        &["▁alpha", "▁beta", "▁gamma", "▁delta"],
        &[0.1, 0.5, 0.9, 1.3],
    );
    assert!(!protocol.ingest(Some(&longer_live)));
    assert_eq!(protocol.snapshot().tentative_words.len(), 3);
}

#[test]
fn short_reading_retains_open_words_with_committed_in_window() {
    // Committed "stedy"@100 revisable; live open "fresh"@1860. A short
    // pass reading (reach 100) must not delete the beyond-reach word —
    // the old wholesale install wiped it.
    let mut protocol = committed_misspelling();
    protocol.ingest(Some(&seg(&["▁fresh"], &[0.5]))); // 1360 + 500 = 1860
    assert_eq!(protocol.snapshot().tentative_words[0].start_ms, 1_860);

    let short = seg(&["▁steady"], &[0.1]); // reach 100, limit 350
    assert_eq!(
        protocol.revise_window(&short, 0),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "stedy");
    assert_eq!(snapshot.tentative, "fresh");

    // Second agreeing pass revises the committed word; the retained open
    // word survives it.
    assert_eq!(
        protocol.revise_window(&short, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady");
    assert_eq!(snapshot.tentative, "fresh");
    assert_eq!(
        snapshot.committed_words[0].end_ms,
        Some(1_860),
        "the committed word is bridged to the retained open word"
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn later_full_coverage_pass_replaces_retained_words() {
    // Retention is not permanent: once a pass reaches all the way past
    // the retained word, it is replaced like any other covered word.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁beta", "▁gamma"],
        &[0.1, 0.5, 0.9],
    )));
    protocol.revise_window(&seg(&["▁one", "▁two"], &[0.2, 0.4]), 0);

    // Full coverage: reach 900 + 250 → limit 1150 sweeps all three words.
    let full = seg(&["▁won", "▁too", "▁gama"], &[0.2, 0.4, 0.9]);
    assert_eq!(
        protocol.revise_window(&full, 0),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "won too gama");
    assert_eq!(
        snapshot.tentative_words,
        vec![
            word("won", 200, Some(400)),
            word("too", 400, Some(900)),
            word("gama", 900, None),
        ]
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn later_pass_partially_overlapping_replaces_only_covered_retained() {
    // The cut is recomputed per pass: a second short pass replaces the
    // covered zone again and the beyond-reach word survives once more
    // (idempotent).
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁beta", "▁gamma"],
        &[0.1, 0.5, 0.9],
    )));
    protocol.revise_window(&seg(&["▁one", "▁two"], &[0.2, 0.4]), 0);

    let overlapping = seg(&["▁won", "▁too"], &[0.2, 0.4]);
    assert_eq!(
        protocol.revise_window(&overlapping, 0),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "won too gamma");
    assert_eq!(
        snapshot.tentative_words,
        vec![
            word("won", 200, Some(400)),
            word("too", 400, Some(900)),
            word("gamma", 900, None),
        ]
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn pass_window_front_past_open_words_retains_prefix() {
    // Head case: the window front sits PAST the open words, so they are
    // before the reading's base and are retained AHEAD of it.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁alpha", "▁beta"], &[0.1, 0.5])));

    let pass = seg(&["▁later"], &[0.2]); // base 600 → later@800
    assert_eq!(
        protocol.revise_window(&pass, 600),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "alpha beta later");
    assert_eq!(
        snapshot.tentative_words,
        vec![
            word("alpha", 100, Some(500)),
            word("beta", 500, Some(800)),
            word("later", 800, None),
        ]
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn retained_words_commit_at_harvest() {
    // Retained words are real open words: the endpoint harvest commits
    // them like any other.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁beta", "▁gamma"],
        &[0.1, 0.5, 0.9],
    )));
    protocol.revise_window(&seg(&["▁one", "▁two"], &[0.2, 0.4]), 0);

    protocol.harvest();
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "one two gamma");
    let starts: Vec<u64> = snapshot
        .committed_words
        .iter()
        .map(|word| word.start_ms)
        .collect();
    assert_eq!(starts, vec![200, 400, 900]);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn junction_bridges_when_reading_count_differs_from_zone() {
    // Junction geometry regression: the reading→retained-tail bridge must
    // target `head + reading.len()` in the SPLICED vec, not the pre-splice
    // zone edge `tail` — the two only coincide when the reading's word
    // count matches the replaced zone width. Here the window front sits
    // at 300 ms, so alpha is a retained prefix, the replaced zone holds
    // ONE open word (beta), and the reading carries TWO words: zone
    // width 1 ≠ reading count 2.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁beta", "▁gamma"],
        &[0.1, 0.5, 0.9],
    )));

    // base 300: one@350, two@450 → reach 450 + 250 = limit 700. beta@500
    // is replaced; gamma@900 is beyond reach and RETAINED. With the
    // buggy `tail` index the bridge lands at the (already closed)
    // one→two boundary instead of closing the dangling `two.end_ms`.
    let pass = seg(&["▁one", "▁two"], &[0.05, 0.15]);
    assert_eq!(
        protocol.revise_window(&pass, 300),
        ReviseOutcome::TentativeReplaced
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "alpha one two gamma");
    assert_eq!(
        snapshot.tentative_words,
        vec![
            word("alpha", 100, Some(500)),
            word("one", 350, Some(450)),
            word("two", 450, Some(900)),
            word("gamma", 900, None),
        ]
    );
    // The mismatch junction: the last reading word is bridged to the
    // first retained word's start; the retained word keeps `None`.
    assert_eq!(snapshot.tentative_words[2].end_ms, Some(900));
    assert_eq!(snapshot.tentative_words[3].end_ms, None);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn retention_does_not_disturb_committed_hysteresis() {
    // The hysteresis compares the COMMITTED region only: pass A retains
    // "fresh" beyond its reach, and pass B (whose reading covers it) must
    // still land the two-pass committed correction — retention never
    // enters the streak input.
    let mut protocol = committed_misspelling();
    protocol.ingest(Some(&seg(&["▁fresh"], &[0.5]))); // fresh@1860

    // Pass A: short reading, fresh retained, the proposal is stored.
    let short = seg(&["▁steady"], &[0.1]);
    assert_eq!(
        protocol.revise_window(&short, 0),
        ReviseOutcome::TentativeReplaced
    );
    assert_eq!(protocol.snapshot().tentative, "fresh");

    // Pass B: the same committed correction, now covering fresh@1860.
    let full = seg(&["▁steady", "▁fresh"], &[0.1, 1.86]);
    assert_eq!(
        protocol.revise_window(&full, 0),
        ReviseOutcome::CommittedRevised,
        "the streak survived the retained open word"
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady");
    assert_eq!(snapshot.tentative, "fresh");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

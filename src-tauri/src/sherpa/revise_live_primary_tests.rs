// Unit tests for the LIVE-STREAM-PRIMARY division of labor: the open
// segment is owned by the live stream (`ingest`), a re-decode pass never
// reads or writes it, and live growth continues between and after passes.
// Included from revise.rs together with revise_tests.rs and
// revise_policy_tests.rs; the shared helpers (seg/word/assertions,
// committed_misspelling) live in revise_tests.rs, spliced into the same
// module scope first — its `use super::*;` glob covers this file too, so
// none is repeated here.

#[test]
fn covering_pass_leaves_open_words_verbatim() {
    // A pass whose reading covers every open word still must not touch
    // them: the live stream's reading (text AND timings) stays on display.
    // This is the regression test for the pre-fix open-half replacement,
    // which made display growth pass-driven (the mid-speech stall).
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(
        &["▁alpha", "▁beta", "▁gamma"],
        &[0.1, 0.5, 0.9],
    )));
    let before = protocol.snapshot();

    // Full-coverage reading that disagrees with every open word.
    let full = seg(&["▁one", "▁too", "▁gama"], &[0.2, 0.4, 0.9]);
    assert_eq!(
        protocol.revise_window(&full, 0),
        ReviseOutcome::NoChange
    );
    assert_eq!(protocol.snapshot(), before, "open words untouched");
    assert_monotonic(&protocol.snapshot());
    assert_join_invariant(&protocol.snapshot());
}

#[test]
fn pass_window_front_past_open_words_leaves_them_alone() {
    // Head case: the window front sits PAST the open words. The old design
    // retained them ahead of the install; live-primary simply never reads
    // them — same observable, by construction.
    let mut protocol = StreamProtocol::new();
    protocol.ingest(Some(&seg(&["▁alpha", "▁beta"], &[0.1, 0.5])));

    let pass = seg(&["▁later"], &[0.2]); // base 600 → later@800
    assert_eq!(
        protocol.revise_window(&pass, 600),
        ReviseOutcome::NoChange
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "alpha beta");
    assert_eq!(
        snapshot.tentative_words,
        vec![word("alpha", 100, Some(500)), word("beta", 500, None)]
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn live_growth_continues_between_and_after_passes() {
    // The display advances at the LIVE cadence while passes run: ingest
    // folds new tokens after a pass (cursor never retired), and a harvest
    // commits whatever the live stream built — including words a pass
    // never saw.
    let mut protocol = committed_misspelling();
    protocol.ingest(Some(&seg(&["▁fresh"], &[0.5]))); // fresh@1860
    assert_eq!(protocol.snapshot().tentative, "fresh");

    // A pass runs over the window; it does not suppress the live stream.
    assert_eq!(
        protocol.revise_window(&seg(&["▁steady", "▁fresh"], &[0.1, 1.86]), 0),
        ReviseOutcome::NoChange
    );
    protocol.ingest(Some(&seg(&["▁fresh", "▁air"], &[0.5, 0.9])));
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "fresh air");
    assert_eq!(snapshot.tentative_words.len(), 2);

    // The harvest commits the LIVE words (not the pass's reading).
    protocol.harvest();
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.tentative, "");
    let committed: Vec<&str> = snapshot
        .committed_words
        .iter()
        .map(|w| w.text.as_str())
        .collect();
    assert_eq!(committed, vec!["stedy", "fresh", "air"]);
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn open_classified_pass_additions_are_dropped_not_queued() {
    // A pass hears a word near the boundary that the live stream has not
    // emitted yet (or mis-timed): start ≥ segment_offset → OPEN class →
    // DROPPED. Nothing is deferred into the open half and nothing is
    // queued — the worst case is a boundary word keeping its live reading
    // until a post-harvest revision, never a suppression.
    let mut protocol = committed_misspelling(); // segment offset 1360
    // The pass adds "ghost" at 1400 (≥ 1360 → open class) after the
    // committed correction.
    let proposal = seg(&["▁steady", "▁ghost"], &[0.1, 1.4]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::NoChange
    );
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady", "open-classified addition dropped");
    assert_eq!(snapshot.tentative, "");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn deferred_pass_changes_nothing_and_ingest_stays_alive() {
    // A committed correction that clears the text gate but not yet the
    // hysteresis streak changes nothing display-wise — and the live ingest
    // cursor keeps counting (the pre-fix pass retired it, freezing the
    // display until the next harvest).
    let mut protocol = committed_misspelling();
    let proposal = seg(&["▁steady"], &[0.1]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::NoChange
    );
    // Live growth still folds right after the deferred pass.
    assert!(protocol.ingest(Some(&seg(&["▁next"], &[0.9]))));
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "stedy");
    assert_eq!(snapshot.tentative, "next");
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

#[test]
fn pass_only_revises_committed_before_the_boundary() {
    // A committed word (start < segment_offset) inside the window is the
    // only thing a pass can rewrite; words the live stream owns (≥ the
    // boundary) are invisible to it even when the reading disagrees.
    let mut protocol = committed_misspelling(); // stedy@100, offset 1360
    protocol.ingest(Some(&seg(&["▁tail"], &[0.7]))); // tail@2060 (live)

    // The reading (window 0, so ts maps straight onto the absolute
    // timeline) "corrects" BOTH words; only the committed one may move —
    // tale@2060 ≥ boundary → open class → dropped.
    let proposal = seg(&["▁steady", "▁tale"], &[0.1, 2.06]);
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::NoChange
    );
    assert_eq!(
        protocol.revise_window(&proposal, 0),
        ReviseOutcome::CommittedRevised
    );
    let snapshot = protocol.snapshot();
    assert_eq!(snapshot.committed, "steady");
    assert_eq!(snapshot.tentative, "tail");
    assert_eq!(
        snapshot.tentative_words[0].start_ms, 2_060,
        "the live word keeps its live-clock timing"
    );
    assert_monotonic(&snapshot);
    assert_join_invariant(&snapshot);
}

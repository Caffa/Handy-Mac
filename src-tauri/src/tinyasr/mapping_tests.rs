//! Canned synthetic [`tinyasr::Event`] streams drive the display state
//! machine — no model, no network, no audio. Locks the tracker's mapping
//! contract: commit-then-partial ordering, tentative replacement, join
//! spacing, ms rounding, `end_ms` on the still-open word, Replace semantics
//! and event diagnostics ignored.

use super::engine::TinyasrTracker;
use crate::sherpa::protocol::StreamSnapshot;

fn word(text: &str, start: f32, end: f32, join: bool) -> tinyasr::Word {
    tinyasr::Word {
        text: text.to_string(),
        start,
        end,
        join,
    }
}

fn drain(tracker: &mut TinyasrTracker, events: Vec<tinyasr::Event>) -> StreamSnapshot {
    tracker.on_events(events.into_iter())
}

#[test]
fn commit_then_partial_ordered_into_tiers() {
    let mut tracker = TinyasrTracker::new();
    let snapshot = drain(
        &mut tracker,
        vec![
            tinyasr::Event::Commit(vec![word("Hello", 0.0, 1.0, false)]),
            tinyasr::Event::Partial {
                open: vec![word("world", 1.4, 2.0, false)],
                tail: vec![word("again", 2.1, 2.4, false)],
            },
        ],
    );
    assert_eq!(snapshot.committed, "Hello");
    assert_eq!(snapshot.tentative, "world again");
    assert_eq!(snapshot.committed_words.len(), 1);
    assert_eq!(snapshot.committed_words[0].start_ms, 0);
    assert_eq!(snapshot.committed_words[0].end_ms, Some(1000));
    // Tentative tier: all words present, last (still-open) end unclaimed.
    assert_eq!(snapshot.tentative_words.len(), 2);
    assert_eq!(snapshot.tentative_words[0].end_ms, Some(2000));
    assert_eq!(snapshot.tentative_words[1].end_ms, None);
}

#[test]
fn next_partial_replaces_tentative_wholesale() {
    let mut tracker = TinyasrTracker::new();
    drain(
        &mut tracker,
        vec![tinyasr::Event::Partial {
            open: vec![word("stale", 0.0, 1.0, false)],
            tail: vec![word("guessy", 1.0, 1.4, false)],
        }],
    );
    let snapshot = drain(
        &mut tracker,
        vec![tinyasr::Event::Partial {
            open: vec![word("better", 0.0, 1.8, false)],
            tail: Vec::new(),
        }],
    );
    assert!(snapshot.committed.is_empty());
    assert_eq!(snapshot.tentative, "better");
    assert_eq!(snapshot.tentative_words.len(), 1);
    assert_eq!(snapshot.tentative_words[0].start_ms, 0);
}

#[test]
fn commit_displaces_tentative() {
    let mut tracker = TinyasrTracker::new();
    drain(
        &mut tracker,
        vec![tinyasr::Event::Partial {
            open: vec![word("open", 0.5, 1.0, false)],
            tail: Vec::new(),
        }],
    );
    let snapshot = drain(
        &mut tracker,
        vec![tinyasr::Event::Commit(vec![word("Done.", 0.5, 1.0, false)])],
    );
    assert_eq!(snapshot.committed, "Done.");
    assert!(snapshot.tentative.is_empty());
    assert!(snapshot.tentative_words.is_empty());
}

#[test]
fn join_spacing_space_unless_glued() {
    let mut tracker = TinyasrTracker::new();
    let snapshot = drain(
        &mut tracker,
        vec![tinyasr::Event::Commit(vec![
            word("Hello", 0.0, 0.5, false),
            // join=true: punctuation glues without a leading space.
            word(",", 0.5, 0.6, true),
            word("then", 0.6, 1.0, false),
            word("-", 1.0, 1.1, true),
        ])],
    );
    assert_eq!(snapshot.committed, "Hello, then-");
    // The first word of a tier never takes a leading space.
    assert_eq!(snapshot.committed_words[0].text, "Hello");
}

#[test]
fn seconds_round_to_milliseconds_by_truncation() {
    let mut tracker = TinyasrTracker::new();
    let snapshot = drain(
        &mut tracker,
        vec![tinyasr::Event::Commit(vec![word(
            "timing", 1.235, 2.4899, false,
        )])],
    );
    assert_eq!(snapshot.committed_words[0].start_ms, 1235);
    assert_eq!(snapshot.committed_words[0].end_ms, Some(2489));
}

#[test]
fn all_committed_words_keep_their_ends() {
    let mut tracker = TinyasrTracker::new();
    let snapshot = drain(
        &mut tracker,
        vec![
            tinyasr::Event::Commit(vec![word("first", 0.0, 1.0, false)]),
            tinyasr::Event::Commit(vec![word("second", 1.2, 2.0, false)]),
        ],
    );
    // Committed words are final — none of them is "still open".
    assert_eq!(snapshot.committed_words[0].end_ms, Some(1000));
    assert_eq!(snapshot.committed_words[1].end_ms, Some(2000));
    assert!(snapshot.tentative_words.is_empty());
}

#[test]
fn replace_rewrites_committed_state_wholesale() {
    let mut tracker = TinyasrTracker::new();
    drain(
        &mut tracker,
        vec![tinyasr::Event::Commit(vec![word(
            "original", 0.0, 1.0, false,
        )])],
    );
    let snapshot = drain(
        &mut tracker,
        vec![tinyasr::Event::Replace(vec![
            word("Re", 0.0, 0.4, false),
            word("-", 0.4, 0.5, true),
            word("written", 0.5, 1.0, true),
        ])],
    );
    // Wholesale rewrite, not an append.
    assert_eq!(snapshot.committed, "Re-written");
    assert_eq!(snapshot.committed_words.len(), 3);
    assert_eq!(snapshot.committed_words[2].start_ms, 500);
}

#[test]
fn eou_events_are_diagnostics_only() {
    let mut tracker = TinyasrTracker::new();
    let before = drain(&mut tracker, Vec::new());
    let after = drain(
        &mut tracker,
        vec![
            tinyasr::Event::Eou { at: 1.0, p: 0.9 },
            tinyasr::Event::Language("en".to_string()),
        ],
    );
    assert_eq!(before, after);
}

#[test]
fn change_gate_drops_identical_repeats() {
    let mut tracker = TinyasrTracker::new();
    // First snapshot from a fresh tracker always emits (nothing recorded yet).
    let first = drain(
        &mut tracker,
        vec![tinyasr::Event::Partial {
            open: vec![word("hello", 0.0, 1.0, false)],
            tail: Vec::new(),
        }],
    );
    assert!(tracker.snapshot_if_changed(first).is_some());
    // Identical repeat (same committed+tentative): nothing new to show.
    let repeat = drain(&mut tracker, Vec::new());
    assert!(tracker.snapshot_if_changed(repeat).is_none());
    // Tentative growth passes the gate and re-arms the comparison.
    let grown = drain(
        &mut tracker,
        vec![tinyasr::Event::Partial {
            open: vec![word("hello", 0.0, 1.0, false)],
            tail: vec![word("world", 1.0, 1.5, false)],
        }],
    );
    assert!(tracker.snapshot_if_changed(grown).is_some());
    // The gate compares against the LATEST emission, not the first.
    let repeat_after_growth = drain(&mut tracker, Vec::new());
    assert!(tracker.snapshot_if_changed(repeat_after_growth).is_none());
}

#[test]
fn tinyasr_model_ids_match_the_registry_family() {
    assert!(crate::tinyasr::is_tinyasr_model_id(
        "dkaraush/tinyasr-en-ru-uk"
    ));
    assert!(crate::tinyasr::is_tinyasr_model_id(
        "dkaraush/tinyasr-uz_cyrillic"
    ));
    // No prefixes: exact family only.
    assert!(!crate::tinyasr::is_tinyasr_model_id("dkaraush/tinyasr"));
    assert!(!crate::tinyasr::is_tinyasr_model_id("dkaraush/other"));
    assert!(!crate::tinyasr::is_tinyasr_model_id(
        "csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06"
    ));
}

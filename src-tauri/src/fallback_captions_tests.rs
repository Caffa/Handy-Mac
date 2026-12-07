// Unit tests for the batch-fallback caption seam state machine.
//
// Split from fallback_captions.rs to keep that module under 500 lines
// (repo precedent: `include!`-style test modules, see sherpa/protocol.rs
// / protocol_tests.rs). The fixtures are the spec — each scripted word
// sequence mirrors a real session shape from
// research/batch-fallback-caption-seam-plan.md §4 M1.

use super::*;

const W: usize = WINDOW_SAMPLES;

/// Build a word list from a space-separated fixture string.
fn words(text: &str) -> Vec<String> {
    tokenize(text)
}

/// The full display text (committed + tentative, word-normalized join).
fn assert_display(snap: &SeamSnapshot, expected: &str) -> String {
    let combined = snap
        .committed
        .split_whitespace()
        .chain(snap.tentative.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(combined, expected, "display text mismatch");
    combined
}

// ─── Helper units ────────────────────────────────────────────────────────

#[test]
fn tokenize_splits_on_whitespace_and_keeps_punctuation() {
    assert_eq!(
        tokenize("hello, world! big "),
        vec!["hello,", "world!", "big"]
    );
    assert_eq!(tokenize("  a\tb\n c  "), vec!["a", "b", "c"]);
    assert!(tokenize("   ").is_empty());
}

#[test]
fn normalize_word_mirrors_frontend_normalize_key() {
    assert_eq!(normalize_word("Hello"), "hello");
    assert_eq!(normalize_word("WORLD!"), "world");
    assert_eq!(normalize_word("okay,"), "okay");
    // Multiple trailing marks stripped (trim_end_matches semantics), like
    // the frontend's /[.,!?:;]+$/.
    assert_eq!(normalize_word("Really?!"), "really");
    assert_eq!(normalize_word("mid.dle"), "mid.dle");
}

#[test]
fn suffix_prefix_match_finds_longest_agreeing_suffix() {
    let open = words("A B C D E F G H");
    let fresh = words("C D E F G H X Y");
    assert_eq!(suffix_prefix_match(&open, &fresh, 0), 6);
    // Wobble variant: skipping one leading word extends the match.
    let wobbled = words("Z C D E F G H X");
    assert_eq!(suffix_prefix_match(&open, &wobbled, 0), 0);
    assert_eq!(suffix_prefix_match(&open, &wobbled, 1), 6);
    // Fully diverged readings match nothing.
    assert_eq!(suffix_prefix_match(&open, &words("p q r s t u v w"), 0), 0);
}

#[test]
fn suffix_anchor_append_uses_longest_rightmost_anchor() {
    // Anchor of 3 ("d e f") found in the fresh reading → append its tail.
    let mut open = words("a b c d e f");
    suffix_anchor_append(&mut open, &words("q r d e f x y"));
    assert_eq!(open, words("a b c d e f x y"));

    // Repeated anchor text: rightmost occurrence wins (fewest appended).
    let mut open = words("a b c end");
    suffix_anchor_append(&mut open, &words("end mid end tail"));
    assert_eq!(open, words("a b c end tail"));

    // No anchor anywhere → freeze (append nothing).
    let mut open = words("a b c d e f");
    suffix_anchor_append(&mut open, &words("p q r s t u v w"));
    assert_eq!(open, words("a b c d e f"));

    // Anchor search only inspects the last ≤5 words of open: "start" is
    // outside the anchor window, so only the "e f" pair anchors.
    let mut open = words("start b c d e f");
    suffix_anchor_append(&mut open, &words("start e f g"));
    assert_eq!(open, words("start b c d e f g"));
}

// ─── Scripted fixtures (the spec) ────────────────────────────────────────

/// 1. speech_len < window across N decodes → open = words each time,
///    committed empty.
#[test]
fn short_recording_never_commits() {
    let mut seam = FallbackCaptionsSeam::new();
    let steps = [
        (16_000, "alpha"),
        (80_000, "alpha beta"),
        (200_000, "alpha beta gamma"),
    ];
    for (speech_len, text) in steps {
        let snap = seam.on_decode(speech_len, text);
        assert_eq!(snap.committed, "");
        assert_eq!(snap.tentative, text);
    }
}

/// 2. open [A..H], words [C..H X Y] → commit [A B], tail [C..H X Y],
///    snapshot text = A B C D E F G H X Y (monotonic growth).
#[test]
fn stable_slide_commits_leaving_words() {
    let mut seam = FallbackCaptionsSeam::new();
    seam.on_decode(200_000, "A B C D E F G H");
    let snap = seam.on_decode(272_000, "C D E F G H X Y");
    assert_eq!(snap.committed, "A B");
    assert_eq!(snap.tentative, "C D E F G H X Y");
    assert_display(&snap, "A B C D E F G H X Y");
}

/// 3. words [Z C..H X] (Z = garbage window-edge re-decode) → w=1 match;
///    commit [A B] from open's old reading; display contains neither Z nor
///    a duplicate B.
#[test]
fn wobble_word_never_displays() {
    let mut seam = FallbackCaptionsSeam::new();
    seam.on_decode(200_000, "A B C D E F G H");
    let snap = seam.on_decode(272_000, "Z C D E F G H X");
    assert_eq!(snap.committed, "A B");
    let display = assert_display(&snap, "A B C D E F G H X");
    assert!(!display.contains('Z'));
}

/// 4. Force the cap (align_cut > carry + MAX_COMMIT_PER_TICK): un-committed
///    exited words stay at open's head, appear in tentative, and the next
///    tick drains them; the display never loses a previously-shown word.
#[test]
fn under_commit_carries_without_loss() {
    let mut seam = FallbackCaptionsSeam::new();
    // 20 words accumulate pre- and at-window-edge…
    seam.on_decode(200_000, "A B C D E F G H I J K L M N O P Q R S T");
    // …then the window slides past 14 of them in one tick: align_cut=14
    // binds the cap at 10.
    let snap = seam.on_decode(400_000, "O P Q R S T U V");
    assert_eq!(snap.committed, "A B C D E F G H I J");
    // Carried words K L M N stay displayed (at the open head).
    assert_eq!(snap.tentative, "K L M N O P Q R S T U V");
    assert_display(&snap, "A B C D E F G H I J K L M N O P Q R S T U V");

    // Next tick drains the carry: K..P commit, nothing was ever lost.
    let snap = seam.on_decode(560_000, "Q R S T U V W X");
    assert_eq!(snap.committed, "A B C D E F G H I J K L M N O P");
    assert_eq!(snap.tentative, "Q R S T U V W X");
    assert_display(&snap, "A B C D E F G H I J K L M N O P Q R S T U V W X");
}

/// 5. Divergent mid-window reading: open frozen (never blank, no commit),
///    genuinely-new tail appended via the ≤5-word anchor.
#[test]
fn weak_match_freezes_but_appends_new_tail() {
    let mut seam = FallbackCaptionsSeam::new();
    seam.on_decode(200_000, "A B C D E F G H");

    // Tick 1: fully diverged, no anchor → display freezes, nothing commits.
    let snap = seam.on_decode(300_000, "p q r s t u v w");
    assert_eq!(snap.committed, "");
    assert_eq!(snap.tentative, "A B C D E F G H");

    // Tick 2: diverged but the fresh reading contains the "G H" suffix
    // followed by new words → frozen head + appended tail, still no commit.
    let snap = seam.on_decode(380_000, "Q R S T G H M N");
    assert_eq!(snap.committed, "");
    assert_eq!(snap.tentative, "A B C D E F G H M N");
}

/// 6. Three consecutive weak ticks re-base the tail to the fresh reading;
///    committed survives the reset.
#[test]
fn three_weak_ticks_rebase_tail() {
    let mut seam = FallbackCaptionsSeam::new();
    seam.on_decode(200_000, "A B C D E F G H");
    // One strong tick to bank committed words.
    let snap = seam.on_decode(280_000, "C D E F G H X Y");
    assert_eq!(snap.committed, "A B");

    // Three weak ticks with divergent readings.
    seam.on_decode(300_000, "p q r s t u v");
    seam.on_decode(380_000, "m n o w x y z");
    let snap = seam.on_decode(460_000, "j k l m n o p");
    // Rebased: open = the fresh reading; committed kept.
    assert_eq!(snap.committed, "A B");
    assert_eq!(snap.tentative, "j k l m n o p");
}

/// 7. Property-style loop over randomized sliding sequences with stable
///    middles: committed never shrinks or rewrites, and every displayed
///    word survives (the combined reading only ever grows at the tail).
#[test]
fn committed_is_append_only() {
    const VOCAB: [&str; 30] = [
        "w00", "w01", "w02", "w03", "w04", "w05", "w06", "w07", "w08", "w09", "w10", "w11", "w12",
        "w13", "w14", "w15", "w16", "w17", "w18", "w19", "w20", "w21", "w22", "w23", "w24", "w25",
        "w26", "w27", "w28", "w29",
    ];
    let mut seam = FallbackCaptionsSeam::new();
    let mut rng: u64 = 0x1234_5678_9abc_def0;
    let mut next = |rng: &mut u64| -> usize {
        *rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*rng >> 33) % VOCAB.len() as u64) as usize
    };

    let mut history: Vec<String> = Vec::new();
    let mut speech_len: usize = 0;
    let mut prev_committed: Vec<String> = Vec::new();
    let mut prev_display: Vec<String> = Vec::new();

    for _tick in 0..60 {
        // The recording grows; the window reading is the tail of the
        // history (stable middle + new tail), like consecutive Parakeet
        // window decodes.
        speech_len += 16_000;
        history.push(VOCAB[next(&mut rng)].to_string());
        if speech_len % 32_000 == 0 {
            history.push(VOCAB[next(&mut rng)].to_string());
        }
        let window = 40.min(history.len());
        let reading = history[history.len() - window..].join(" ");
        let snap = seam.on_decode(speech_len, &reading);

        // committed is append-only: the previous committed word sequence is
        // a prefix of the new one.
        let committed: Vec<String> = snap
            .committed
            .split_whitespace()
            .map(String::from)
            .collect();
        assert!(
            committed.len() >= prev_committed.len()
                && committed[..prev_committed.len()] == prev_committed[..],
            "committed regressed at tick {_tick}: {prev_committed:?} -> {committed:?}"
        );

        // Nothing displayed is ever lost: the previous full display word
        // sequence is a prefix of the new one (stable middles — no
        // corrections in this fixture).
        let display: Vec<String> = snap
            .committed
            .split_whitespace()
            .chain(snap.tentative.split_whitespace())
            .map(String::from)
            .collect();
        assert!(
            display.len() >= prev_display.len()
                && display[..prev_display.len()] == prev_display[..],
            "display lost words at tick {_tick}: {prev_display:?} -> {display:?}"
        );

        prev_committed = committed;
        prev_display = display;
    }

    // The fixture actually exercised commits (speech ran well past the
    // window) — otherwise the assertions above are vacuous.
    assert!(prev_committed.len() > 10);
}

/// 8. Repeated words across the seam: the emitted strings are the frontend
///    fixtures — committed prefix stable across ticks, repeats preserved in
///    order (M3's assignCaptionKeys keys stay stable against these).
#[test]
fn repeated_words_keep_keys_stable_after_commit() {
    let mut seam = FallbackCaptionsSeam::new();
    let first = seam.on_decode(200_000, "the cat sat the the the on the mat");
    assert_eq!(first.committed, "");
    assert_eq!(first.tentative, "the cat sat the the the on the mat");

    let second = seam.on_decode(280_000, "sat the the the on the mat again");
    assert_eq!(second.committed, "the cat");
    assert_eq!(second.tentative, "sat the the the on the mat again");

    // Next tick: committed grows by append only; every "the" from the
    // earlier reading survives in the display in its original order.
    let third = seam.on_decode(380_000, "the the on the mat again now");
    assert_eq!(third.committed, "the cat sat the");
    assert_eq!(third.tentative, "the the on the mat again now");
    assert_display(&third, "the cat sat the the the on the mat again now");
}

/// 9a. reset() clears everything; the next recording starts fresh.
#[test]
fn reset_clears_all() {
    let mut seam = FallbackCaptionsSeam::new();
    seam.on_decode(200_000, "A B C D E F G H");
    let snap = seam.on_decode(280_000, "C D E F G H X Y");
    assert_eq!(snap.committed, "A B");

    seam.reset();
    let snap = seam.on_decode(16_000, "fresh start words here");
    assert_eq!(snap.committed, "");
    assert_eq!(snap.tentative, "fresh start words here");
}

/// 9b. An empty decode reading is NoChange: unchanged snapshot, state
///     untouched.
#[test]
fn empty_text_is_nochange() {
    let mut seam = FallbackCaptionsSeam::new();
    seam.on_decode(200_000, "A B C D E F G H");
    let before = seam.on_decode(280_000, "C D E F G H X Y");
    assert_eq!(before.committed, "A B");

    let snap = seam.on_decode(300_000, "   ");
    assert_eq!(snap, before);

    // State truly untouched: a subsequent real decode aligns against the
    // pre-empty reading.
    let snap = seam.on_decode(380_000, "E F G H X Y Z");
    assert_eq!(snap.committed, "A B C D");
    assert_eq!(snap.tentative, "E F G H X Y Z");
}

/// 10. CJK runs are single tokens (whitespace-run alignment granularity —
///     documented limitation); commit cycles work at run granularity and
///     the display is unaffected.
#[test]
fn cjk_runs_are_single_tokens() {
    assert_eq!(tokenize("你好世界"), vec!["你好世界"]);

    let mut seam = FallbackCaptionsSeam::new();
    let first = seam.on_decode(200_000, "你好 世界 今天 天气 很 好 真的 不错");
    assert_eq!(first.tentative, "你好 世界 今天 天气 很 好 真的 不错");

    // Window slides past the front runs: the leaving runs commit from
    // open's previous reading (run-granular alignment — a ≥6-run shared
    // middle, same rule as English words).
    let second = seam.on_decode(280_000, "今天 天气 很 好 真的 不错 朋友们");
    assert_eq!(second.committed, "你好 世界");
    assert_eq!(second.tentative, "今天 天气 很 好 真的 不错 朋友们");
    assert_display(&second, "你好 世界 今天 天气 很 好 真的 不错 朋友们");
}

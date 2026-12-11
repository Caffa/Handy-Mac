use super::*;
use crate::managers::transcription::StreamWordTiming;

fn word(text: &str, start_ms: u64, end_ms: u64, tentative: bool) -> StreamWordTiming {
    StreamWordTiming {
        text: text.to_string(),
        start_ms,
        end_ms: Some(end_ms),
        tentative,
    }
}

/// Token anchored at `stream_anchor_ms` on the raw stream-audio clock.
fn token_at(text: &str, chars_anchor: usize, stream_anchor_ms: u64) -> InjectedToken {
    InjectedToken {
        text: text.to_string(),
        chars_anchor,
        ms_anchor: 0,
        clip_anchor_ms: None,
        stream_anchor_ms: Some(stream_anchor_ms),
    }
}

/// Legacy token: no stream anchor, placement rides the char meter.
fn legacy_token(text: &str, chars_anchor: usize) -> InjectedToken {
    InjectedToken {
        text: text.to_string(),
        chars_anchor,
        ms_anchor: 0,
        clip_anchor_ms: None,
        stream_anchor_ms: None,
    }
}

#[test]
fn press_mid_sentence_lands_at_voice_cursor_in_tentative() {
    // The reported bug: tinyasr commits only at sentence ends, so the whole
    // open sentence lives in the tentative tier while the committed-prefix
    // char meter sits at 0 — legacy placement pins the token to the front.
    let committed = "First one.";
    let tentative = "please send the report";
    let words = [
        word("First", 0, 300, false),
        word("one.", 400, 600, false),
        word("please", 2_000, 2_300, true),
        word("send", 2_400, 2_700, true),
        word("the", 2_800, 3_000, true),
        word("report", 3_100, 3_400, true),
    ];
    let tokens = [token_at("[[T]]", 0, 2_500)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, ("First one.".to_string(), "please send [[T]] the report".to_string()));
    // Differs from the legacy committed-prefix splice that caused the bug.
    assert_ne!(out.0, splice_display(committed, &tokens));
}

#[test]
fn press_inside_committed_prefix_places_mid_tier() {
    let committed = "alpha beta gamma";
    let tentative = "delta follows";
    let words = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, false),
        word("gamma", 800, 1_200, false),
        word("delta", 2_000, 2_300, true),
        word("follows", 2_400, 2_700, true),
    ];
    let tokens = [token_at("[[T]]", 0, 500)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(
        out,
        ("alpha beta [[T]] gamma".to_string(), "delta follows".to_string())
    );
}

#[test]
fn press_before_first_word_lands_at_front_with_committed_text() {
    // Lead-in silence before the first word: the press sits before every
    // start_ms, so it lands at the very front of the visible text.
    let committed = "alpha beta";
    let tentative = "";
    let words = [
        word("alpha", 300, 600, false),
        word("beta", 700, 1_000, false),
    ];
    let tokens = [token_at("[[T]]", 0, 50)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, ("[[T]] alpha beta".to_string(), String::new()));
}

#[test]
fn press_before_first_word_lands_at_front_without_committed_text() {
    let committed = "";
    let tentative = "alpha beta";
    let words = [
        word("alpha", 2_000, 2_300, true),
        word("beta", 2_400, 2_700, true),
    ];
    let tokens = [token_at("[[T]]", 0, 50)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, (String::new(), "[[T]] alpha beta".to_string()));
}

#[test]
fn press_past_last_word_clamps_to_end_of_visible_text() {
    let committed = "alpha beta";
    let tentative = "gamma delta";
    let words = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, false),
        word("gamma", 2_000, 2_300, true),
        word("delta", 2_400, 2_700, true),
    ];
    let tokens = [token_at("[[T]]", 0, 99_999)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, ("alpha beta".to_string(), "gamma delta [[T]]".to_string()));
}

#[test]
fn mid_word_press_lands_after_that_word() {
    // A press inside the word in progress resolves to that word's own
    // start_ms: the token lands after it, not before.
    let committed = "alpha beta";
    let tentative = "gamma delta";
    let words = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, false),
        word("gamma", 2_000, 2_400, true),
        word("delta", 2_500, 2_800, true),
    ];
    let tokens = [token_at("[[T]]", 0, 2_200)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, ("alpha beta".to_string(), "gamma [[T]] delta".to_string()));
}

#[test]
fn press_in_pause_after_committed_sentence_appends_to_committed() {
    // Press at 1000 ms: past the committed sentence's last word (700) but
    // before the next tentative word (2000) — the token appends to the
    // committed tier.
    let committed = "alpha beta.";
    let tentative = "gamma delta";
    let words = [
        word("alpha", 0, 300, false),
        word("beta.", 400, 700, false),
        word("gamma", 2_000, 2_300, true),
        word("delta", 2_400, 2_700, true),
    ];
    let tokens = [token_at("[[T]]", 0, 1_000)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(
        out,
        ("alpha beta. [[T]]".to_string(), "gamma delta".to_string())
    );
}

#[test]
fn anchor_equal_to_start_ms_counts_that_word() {
    // Boundary: `start_ms <= anchor` is inclusive — a press exactly at a
    // word's start lands AFTER that word.
    let committed = "";
    let tentative = "alpha beta";
    let words = [
        word("alpha", 2_000, 2_300, true),
        word("beta", 2_400, 2_700, true),
    ];
    let tokens = [token_at("[[T]]", 0, 2_400)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, (String::new(), "alpha beta [[T]]".to_string()));
}

#[test]
fn cjk_unspaced_words_tile_and_place() {
    // CJK text has no whitespace: tiling still matches each word's chars
    // exactly at the cursor, and the token lands after the spoken word.
    let committed = "";
    let tentative = "你好世界";
    let words = [word("你好", 0, 300, true), word("世界", 300, 600, true)];
    let tokens = [token_at("[[T]]", 0, 200)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, (String::new(), "你好 [[T]] 世界".to_string()));
}

// --- Fallbacks: byte-identical legacy behavior ---

#[test]
fn no_words_falls_back_to_legacy_splice_with_tentative_passthrough() {
    let committed = "hello world";
    let tentative = " tail";
    let tokens = [token_at("[[T]]", 3, 1_000)];
    let out = splice_display_with_words(committed, tentative, None, &tokens);
    assert_eq!(
        out,
        (
            splice_display(committed, &tokens),
            tentative.to_string()
        )
    );
}

#[test]
fn empty_word_list_falls_back_to_legacy_splice() {
    let committed = "hello world";
    let tentative = " tail";
    let tokens = [token_at("[[T]]", 3, 1_000)];
    let out = splice_display_with_words(committed, tentative, Some(&[]), &tokens);
    assert_eq!(out, (splice_display(committed, &tokens), tentative.to_string()));
}

#[test]
fn untiled_text_mismatch_falls_back_to_legacy_splice() {
    let committed = "hello world";
    let tentative = " tail";
    // "alpha" cannot tile "hello world": mismatch degrades to legacy.
    let words = [word("alpha", 0, 300, false), word("tail", 1_000, 1_300, true)];
    let tokens = [token_at("[[T]]", 3, 1_000)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, (splice_display(committed, &tokens), tentative.to_string()));
}

#[test]
fn trailing_unexplained_text_falls_back_to_legacy_splice() {
    // The words tile only "alpha beta" but the committed text carries
    // unexplained trailing text: the tiling is rejected wholesale.
    let committed = "alpha beta extra";
    let tentative = "";
    let words = [word("alpha", 0, 300, false), word("beta", 400, 700, false)];
    let tokens = [token_at("[[T]]", 3, 500)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, (splice_display(committed, &tokens), tentative.to_string()));
}

#[test]
fn no_tokens_returns_inputs_byte_identical() {
    let committed = "alpha beta";
    let tentative = "gamma delta";
    let words = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, false),
        word("gamma", 2_000, 2_300, true),
        word("delta", 2_400, 2_700, true),
    ];
    let out = splice_display_with_words(committed, tentative, Some(&words), &[]);
    assert_eq!(
        out,
        (committed.to_string(), tentative.to_string())
    );
}

// --- Multi-token ordering and stability ---

#[test]
fn press_order_kept_across_tiers() {
    // First click anchors in the committed tier, second in the tentative
    // tier; reading order (committed then tentative) preserves click order.
    let committed = "alpha beta";
    let tentative = "gamma delta";
    let words = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, false),
        word("gamma", 2_000, 2_300, true),
        word("delta", 2_400, 2_700, true),
    ];
    let tokens = [token_at("[[T1]]", 0, 500), token_at("[[T2]]", 0, 2_100)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(
        out,
        ("alpha beta [[T1]]".to_string(), "gamma [[T2]] delta".to_string())
    );
}

#[test]
fn same_anchor_keeps_click_order() {
    let committed = "";
    let tentative = "alpha beta";
    let words = [
        word("alpha", 0, 300, true),
        word("beta", 400, 700, true),
    ];
    // Both presses at 350 ms resolve after "alpha": the copy cursor keeps
    // the second token behind the first.
    let tokens = [token_at("[[T1]]", 0, 350), token_at("[[T2]]", 0, 350)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, (String::new(), "alpha [[T1]] [[T2]] beta".to_string()));
}

#[test]
fn token_without_stream_anchor_keeps_legacy_index() {
    // Tokens recorded before the stream anchor existed ride the char meter
    // even when usable timings are present.
    let committed = "hello world";
    let tentative = " tail";
    let words = [
        word("hello", 0, 300, false),
        word("world", 400, 700, false),
        word("tail", 1_000, 1_300, true),
    ];
    let tokens = [legacy_token("[[T]]", 6)];
    let out = splice_display_with_words(committed, tentative, Some(&words), &tokens);
    assert_eq!(out, ("hello [[T]] world".to_string(), " tail".to_string()));
}

#[test]
fn position_stable_as_text_grows() {
    // Every emission re-splices the grown base with the same tokens: the
    // anchor maps to the same word regardless of how much newer text
    // followed the press.
    let words_first = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, true),
        word("gamma", 800, 1_200, true),
    ];
    let tokens = [token_at("[[T]]", 0, 500)];
    let first = splice_display_with_words("alpha", "beta gamma", Some(&words_first), &tokens);
    assert_eq!(first, ("alpha".to_string(), "beta [[T]] gamma".to_string()));

    let words_grown = [
        word("alpha", 0, 300, false),
        word("beta", 400, 700, true),
        word("gamma", 800, 1_200, true),
        word("delta", 1_300, 1_600, true),
        word("epsilon", 1_700, 2_000, true),
    ];
    let grown = splice_display_with_words(
        "alpha",
        "beta gamma delta epsilon",
        Some(&words_grown),
        &tokens,
    );
    assert_eq!(
        grown,
        ("alpha".to_string(), "beta [[T]] gamma delta epsilon".to_string())
    );
}

#[test]
fn tentative_to_committed_promotion_keeps_token_after_same_word() {
    // The anchor maps to a word, not a tier position: when the engine later
    // promotes the sentence into the committed tier, re-splicing the new
    // base keeps the token after the same word.
    let words_tentative = [word("alpha", 0, 300, true), word("beta", 400, 700, true)];
    let tokens = [token_at("[[T]]", 0, 350)];
    let before = splice_display_with_words("", "alpha beta", Some(&words_tentative), &tokens);
    assert_eq!(before, (String::new(), "alpha [[T]] beta".to_string()));

    let words_committed = [word("alpha", 0, 300, false), word("beta", 400, 700, false)];
    let after = splice_display_with_words("alpha beta", "", Some(&words_committed), &tokens);
    assert_eq!(after, ("alpha [[T]] beta".to_string(), String::new()));
}

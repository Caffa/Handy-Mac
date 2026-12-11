use std::sync::atomic::Ordering;

use super::*;

#[test]
fn begin_replaces_stale_session() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    let _ = reg.record_token("old");
    reg.begin("s2".to_string(), None);
    // The stale token is gone; the new session starts empty.
    assert!(reg.tokens_for_display().is_empty());
    reg.finalize(&"s2".to_string());
    let (tokens, _) = reg.take_final(&"s2".to_string()).unwrap();
    assert!(tokens.is_empty());
}

#[test]
fn begin_resets_display_meter() {
    let reg = VoiceInsertRegistry::new();
    reg.note_display_chars(500);
    reg.begin("s1".to_string(), None);
    reg.finalize(&"s1".to_string());
    let (_, totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(totals.total_chars, 0);
}

#[test]
fn finalize_freezes_totals_and_rejects_later_tokens() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_chars(42);
    assert!(reg.record_token("mid").is_ok());
    reg.finalize(&"s1".to_string());
    assert!(reg.record_token("late").is_err());
    assert!(reg.tokens_for_display().is_empty());
    let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].text, "mid");
    assert_eq!(tokens[0].chars_anchor, 42);
    assert_eq!(totals.total_chars, 42);
}

#[test]
fn take_drains_and_clears() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    let _ = reg.record_token("a");
    reg.finalize(&"s1".to_string());
    assert!(reg.take_final(&"s1".to_string()).is_some());
    // Second take: nothing left.
    assert!(reg.take_final(&"s1".to_string()).is_none());
}

#[test]
fn record_rejected_without_active_session() {
    let reg = VoiceInsertRegistry::new();
    assert_eq!(reg.record_token("nope"), Err(RegistryError::NotRecording));
}

#[test]
fn token_cap_rejects_past_max() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    for i in 0..MAX_TOKENS_PER_SESSION {
        assert!(
            reg.record_token(&format!("t{i}")).is_ok(),
            "token {i} rejected early"
        );
    }
    assert_eq!(reg.record_token("overflow"), Err(RegistryError::BufferFull));
    // The buffer holds exactly the cap.
    reg.finalize(&"s1".to_string());
    let (tokens, _) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens.len(), MAX_TOKENS_PER_SESSION);
}

#[test]
fn record_token_immediately_after_begin_sees_meter_zero() {
    // Companion to begin()'s ordering-invariant doc: the meter reset is
    // covered by the `inner` lock, so the first token of a new session
    // always anchors at 0 chars even if the previous recording's meter
    // was already advanced.
    let reg = VoiceInsertRegistry::new();
    reg.note_display_chars(500);
    reg.begin("s1".to_string(), None);
    reg.record_token("first").unwrap();
    let tokens = reg.tokens_for_display();
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].chars_anchor, 0);
    assert!(tokens[0].ms_anchor < 5_000);
}

#[test]
fn take_final_rejects_session_mismatch() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    let _ = reg.record_token("a");
    reg.finalize(&"s1".to_string());
    assert!(reg.take_final(&"other".to_string()).is_none());
    // The s1 buffer is untouched by the mismatched take.
    assert!(reg.take_final(&"s1".to_string()).is_some());
}

#[test]
fn display_meter_is_monotonic_max() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_chars(100);
    reg.note_display_chars(40); // batch fallback shrink — ignored
    reg.note_display_chars(80); // still below max — ignored
    reg.finalize(&"s1".to_string());
    let (_, totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(totals.total_chars, 100);
}

// --- Display-base cache and insert refresh ---

#[test]
fn record_token_refresh_splices_from_cached_base() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_base("hello world", " and counting", None);
    reg.note_display_chars(6);
    let refresh = reg.record_token_with_refresh("[[T]]").unwrap();
    assert_eq!(
        refresh,
        Some(("hello [[T]] world".to_string(), " and counting".to_string()))
    );
}

#[test]
fn record_token_refresh_is_none_without_cached_base() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_chars(6);
    // No emission ran since begin: no base to re-splice from.
    assert_eq!(reg.record_token_with_refresh("[[T]]").unwrap(), None);
}

#[test]
fn repeated_records_do_not_duplicate_tokens_in_refresh() {
    // The base stays raw: every refresh re-splices the same base with
    // all tokens, so tokens neither accumulate inside the base nor
    // double-insert.
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_base("hello world", "", None);
    reg.note_display_chars(6);
    assert_eq!(
        reg.record_token_with_refresh("[[T1]]").unwrap(),
        Some(("hello [[T1]] world".to_string(), String::new()))
    );
    reg.note_display_chars(6);
    assert_eq!(
        reg.record_token_with_refresh("[[T2]]").unwrap(),
        Some(("hello [[T1]] [[T2]] world".to_string(), String::new()))
    );
}

#[test]
fn begin_clears_the_display_base() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_base("old text", "", None);
    reg.begin("s2".to_string(), None);
    reg.note_display_chars(4);
    // The new session has no base: no refresh.
    assert_eq!(reg.record_token_with_refresh("[[T]]").unwrap(), None);
}

#[test]
fn refresh_rejected_after_finalize() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_base("hello world", "", None);
    reg.finalize(&"s1".to_string());
    assert_eq!(
        reg.record_token_with_refresh("[[T]]"),
        Err(RegistryError::NotRecording)
    );
}

// --- Audio clip anchors (capture control) ---

/// An unarmed capture control with `samples` already pushed into the
/// processed clip (tests the armed gate, not the buffer contents).
fn capture_with(samples: usize) -> Arc<CaptureControl> {
    let capture = Arc::new(CaptureControl::new(0, false));
    if samples > 0 {
        capture.processed.lock().extend(vec![0.0f32; samples]);
    }
    capture
}

/// An armed capture control whose processed clip holds `samples` of
/// audio: `arm()` runs first (it clears `processed` for the fresh
/// recording), then `samples` accumulate while armed — the shape a real
/// recording produces (arm → VAD appends → press).
fn armed_capture_with(samples: usize) -> Arc<CaptureControl> {
    let capture = capture_with(0);
    capture.arm("test");
    if samples > 0 {
        capture.processed.lock().extend(vec![0.0f32; samples]);
    }
    capture
}

#[test]
fn armed_capture_anchors_press_in_clip_ms() {
    // ⑩ Armed capture with one second of processed audio: the press
    // anchors at 1000 clip ms alongside the legacy anchors.
    let reg = VoiceInsertRegistry::new();
    let capture = armed_capture_with(16_000);
    reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
    assert!(reg.record_token("voice").is_ok());
    reg.finalize(&"s1".to_string());
    let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens[0].clip_anchor_ms, Some(1_000));
    assert!(tokens[0].ms_anchor < 5_000);
    // Nothing stamped yet: totals keep the clip fields empty.
    assert_eq!(totals.total_clip_ms, None);
    assert_eq!(totals.leading_pad_ms, 0);
}

#[test]
fn unarmed_capture_degrades_to_none_clip_anchor() {
    // ⑪ A capture control that is not armed (or no capture at all)
    // leaves the clip anchor None; legacy anchors still land.
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), Some(capture_with(16_000)));
    assert!(reg.record_token("voice").is_ok());
    reg.finalize(&"s1".to_string());
    let (tokens, _totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens[0].clip_anchor_ms, None);

    reg.begin("s2".to_string(), None);
    assert!(reg.record_token("plain").is_ok());
    reg.finalize(&"s2".to_string());
    let (tokens, totals) = reg.take_final(&"s2".to_string()).unwrap();
    assert_eq!(tokens[0].clip_anchor_ms, None);
    assert_eq!(totals.total_clip_ms, None);
    assert_eq!(totals.leading_pad_ms, 0);
}

#[test]
fn finalize_reads_stamped_clip_totals_and_pad() {
    // ⑫ The stop path's stamps freeze into the finalized totals.
    let reg = VoiceInsertRegistry::new();
    let capture = armed_capture_with(16_000);
    reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
    assert!(reg.record_token("mid").is_ok());
    capture
        .final_clip_ms
        .store(2_500, Ordering::Release);
    capture
        .leading_pad_ms
        .store(1_500, Ordering::Release);
    reg.finalize(&"s1".to_string());
    let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens[0].clip_anchor_ms, Some(1_000));
    assert_eq!(totals.total_clip_ms, Some(2_500));
    assert_eq!(totals.leading_pad_ms, 1_500);
}

#[test]
fn zero_clip_stamp_degrades_to_none() {
    // ⑬ Without a stamp (0) the finalized totals degrade to None — the
    // splice falls back to the legacy anchors — while the pad (0) still
    // reads through.
    let reg = VoiceInsertRegistry::new();
    let capture = armed_capture_with(16_000);
    reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
    assert!(reg.record_token("mid").is_ok());
    capture
        .leading_pad_ms
        .store(750, Ordering::Release);
    reg.finalize(&"s1".to_string());
    let (_, totals) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(totals.total_clip_ms, None);
    assert_eq!(totals.leading_pad_ms, 750);
}

// --- Stream anchor (raw router-feed samples) ---

#[test]
fn armed_capture_anchors_press_in_stream_ms() {
    // 32 000 raw samples fed to the router while armed = 2 000 ms on the
    // stream clock the word timings use.
    let reg = VoiceInsertRegistry::new();
    let capture = armed_capture_with(0);
    capture.stream_fed_samples.store(32_000, Ordering::Relaxed);
    reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
    assert!(reg.record_token("voice").is_ok());
    reg.finalize(&"s1".to_string());
    let (tokens, _) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens[0].stream_anchor_ms, Some(2_000));
}

#[test]
fn unarmed_capture_degrades_to_none_stream_anchor() {
    // Same gate as the clip anchor: not armed (or no capture at all) →
    // no stream anchor.
    let reg = VoiceInsertRegistry::new();
    let capture = capture_with(0);
    capture.stream_fed_samples.store(32_000, Ordering::Relaxed);
    reg.begin("s1".to_string(), Some(capture));
    assert!(reg.record_token("voice").is_ok());
    reg.finalize(&"s1".to_string());
    let (tokens, _) = reg.take_final(&"s1".to_string()).unwrap();
    assert_eq!(tokens[0].stream_anchor_ms, None);

    reg.begin("s2".to_string(), None);
    assert!(reg.record_token("plain").is_ok());
    reg.finalize(&"s2".to_string());
    let (tokens, _) = reg.take_final(&"s2".to_string()).unwrap();
    assert_eq!(tokens[0].stream_anchor_ms, None);
}

/// Word timings for the tiled base "alpha beta": both words committed.
fn alpha_beta_words() -> Vec<crate::managers::transcription::StreamWordTiming> {
    vec![
        crate::managers::transcription::StreamWordTiming {
            text: "alpha".to_string(),
            start_ms: 0,
            end_ms: Some(300),
            tentative: false,
        },
        crate::managers::transcription::StreamWordTiming {
            text: "beta".to_string(),
            start_ms: 400,
            end_ms: Some(700),
            tentative: false,
        },
    ]
}

#[test]
fn refresh_uses_word_timings_not_the_char_meter() {
    // The char meter is deliberately left at 0 (legacy placement would pin
    // the token to the front); the stream anchor at 1000 ms maps after
    // "beta" through the word timings.
    let reg = VoiceInsertRegistry::new();
    let capture = armed_capture_with(0);
    capture.stream_fed_samples.store(16_000, Ordering::Relaxed);
    reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
    reg.note_display_base("alpha beta", "", Some(&alpha_beta_words()));
    reg.note_display_chars(0);
    let refresh = reg.record_token_with_refresh("[[T]]").unwrap();
    assert_eq!(
        refresh,
        Some(("alpha beta [[T]]".to_string(), String::new()))
    );
}

#[test]
fn refresh_matches_the_streaming_splice_of_the_same_base() {
    // The press refresh and the streaming emit path must agree byte for
    // byte: both run splice_display_with_words over the cached raw base.
    let words = [
        crate::managers::transcription::StreamWordTiming {
            text: "alpha".to_string(),
            start_ms: 0,
            end_ms: Some(300),
            tentative: false,
        },
        crate::managers::transcription::StreamWordTiming {
            text: "beta".to_string(),
            start_ms: 400,
            end_ms: Some(700),
            tentative: true,
        },
        crate::managers::transcription::StreamWordTiming {
            text: "gamma".to_string(),
            start_ms: 800,
            end_ms: Some(1_200),
            tentative: true,
        },
    ];
    let reg = VoiceInsertRegistry::new();
    let capture = armed_capture_with(0);
    capture.stream_fed_samples.store(16_000, Ordering::Relaxed);
    reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
    reg.note_display_base("alpha", "beta gamma", Some(&words));
    reg.note_display_chars(5);
    let refresh = reg.record_token_with_refresh("[[T]]").unwrap();
    let tokens = reg.tokens_for_display();
    assert_eq!(
        refresh,
        Some(splice_display_with_words(
            "alpha",
            "beta gamma",
            Some(&words),
            &tokens
        ))
    );
}

#[test]
fn base_without_words_keeps_legacy_refresh() {
    let reg = VoiceInsertRegistry::new();
    reg.begin("s1".to_string(), None);
    reg.note_display_base("hello world", " tail", None);
    reg.note_display_chars(6);
    let refresh = reg.record_token_with_refresh("[[T]]").unwrap();
    assert_eq!(refresh, Some(("hello [[T]] world".to_string(), " tail".to_string())));
}

#[test]
fn no_active_session_yields_no_refresh() {
    let reg = VoiceInsertRegistry::new();
    assert_eq!(
        reg.record_token_with_refresh("[[T]]"),
        Err(RegistryError::NotRecording)
    );
}

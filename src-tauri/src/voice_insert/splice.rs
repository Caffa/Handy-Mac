//! Pure anchor/splice math for voice-insert tokens.
//!
//! No Tauri deps: everything here operates on plain strings and the
//! [`InjectedToken`] / [`AnchorTotals`] value types, so the behavior is fully
//! unit-testable without an app handle.
//!
//! Two splice targets exist:
//! - [`splice_tokens`] — final transcription text, positioned by a fractional
//!   anchor (char fraction, falling back to time fraction) computed against
//!   the recorded audio's totals.
//! - [`splice_display`] — live-caption display text, positioned by the
//!   display-time char anchor. Because every live captions emission
//!   re-derives its text from the same underlying base string, re-splicing
//!   from that base each tick defeats the 2.5s batch rewrite that would
//!   otherwise drop already-inserted tokens.
//!
//! Both targets share [`insert_token_at`], which applies a deterministic,
//! token-aware, punctuation-aware tidy at each splice join. Dictations
//! carry sentence-break artifacts around inserted tokens (`in.[[Note]]`,
//! `[[Note]] . and`, `[[Note]] , which`), so at every join: when the
//! sentence provably continues after the token (the following word starts
//! lowercase, or the token text starts lowercase), spurious sentence-final
//! marks are stripped before the token and demoted to a single comma after
//! it; otherwise sentence-final marks attach verbatim to the token and lone
//! commas/semicolons/colons attach with one space. The tidy is join-local
//! and conservative: token text is never mutated, CJK-mark joins and
//! newline-adjacent joins are byte-level no-ops, and dictations without
//! tokens are untouched. Token text itself is never mutated, but the first
//! following base word may be lowercased at a sentence-adjacent join — when
//! (a) the trimmed output-so-far ends sentence-final, (b) the lead is
//! whitespace-only (no punctuation will render after the token), and (c) the
//! base char at the join's `lead_end` is an ASCII uppercase letter. That
//! capital is an ASR artifact of the insert pause (bug row 62949); exactly
//! one char is lowercased, and no other base text is touched. On a
//! whitespace-only lead the post-token side
//! falls back to the pre-existing pad rules verbatim, but the pre-token
//! strip still applies when the gate is satisfied by the token's own
//! lowercase text.

use log::debug;

/// A single externally injected token with both anchor coordinate systems.
///
/// Anchors, in priority order (see [`token_fraction`]):
/// - `clip_anchor_ms` — audio-clip-relative press time (16 kHz VAD-processed
///   samples at press time). The primary coordinate: it maps through the
///   chunk timeline of the final transcription.
/// - `chars_anchor` / `ms_anchor` — legacy display-meter fallbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedToken {
    /// Raw token text as submitted (trimmed at insert time).
    pub text: String,
    /// Anchor as a character offset into the display/live text at insert time.
    pub chars_anchor: usize,
    /// Anchor as milliseconds since the recording started.
    pub ms_anchor: u64,
    /// Press position in the recorded audio clip: milliseconds of the
    /// VAD-processed samples at press time, before the final clip's leading
    /// silence pad. [`Some`] only while the capture control is armed at the
    /// press.
    pub clip_anchor_ms: Option<u64>,
    /// Press position in the raw stream-audio clock: milliseconds of the
    /// raw 16 kHz samples fed to the live-captions router while armed — the
    /// same clock `StreamWordTiming::start_ms` uses. Live captions only
    /// (see [`splice_display_with_words`]); the final splice ignores it.
    /// [`Some`] only while the capture control is armed at the press.
    pub stream_anchor_ms: Option<u64>,
}

/// Totals of a recording session, captured when the recording finalizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnchorTotals {
    /// Total characters of live/display text seen during the recording.
    pub total_chars: usize,
    /// Total duration of the recording in milliseconds.
    pub total_ms: u64,
    /// Length of the finished audio clip in milliseconds, before the
    /// leading silence pad (`None` when the manager did not stamp it).
    pub total_clip_ms: Option<u64>,
    /// Leading silence pad of the finished clip in milliseconds (whisper
    /// family pads short clips to 3 s so the first words survive).
    pub leading_pad_ms: u64,
}

/// One chunk's place on the two axes of a finished transcription: where its
/// decoded audio sits on the padded clip (`audio_start_ms..audio_end_ms`)
/// and where its transcript sits in the joined text (`char_start..char_end`,
/// chars). Zero audio or char width collapses at resolve time to the span's
/// start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioChunkSpan {
    pub audio_start_ms: u64,
    pub audio_end_ms: u64,
    pub char_start: usize,
    pub char_end: usize,
    /// The row text is a single word: the trimmed row text has no internal
    /// whitespace and the script spaces its words (an unspaced-script row —
    /// a whole CJK or Thai sentence — is not one word). The span's char
    /// range itself includes the leading separator, which rides with the
    /// following row. A press inside the span's audio resolves after that
    /// word (`char_end` — live parity with `resolve_placement` in
    /// `live_placement.rs`) instead of interpolating within it;
    /// segment/whole-chunk spans keep interpolation.
    pub word_granularity: bool,
}

/// The chunking of one finished transcription, in order: per-chunk
/// audio↔char spans used to map audio-time anchors into text fractions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkTimeline {
    pub spans: Vec<AudioChunkSpan>,
}

/// How far past the whitespace window the word-end fallback walks to find
/// the end of the word containing the raw index. Real dictation words plus
/// their trailing punctuation terminate well inside this bound; a longer
/// unbroken run (a URL) exhausts it and keeps the raw index rather than
/// jumping blindly past an unknown amount of text.
const WORD_END_SCAN: usize = 16;

/// Whether `c` continues the ASCII word run the word-end fallback walks:
/// word characters and punctuation. CJK and other non-ASCII scripts are
/// deliberately excluded — they have no whitespace-based words, so their
/// raw-index placement stays the intended behavior.
fn is_word_run_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c.is_ascii_punctuation()
}

/// Snap a raw char index to a word boundary: scan forward for whitespace
/// within `max_scan` chars and insert before it. When none is found and the
/// raw index sits INSIDE a word run (a word character continues to its
/// left), resolve to the end of that word instead of the raw index — the
/// mid-word press lands after the word it split, matching the live
/// placement's after-the-word rule. The walk goes up to [`WORD_END_SCAN`]
/// chars while [`is_word_run_char`] holds; the first whitespace past the
/// run, or end-of-text, is the word's end. A run that ends in a
/// non-ASCII-word character or does not terminate within the window keeps
/// the raw index, as does an index already at a word start (or the text
/// start) — those are boundaries. Scanning by chars (not bytes) keeps this
/// multibyte-safe.
fn snap_to_word_boundary(base: &str, raw_index: usize, max_scan: usize) -> usize {
    let total_chars = base.chars().count();
    if raw_index >= total_chars {
        return total_chars;
    }
    let scan_end = (raw_index + max_scan).min(total_chars);
    for idx in raw_index..scan_end {
        if base.chars().nth(idx).is_some_and(|c| c.is_whitespace()) {
            return idx;
        }
    }
    // Word-end fallback: only for an index strictly inside a word run (the
    // character to its left continues the run); an index at a word's first
    // char or at the text start is already a boundary.
    let inside_word = raw_index > 0
        && base
            .chars()
            .nth(raw_index - 1)
            .is_some_and(is_word_run_char);
    if !inside_word {
        return raw_index;
    }
    let word_scan_end = (raw_index + WORD_END_SCAN).min(total_chars);
    let mut idx = raw_index;
    while idx < word_scan_end {
        match base.chars().nth(idx) {
            Some(c) if c.is_whitespace() => return idx,
            Some(c) if is_word_run_char(c) => idx += 1,
            _ => return raw_index,
        }
    }
    if idx == total_chars {
        total_chars
    } else {
        raw_index
    }
}

/// Copy `base` chars up to `char_index` into `out`, tracking how many base
/// chars have already been copied. Returns the updated copy count.
pub(super) fn copy_base_chars_up_to(
    base_chars: &[char],
    out: &mut String,
    copied: &mut usize,
    char_index: usize,
) {
    while *copied < char_index && *copied < base_chars.len() {
        out.push(base_chars[*copied]);
        *copied += 1;
    }
}

/// Sentence-final punctuation: a character that can close a sentence at a
/// splice join. Mirror of the `opens_sentence` precedent in
/// `audio_toolkit::text` (that helper is word-scoped and private there, so
/// splice keeps its own copy).
fn is_sentence_final(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | '…')
}

/// Line/paragraph breaks whose formatting is preserved at a join: the
/// classic newline/carriage return plus Unicode U+2028 (LINE SEPARATOR)
/// and U+2029 (PARAGRAPH SEPARATOR) — both are `char::is_whitespace`, so
/// without this check the tidy would consume across them.
fn is_line_break(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Punctuation that participates in a splice join: sentence-final marks plus
/// mid-sentence separators. Deliberately ASCII + `…` only — fullwidth/CJK
/// marks (。，！…) are not join punctuation, so CJK joins are structural
/// no-ops for the tidy.
fn is_join_punct(c: char) -> bool {
    is_sentence_final(c) || matches!(c, ',' | ';' | ':')
}

/// The base-side lead of one splice join: the run of whitespace and/or join
/// punctuation that follows the copy cursor, plus whether the word after it
/// continues the sentence (starts lowercase).
#[derive(Debug, Clone, PartialEq, Eq)]
struct JoinContinuation {
    /// Base-char index just past the leading whitespace/punctuation run.
    lead_end: usize,
    /// The join-punctuation characters in the run, in order (whitespace
    /// excluded). Empty when the lead is whitespace-only or absent.
    punct: Vec<char>,
    /// Whether the first character after the run is a lowercase alphabetic
    /// character. `None` when nothing follows (end of base). Digit- or
    /// punctuation-first continuations read as `Some(false)`.
    next_word_lowercase: Option<bool>,
}

/// Parse the continuation that follows `from` in the base text.
///
/// Returns `None` to bail out of every tidy rule and keep the verbatim
/// pre-tidy behavior: when a line break would be consumed (line/paragraph
/// formatting is preserved), or when the punctuation run is multi-char with
/// no sentence-final mark (e.g. `,,` — unhandled, kept verbatim).
fn parse_join_continuation(base_chars: &[char], from: usize) -> Option<JoinContinuation> {
    if from >= base_chars.len() {
        // Token lands at the end of the base: there is no lead to consume,
        // but the join still gates the pre-token strip (no word follows).
        return Some(JoinContinuation {
            lead_end: from,
            punct: Vec::new(),
            next_word_lowercase: None,
        });
    }

    let mut punct = Vec::new();
    let mut idx = from;
    while idx < base_chars.len() {
        let ch = base_chars[idx];
        if is_line_break(ch) {
            return None; // preserve line/paragraph formatting
        }
        if is_join_punct(ch) {
            punct.push(ch);
        } else if !ch.is_whitespace() {
            break;
        }
        idx += 1;
    }

    // Multi-char runs without any sentence-final mark (e.g. `,,`) are
    // unhandled: bail entirely rather than guess at the author's intent.
    if punct.len() > 1 && !punct.iter().any(|&c| is_sentence_final(c)) {
        return None;
    }

    let next_word_lowercase = base_chars
        .get(idx)
        .map(|&c| c.is_alphabetic() && c.is_lowercase());
    Some(JoinContinuation {
        lead_end: idx,
        punct,
        next_word_lowercase,
    })
}

/// Conservative sentence-continuation gate for one join: the sentence is
/// deemed to continue after the token when the word following the join
/// starts lowercase, or when the token text itself starts with a lowercase
/// alphanumeric character. No word/connective lists — digits, punctuation
/// and end-of-text all count as "not continuing".
fn sentence_continues(join: &JoinContinuation, token_text: &str) -> bool {
    if join.next_word_lowercase == Some(true) {
        return true;
    }
    token_text
        .trim()
        .chars()
        .find(|&c| c.is_alphanumeric())
        .is_some_and(|c| c.is_lowercase())
}

/// Gated pre-token strip: when the sentence continues after the token,
/// remove a sentence-final punctuation run (plus the trailing whitespace in
/// front of it) from the output tail, so the leading pad logic re-adds
/// exactly one space. Comma-only runs are never stripped, and any line break
/// in the scanned tail bails out entirely to preserve line/paragraph
/// formatting.
///
/// `base_run_start` is the output byte offset where this insertion's
/// freshly copied base segment begins; the scan never crosses it, so text
/// derived from previously inserted tokens (or their join emissions) is
/// never mutated.
fn strip_pre_token_punct(out: &mut String, base_run_start: usize, continues: bool) {
    if !continues {
        return;
    }

    // Walk (byte offset, char) pairs backwards so the final truncate lands
    // on a char boundary — `…` is multi-byte and a char-count offset would
    // panic.
    let mut cut: Option<usize> = None;
    let mut sentence_final = false;
    let mut punct_seen = 0;
    for (byte_idx, ch) in out.char_indices().rev() {
        if byte_idx < base_run_start {
            break; // never touch text emitted before this base segment
        }
        if is_line_break(ch) {
            return; // keep line/paragraph formatting
        }
        if punct_seen == 0 && ch.is_whitespace() {
            cut = Some(byte_idx);
            continue;
        }
        if is_join_punct(ch) {
            sentence_final |= is_sentence_final(ch);
            punct_seen += 1;
            cut = Some(byte_idx);
            continue;
        }
        break;
    }

    let cut = cut.filter(|_| sentence_final);
    if let Some(cut) = cut {
        out.truncate(cut);
    }
}

/// Append a trimmed token with single-space padding, tidying both sides of
/// the splice join.
///
/// Before padding, the gated pre-token strip may remove a sentence-final run
/// from the output tail (see [`strip_pre_token_punct`]). After the token, the
/// parsed base lead decides — atomically — between the pre-existing trailing
/// pad (whitespace-only or bailed lead) and the canonical join emission
/// (see [`emit_post_token_join`]): a pad is never pushed before deciding,
/// which is exactly how the `]] ,` artifact was born.
pub(super) fn insert_token_at(
    out: &mut String,
    base_chars: &mut [char],
    copied: &mut usize,
    text: &str,
    base_run_start: usize,
) {
    // Parse the join continuation once, before mutating `out`; the same
    // description gates the pre-token strip and drives the post-token
    // emission.
    let join = parse_join_continuation(base_chars, *copied);
    let continues = join
        .as_ref()
        .is_some_and(|join| sentence_continues(join, text));

    strip_pre_token_punct(out, base_run_start, continues);

    // Sentence-adjacent join (bug row 62949): when the trimmed output so far
    // ends sentence-final, the lead is whitespace-only (no punctuation will
    // render after the token), and the next base word starts with an ASCII
    // uppercase letter, that capital is an ASR artifact of the pause —
    // lowercase it in the base chars so the remainder copy renders it.
    // Token text itself is never touched.
    let lowercase_next = join.as_ref().is_some_and(|join| {
        join.punct.is_empty()
            && out
                .trim_end()
                .chars()
                .next_back()
                .is_some_and(is_sentence_final)
            && base_chars
                .get(join.lead_end)
                .is_some_and(|&c| c.is_ascii_uppercase())
    });
    if lowercase_next {
        let lead_end = join.as_ref().map_or(0, |join| join.lead_end);
        base_chars[lead_end] = base_chars[lead_end].to_ascii_lowercase();
    }

    if !out.is_empty() && !out.ends_with(char::is_whitespace) {
        out.push(' ');
    }
    out.push_str(text.trim());

    match join {
        Some(join) if !join.punct.is_empty() => {
            emit_post_token_join(out, base_chars, copied, &join, continues);
        }
        _ => {
            // Whitespace-only or bailed lead: pre-existing pad, verbatim.
            if *copied < base_chars.len() && !base_chars[*copied].is_whitespace() {
                out.push(' ');
            }
        }
    }
}

/// Emit the canonical post-token join in place of the parsed base lead and
/// advance the copy cursor exactly to `lead_end`, so the consumed run is
/// never re-copied by the remainder pass.
///
/// - Sentence-continuing join: the whole punctuation run is demoted to a
///   single comma (`…[[X]]. and…` → `…[[X]], and…`), skipped when the
///   token's own text already ends sentence-final (`[[X]].` keeps
///   `…[[X]]. and…` — no `]].,` double closure).
/// - Otherwise (capital continuation, digit/punct-first word, or end of
///   text): the punctuation run is attached verbatim, zero space before it
///   (`…[[X]] . It…` → `…[[X]]. It…`).
///
/// One space follows when base content remains after the lead; nothing is
/// emitted at end of text, keeping the output free of trailing space.
fn emit_post_token_join(
    out: &mut String,
    base_chars: &[char],
    copied: &mut usize,
    join: &JoinContinuation,
    continues: bool,
) {
    let demote = continues && join.punct.iter().any(|&c| is_sentence_final(c));
    if demote {
        // A token carrying its own sentence-final mark (`[[X]].`) must not
        // gain a demoted comma on top (`]].,`): its own mark already closes
        // the join, so the comma is skipped. The pad and cursor advance
        // below happen either way.
        if !out.chars().next_back().is_some_and(is_sentence_final) {
            out.push(',');
        }
    } else {
        for &ch in &join.punct {
            out.push(ch);
        }
    }
    if join.lead_end < base_chars.len() {
        out.push(' ');
    }
    *copied = join.lead_end;
}

/// The span whose audio range contains `press_ms`, or the nearest one: the
/// last span when the press falls past every span, the first when it falls
/// before. A `None` result means there are no spans at all.
fn span_for_press(spans: &[AudioChunkSpan], press_ms: u64) -> Option<(usize, &AudioChunkSpan)> {
    let idx = spans
        .partition_point(|span| span.audio_end_ms <= press_ms)
        .min(spans.len().saturating_sub(1));
    spans.get(idx).map(|span| (idx, span))
}

/// Resolve one token's target fraction of the final text's characters, from
/// the first usable anchor:
///
/// 1. chunk timeline + audio clip anchor + a stamped clip length: the press
///    lands on the padded clip timeline (clip ms + leading pad), the
///    containing span turns it into an intra-chunk fraction, and that
///    fraction becomes a char offset inside the span's transcript slice;
///    the fraction is taken against the last span's `char_end`, so the
///    mapping is a plain fraction of the text;
/// 2. clip anchor without (or with an unusable) timeline: a plain fraction
///    of the padded clip length.
/// 3. legacy: the display char meter fraction (chars_anchor/total_chars).
/// 4. legacy: the wall-clock fraction (ms_anchor/total_ms).
/// 5. nothing usable (empty recording): 1.0, append at the end.
fn token_fraction(
    token: &InjectedToken,
    totals: &AnchorTotals,
    timeline: Option<&ChunkTimeline>,
) -> f64 {
    // Audio-clip anchors need the finished clip's length stamped (the
    // caller gates the whole path on it); the pad shifts the press onto the
    // padded timeline the chunk decoder saw.
    let usable =
        timeline.is_some() && token.clip_anchor_ms.is_some() && totals.total_clip_ms.is_some();
    if usable {
        let (timeline, clip_anchor_ms) = (timeline.expect("checked above"), token.clip_anchor_ms);
        let press_ms = clip_anchor_ms
            .expect("checked above")
            .saturating_add(totals.leading_pad_ms);
        if let Some((idx, span)) = span_for_press(&timeline.spans, press_ms) {
            // Word-granularity span: live parity with `resolve_placement`
            // (live_placement.rs). A press inside the word's audio resolves
            // after the word in progress (`char_end`); a press in the pause
            // before it resolves to the span's `char_start` — the separator
            // that rides with this row, i.e. after the previous word.
            let target_char = if span.word_granularity {
                if press_ms >= span.audio_start_ms {
                    span.char_end
                } else {
                    span.char_start
                }
            } else {
                // Segment/whole-chunk span: interpolate the press across the
                // span's chars (behavior unchanged).
                let span_len_ms = span.audio_end_ms.saturating_sub(span.audio_start_ms);
                let into_ms = press_ms.saturating_sub(span.audio_start_ms);
                let intra = if span_len_ms == 0 {
                    // Zero audio width: collapse to the span's start char.
                    0.0
                } else {
                    (into_ms as f64 / span_len_ms as f64).min(1.0)
                };
                let span_chars = span.char_end.saturating_sub(span.char_start);
                // Zero char width: round(anything × 0) = 0, so this collapses
                // to `char_start` on its own — an empty transcript chunk keeps
                // the press at its zero-width boundary.
                (span.char_start + (intra * span_chars as f64).round() as usize).min(span.char_end)
            };
            if let Some(last) = timeline.spans.last() {
                if last.char_end > 0 {
                    let fraction = target_char as f64 / last.char_end as f64;
                    debug!(
                        "voice-insert: press={}ms pad={}ms span={}/{} char={}/{} fraction={:.3}",
                        press_ms,
                        totals.leading_pad_ms,
                        idx + 1,
                        timeline.spans.len(),
                        target_char,
                        last.char_end,
                        fraction
                    );
                    return fraction;
                }
            }
        }
    }
    if let (Some(clip_anchor_ms), Some(total_clip_ms)) =
        (token.clip_anchor_ms, totals.total_clip_ms)
    {
        let padded_total = total_clip_ms.saturating_add(totals.leading_pad_ms);
        if padded_total > 0 {
            return (clip_anchor_ms + totals.leading_pad_ms) as f64 / padded_total as f64;
        }
    }
    // Legacy tail: the audio-clip path was unusable — no timeline (untimed
    // final model), no clip anchor (bypass insert), or no stamped clip
    // length — so placement rides the display-meter fractions. Log once per
    // token per final splice; placement is then only as exact as the live
    // text the meter measured. The untimed-model case is by design, so this
    // stays at debug level.
    debug!(
        "voice-insert: legacy anchor fallback for token of {} chars (clip_anchor_ms={:?}, total_clip_ms={:?}, timeline={})",
        token.text.chars().count(),
        token.clip_anchor_ms,
        totals.total_clip_ms,
        timeline.is_some()
    );
    if totals.total_chars > 0 {
        token.chars_anchor as f64 / totals.total_chars as f64
    } else if totals.total_ms > 0 {
        token.ms_anchor as f64 / totals.total_ms as f64
    } else {
        // No anchor basis at all (empty recording): append at the end.
        1.0
    }
}

/// Splice finalized tokens into the final transcription text.
///
/// Thin [`splice_tokens_with_timeline`] delegate (legacy paths, used only
/// when clip anchors are absent): the legacy fraction paths, as before this
/// gained chunk timelines.
pub fn splice_tokens(base: &str, tokens: &[InjectedToken], totals: &AnchorTotals) -> String {
    splice_tokens_with_timeline(base, tokens, totals, None)
}

/// Splice finalized tokens into the final transcription text, mapping
/// audio-time presses through `timeline`'s chunk spans when available and
/// falling back to the legacy fraction paths otherwise.
///
/// Per token (applied in click order; earlier insertions shift later indices
/// because the copy cursor keeps moving through the original base):
/// 1. fraction = [`token_fraction`];
/// 2. target char index = round(fraction × base char count);
/// 3. word-boundary snap: scan forward for whitespace within 5 chars, else
///    insert at the target index;
/// 4. insert the trimmed token with single-space padding;
/// 5. tidy the join (see [`insert_token_at`]): gated pre-token strip of
///    sentence-final runs before the token, and canonical post-token
///    emission (comma demotion or verbatim attachment) in place of the
///    base's leading punctuation run.
///
/// An empty token list returns the base unchanged (idempotent).
pub fn splice_tokens_with_timeline(
    base: &str,
    tokens: &[InjectedToken],
    totals: &AnchorTotals,
    timeline: Option<&ChunkTimeline>,
) -> String {
    if tokens.is_empty() {
        return base.to_string();
    }

    let mut base_chars: Vec<char> = base.chars().collect();
    let base_len = base_chars.len();

    let mut out = String::with_capacity(base.len());
    let mut copied = 0usize; // base chars already copied into `out`

    for token in tokens {
        let fraction = token_fraction(token, totals, timeline);
        let raw_index = ((fraction * base_len as f64).round() as usize).min(base_len);
        let index = snap_to_word_boundary(base, raw_index, 5).min(base_len);

        let base_run_start = out.len();
        copy_base_chars_up_to(&base_chars, &mut out, &mut copied, index);
        insert_token_at(
            &mut out,
            &mut base_chars,
            &mut copied,
            &token.text,
            base_run_start,
        );
    }

    // Copy the remainder of the base.
    copy_base_chars_up_to(&base_chars, &mut out, &mut copied, base_len);
    out
}

/// Splice tokens into the live display text at their display-time anchors.
///
/// Legacy, no-timings path: each token is inserted at
/// `min(chars_anchor, display length)`, so every emission re-derives the
/// same text from the same base — tokens neither accumulate nor get lost to
/// the 2.5s batch rewrite. The committed-prefix char meter is exact only
/// when the engine commits every word it displays; streaming engines commit
/// at sentence ends, so live placement should prefer
/// [`splice_display_with_words`] when word timings exist.
pub fn splice_display(live_text: &str, tokens: &[InjectedToken]) -> String {
    if tokens.is_empty() {
        return live_text.to_string();
    }

    let mut live_chars: Vec<char> = live_text.chars().collect();
    let live_len = live_chars.len();

    let mut out = String::with_capacity(live_text.len());
    let mut copied = 0usize;

    for token in tokens {
        let index = token.chars_anchor.min(live_len);
        let base_run_start = out.len();
        copy_base_chars_up_to(&live_chars, &mut out, &mut copied, index);
        insert_token_at(
            &mut out,
            &mut live_chars,
            &mut copied,
            &token.text,
            base_run_start,
        );
    }

    copy_base_chars_up_to(&live_chars, &mut out, &mut copied, live_len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str, chars_anchor: usize, ms_anchor: u64) -> InjectedToken {
        InjectedToken {
            text: text.to_string(),
            chars_anchor,
            ms_anchor,
            clip_anchor_ms: None,
            stream_anchor_ms: None,
        }
    }

    #[test]
    fn mid_string_token_inserts_at_fraction() {
        // "hello world" (11 chars); anchor 5/11 → index 5, which is the
        // separating whitespace → insert right before "world".
        let out = splice_tokens(
            "hello world",
            &[token("TOKEN", 5, 0)],
            &AnchorTotals {
                total_chars: 11,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "hello TOKEN world");
    }

    #[test]
    fn boundary_snap_scans_forward_for_whitespace() {
        // Anchor 5/13 in "one two three" lands inside "two" (4..7); the
        // forward scan within 5 chars finds the space at 7 → insert there.
        let out = splice_tokens(
            "one two three",
            &[token("X", 5, 0)],
            &AnchorTotals {
                total_chars: 13,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "one two X three");
    }

    #[test]
    fn multi_token_order_and_running_offset() {
        // Tokens anchored at 3/11 and 7/11 of "aaa bbb ccc": both targets are
        // word boundaries; the second insert lands after the first even
        // though the copy cursor already moved past the original anchor area.
        let out = splice_tokens(
            "aaa bbb ccc",
            &[token("T1", 3, 0), token("T2", 7, 0)],
            &AnchorTotals {
                total_chars: 11,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "aaa T1 bbb T2 ccc");
    }

    #[test]
    fn anchors_at_zero_and_full_percent() {
        let out = splice_tokens(
            "middle text",
            &[token("START", 0, 0), token("END", 11, 0)],
            &AnchorTotals {
                total_chars: 11,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "START middle text END");
    }

    #[test]
    fn empty_base_returns_tokens() {
        let out = splice_tokens(
            "",
            &[token("ONLY", 3, 500)],
            &AnchorTotals {
                total_chars: 0,
                total_ms: 1000,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "ONLY");
    }

    #[test]
    fn zero_total_chars_falls_back_to_time_anchor() {
        // total_chars == 0 → fraction from ms: 250/1000 = 0.25 → 0.25 × 9
        // chars of "abcde fgh" = 2.25 → char 2, inside "abcde", where the
        // whitespace snap finds the space at 5. A broken ms fallback
        // resolves to char 0 ("T abcde fgh"), so this discriminates.
        let out = splice_tokens(
            "abcde fgh",
            &[token("T", 0, 250)],
            &AnchorTotals {
                total_chars: 0,
                total_ms: 1000,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "abcde T fgh");
    }

    #[test]
    fn cjk_string_inserts_without_word_boundary() {
        // 10 CJK chars, no whitespace: the boundary scan falls through and
        // the raw index is used. Single-space padding still applies.
        let base = "你好世界这是测试文本";
        let out = splice_tokens(
            base,
            &[token("注", 6, 0)],
            &AnchorTotals {
                total_chars: 10,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        let expected = "你好世界这是 注 测试文本";
        assert_eq!(out, expected);
    }

    #[test]
    fn empty_tokens_is_idempotent() {
        assert_eq!(
            splice_tokens(
                "unchanged",
                &[],
                &AnchorTotals {
                    total_chars: 9,
                    total_ms: 9,
                    total_clip_ms: None,
                    leading_pad_ms: 0,
                }
            ),
            "unchanged"
        );
    }

    #[test]
    fn display_splice_inserts_at_char_anchor() {
        let out = splice_display("live caption text", &[token("ALIAS", 4, 0)]);
        assert_eq!(out, "live ALIAS caption text");
    }

    #[test]
    fn display_splice_clamps_overflowing_anchor() {
        let out = splice_display("short", &[token("X", 100, 0)]);
        assert_eq!(out, "short X");
    }

    #[test]
    fn display_splice_is_repeatable_from_same_base() {
        // Every emission re-derives from the same base: same inputs, same
        // output — tokens neither drift nor accumulate.
        let tokens = [token("A", 3, 0), token("B", 9, 0)];
        let first = splice_display("the quick brown fox", &tokens);
        let second = splice_display("the quick brown fox", &tokens);
        assert_eq!(first, second);
        assert_eq!(first, "the A quick B brown fox");
    }

    #[test]
    fn token_text_is_trimmed_on_insert() {
        // Anchor at the text start; the assertion pins the trim ("padded",
        // not "  padded  "), not the anchor arithmetic.
        let out = splice_tokens(
            "word",
            &[token("  padded  ", 0, 0)],
            &AnchorTotals {
                total_chars: 4,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "padded word");
    }

    // --- Pre-token strip (gated sentence-final runs before the token) ---

    /// splice_tokens helper: total_chars = base char count so `chars_anchor`
    /// is the raw target index.
    fn at_base_chars(base: &str, anchor: usize, text: &str) -> String {
        splice_tokens(
            base,
            &[token(text, anchor, 0)],
            &AnchorTotals {
                total_chars: base.chars().count(),
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        )
    }

    #[test]
    fn pre_strip_removes_sentence_final_before_token() {
        // Anchor 12 (the '.') snaps forward to the space at 13, so the
        // dictation's "in." tail sits in `out` when the token lands. The
        // sentence continues ("and" lowercase), so the dot is stripped and
        // the pad re-adds exactly one space.
        let out = at_base_chars("as I said in. and later", 12, "[[Novel Draft]]");
        assert_eq!(out, "as I said in [[Novel Draft]] and later");
    }

    #[test]
    fn pre_strip_handles_multibyte_ellipsis_byte_safely() {
        // Same join with '…' (3 bytes): the truncate must use the char's
        // byte offset, not a char count, or it panics mid-character.
        let out = at_base_chars("as I said in… and later", 12, "[[Novel Draft]]");
        assert_eq!(out, "as I said in [[Novel Draft]] and later");
    }

    #[test]
    fn pre_strip_removes_mixed_punct_run_whole() {
        // ".," is one run: the whole run goes, not just the sentence mark.
        let out = at_base_chars("as I said in., and later", 12, "[[Novel Draft]]");
        assert_eq!(out, "as I said in [[Novel Draft]] and later");
    }

    #[test]
    fn pre_strip_gated_off_by_capital_continuation() {
        // "Then" is capitalized: a genuine sentence boundary — the dot
        // survives untouched. The capital itself is now lowercased: at a
        // sentence-adjacent whitespace-only join it reads as the ASR pause
        // artifact from bug row 62949 (2026-12-29) — expectation flipped
        // for that motivating case.
        let out = splice_display("I was done. Then we", &[token("[[X]]", 11, 0)]);
        assert_eq!(out, "I was done. [[X]] then we");
    }

    #[test]
    fn pre_strip_never_touches_comma_only_run() {
        // The gate is true ("see" lowercase) but the out-tail run is a lone
        // comma with no sentence-final mark: never stripped.
        let out = splice_display("as I said, see more", &[token("[[X]]", 10, 0)]);
        assert_eq!(out, "as I said, [[X]] see more");
    }

    #[test]
    fn token_at_text_start_has_no_pre_strip_effect() {
        // Nothing has been copied yet, so there is no out tail to tidy.
        let out = splice_display("and later", &[token("[[Novel Draft]]", 0, 0)]);
        assert_eq!(out, "[[Novel Draft]] and later");
    }

    #[test]
    fn no_tokens_leaves_punctuation_rich_base_byte_identical() {
        // Invariant: without tokens the tidy never runs at all.
        let base = "Wait... what? Really: yes!";
        assert_eq!(
            splice_tokens(
                base,
                &[],
                &AnchorTotals {
                    total_chars: base.chars().count(),
                    total_ms: 0,
                    total_clip_ms: None,
                    leading_pad_ms: 0,
                }
            ),
            base
        );
    }

    #[test]
    fn newline_in_join_bails_all_rules() {
        // The join lead contains a newline: every rule bails and the
        // pre-tidy byte shape is preserved (line formatting wins).
        let out = splice_display("done.\nmore", &[token("[[X]]", 5, 0)]);
        assert_eq!(out, "done. [[X]]\nmore");
    }

    #[test]
    fn unicode_line_separator_in_join_bails_all_rules() {
        // U+2028 (LINE SEPARATOR) is `char::is_whitespace`, but it is a
        // line break: like `\n`, a lead containing it must bail every rule
        // and the output must be byte-identical to the no-tidy shape.
        let out = splice_display("done.\u{2028}more", &[token("[[X]]", 5, 0)]);
        assert_eq!(out, "done. [[X]]\u{2028}more");
    }

    #[test]
    fn pre_strip_removes_whitespace_run_with_punct() {
        // Anchor past the tail, so `out` ends in "in.  " (dot plus
        // double space): run and whitespace go together, exactly one space
        // comes back between token and continuation.
        let out = splice_display("in.  more", &[token("[[x]]", 5, 0)]);
        assert_eq!(out, "in [[x]] more");
    }

    #[test]
    fn token_lowercase_alnum_drives_gate_at_end_of_base() {
        // No base word follows (end of text), but the token itself starts
        // lowercase: the gate is still true, so the dictation's tail dot is
        // stripped.
        let out = splice_display("I was done.", &[token("[[and then]]", 11, 0)]);
        assert_eq!(out, "I was done [[and then]]");
    }

    #[test]
    fn alias_token_passes_through_untouched() {
        // Alias syntax is opaque token text — the tidy never rewrites it.
        let out = splice_display("see note here", &[token("[[Note|alias]]", 4, 0)]);
        assert_eq!(out, "see [[Note|alias]] note here");
    }

    #[test]
    fn cjk_fullwidth_punct_join_is_noop() {
        // '。' is not join punctuation (ASCII + '…' only): the join is a
        // structural no-op and the output is byte-identical to pre-tidy
        // behavior (pad, token, pad, remainder copy).
        let out = splice_display("你好。再见", &[token("注", 2, 0)]);
        assert_eq!(out, "你好 注 。再见");
    }

    #[test]
    fn token_text_with_punctuation_not_mutated() {
        // Token text carries its own trailing period: it passes through
        // byte-identical; only join punctuation around it is considered.
        let out = splice_display("see also and more", &[token("[[X]].", 8, 0)]);
        assert_eq!(out, "see also [[X]]. and more");
    }

    // --- Post-token emission (comma demotion / verbatim attachment) ---

    #[test]
    fn headline_artifact_pretoken_dictated_period() {
        // Headline artifact 1 (test matrix 1 / 21a): "…as I said
        // in.[[Novel Draft]] and later…" — the dictation's tail dot is
        // stripped before the token.
        let out = at_base_chars("as I said in. and later", 12, "[[Novel Draft]]");
        assert_eq!(out, "as I said in [[Novel Draft]] and later");
    }

    #[test]
    fn headline_artifact_posttoken_dictated_period() {
        // Headline artifact 2 (test matrix 8 / 21b): "…see also
        // [[Research Notes]]. and later…" — the surviving dot demotes to a
        // comma because the sentence continues.
        let out = splice_display("see also. and later", &[token("[[Research Notes]]", 8, 0)]);
        assert_eq!(out, "see also [[Research Notes]], and later");
    }

    #[test]
    fn demote_skips_comma_after_token_with_own_sentence_final() {
        // Same join, but the token carries its own sentence-final mark
        // (`[[X]].`): demoting the base's dot to a comma would render
        // `]].,` — the comma is skipped and the token's own mark closes
        // the join. The pad and cursor advance still happen.
        let out = splice_display("see also. and later", &[token("[[X]].", 8, 0)]);
        assert_eq!(out, "see also [[X]]. and later");
    }

    #[test]
    fn headline_artifact_space_before_comma() {
        // Headline artifact 3 (test matrix 11a / 21c): "…the [[Map]] ,
        // which…" — the lone comma attaches to the token with one space.
        let out = splice_display("the, which", &[token("[[Map]]", 3, 0)]);
        assert_eq!(out, "the [[Map]], which");
    }

    #[test]
    fn post_demotes_spaced_punct_run_via_tokens() {
        // Test matrix 9: the artifact mechanism where the punctuation sits
        // detached in the base lead ("see also . and later") rather than
        // attached to the dictation tail — still one comma after emission.
        let out = at_base_chars("see also . and later", 8, "[[Research Notes]]");
        assert_eq!(out, "see also [[Research Notes]], and later");
    }

    #[test]
    fn post_preserves_genuine_sentence_boundary() {
        // Test matrix 10a: "It" is capitalized and the sentence really
        // ended — the period survives, attached to the token, capital kept.
        let out = splice_display("back to. It anchors", &[token("[[Zettelkasten]]", 7, 0)]);
        assert_eq!(out, "back to [[Zettelkasten]]. It anchors");
    }

    #[test]
    fn pre_and_post_gated_off_by_capital_continuation() {
        // Test matrix 10b: capital continuation gates off both tidy sides at
        // once — the pre-token dot stays in place and no post artifact
        // cleanup fires. The capital is still lowercased at the
        // sentence-adjacent whitespace-only join (ASR pause artifact, bug
        // row 62949 (2026-12-29) — expectation flipped for that motivating
        // case).
        let out = splice_display("as I said in. Then we", &[token("[[X]]", 13, 0)]);
        assert_eq!(out, "as I said in. [[X]] then we");
    }

    #[test]
    fn comma_attach_ungated_capital_continuation() {
        // Test matrix 11b: comma attach happens regardless of the gate —
        // "Which" capitalized still yields an attached comma.
        let out = splice_display("the, Which", &[token("[[Map]]", 3, 0)]);
        assert_eq!(out, "the [[Map]], Which");
    }

    #[test]
    fn post_demotes_multi_char_run_to_single_comma() {
        // Test matrix 12: ".." + lowercase continuation collapses to a
        // single comma.
        let out = splice_display("see.. and later", &[token("[[x]]", 3, 0)]);
        assert_eq!(out, "see [[x]], and later");
    }

    #[test]
    fn post_attaches_sentence_final_at_end_of_text() {
        // Test matrix 13: sentence-final run at end of text attaches
        // verbatim with no trailing space.
        let out = splice_display("see .", &[token("[[Map]]", 3, 0)]);
        assert_eq!(out, "see [[Map]].");
    }

    #[test]
    fn multi_token_tidied_first_join_keeps_second_placement() {
        // Test matrix 14: the first join's post-rule consumes its base lead
        // (cursor lands exactly on lead_end); the second token's placement
        // and its own tidy stay uncorrupted.
        let out = splice_display(
            "one. two. three",
            &[token("[[t1]]", 3, 0), token("[[t2]]", 8, 0)],
        );
        assert_eq!(out, "one [[t1]], two [[t2]], three");
    }

    #[test]
    fn pre_strip_removes_dot_before_token_display_path() {
        // Display-path twin of the headline pre-token artifact: the dot is
        // already inside `out` when the token lands (anchor past it), so
        // only the strip can tidy it.
        let out = splice_display(
            "as I said in. and later",
            &[token("[[Novel Draft]]", 13, 0)],
        );
        assert_eq!(out, "as I said in [[Novel Draft]] and later");
    }

    #[test]
    fn strip_never_crosses_into_previous_token_text() {
        // Token one ends with its own period; token two anchors at the same
        // spot. The strip's base-run boundary stops the backward scan, so
        // token one's text survives byte-identical (this is what the
        // naive out-tail scan would eat: "a [[X1] [[x2]] b").
        let out = splice_display("a. b", &[token("[[X1]].", 2, 0), token("[[x2]]", 2, 0)]);
        assert_eq!(out, "a [[X1]]. [[x2]] b");
    }

    // --- Sentence-adjacent capital lowercase (bug row 62949) ---

    #[test]
    fn sentence_adjacent_capital_lowercased_after_token() {
        // Bug row 62949 (2026-12-29) repro: the token lands right after a
        // sentence boundary and ASR capitalized the next word mid-sentence.
        // Conditions (a) output ends '.', (b) whitespace-only lead,
        // (c) 'H' ASCII uppercase all hold → "had".
        let out = splice_display(
            "They were children. Had 12 fuels.",
            &[token("[[Char - Si Zonglian|Zonglian]]", 20, 0)],
        );
        assert_eq!(
            out,
            "They were children. [[Char - Si Zonglian|Zonglian]] had 12 fuels."
        );
    }

    #[test]
    fn sentence_adjacent_capital_lowercased_finalize_path() {
        // Finalize-path twin of the bug repro through the fraction anchor
        // (19/33 lands on the whitespace before "Had"; the word-boundary
        // snap keeps it there) — same lowercase via the remainder copy.
        let base = "They were children. Had 12 fuels.";
        let out = splice_tokens_with_timeline(
            base,
            &[token("[[X]]", 19, 0)],
            &AnchorTotals {
                total_chars: base.chars().count(),
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
            None,
        );
        assert_eq!(out, "They were children. [[X]] had 12 fuels.");
    }

    #[test]
    fn genuine_punct_after_token_position_keeps_capital() {
        // Boundary: the genuine sentence-final mark renders after the token
        // (join.punct non-empty), so the capital is truly sentence-initial —
        // condition (b) fails and the output is unchanged.
        let out = splice_display("back to. It anchored", &[token("[[Zettelkasten]]", 7, 0)]);
        assert_eq!(out, "back to [[Zettelkasten]]. It anchored");
    }

    #[test]
    fn next_word_lowercase_or_digit_leaves_join_unchanged() {
        // Condition (c) fails: the next base char is not an ASCII uppercase
        // letter, so the new rule adds nothing. Both outputs are the
        // pre-fix renders — in the lowercase variant the pre-token strip's
        // own lowercase-continuation gate still removes the artifact dot
        // (documented behavior, unchanged by this rule); the digit variant
        // is byte-identical.
        let lower = splice_display(
            "They were children. had 12 fuels.",
            &[token("[[X]]", 20, 0)],
        );
        assert_eq!(lower, "They were children [[X]] had 12 fuels.");
        let digit = splice_display("They were children. 12 fuels.", &[token("[[X]]", 20, 0)]);
        assert_eq!(digit, "They were children. [[X]] 12 fuels.");
    }

    #[test]
    fn token_at_text_start_keeps_capital() {
        // Condition (a) fails: nothing precedes the token, so there is no
        // sentence-adjacent join — the capital is genuine and kept.
        let out = splice_display("Had 12 fuels.", &[token("[[X]]", 0, 0)]);
        assert_eq!(out, "[[X]] Had 12 fuels.");
    }

    #[test]
    fn token_own_trailing_period_is_not_the_lowercase_trigger() {
        // The token's own trailing '.' is token text — never mutated — and
        // must not count as condition (a)'s sentence-final trigger (that is
        // measured on the output before the token). "Then" keeps its
        // capital and "[[X]]." passes through byte-identical.
        let out = splice_display("as I said in Then we", &[token("[[X]].", 12, 0)]);
        assert_eq!(out, "as I said in [[X]]. Then we");
    }

    // --- Chunk timelines (audio-time anchors) ---

    /// Totals with stamped clip fields so the audio anchors resolve.
    fn clip_totals(total_clip_ms: u64, leading_pad_ms: u64) -> AnchorTotals {
        AnchorTotals {
            total_chars: 0,
            total_ms: 0,
            total_clip_ms: Some(total_clip_ms),
            leading_pad_ms,
        }
    }

    fn span(
        audio_start_ms: u64,
        audio_end_ms: u64,
        char_start: usize,
        char_end: usize,
    ) -> AudioChunkSpan {
        AudioChunkSpan {
            audio_start_ms,
            audio_end_ms,
            char_start,
            char_end,
            word_granularity: false,
        }
    }

    /// A word-granularity span: the row's char range has no internal
    /// whitespace (the model emitted a word-level timestamp).
    fn word_span(
        audio_start_ms: u64,
        audio_end_ms: u64,
        char_start: usize,
        char_end: usize,
    ) -> AudioChunkSpan {
        AudioChunkSpan {
            word_granularity: true,
            ..span(audio_start_ms, audio_end_ms, char_start, char_end)
        }
    }

    #[test]
    fn timeline_press_maps_into_containing_span() {
        // ① Two spans tiling 0..10 s over "onetwo": A (0..5 s → "one", chars
        // 0..3), B (5..10 s → "two", chars 3..6). A press at 4.9 s is 98% of
        // the way through A → char 3, which is B's start; a press at 1.25 s
        // is 25% into A → char 1. Both raw indices sit mid-run in the
        // whitespace-free base, so the word-end snap resolves them to the
        // run's end — the containing-span mapping itself is pinned directly
        // on `span_for_press` below. No whitespace, so the raw indices stand
        // only when a run fails to terminate.
        let timeline = ChunkTimeline {
            spans: vec![span(0, 5_000, 0, 3), span(5_000, 10_000, 3, 6)],
        };
        let totals = clip_totals(10_000, 0);
        let late = splice_tokens_with_timeline(
            "onetwo",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(4_900),
                stream_anchor_ms: None,
            }],
            &totals,
            Some(&timeline),
        );
        assert_eq!(late, "onetwo TOKEN");
        let early = splice_tokens_with_timeline(
            "onetwo",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(1_250),
                stream_anchor_ms: None,
            }],
            &totals,
            Some(&timeline),
        );
        assert_eq!(early, "onetwo TOKEN");
    }

    #[test]
    fn span_for_press_picks_the_containing_span() {
        // The span↔press mapping behind `token_fraction`, pinned directly:
        // the first span whose audio end is past the press — nearest-past
        // clamp to the last span when the press falls past every span.
        let spans = vec![span(0, 5_000, 0, 3), span(5_000, 10_000, 3, 6)];
        let (idx, _) = span_for_press(&spans, 4_900).unwrap();
        assert_eq!(idx, 0);
        let (idx, _) = span_for_press(&spans, 5_100).unwrap();
        assert_eq!(idx, 1);
        let (idx, _) = span_for_press(&spans, 20_000).unwrap();
        assert_eq!(idx, 1);
        let (idx, _) = span_for_press(&spans, 0).unwrap();
        assert_eq!(idx, 0);
    }

    #[test]
    fn token_fraction_interpolates_within_unflagged_spans() {
        // Intra-span interpolation, pinned directly on `token_fraction`:
        // the press maps linearly into the containing span's char range,
        // normalized against the last span's char end.
        let timeline = ChunkTimeline {
            spans: vec![span(0, 5_000, 0, 3), span(5_000, 10_000, 3, 6)],
        };
        let totals = clip_totals(10_000, 0);
        let press = |clip_anchor_ms: u64| InjectedToken {
            text: "T".to_string(),
            chars_anchor: 0,
            ms_anchor: 0,
            clip_anchor_ms: Some(clip_anchor_ms),
            stream_anchor_ms: None,
        };
        // 25% into span A → char 1 of 6.
        let early = token_fraction(&press(1_250), &totals, Some(&timeline));
        assert!((early - 1.0 / 6.0).abs() < 1e-12);
        // 98% into span A → char 3 (saturates at char_end) → 0.5.
        let late = token_fraction(&press(4_900), &totals, Some(&timeline));
        assert!((late - 0.5).abs() < 1e-12);
    }

    #[test]
    fn timeline_zero_width_span_collapses_to_char_start() {
        // ② The right chunk's transcript is empty: its span is zero-width,
        // so a press inside it resolves to char_start (3) → fraction 3/3 =
        // 1.0 → the token goes to the end of the base.
        let timeline = ChunkTimeline {
            spans: vec![span(0, 5_000, 0, 3), span(5_000, 10_000, 3, 3)],
        };
        let out = splice_tokens_with_timeline(
            "onetwo",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(7_500),
                stream_anchor_ms: None,
            }],
            &clip_totals(10_000, 0),
            Some(&timeline),
        );
        assert_eq!(out, "onetwo TOKEN");
    }

    #[test]
    fn leading_pad_shifts_press_onto_padded_timeline() {
        // Synthetic: in production pad > 0 implies a sub-3s clip, which is
        // never chunk-cut, so a padded timeline cannot occur there — this
        // test validates the pure math of the pad shift.
        // ③ Clip 1250 ms padded with a 1750 ms leading pad; the (single) span
        // covers the padded clip 1750..3000 ms. A clip-time press of 500 ms
        // is padded to 2250 ms → (2250−1750)/(3000−1750) = 40% into "abcdef"
        // → char round(0.4 × 6) = 2 — mid-run, so the word-end snap appends
        // after "abcdef" instead of splitting it.
        let timeline = ChunkTimeline {
            spans: vec![span(1_750, 3_000, 0, 6)],
        };
        let out = splice_tokens_with_timeline(
            "abcdef",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(500),
                stream_anchor_ms: None,
            }],
            &clip_totals(1_250, 1_750),
            Some(&timeline),
        );
        assert_eq!(out, "abcdef TOKEN");
    }

    #[test]
    fn clip_anchor_without_timeline_is_plain_audio_fraction() {
        // ④ No timeline, but stamped clip fields: the press normalizes
        // against the padded clip length (1000+0)/(2000+0) = 0.5 → char 3 —
        // mid-run in the whitespace-free base, so the word-end snap appends
        // after the run. The legacy anchors would resolve differently (0
        // chars → "TOKEN onetwo", 9999 ms / 9999 ms), so the outcome still
        // proves the clip path took priority.
        let out = splice_tokens_with_timeline(
            "onetwo",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 9_999,
                clip_anchor_ms: Some(1_000),
                stream_anchor_ms: None,
            }],
            &clip_totals(2_000, 0),
            None,
        );
        assert_eq!(out, "onetwo TOKEN");
    }

    #[test]
    fn no_clip_anchor_keeps_legacy_bytes() {
        // ⑤ Without a clip anchor the output is byte-identical to the
        // legacy splices, even though clip totals are present on the totals
        // and a timeline is passed.
        let base = "as I said in. and later";
        let tokens = [token("[[Novel Draft]]", 12, 0)];
        let totals = AnchorTotals {
            total_chars: 23,
            total_ms: 0,
            total_clip_ms: Some(9_999),
            leading_pad_ms: 0,
        };
        let legacy = splice_tokens(base, &tokens, &totals);
        let timeline = ChunkTimeline {
            spans: vec![span(0, 9_999, 0, 23)],
        };
        assert_eq!(
            legacy,
            splice_tokens_with_timeline(base, &tokens, &totals, Some(&timeline))
        );
        assert_eq!(legacy, "as I said in [[Novel Draft]] and later");
    }

    #[test]
    fn timeline_without_stamped_clip_length_falls_back_to_legacy() {
        // ⑥ A timeline needs the finished clip's length (total_clip_ms) to
        // be trustworthy: None degrades the whole audio-anchor path to the
        // legacy char meter.
        let timeline = ChunkTimeline {
            spans: vec![span(0, 10_000, 0, 6)],
        };
        let totals = AnchorTotals {
            total_chars: 6,
            total_ms: 10_000,
            total_clip_ms: None,
            leading_pad_ms: 0,
        };
        // chars_anchor 6/6 → char 6 (append at the end); the clip anchor
        // near clip start would resolve to char ~0 instead.
        let out = splice_tokens_with_timeline(
            "onetwo",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 6,
                ms_anchor: 1,
                clip_anchor_ms: Some(1),
                stream_anchor_ms: None,
            }],
            &totals,
            Some(&timeline),
        );
        assert_eq!(out, "onetwo TOKEN");
    }

    #[test]
    fn timeline_resolved_index_snaps_forward_to_whitespace() {
        // ⑦ 80% into span A's transcript "one two" → char ~6, mid-word
        // ("two" spans 4..7): the forward scan within 5 chars finds the
        // space at 7 → the insert lands before "three".
        let timeline = ChunkTimeline {
            spans: vec![span(0, 5_000, 0, 7), span(5_000, 10_000, 7, 13)],
        };
        let out = splice_tokens_with_timeline(
            "one two three",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(4_000),
                stream_anchor_ms: None,
            }],
            &clip_totals(10_000, 0),
            Some(&timeline),
        );
        assert_eq!(out, "one two TOKEN three");
    }

    // --- Per-word timelines (transcript_spans output, hand-tiled) ---

    #[test]
    fn word_timeline_places_pause_press_after_the_gap() {
        // ⑧ The dictation pause scenario with real per-word spans tiling the
        // text: five words with a 17 s audio gap between gamma and delta. A
        // press at 1.3 s sits inside the gap — the containing span is
        // delta's, whose char_start is the separator before it — so the
        // token lands after gamma, where the old linear fraction put it
        // inside alpha.
        let timeline = ChunkTimeline {
            spans: vec![
                span(0, 320, 0, 5),
                span(400, 720, 5, 10),
                span(800, 1_120, 10, 16),
                span(19_000, 19_320, 16, 22),
                span(19_400, 19_800, 22, 30),
            ],
        };
        let out = splice_tokens_with_timeline(
            "alpha beta gamma delta epsilon",
            &[InjectedToken {
                text: "[[T]]".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(1_300),
                stream_anchor_ms: None,
            }],
            &clip_totals(20_000, 0),
            Some(&timeline),
        );
        assert_eq!(out, "alpha beta gamma [[T]] delta epsilon");
    }

    #[test]
    fn word_timeline_press_before_short_word_lands_before_it() {
        // ⑨ Tiling trap: a press in the pause before the 2-letter word
        // resolves to that span's char_start — the separator space — and
        // the token lands BEFORE "to". A whole-chunk span would instead
        // resolve mid-word ("to" spans chars 4..7) and the forward snap
        // would jump past the word.
        let timeline = ChunkTimeline {
            spans: vec![
                span(0, 300, 0, 3),
                span(600, 800, 3, 6),
                span(1_200, 1_500, 6, 12),
            ],
        };
        let out = splice_tokens_with_timeline(
            "one to three",
            &[InjectedToken {
                text: "[[T]]".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(550),
                stream_anchor_ms: None,
            }],
            &clip_totals(1_500, 0),
            Some(&timeline),
        );
        assert_eq!(out, "one [[T]] to three");
    }

    #[test]
    fn word_timeline_press_past_last_word_appends_at_end() {
        // ⑩ A press after the last word's audio_end_ms resolves to the last
        // span (nearest-past clamps) and its fraction saturates to 1.0 —
        // the token appends at the end of the base.
        let timeline = ChunkTimeline {
            spans: vec![
                span(0, 300, 0, 3),
                span(600, 800, 3, 6),
                span(1_200, 1_500, 6, 12),
            ],
        };
        let out = splice_tokens_with_timeline(
            "one to three",
            &[InjectedToken {
                text: "[[T]]".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(5_000),
                stream_anchor_ms: None,
            }],
            &clip_totals(1_500, 0),
            Some(&timeline),
        );
        assert_eq!(out, "one to three [[T]]");
    }

    // --- Word-end snap fallback (mid-word press hardening, 2026-12-11) ---

    #[test]
    fn word_timeline_mid_word_press_at_text_end_lands_after_the_word() {
        // Real-event repro (2026-12-11, Parakeet TDT final, log line
        // "press=25256ms pad=0ms span=45/45 char=226/232 fraction=0.974"):
        // the press resolved inside the last word "selling?" and the 5-char
        // whitespace scan crossed only "lling" to end-of-text, so the token
        // spliced mid-word ("…se [[T]] lling?"). Span bounds make the
        // interpolation land on char 226 exactly (156/468 = ⅓ of the 9-char
        // range starting at char 223). The word-end snap must append after
        // "selling?" instead.
        let base = "He would not fix this problem. He only ever talked to his wife, which did nothing. So she was not sorry. She had saved herself. Could he promise that his wife would never try to sell her again when clearly she got away with selling?";
        let timeline = ChunkTimeline {
            spans: vec![span(0, 25_000, 0, 223), span(25_100, 25_568, 223, 232)],
        };
        let out = splice_tokens_with_timeline(
            base,
            &[InjectedToken {
                text: "[[Link]]".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(25_256),
                stream_anchor_ms: None,
            }],
            &clip_totals(27_592, 0),
            Some(&timeline),
        );
        assert_eq!(out, format!("{base} [[Link]]"));
    }

    #[test]
    fn timeline_long_word_mid_text_press_lands_after_the_word() {
        // Interpolation lands mid-word ("transcribing", 12 letters — no
        // whitespace inside the 5-char scan window): the word-end snap walks
        // the word run to its space and inserts after the word instead.
        let timeline = ChunkTimeline {
            spans: vec![
                span(0, 100, 0, 4),
                span(200, 1_200, 4, 17),
                span(1_300, 1_400, 17, 23),
            ],
        };
        let out = splice_tokens_with_timeline(
            "one transcribing three",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(700),
                stream_anchor_ms: None,
            }],
            &clip_totals(1_400, 0),
            Some(&timeline),
        );
        assert_eq!(out, "one transcribing TOKEN three");
    }

    #[test]
    fn word_end_snap_appends_at_end_of_text() {
        // Plain end-of-text case (legacy char-anchor path): anchor 3/6 lands
        // raw at char 3, the scan crosses only word chars ("def") to
        // end-of-text → the token appends at the end (was mid-run "abc X def").
        let out = splice_tokens(
            "abcdef",
            &[token("X", 3, 0)],
            &AnchorTotals {
                total_chars: 6,
                total_ms: 0,
                total_clip_ms: None,
                leading_pad_ms: 0,
            },
        );
        assert_eq!(out, "abcdef X");
    }

    // --- Word-granularity spans: after-the-word resolution (live parity) ---

    #[test]
    fn word_granularity_span_resolves_mid_span_press_after_the_word() {
        // Live parity (`resolve_placement`): a press inside a word's audio
        // span lands after the word in progress — no intra-span
        // interpolation. The repro shape: pressing as "selling?" finishes
        // (press ⅓ into the span) must append after the word, which the
        // interpolated char 226 got wrong.
        let base = "He would not fix this problem. He only ever talked to his wife, which did nothing. So she was not sorry. She had saved herself. Could he promise that his wife would never try to sell her again when clearly she got away with selling?";
        let timeline = ChunkTimeline {
            spans: vec![
                word_span(0, 25_000, 0, 223),
                word_span(25_100, 25_568, 223, 232),
            ],
        };
        let out = splice_tokens_with_timeline(
            base,
            &[InjectedToken {
                text: "[[Link]]".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(25_256),
                stream_anchor_ms: None,
            }],
            &clip_totals(27_592, 0),
            Some(&timeline),
        );
        assert_eq!(out, format!("{base} [[Link]]"));
    }

    #[test]
    fn word_granularity_mid_word_press_lands_after_that_word() {
        // A press inside a long word goes after THAT word — even when the
        // word-end snap alone could not rescue it: the interpolated raw
        // index (char 5) sits more than WORD_END_SCAN chars from the word's
        // end, so the snap would bail and splice mid-word. The
        // word-granularity flag resolves the press to the word's `char_end`
        // instead.
        let timeline = ChunkTimeline {
            spans: vec![
                word_span(0, 100, 0, 3),
                word_span(200, 1_200, 3, 25),
                word_span(1_300, 1_400, 25, 32),
            ],
        };
        let out = splice_tokens_with_timeline(
            "one incomprehensibilities indeed",
            &[InjectedToken {
                text: "TOKEN".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(300),
                stream_anchor_ms: None,
            }],
            &clip_totals(1_400, 0),
            Some(&timeline),
        );
        assert_eq!(out, "one incomprehensibilities TOKEN indeed");
    }

    #[test]
    fn word_granularity_gap_press_keeps_the_separator() {
        // A press in the pause BEFORE a word span keeps the separator
        // behavior: it resolves after the previous word, same as the live
        // rule's last-word-with-start-≤-anchor.
        let timeline = ChunkTimeline {
            spans: vec![
                word_span(0, 300, 0, 3),
                word_span(600, 800, 3, 6),
                word_span(1_200, 1_500, 6, 12),
            ],
        };
        let out = splice_tokens_with_timeline(
            "one to three",
            &[InjectedToken {
                text: "[[T]]".to_string(),
                chars_anchor: 0,
                ms_anchor: 0,
                clip_anchor_ms: Some(550),
                stream_anchor_ms: None,
            }],
            &clip_totals(1_500, 0),
            Some(&timeline),
        );
        assert_eq!(out, "one [[T]] to three");
    }
}

//! Live-caption token placement from stream word timings.
//!
//! [`splice_display`] positions tokens by the committed-prefix char meter —
//! exact only when the engine commits every word it displays. Streaming
//! engines (tinyasr, sherpa) commit only at sentence ends, so at press time
//! the meter lags the visible text and legacy placement lands at the front.
//! [`splice_display_with_words`] instead maps each token's
//! `stream_anchor_ms` (press position on the raw stream-audio clock — the
//! same clock `StreamWordTiming::start_ms` uses) onto the word timeline
//! tiled across the committed+tentative display text: the token lands after
//! the word being spoken at the press. Missing or untileable timings fall
//! back to byte-identical legacy behavior.

use log::debug;

use super::splice::{copy_base_chars_up_to, insert_token_at, splice_display, InjectedToken};
use crate::managers::transcription::StreamWordTiming;

/// One display tier of the live caption split.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tier {
    Committed,
    Tentative,
}

/// A word tiled onto one tier's text: placement index is the tier char
/// offset just past the word's text, and `start_ms` is the stream clock
/// value a press anchor is matched against.
struct TiledWord {
    tier: Tier,
    /// Char index in the tier's text just past this word.
    char_end: usize,
    start_ms: u64,
}

/// Tile one tier's words (in stream order) onto its text. Mirrors
/// `tile_timed_rows`: blank words dropped, whitespace skipped at the
/// cursor, each word's trimmed text must match EXACTLY at the cursor
/// (never a substring search — repeated words would mis-tile), and
/// unexplained trailing text rejects the whole tiling. Returns each kept
/// word's `(char_end, start_ms)` in stream order.
fn tile_tier<'a>(
    text: &str,
    words: impl Iterator<Item = &'a StreamWordTiming>,
) -> Option<Vec<(usize, u64)>> {
    let chars: Vec<char> = text.chars().collect();
    let mut tiled = Vec::new();
    let mut cursor = 0usize;
    for word in words {
        let word_chars: Vec<char> = word.text.trim().chars().collect();
        if word_chars.is_empty() {
            continue;
        }
        while cursor < chars.len() && chars[cursor].is_whitespace() {
            cursor += 1;
        }
        let end = cursor + word_chars.len();
        if chars.get(cursor..end)? != word_chars.as_slice() {
            return None;
        }
        cursor = end;
        tiled.push((end, word.start_ms));
    }
    // Unexplained trailing text (beyond whitespace) rejects the tiling.
    while cursor < chars.len() && chars[cursor].is_whitespace() {
        cursor += 1;
    }
    if cursor != chars.len() {
        return None;
    }
    Some(tiled)
}

/// Tile the word timings onto (`committed`, `tentative`): each tier's words
/// tile its own text, keyed by the `tentative` flag. `None` when there is
/// nothing to tile or any text mismatches.
fn tile_words(
    committed: &str,
    tentative: &str,
    words: &[StreamWordTiming],
) -> Option<Vec<TiledWord>> {
    if words.is_empty() {
        return None;
    }
    let committed_tiled = tile_tier(committed, words.iter().filter(|word| !word.tentative))?;
    let tentative_tiled = tile_tier(tentative, words.iter().filter(|word| word.tentative))?;
    let tiled = committed_tiled
        .into_iter()
        .map(|(char_end, start_ms)| TiledWord {
            tier: Tier::Committed,
            char_end,
            start_ms,
        })
        .chain(
            tentative_tiled
                .into_iter()
                .map(|(char_end, start_ms)| TiledWord {
                    tier: Tier::Tentative,
                    char_end,
                    start_ms,
                }),
        )
        .collect::<Vec<_>>();
    if tiled.is_empty() {
        return None;
    }
    Some(tiled)
}

/// Where one token goes: which tier and which char index of that tier.
struct Placement {
    tier: Tier,
    index: usize,
}

/// Resolve one token's placement against the tiled timeline. No stream
/// anchor → legacy (committed tier at the char meter). Otherwise the last
/// tiled word with `start_ms <= anchor` wins (mid-word presses land after
/// the word in progress); an anchor before every word lands at index 0 of
/// the first word's tier.
fn resolve_placement(token: &InjectedToken, tiled: &[TiledWord]) -> Placement {
    let Some(anchor) = token.stream_anchor_ms else {
        return Placement {
            tier: Tier::Committed,
            index: token.chars_anchor,
        };
    };
    match tiled.iter().rev().find(|word| word.start_ms <= anchor) {
        Some(word) => Placement {
            tier: word.tier,
            index: word.char_end,
        },
        None => Placement {
            tier: tiled[0].tier,
            index: 0,
        },
    }
}

/// Splice `(char index, token text)` placements into one tier's text, in
/// click order — the `splice_display` loop with explicit indices. The copy
/// cursor only moves forward (`index = min(len).max(copied)`), so a
/// placement that regresses behind an earlier token's cursor lands at the
/// cursor instead — click order wins.
fn splice_at_indices(base: &str, placements: &[(usize, &str)]) -> String {
    if placements.is_empty() {
        return base.to_string();
    }
    let mut chars: Vec<char> = base.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(base.len());
    let mut copied = 0usize;
    for &(index, text) in placements {
        let index = index.min(len).max(copied);
        let base_run_start = out.len();
        copy_base_chars_up_to(&chars, &mut out, &mut copied, index);
        insert_token_at(&mut out, &mut chars, &mut copied, text, base_run_start);
    }
    copy_base_chars_up_to(&chars, &mut out, &mut copied, len);
    out
}

/// Splice tokens into the live display pair, positioning each token at the
/// word being spoken at its press.
///
/// Per token, `stream_anchor_ms` is mapped onto the word timeline tiled
/// across (`committed`, `tentative`): the token lands at the end of the
/// last word whose `start_ms` is at or before the anchor (mid-word presses
/// land after the word in progress). Tokens without a stream anchor ride
/// the legacy committed-prefix char meter. Tokens are applied in click
/// order. No usable word timings → byte-identical legacy behavior:
/// `(splice_display(committed, tokens), tentative)`. No tokens → inputs
/// returned unchanged.
pub fn splice_display_with_words(
    committed: &str,
    tentative: &str,
    words: Option<&[StreamWordTiming]>,
    tokens: &[InjectedToken],
) -> (String, String) {
    if tokens.is_empty() {
        return (committed.to_string(), tentative.to_string());
    }
    let tiled = match words.filter(|words| !words.is_empty()) {
        Some(words) => tile_words(committed, tentative, words),
        None => None,
    };
    let Some(tiled) = tiled else {
        debug!(
            "voice-insert: live placement has no usable word timings (present={}) — \
             legacy committed-meter placement for {} token(s)",
            words.is_some(),
            tokens.len()
        );
        return (splice_display(committed, tokens), tentative.to_string());
    };
    let mut committed_placements: Vec<(usize, &str)> = Vec::new();
    let mut tentative_placements: Vec<(usize, &str)> = Vec::new();
    for token in tokens {
        let placement = resolve_placement(token, &tiled);
        match placement.tier {
            Tier::Committed => committed_placements.push((placement.index, &token.text)),
            Tier::Tentative => tentative_placements.push((placement.index, &token.text)),
        }
    }
    (
        splice_at_indices(committed, &committed_placements),
        splice_at_indices(tentative, &tentative_placements),
    )
}

// Tests are in a separate file to keep this module under 500 lines (repo
// precedent: `include!`-style test modules).
#[cfg(test)]
mod tests {
    include!("live_placement_tests.rs");
}

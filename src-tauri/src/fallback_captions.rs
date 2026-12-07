//! Pure committed/tentative state machine for the batch-fallback live
//! captions (the "seam").
//!
//! The batch fallback (`AudioRecordingManager::new` in
//! `managers/audio.rs`) re-decodes the last 15 s of speech-only audio every
//! ~900 ms and used to emit the ENTIRE window transcript as one event, so
//! the caption's front vanished once speech outgrew the window. This module
//! turns the stream of window decodes into an append-only `committed`
//! prefix plus a volatile `tentative` tail (plan:
//! `research/batch-fallback-caption-seam-plan.md`, design D1).
//!
//! Commit rule — commit-at-exit, previous full-context reading, via
//! wobble-tolerant suffix–prefix alignment:
//!
//! - `committed` — append-only frozen words (per recording session).
//! - `open` — the uncommitted display reading: an optional carry head
//!   (words that already exited the window but weren't confidently
//!   committed) followed by the fresh reading of the in-window audio.
//!
//! Under-commit is lossless: un-committed exited words ride in the carry
//! (still displayed) and drain on later ticks. Over-commit is bounded by a
//! per-tick cap. Weak/diverged decodes freeze the tail (never blank — the
//! "empty reading is NoChange" lesson) and re-base after three ticks; a
//! rebase commits the head words the fresh reading cannot cover (they were
//! displayed and have exited any decode scope), so a rebase never erases
//! shown text.
//!
//! Alignment granularity is the whitespace token. Unspaced scripts (CJK,
//! Thai-style) decode a whole window as ONE token: such readings can never
//! suffix–prefix-match (k ≤ 1 < MIN_MATCH_WORDS) nor anchor-append, so
//! `committed` stays empty and the display degrades to wholesale-replace
//! with ~2-tick freezes between weak rebases. The seam never garbles text —
//! the display is always exactly one decode reading — it just cannot
//! guarantee monotonic display there. Char-level alignment is a planned
//! follow-up (not implemented here; English-only Parakeet v2 in production).
//!
//! Pure module: no I/O, no Tauri types — tests script word sequences
//! directly (`fallback_captions_tests.rs`, `include!` pattern per
//! `sherpa/protocol.rs`). Wiring lives in `managers/audio.rs`.

use log::debug;
use log::info;

/// The seam's notion of the decode window. MUST equal
/// `FALLBACK_WINDOW_SAMPLES` in `managers/audio.rs` (kept duplicated so
/// this module stays pure and audio.rs's constants stay untouched).
const WINDOW_SAMPLES: usize = 15 * 16000;

/// Window-edge wobble words skipped at the head of the fresh reading
/// before the suffix–prefix match (garbage re-decodes at the window front).
const WOBBLE_SKIP_MAX: usize = 3;
/// Minimum agreeing suffix–prefix length for a strong alignment.
const MIN_MATCH_WORDS: usize = 6;
/// Per-tick bound on committed words (bounds divergence over-commit).
const MAX_COMMIT_PER_TICK: usize = 10;
/// Consecutive weak ticks before the open tail re-bases to the fresh
/// reading.
const WEAK_RESET_TICKS: u32 = 3;
/// Longest open suffix used as the weak-path append anchor.
const ANCHOR_MAX_WORDS: usize = 5;

/// One display snapshot of the seam: the append-only committed prefix and
/// the volatile open reading, words joined with single spaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SeamSnapshot {
    pub committed: String,
    pub tentative: String,
}

/// Batch-fallback caption seam state (per recording session; `reset()` at
/// `arm_capture` and `set_router_attached`).
#[derive(Debug, Default)]
pub(crate) struct FallbackCaptionsSeam {
    /// Append-only frozen words.
    committed: Vec<String>,
    /// The uncommitted display reading: carry head + fresh in-window
    /// reading.
    open: Vec<String>,
    /// Words that left the window but are not yet committed (still
    /// displayed at the open head).
    carry: usize,
    /// Consecutive weak (diverged) decodes.
    weak_streak: u32,
    /// Previous batch-buffer length at decode (for dt_samples logging).
    prev_speech_len: usize,
}

/// Word normalization for alignment: case-insensitive, trailing sentence
/// punctuation stripped — mirrors `sherpa::revise::normalize_word` and the
/// frontend's `normalizeKey`, so a re-decode's punctuation/case jitter
/// never breaks the match.
fn normalize_word(text: &str) -> String {
    let lowered = text.to_lowercase();
    lowered
        .trim_end_matches(['.', ',', '!', '?', ':', ';'])
        .to_string()
}

/// Tokenize a decode reading into alignment tokens: split on whitespace,
/// keep punctuation (CJK runs stay single tokens — alignment granularity is
/// whitespace runs, a documented limitation).
fn tokenize(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

/// Largest k such that the last k words of `open` equal words
/// `w .. w + k` of `words` (word-normalized). 0 when none.
fn suffix_prefix_match(open: &[String], words: &[String], w: usize) -> usize {
    let norm_open: Vec<String> = open.iter().map(|s| normalize_word(s)).collect();
    let norm_words: Vec<String> = words.iter().map(|s| normalize_word(s)).collect();
    let max_k = norm_open.len().min(norm_words.len().saturating_sub(w));
    for k in (1..=max_k).rev() {
        if norm_open[norm_open.len() - k..] == norm_words[w..w + k] {
            return k;
        }
    }
    0
}

/// Weak-path append: find the longest suffix of `open` (≤
/// `ANCHOR_MAX_WORDS` words) that occurs as a contiguous block in `words`
/// (rightmost occurrence — appending the fewest words) and append the words
/// after that block. No anchor (fully diverged reading) appends nothing —
/// the display freezes rather than duplicating garbage.
fn suffix_anchor_append(open: &mut Vec<String>, words: &[String]) {
    let suffix_start = open.len().saturating_sub(ANCHOR_MAX_WORDS);
    let suffix_norm: Vec<String> = open[suffix_start..]
        .iter()
        .map(|s| normalize_word(s))
        .collect();
    let words_norm: Vec<String> = words.iter().map(|s| normalize_word(s)).collect();
    for anchor_len in (1..=suffix_norm.len()).rev() {
        let anchor = &suffix_norm[suffix_norm.len() - anchor_len..];
        if let Some(at) = words_norm
            .windows(anchor_len)
            .rposition(|window| window == anchor)
        {
            open.extend(words[at + anchor_len..].iter().cloned());
            return;
        }
    }
}

impl FallbackCaptionsSeam {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Clear all protocol state (new recording session, or a live-model ↔
    /// fallback branch flip mid-session).
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Accept one window decode. `speech_len` is the batch-buffer length at
    /// window capture (samples); `text` is the RAW decode text (before
    /// voice-insert splicing, so alignment never sees token text).
    ///
    /// Returns the display snapshot AFTER updating the protocol state.
    pub(crate) fn on_decode(&mut self, speech_len: usize, text: &str) -> SeamSnapshot {
        let words = tokenize(text);
        let dt_samples = speech_len.saturating_sub(self.prev_speech_len);
        self.prev_speech_len = speech_len;

        // Empty reading is NoChange: never blank the display, never commit
        // (production guards this before calling; the seam defends too).
        if words.is_empty() {
            debug!(
                "[SEAM] empty reading — no change (dt_samples={dt_samples}, committed_len={}, tail_len={})",
                self.committed.len(),
                self.open.len()
            );
            return self.snapshot();
        }

        let cur_front = speech_len.saturating_sub(WINDOW_SAMPLES);
        if cur_front == 0 {
            // Window not truncated — nothing can leave; the fresh reading
            // IS the whole display.
            self.open = words;
            debug!(
                "[SEAM] pre-window tick (dt_samples={dt_samples}, committed_len={}, tail_len={})",
                self.committed.len(),
                self.open.len()
            );
            return self.snapshot();
        }

        // Wobble-skipped suffix–prefix match: maximize k, then prefer the
        // smallest w on ties (wobble words at the head of the fresh reading
        // are window-edge garbage and never display).
        let mut best: Option<(usize, usize)> = None; // (w, k)
        for w in 0..=WOBBLE_SKIP_MAX {
            let k = suffix_prefix_match(&self.open, &words, w);
            if k >= MIN_MATCH_WORDS && best.map_or(true, |(_, best_k)| k > best_k) {
                best = Some((w, k));
            }
        }

        if let Some((w, k)) = best {
            // Strong alignment. open[..align_cut] is carry + leaving words;
            // commit them from open's previous full-context reading, capped
            // per tick so a spurious anchor over-commits at most
            // MAX_COMMIT_PER_TICK words.
            let align_cut = self.open.len() - k;
            let commit_j = align_cut.min(self.carry + MAX_COMMIT_PER_TICK);
            let committed_new: Vec<String> = self.open[..commit_j].to_vec();
            let mut new_open: Vec<String> = self.open[commit_j..align_cut].to_vec();
            new_open.extend_from_slice(&words[w..]);
            self.committed.extend(committed_new);
            self.open = new_open;
            self.carry = align_cut - commit_j;
            self.weak_streak = 0;
            if commit_j < align_cut {
                info!(
                    "[SEAM-CAP] commit cap bound this tick: commit_j={commit_j} align_cut={align_cut} carry={}",
                    self.carry
                );
            }
            debug!(
                "[SEAM] strong align: dt_samples={dt_samples} k={k} w={w} commit_j={commit_j} carry={} committed_len={} tail_len={}",
                self.carry,
                self.committed.len(),
                self.open.len()
            );
        } else {
            // Weak path: decode diverged mid-window. Keep `open` (stale but
            // visible — nothing is lost) and append only the genuinely-new
            // tail via the ≤5-word anchor. No commit.
            self.weak_streak += 1;
            let tail_before = self.open.len();
            suffix_anchor_append(&mut self.open, &words);
            let appended = self.open.len() - tail_before;
            debug!(
                "[SEAM-WEAK] dt_samples={dt_samples} appended={appended} weak_streak={} committed_len={} tail_len={}",
                self.weak_streak,
                self.committed.len(),
                self.open.len()
            );
            if self.weak_streak >= WEAK_RESET_TICKS {
                info!(
                    "[SEAM-RESET] weak_streak={} — rebasing open to the fresh reading (committed_len={})",
                    self.weak_streak,
                    self.committed.len()
                );
                // Commit the head words the fresh reading cannot cover
                // BEFORE rebasing: they already exited the window (no later
                // decode scope can recover them) and were displayed —
                // dropping them would erase shown text permanently (deep
                // review 2026-12-07: a repeated-word run hitting k=5 for
                // three ticks lost 4 displayed "the"s). Bounded over-commit,
                // same class as MAX_COMMIT_PER_TICK (plan §2 D1).
                let keep = words.len().min(self.open.len());
                let exiting = self.open.len() - keep;
                self.committed.extend(self.open[..exiting].iter().cloned());
                self.open = words;
                self.carry = 0;
                self.weak_streak = 0;
            }
        }

        self.snapshot()
    }

    /// Flatten the current state into the display snapshot (words joined
    /// with single spaces).
    fn snapshot(&self) -> SeamSnapshot {
        SeamSnapshot {
            committed: self.committed.join(" "),
            tentative: self.open.join(" "),
        }
    }
}

// Tests are in a separate file to keep this module under 500 lines.
// The tests script word sequences directly — the fixtures are the spec.
#[cfg(test)]
mod tests {
    include!("fallback_captions_tests.rs");
}

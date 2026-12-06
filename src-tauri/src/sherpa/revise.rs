//! Window-scoped revision of committed words for the re-decode pass.
//!
//! The re-decode pass reads a ≤15 s rolling audio window that spans
//! sentence boundaries, so its reading describes BOTH the open segment
//! (tentative) and previously committed words. [`StreamProtocol::
//! revise_window`] replaces the open half within the reading's coverage
//! (`[base, reach + tolerance]` — beyond-reach open words are retained
//! for a later covering pass) and may additionally REWRITE committed
//! words inside the window:
//!
//! - Revisable set: committed words with `start_ms >= window_start_ms`
//!   plus all open words; committed words before the window start are
//!   frozen forever.
//! - Word identity is a normalized longest-common-prefix between the old
//!   revisable tail and the candidates ([`normalize_word`] = lowercase +
//!   trailing punctuation stripped); agreeing words keep their old text
//!   and timings (minimal churn), the divergent tail takes candidate text
//!   and timings.
//! - Hysteresis ([`REVISION_STABLE_PASSES`]): a committed rewrite applies
//!   only when the re-decode proposed the same COMMITTED REGION on two
//!   consecutive passes (open-tail growth does not reset the streak), and
//!   only when the region sits at least
//!   [`REVISION_LIVE_EDGE_GUARD_MS`] behind the fed audio (the live edge
//!   is still settling). Deletions (the re-decode concludes a committed
//!   word never existed) are silent — matching Telegram.
//! - The window's leading edge may clip a frozen word's pronunciation;
//!   its garbled reading can prepend a bogus candidate. One alignment
//!   retry skips `candidates[0]` when the boundary word straddles the
//!   window front.

use super::{SegmentResult, StreamProtocol, WordTiming};

/// A committed-word rewrite applies only when the re-decode proposed the
/// same reading on two consecutive passes (the previous pass and this one):
/// one dissenting or freshly-changed reading never revises committed
/// words, so captions do not flip-flop.
pub const REVISION_STABLE_PASSES: usize = 2;

/// Divergence closer to the live audio edge than this is deferred: the
/// area right behind the fed-audio front is still settling, so revisions
/// wait until the divergent region is at least this old.
pub const REVISION_LIVE_EDGE_GUARD_MS: u64 = 1_500;

/// Added to the reading's last word start when deciding which live words
/// sit beyond the pass's decode reach: the two clocks can disagree
/// slightly for the same word, and the cut must err toward replacement so
/// a word the pass emitted is never retained as a duplicate.
const REVISION_REACH_TOLERANCE_MS: u64 = 250;

/// Outcome of one re-decode pass fed to the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviseOutcome {
    /// Malformed or empty reading: nothing was touched.
    NoChange,
    /// Only the open half changed (reach-bounded replace — see
    /// [`StreamProtocol::revise_window`]); committed words are exactly as
    /// before.
    TentativeReplaced,
    /// The committed prefix was rewritten inside the revisable window
    /// (and the tentative half replaced as well).
    CommittedRevised,
}

/// The previous pass's re-decode proposal, kept for the hysteresis
/// comparison. `texts` is the normalized COMMITTED-REGION proposal only
/// (`new_tail[..new_tail_committed_count]` — open words excluded, so
/// tail growth between passes cannot reset the streak); `streak` counts
/// consecutive passes whose committed-region proposal was `texts`,
/// including the pass that last stored it.
#[derive(Debug)]
pub(super) struct PendingProposal {
    texts: Vec<String>,
    streak: usize,
}

/// Revision word identity: case-insensitive, trailing run of sentence
/// punctuation ignored (a re-decode's punctuation jitter must not cause
/// rewrites).
fn normalize_word(text: &str) -> String {
    let lowered = text.to_lowercase();
    lowered
        .trim_end_matches(['.', ',', '!', '?', ':', ';'])
        .to_string()
}

/// Parse a re-decode reading into words (the same token→word rules as the
/// live ingest, including the standalone-marker rule — see
/// [`super::StreamProtocol::ingest`]), with `base` as the absolute-ms time
/// of segment-second 0. Returns `None` for readings without usable
/// parallel timestamps.
fn parse_candidates(segment: &SegmentResult, base: u64) -> Option<Vec<WordTiming>> {
    let timestamps = segment.timestamps.as_ref()?;
    if segment.tokens.len() > timestamps.len() {
        return None;
    }
    let mut words: Vec<WordTiming> = Vec::with_capacity(segment.tokens.len());
    let mut pending_start: Option<u64> = None;
    for (token, ts) in segment.tokens.iter().zip(timestamps.iter()) {
        let start_ms = base.saturating_add((*ts * 1000.0).round().max(0.0) as u64);
        match token.strip_prefix('▁').or_else(|| token.strip_prefix(' ')) {
            Some(rest) => {
                if rest.is_empty() {
                    // Standalone `▁`/space marker: it carries no word
                    // itself, but the bare pieces that follow belong to a
                    // NEW word starting here. `get_or_insert` keeps the
                    // EARLIEST marker on a double marker.
                    pending_start.get_or_insert(start_ms);
                    continue;
                }
                // Word-initial piece: supersedes any pending marker.
                pending_start = None;
                if let Some(previous) = words.last_mut() {
                    if previous.end_ms.is_none() {
                        previous.end_ms = Some(start_ms);
                    }
                }
                words.push(WordTiming {
                    text: rest.to_string(),
                    start_ms,
                    end_ms: None,
                });
            }
            // Continuation piece: a pending marker (see the standalone
            // arm above) means it opens a NEW word at the marker's start
            // rather than appending to the previous one; otherwise append
            // to the word being built (or open one if the pass somehow
            // starts mid-word).
            None => {
                if let Some(start) = pending_start.take() {
                    if let Some(previous) = words.last_mut() {
                        if previous.end_ms.is_none() {
                            previous.end_ms = Some(start);
                        }
                    }
                    words.push(WordTiming {
                        text: token.clone(),
                        start_ms: start,
                        end_ms: None,
                    });
                } else if let Some(word) = words.last_mut() {
                    word.text.push_str(token);
                } else {
                    words.push(WordTiming {
                        text: token.clone(),
                        start_ms,
                        end_ms: None,
                    });
                }
            }
        }
    }
    Some(words)
}

/// Positional normalized-text agreement length between the old tail and
/// the candidates from `candidate_offset` on.
fn longest_agreement(
    old: &[WordTiming],
    candidates: &[WordTiming],
    candidate_offset: usize,
) -> usize {
    old.iter()
        .zip(candidates.iter().skip(candidate_offset))
        .take_while(|(old_word, candidate_word)| {
            normalize_word(&old_word.text) == normalize_word(&candidate_word.text)
        })
        .count()
}

/// The open-word replacement zone for one pass reading: starts are sorted
/// (existing invariant); the zone `open[head..tail]` is replaced by the
/// reading while `open[..head]` and `open[tail..]` are RETAINED.
fn open_replacement_zone(open: &[WordTiming], base: u64, reach_limit: u64) -> (usize, usize) {
    let head = open.partition_point(|word| word.start_ms < base);
    let tail = open.partition_point(|word| word.start_ms <= reach_limit);
    (head, tail.max(head))
}

impl StreamProtocol {
    /// Fold one re-decode pass reading into the protocol state.
    ///
    /// The window starts at `window_start_ms` (absolute ms of the buffered
    /// window's first sample). Committed words before the window start are
    /// frozen; committed words inside it plus all open words form the
    /// revisable tail that the candidates are aligned against. The open
    /// half is replaced within the reading's coverage on every well-formed
    /// pass (beyond-reach open words are retained); a committed rewrite
    /// additionally requires the hysteresis policy above.
    /// [`ReviseOutcome::NoChange`] is returned only for malformed or empty
    /// readings (nothing was touched).
    pub fn revise_window(
        &mut self,
        segment: &SegmentResult,
        window_start_ms: u64,
    ) -> ReviseOutcome {
        // Index of the first committed word inside the revisable window:
        // words before it are frozen (outside the ~15 s re-decode reach).
        let first_revisable = self
            .committed_words
            .partition_point(|word| word.start_ms < window_start_ms);

        // Candidate base floor: the last FROZEN word's start (all committed
        // words when none are revisable — byte-identical to the
        // `replace_tentative` clamp), so candidate times can never cross
        // into frozen territory.
        let frozen_floor = if first_revisable > 0 {
            self.committed_words[first_revisable - 1].start_ms
        } else {
            0
        };
        let base = window_start_ms.max(frozen_floor);

        let Some(candidates) = parse_candidates(segment, base) else {
            return ReviseOutcome::NoChange;
        };
        if candidates.is_empty() {
            // An empty reading must not wipe the tentative (a window of
            // silence must not erase live words or retire the ingest).
            return ReviseOutcome::NoChange;
        }

        if first_revisable == self.committed_words.len() {
            return self.replace_tentative_only(candidates, base);
        }
        self.revise_with_committed(candidates, first_revisable, window_start_ms, base)
    }

    /// Subsumption path: no committed word is revisable. The reading
    /// replaces open words within `[base, reach + tolerance]`; beyond it
    /// open words are retained for a later, longer covering pass.
    fn replace_tentative_only(&mut self, words: Vec<WordTiming>, base: u64) -> ReviseOutcome {
        let reach_limit = words
            .last()
            .map_or(0, |word| word.start_ms)
            .saturating_add(REVISION_REACH_TOLERANCE_MS);
        let (head, tail) = open_replacement_zone(&self.open_words, base, reach_limit);
        // Reading length in the spliced vec (consumed by the extend
        // below): the reading→retained-tail junction sits at
        // `head + reading_len`, which only coincides with the pre-splice
        // zone edge `tail` when the reading's word count matches the
        // replaced zone width.
        let reading_len = words.len();
        let old = std::mem::take(&mut self.open_words);
        let mut open: Vec<WordTiming> = old[..head].to_vec();
        open.extend(words);
        open.extend(old[tail..].iter().cloned());
        // Bridge the two splice junctions (retained head → reading at
        // `head`, reading → retained tail at `head + reading_len`) so a
        // retained word never keeps a dangling `None` end across the
        // splice (ends are derived data).
        for junction in [head, head + reading_len] {
            if junction == 0 || junction >= open.len() {
                continue;
            }
            let right_start = open[junction].start_ms;
            let left = &mut open[junction - 1];
            if left.end_ms.is_none() {
                left.end_ms = Some(right_start);
            }
        }
        // Covers the retained tail as well as the reading's own words.
        if let Some(last) = open.last() {
            self.last_word_ms = self.last_word_ms.max(last.start_ms);
        }
        self.open_words = open;
        // Retire the live ingest cursor for this segment: further
        // live-segment readings must not fold on top of the pass's words.
        // Total retirement stays with beyond-reach retention: the live
        // cumulative hypothesis is not append-only (sherpa can rescore or
        // rewrite already-ingested words), retention already preserves
        // those words, and pass cadence drives display freshness.
        self.tokens_consumed = usize::MAX;
        // The pass owns the open segment's words, so a live-ingest
        // pending marker is meaningless.
        self.pending_word_start_ms = None;
        ReviseOutcome::TentativeReplaced
    }

    /// Revision path: at least one committed word is inside the window, so
    /// the candidates align against committed-tail + the open words within
    /// the reading's coverage, and may rewrite the committed part under
    /// the policy. The hysteresis streak (gate c below) compares the
    /// proposed COMMITTED region only — the open tail is not part of the
    /// proposal identity.
    fn revise_with_committed(
        &mut self,
        candidates: Vec<WordTiming>,
        first_revisable: usize,
        window_start_ms: u64,
        base: u64,
    ) -> ReviseOutcome {
        // Reach-bounded replacement on the RAW candidates: the last
        // word's start (pre-merge) is the honest "pass decoded through
        // here" signal. Open words beyond it are retained and flank the
        // install below; a later covering pass replaces them.
        let reach_limit = candidates
            .last()
            .map_or(0, |word| word.start_ms)
            .saturating_add(REVISION_REACH_TOLERANCE_MS);
        let (head, tail) = open_replacement_zone(&self.open_words, base, reach_limit);
        let open_words = std::mem::take(&mut self.open_words);
        let retained_head: Vec<WordTiming> = open_words[..head].to_vec();
        let replace_zone = &open_words[head..tail];
        let retained_tail: Vec<WordTiming> = open_words[tail..].to_vec();

        // The old revisable tail (committed window words, then the
        // trimmed open replace zone) the candidates are aligned against.
        let tail_committed_count = self.committed_words.len() - first_revisable;
        let old_tail: Vec<WordTiming> = self.committed_words[first_revisable..]
            .iter()
            .chain(replace_zone.iter())
            .cloned()
            .collect();

        // Alignment, with the one straddler retry: when the window's
        // leading edge clips a frozen word, its garbled reading can be a
        // bogus leading candidate; probe aligning after skipping it once.
        // A probe that finds no agreement is reverted (the whole tail then
        // diverges from candidate[0] on).
        let mut candidate_skip = 0;
        let mut agreement = longest_agreement(&old_tail, &candidates, 0);
        if agreement == 0 && self.boundary_word_straddles(first_revisable, window_start_ms) {
            let retried = longest_agreement(&old_tail, &candidates, 1);
            if retried > 0 {
                candidate_skip = 1;
                agreement = retried;
            }
        }

        // Construct the merged new tail (kept agreements + candidate words
        // for the divergent tail) with per-word committed classification,
        // but do not install it yet.
        let divergent_candidates = &candidates[candidate_skip + agreement..];
        let divergent_old_count = old_tail.len() - agreement;
        let mut new_tail: Vec<WordTiming> = old_tail[..agreement].to_vec();
        let mut new_tail_committed_count = agreement.min(tail_committed_count);
        for (offset, candidate) in divergent_candidates.iter().enumerate() {
            let old_position = agreement + offset;
            let is_committed = if offset < divergent_old_count {
                // Replaces the old tail word at this position: inherits its
                // region (committed tail vs open words).
                old_position < tail_committed_count
            } else {
                // Addition beyond the old tail: the segment boundary is the
                // anchor (committed content predates the open segment).
                candidate.start_ms < self.segment_offset_ms
            };
            if is_committed && new_tail_committed_count == new_tail.len() {
                new_tail_committed_count += 1;
            }
            let prev_start = new_tail.last().map(|word| word.start_ms);
            let start_ms = prev_start.map_or(candidate.start_ms, |prev| {
                // Monotonic clamp: the re-decode's clock is a second clock;
                // never let a candidate time move a word backwards.
                candidate.start_ms.max(prev)
            });
            new_tail.push(WordTiming {
                text: candidate.text.clone(),
                start_ms,
                end_ms: candidate.end_ms,
            });
        }

        // Policy gate (a): the committed part of the tail must actually
        // differ before a rewrite is considered.
        let old_committed_tail = &old_tail[..tail_committed_count];
        let new_committed_tail = &new_tail[..new_tail_committed_count];
        let committed_changed = new_committed_tail.len() != old_committed_tail.len()
            || new_committed_tail
                .iter()
                .zip(old_committed_tail)
                .any(|(new_word, old_word)| {
                    normalize_word(&new_word.text) != normalize_word(&old_word.text)
                });

        // Policy gate (d): the first divergent word (old word, or the first
        // added candidate when the rewrite is a pure addition) must sit far
        // enough behind the live audio edge.
        let guard_word_start = if agreement < old_tail.len() {
            old_tail[agreement].start_ms
        } else {
            divergent_candidates
                .first()
                .map(|word| word.start_ms)
                .unwrap_or(0)
        };
        let fed_ms = self.fed_samples * 1000 / 16_000;
        let live_edge_ok = fed_ms.saturating_sub(guard_word_start) >= REVISION_LIVE_EDGE_GUARD_MS;

        // Policy gate (c): the same COMMITTED-REGION proposal was made on
        // the previous pass too. The streak measures the committed region's
        // stability — `new_tail[..new_tail_committed_count]`, computed
        // AFTER the merge — never the whole reading: with the 1.5 s pass
        // pad every pass's open tail grows into fresh live audio, and a
        // whole-window comparison would pin the streak at 1 and starve
        // mid-speech committed corrections.
        let stable = {
            let committed_texts: Vec<String> = new_tail[..new_tail_committed_count]
                .iter()
                .map(|word| normalize_word(&word.text))
                .collect();
            let matched = self
                .pending_candidates
                .as_ref()
                .is_some_and(|pending| pending.texts == committed_texts);
            let streak = if matched {
                self.pending_candidates.as_ref().unwrap().streak + 1
            } else {
                1
            };
            self.pending_candidates = Some(PendingProposal {
                texts: committed_texts,
                streak,
            });
            streak >= REVISION_STABLE_PASSES
        };

        let applied = committed_changed && stable && live_edge_ok;
        let open_half = new_tail.split_off(new_tail_committed_count);
        if applied {
            self.committed_words.truncate(first_revisable);
            self.committed_words.extend(new_tail);
            self.pending_candidates = None;
        }
        // Deferred or applied, the open half carries the pass's words;
        // the retained beyond-reach words flank it (retained_head is
        // always empty in practice — the open segment starts at/after the
        // window base — handled uniformly, no assert).
        let mut open = retained_head;
        open.extend(open_half);
        open.extend(retained_tail);
        self.open_words = open;
        self.tokens_consumed = usize::MAX;
        // The pass owns the open segment's words, so a live-ingest
        // pending marker is meaningless.
        self.pending_word_start_ms = None;
        self.rebuild_tail_ends(first_revisable);

        let all_max = self
            .committed_words
            .iter()
            .chain(self.open_words.iter())
            .map(|word| word.start_ms)
            .max()
            .unwrap_or(0);
        self.last_word_ms = self.last_word_ms.max(all_max);

        if applied {
            ReviseOutcome::CommittedRevised
        } else {
            ReviseOutcome::TentativeReplaced
        }
    }

    /// Whether the window's leading edge cuts through a frozen word's
    /// span: then the first re-decode candidate may be a garbled reading
    /// of that clipped audio, and aligning after skipping it is probed.
    fn boundary_word_straddles(&self, first_revisable: usize, window_start_ms: u64) -> bool {
        if first_revisable == 0 {
            return false;
        }
        match self.committed_words[first_revisable - 1].end_ms {
            None => true,
            Some(end) => end > window_start_ms,
        }
    }

    /// Rebuild `end_ms` across [last frozen word → merged tail]: every
    /// word closes at the next word's start; the tail's last word keeps
    /// `None`. Ends are derived data — text and start semantics are set
    /// above.
    fn rebuild_tail_ends(&mut self, first_revisable: usize) {
        let committed_tail_count = self.committed_words.len() - first_revisable;
        let tail_starts: Vec<u64> = self.committed_words[first_revisable..]
            .iter()
            .chain(self.open_words.iter())
            .map(|word| word.start_ms)
            .collect();
        for (index, word) in self.committed_words[first_revisable..]
            .iter_mut()
            .enumerate()
        {
            word.end_ms = tail_starts.get(index + 1).copied();
        }
        for (offset, word) in self.open_words.iter_mut().enumerate() {
            let index = committed_tail_count + offset;
            word.end_ms = tail_starts.get(index + 1).copied();
        }
        if first_revisable > 0 {
            if let Some(first_tail_start) = tail_starts.first().copied() {
                self.committed_words[first_revisable - 1].end_ms = Some(first_tail_start);
            }
        }
    }
}

// Tests are in a separate file to keep this module under 500 lines (repo
// precedent: `include!`-style test modules). No ONNX model needed.
#[cfg(test)]
mod tests {
    include!("revise_tests.rs");
    include!("revise_policy_tests.rs");
    include!("revise_reach_tests.rs");
}

//! Committed-word revision for the re-decode pass (live-stream-primary
//! display).
//!
//! Division of labor: the LIVE stream owns the open segment — `ingest()`
//! folds new tokens as the decoder emits them, so display cadence is the
//! model's chunk cadence. A re-decode pass reading is used EXCLUSIVELY for
//! committed territory: [`StreamProtocol::revise_window`] aligns the
//! reading against the committed words inside the ≤15 s window and may
//! REWRITE them under the policy below. Open-segment words are never read
//! or written by a pass — candidates classified as open (at/after the
//! segment boundary `segment_offset_ms`) are dropped, never installed, so
//! a pass can no longer suppress or reshape live growth:
//!
//! - Revisable set: committed words with `start_ms >= window_start_ms`;
//!   committed words before the window start are frozen forever.
//! - Word identity is a normalized longest-common-prefix between the old
//!   committed tail and the candidates ([`normalize_word`] = lowercase +
//!   trailing punctuation stripped); agreeing words keep their old text
//!   and timings (minimal churn), the divergent tail takes candidate text
//!   and timings.
//! - Hysteresis ([`REVISION_STABLE_PASSES`]): a committed rewrite applies
//!   only when the re-decode proposed the same COMMITTED REGION on two
//!   consecutive passes, and only when the region sits at least
//!   [`REVISION_LIVE_EDGE_GUARD_MS`] behind the fed audio (the live edge
//!   is still settling). Deletions (the re-decode concludes a committed
//!   word never existed) are silent — matching Telegram.
//! - The window's leading edge may clip a frozen word's pronunciation;
//!   its garbled reading can prepend a bogus candidate. One alignment
//!   retry skips `candidates[0]` when the boundary word straddles the
//!   window front.
//!
//! Corrections of fresh (uncommitted) words are accepted as delayed: they
//! land post-harvest via the committed revision path once the live stream
//! has committed them (the Telegram model).

// The parent protocol's harvest-rebase latency const (chunk-16 right
// context): shared here for the boundary-straddler addition guard — never
// duplicate the value.
use super::CHUNK_LATENCY_MS;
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

/// Outcome of one re-decode pass fed to the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviseOutcome {
    /// Malformed/empty reading, no revisable committed word, an agreeing
    /// reading, or a deferred proposal: nothing was touched. The live
    /// stream owns the open segment, so a pass that does not revise
    /// committed words changes nothing at all.
    NoChange,
    /// The committed prefix was rewritten inside the revisable window.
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

impl StreamProtocol {
    /// Fold one re-decode pass reading into the protocol state.
    ///
    /// The window starts at `window_start_ms` (absolute ms of the buffered
    /// window's first sample). Committed words before the window start are
    /// frozen; the committed words inside it are the ONLY thing a pass can
    /// revise — the open segment belongs to the live stream and is never
    /// read or written here (live-stream-primary display; see the module
    /// docs). A committed rewrite additionally requires the hysteresis
    /// policy above.
    /// [`ReviseOutcome::NoChange`] is returned whenever nothing was
    /// touched (malformed/empty reading, no revisable committed word, an
    /// agreeing reading, or a deferred proposal).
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
        // words when none are revisable), so candidate times can never
        // cross into frozen territory.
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
            // An empty reading must not wipe anything (a window of silence
            // must not erase live words).
            return ReviseOutcome::NoChange;
        }

        if first_revisable == self.committed_words.len() {
            // No committed word is revisable (session start until the
            // first harvest): the live stream owns everything a pass
            // could see. Passes do nothing here — correct Telegram
            // behavior; the display grows at the model's chunk cadence.
            return ReviseOutcome::NoChange;
        }
        self.revise_committed(candidates, first_revisable, window_start_ms)
    }

    /// Revision path: at least one committed word is inside the window, so
    /// the candidates align against the COMMITTED window words. Open words
    /// are never part of the comparison: candidates classified as open
    /// (at/after the segment boundary `segment_offset_ms`) are DROPPED —
    /// the live ingest already displays its own reading of that audio, and
    /// folding a second copy would double-count. The hysteresis streak
    /// (gate c below) compares the proposed COMMITTED region only.
    fn revise_committed(
        &mut self,
        candidates: Vec<WordTiming>,
        first_revisable: usize,
        window_start_ms: u64,
    ) -> ReviseOutcome {
        // The old committed tail (committed window words ONLY) the
        // candidates are aligned against.
        let old_tail: Vec<WordTiming> = self.committed_words[first_revisable..].to_vec();
        let tail_committed_count = old_tail.len();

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

        // Construct the proposed committed tail (kept agreements +
        // committed-classified candidate words) but do not install it yet.
        let divergent_candidates = &candidates[candidate_skip + agreement..];
        let divergent_old_count = old_tail.len() - agreement;
        let mut new_tail: Vec<WordTiming> = old_tail[..agreement].to_vec();
        let mut new_tail_committed_count = agreement.min(tail_committed_count);
        for (offset, candidate) in divergent_candidates.iter().enumerate() {
            let is_committed = if offset < divergent_old_count {
                // Replaces the old committed word at this position:
                // committed by inheritance (the live stream will never
                // re-emit it — its hypothesis was reset at the harvest
                // that committed it).
                true
            } else {
                // Addition beyond the old tail: the segment boundary is
                // the anchor (committed content predates the open
                // segment). An open-classified addition (start at/after
                // the boundary) is DROPPED — it describes audio the live
                // stream owns and is already displaying.
                //
                // Boundary-straddler guard: an addition starting within
                // the last [`CHUNK_LATENCY_MS`] before the boundary is
                // DROPPED even though its audio genuinely predates the
                // boundary. At a rule3 mid-speech cut (every 15 s, no
                // silence requirement) the old segment never emitted a
                // word straddling the decoded edge; after the harvest the
                // live stream re-decodes it in the NEW segment (start ≈
                // boundary → open), so a pass copy installed here would
                // duplicate it on the display until the next harvest (deep
                // review `research/live-primary-deep-review.md` §1A). An
                // EMITTED committed word can never be an addition (it
                // would agree positionally), so the guard only defers
                // genuine boundary-adjacent pass-splits by one segment —
                // the accepted delayed-correction model.
                candidate.start_ms < self.segment_offset_ms
                    && candidate.start_ms <= self.segment_offset_ms.saturating_sub(CHUNK_LATENCY_MS)
            };
            if !is_committed {
                continue;
            }
            if new_tail_committed_count == new_tail.len() {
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
        // stability — `new_tail[..new_tail_committed_count]` — never the
        // whole reading: open-classified candidates are dropped before this
        // point, so fresh live audio can enter the proposal only as a
        // boundary-adjacent misclassification, which cannot accumulate the
        // way the old open-half install did (the committed region
        // stabilizes across passes once the audio settles).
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
        if applied {
            self.committed_words.truncate(first_revisable);
            self.committed_words.extend(new_tail);
            self.pending_candidates = None;
            // The committed tail changed, so the derived ends across
            // [last frozen word → committed tail → open words] must be
            // rebuilt (text and start semantics are set above).
            self.rebuild_tail_ends(first_revisable);
            let all_max = self
                .committed_words
                .iter()
                .chain(self.open_words.iter())
                .map(|word| word.start_ms)
                .max()
                .unwrap_or(0);
            self.last_word_ms = self.last_word_ms.max(all_max);
            return ReviseOutcome::CommittedRevised;
        }
        // Deferred (or unchanged) proposal: NOTHING is touched. The open
        // half stays exactly as the live stream built it and the ingest
        // cursor keeps counting — a pass can no longer hold back live
        // growth until the next harvest (the stall this module once had).
        ReviseOutcome::NoChange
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
    include!("revise_live_primary_tests.rs");
}

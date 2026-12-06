# Deep Review: live-stream-primary display (7629a5ab..2ccc603c)

Status: COMPLETE. Reviewer: deep semantic pass (correctness/edge cases). Date: 2026-12-07.
Scope: 902e811c (revise_window rewrite), 457484b/4572484b (Zipformer 320ms + resolve_model_file),
958e7739 (test re-pace), 2ccc603c (ADR). Contract: research/pass-stall-and-model-swap-plan.md §2.
Analytic review PASSED; this is the semantics pass. All 48 sherpa unit tests pass at HEAD.

---

## Verdict: APPROVE (with 2 flagged issues, neither blocking)

The plan contract is implemented faithfully and the starvation mechanism that broke twice in
real sessions is structurally eliminated (verified below). Two real but bounded semantic gaps
exist that the plan/ADR text does not mention; both are bounded, mostly self-healing, and do
not reintroduce suppression.

---

## 1. Merge semantics (`revise.rs::revise_window` / `revise_committed`)

### 1A. Boundary-misclassified batch: traced, bounded, no new starvation — but a new (bounded) duplication mode

**Alignment/region definition is unchanged from the old code** (`new_tail[..new_tail_committed_count]`,
revise.rs gate c): for the *same* sequence of pass readings, apply/defer decisions are identical
old vs new. What changed is strictly narrowing:

- Old code: the committed region could grow *every pass* with committed-classified open additions
  across the whole reach-bounded replace zone → structural streak reset (plan §1.1(a), the verified
  killer). New code: only candidates with `start_ms < segment_offset_ms` enter the region; all
  open-classified additions are dropped before the streak compares. The misclassified set is
  bounded by the audio between the true segment start and the boundary — with
  `CHUNK_LATENCY_MS=640` ≈ the chunk-16 encoder chunk (research doc: C=16 → 0.64 s), both
  registry models have ~zero-width skew; the exposure is per-word jitter, not a growing batch.
- New code is also *less* starvation-prone at the alignment step: `old_tail` is the committed
  window slice only (protocol.rs field doc; revise.rs `revise_committed`), so live open-tail
  growth can no longer shift `divergent_old_count`/agreement between passes the way the old
  committed+replace-zone tail could.

**However — the plan §2.1 invariant "pass candidates < boundary revise words the live stream
will never re-emit" has one real exception: the segment-boundary straddler.**

Trace (rule3 cut, `ENDPOINT_RULE3_MIN_UTTERANCE_LENGTH = 15.0`, fires mid-speech with no
silence requirement):

1. At the cut, `segment_offset_ms = fed−640` ≈ the decoded edge. A word whose audio *straddles*
   the edge was never (fully) emitted by the old segment; `harvest()` commits it NOT; after
   `reset`, live re-decodes it in the **new** segment at ts≈0 → live start ≈ boundary → **open**.
2. The pass decodes the full window: the same word's candidate start ≈ true audio start, which
   is genuinely **< boundary** → classified **committed** (revise.rs: `candidate.start_ms <
   self.segment_offset_ms`). This is not clock skew — the audio really does predate the boundary.
3. Beyond the agreement (the normal case: full agreement with committed tail) it is an
   **addition** → installed into committed after 2 stable passes (guard passes: the audio is
   ≥1.5 s old ~2.1 s after the cut).
4. Display now shows the word twice (pass copy committed + live copy tentative) until the next
   harvest folds live's copy in; the positional replacement cascade then squeezes one copy
   (offset-shift rewrite, committed-by-inheritance), requiring 2 stable passes + the 1.5 s guard
   → heals ~2–5 s after the next harvest. If passes wobble on that region, or `finalize` lands
   inside the window, the duplicate persists into the final paste.

Bounded impact: ≤1 word per rule3 cut (rule1/rule2 cuts have ≥1.0 s trailing silence at the
edge → no straddler). Frequency: once per 15 s of continuous speech. Transient in the common
case. Not a suppression path — the display keeps growing via live ingest throughout.

*Optional one-line mitigation (not required):* additions beyond the old tail classified committed
could additionally require `start_ms <= segment_offset_ms - CHUNK_LATENCY_MS` — an emitted
committed word cannot be an addition (it would agree positionally), so this only defers
boundary-adjacent pass-splits by one segment (consistent with the accepted delayed-correction
model) and kills straddler/phantom additions.

**Streak/hysteresis interaction for a real correction whose candidates straddle the boundary:**
the straddler's (committed-classified) text enters the region. If the pass's reading of that
boundary word is stable (typical — it is settled audio), the region stabilizes and the legitimate
correction applies *with* the straddler baked in (the duplication above). If it wobbles, the
streak resets and the correction waits — the same dynamics the old code had for the committed
region, strictly narrowed by the drop rule. **No permanent starvation identified where the old
code applied the rewrite.** `open_tail_growth_does_not_reset_revision_hysteresis` and
`committed_region_change_still_resets_hysteresis` pin both directions.

### 1B. Committed-by-inheritance + rebuild_tail_ends on the applied branch only: correct

- Replacement (`offset < divergent_old_count`) → unconditional committed-by-inheritance. Since
  the alignment base is the committed slice only, "replaces a committed word" is now exact —
  the old code's replace-zone chaining (which could classify a replacement as open) is gone.
- `rebuild_tail_ends(first_revisable)` runs only on the applied branch — correct, because the
  deferred branch now touches nothing (old code deferred *and* reinstalled the open half, which
  is why it had to rebuild there). Ends are derived from starts across
  [last frozen → committed tail → open]; the frozen boundary word's `end_ms` is re-closed at the
  first revisable start (`committed_words[first_revisable - 1]`, revise.rs:408-412) — pinned by
  `monotonic_starts_and_end_rebuild_across_revised_boundary` (hello.end=600) and
  `following_words_keep_coherent_timings_after_revision`.
- Deletion (shorter candidate list) truncates via the merge and rebuilds — `deletion_of_
  committed_word_is_silent_after_hysteresis` passes. Truncation-deletion of real words by pass
  decode truncation is not reachable: committed audio sits ≥ ~1.6 s behind the edge and the
  1.5 s pass pad guarantees the pass decodes through the live edge (`PASS_TAIL_PAD_SECONDS`).
- `last_word_ms.max(all_max)` only on the applied branch → feeds the harvest rebase clamp;
  `revision_updates_last_word_ms_for_rebase` covers the moved-later case.

## 2. Silent deletion / open-word safety

- `revise_window`/`revise_committed` contain **no writes to `open_words`** (verified: the only
  `open_words` writers are `ingest` (append), `harvest` (append into committed), and
  `drain_open_into_committed` (finalize)). Dropping open-classified candidates is a `continue`
  in the candidate loop — it cannot delete open words.
- Deletion of a committed word missing from candidates works through positional replacement
  (shorter divergent list → `committed_changed` via length) after hysteresis — semantics
  preserved; test passes.
- Harvest drain: unchanged (`committed_words.append(&mut open_words)`, cursor reset to 0,
  `pending_candidates`/`pending_word_start_ms` cleared). Live growth between passes is
  cursor-driven and the cursor is never retired (see §3), so no live words can be lost between
  passes. Pinned by `live_growth_continues_between_and_after_passes` and
  `covering_pass_leaves_open_words_verbatim`.

## 3. `tokens_consumed` cursor: sound

- Writes (grep-verified): `ingest` +1 per folded token; `harvest` → 0. **No pass-side writes
  remain** — the `usize::MAX` retirement is fully removed from both old pass paths.
- Double-count analysis: a pass never inserts words into the open segment, so the live cursor's
  skip-window is untouched. Committed revisions replace words whose live hypothesis was reset at
  the harvest that committed them — no overlap with the live stream's token space. The one
  overlap case is the boundary straddler (§1A): it is a *display-level* duplication across the
  committed/open split, not a cursor double-count (live's copy is folded exactly once by the
  cursor; the pass's copy never enters the live token space).
- The plan's literal claim "pass candidates < segment_offset_ms can only REVISE existing
  committed words, never insert new ones" is **not literally true** — committed-classified
  *additions* are possible (legitimate pass-splits of committed words, boundary straddlers,
  clock-skew phantoms). Legitimate splits are safe (no live re-emit); straddlers are §1A. The
  *cursor* invariant the plan actually needs ("no ingestion double-count") does hold.

## 4. `tests/sherpa_protocol.rs` Kroko pacing: real flake risk (suggestion only)

The ADR records the verified Kroko run as **"2 events / 1200 ms gaps"** — i.e.
`MIN_GROWTH_EVENTS = 2` passed with **zero headroom**. With live-primary, a growth event is a
word-bearing live decode emission; on Kroko (~1.28 s cadence) over the 3.85 s wav there are
~3 emissions, one consumed by the cold-start skip → exactly 2. Flake vectors:

- Any run where one fewer emission bears new words (cold start swallowing a burst, or an
  ONNX thread/SIMD tie-flip merging two bursts) measures 1 → **fail** on a legitimate run.
- `MAX_GROWTH_GAP_MS = 2_000` vs a 1.28 s cadence: a single *empty* emission (no new tokens
  between two word-bearing ones) stretches the gap to ~2.56 s → **fail**. The gap bound is the
  stall detector, but 2.0 s sits too close to the legitimate 2×cadence gap.

Safe bound suggestion (do-not-require): `MIN_GROWTH_EVENTS = 1` (pure liveness — "live ingest
produced growth"; the stall signal is the gap bound + the ≈0 identical-snapshot instrumentation),
and either `MAX_GROWTH_GAP_MS ≈ 2.6–3 s` for Kroko (accepting weaker detection of the old
2.1–2.4 s stall shape) or a median-based gap bound mirroring the spike's
`HANDY_SHERPA_MAX_CADENCE_MS` approach (robust to one stretched gap by construction). The
Zipformer run (10 events / 400 ms gaps) has ample headroom on both axes.

## 5. `resolve_model_file` edge cases: not exploitable in practice

- Prefix match is `starts_with(stem) && ends_with(ext)` on directory-entry names —
  `encoder.minjonnx` would match, but the directory is an HF snapshot at a **pinned SHA**
  (registry pins `672fbf1b…`; Kroko precedent), so its contents are immutable repo files; no
  such name exists. Symlinks: HF snapshot entries are symlinks to blobs; `is_file()` follows
  them and `entry.path()` opens fine — no loop possible without filesystem compromise.
- Unreadable dir entries: `entries.flatten()` skips them; `read_dir` failure → loud
  "missing" error. Non-file entries (dirs named `*.onnx`) would match by name and could return
  a directory path — but again cannot occur at a pinned SHA, and the failure downstream is loud.
- **One realistic trap, loud not silent:** the 2023-06-26 repo also ships the fp32 encoder
  (262 MB) and the left-64 variant (research doc §1). If a user pre-populates the HF cache with
  the *whole* repo at the pinned SHA (e.g. `hf download` of all files), the snapshot dir holds
  ≥2 `encoder*.onnx` files → resolve fails with "no unique … found N candidates". This is the
  designed never-guess behavior (fails loudly, names the ambiguity; `ambiguous_prefix_match_
  is_an_error` pins it), but it means a fully-cached repo cannot load. If ever worth fixing:
  pass the registry-declared `filename` down as the preferred match. Not required.

## 6. `engine.rs` feed loop / emit path: no storms, instrumentation intact

- Per feed: `poll_pass_results` (drains ≤1 result — single in-flight slot) → live decode drain →
  optional pass launch → `poll` (ingest/harvest) → snapshot synthesis (`changed &&
  snapshot_opt.is_none()`). A pass that revises committed produces **at most one**
  committed-change emit per applied pass; passes are serialized at ≥300 ms cadence → ≤~3.3
  committed emits/s worst case, each a real text change. Live emits are chunk-cadence
  (~1.28 s / ~320 ms) and tentative-only emits still clear both floors (100 ms audio / 80 ms
  wall) at those cadences. Deferred passes (`NoChange`) synthesize nothing and touch nothing.
- Committed changes bypass both throttles by design — a fast oscillation would need the
  hysteresis to pass on alternating regions, which `alternating_candidates_never_apply` pins as
  impossible.
- Identical-snapshot instrumentation ([PASS-DIAG] "produced identical snapshot"): fires only
  when `changed && last_emitted == snapshot`. Post-fix, `changed=true` requires `CommittedRevised`
  (text/len change vs the old committed tail), so an identical *display* is essentially
  unreachable — the line is now a pure regression alarm, exactly as the ADR describes. A
  `NoChange` pass never reaches it (changed=false) — the log-noise reduction the plan promised.
- `TentativeReplaced` deleted with zero remaining references (grep-verified, incl. bindings.ts).

---

## Issues (non-blocking)

1. **Segment-boundary straddler duplication** (§1A/§3): at a rule3 mid-speech cut, the pass's
   copy of the straddling word is committed-classified (its audio genuinely predates the
   boundary) while live re-emits it in the new segment → transient duplicate word (display,
   then committed after harvest) until the replacement cascade heals it; can persist into the
   final paste if finalize lands inside the heal window or pass readings wobble. Bounded to
   ≤1 word per 15 s of continuous speech; no suppression. Suggested optional guard: require
   committed-classified *additions* to start ≥ `CHUNK_LATENCY_MS` before the boundary.
2. **Kroko env-gated test zero headroom** (§4): `MIN_GROWTH_EVENTS=2` measured==2 on the
   recorded run; `MAX_GROWTH_GAP_MS=2000` < the legitimate 2×cadence gap (2.56 s). Suggested:
   MIN=1 and a median-based or ~3 s gap bound. Suggestion only, per instructions.

## Checks that passed cleanly

- Open-word write surface (§2), cursor retirement removal (§3), rebuild_tail_ends/frozen-end
  correctness (§1B), deletion semantics, straddler-retry (window-front) preservation, harvest
  clearing of pending proposals, `last_word_ms` rebase interaction, emit throttles and storm
  bounds (§6), resolver ambiguity/missing-error loudness (§5), ADR/test contract alignment.

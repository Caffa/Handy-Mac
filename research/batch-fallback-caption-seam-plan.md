# Batch-Fallback Caption Seam — Fix Plan

**Status:** IMPLEMENTED (M1–M4) — live-session verification pending
**Date:** 2026-12-07
**Branch:** `sync/upstream-2026-12`
**Symptoms:** Parakeet live captions (batch-fallback path) — (1) front text vanishes once speech > 15 s, (2) cool-animation replay storms / ordinal-shift remounts, (3) filler filter eats genuine openings per sliding window, (4) window-edge word damage. Speed is GOOD — cadence (~900 ms) and Metal batch decode must stay.

Root-cause investigation (2026-12-07): `should_attach_router` is false for Parakeet TDT v2 (batch-only), so live captions run on the batch-fallback path in `AudioRecordingManager::new` (`src-tauri/src/managers/audio.rs`): every ≥900 ms, `window_tail()` the last 15 s of speech-only audio (+0.3 s pad), full mel re-encode + batch decode, emit the ENTIRE window transcript as `partial-transcription`; the frontend wholesale-replaces the caption per event. Introduced/re-paced by commit `0ac03a2d` (Dec 5, was 2.5 s whole-buffer).

---

## 0. Context (verified in code)

- **Fallback emit site**: `on_audio` closure in `AudioRecordingManager::new` (`src-tauri/src/managers/audio.rs`; constants `STREAMING_INTERVAL_MS=900`, `FALLBACK_WINDOW_SAMPLES=15*16000`, `FALLBACK_WINDOW_PAD_SAMPLES=4800`); decode via `tm.try_lock_for(2s)` → `guard.transcribe(window_tail(...))` → `app_handle.emit("partial-transcription", &result)`. **This is the ONLY emitter of `partial-transcription` in the codebase** (grep-verified).
- **Payload shape**: `TranscriptionOutput { text, model_id, chunk_timeline: #[serde(skip)] }` — segments never serialize; the frontend's `segments`-merge branch is dead; the fallback branch wholesale-replaces `streamingText` + rebuilds `captionSegmentsFromText` (`useLiveCaptions.ts` partial handler).
- **Word timings are NOT available**: `transcribe-cpp` 0.4.0 `Transcript` *does* have `words: Vec<Word>` (t0/t1 ms), but Handy's `transcription.rs` drops everything except text, and `chunk_timeline` is chunk-granular. Threading timings out would mean editing the tinyasr conflict zone → rejected for now (kept as probe, §5).
- **Frontend already has the target machinery**: `stream-text-event` (`StreamTextEvent { committed, tentative, words? }`) listener in `useLiveCaptions.ts` with skip-guard, `filterStreamingText(combined)`, `assignCaptionKeys(buildCaptionSegments(committed, tentative))` → content keys `c|t:<word>#<occurrence>`, tentative-blue → one-shot 700 ms `caption-word-cool` CSS animation on commit (Telegram-style). `useRouterPreview.ts` does **not** consume streaming text (grep-verified). No other frontend consumers of either event.
- **Prior art**: `src-tauri/src/sherpa/protocol.rs` + `revise.rs` (pure committed/tentative state machine, positional alignment, hysteresis, empty-reading-is-NoChange), `research/pass-stall-and-model-swap-plan.md`, `research/apple-telegram-live-captions-cadence-comparison.md`. Learning-log 2026-12-05 documents the current content-key fix and accepts the ordinal-shift case as "rare" — the 15 s window made it constant.
- **`StreamingSeamState::resolve()`**: live-TM branch is shadowed by the `router_attached` early-return in the frame callback — the fallback runs for BOTH `live_captions_model=""` and `live_captions_model=<batch id>` on the **main** TM. The fix covers both by construction; no seam-branch changes needed.
- **Conflict map (tinyasr sessions)**: they touch `src-tauri/src/managers/model.rs`, `lib.rs`, `managers/transcription.rs` (live edits during planning: commits `9e5a296b`, `5cd16918`), `tinyasr/*`, `audio_toolkit/text.rs`, `ModelSelector*` components. Our changes: **zero** `transcription.rs`/`model.rs` edits; one additive `mod` line in `lib.rs`; new standalone files; one confined region of `audio.rs`; frontend files tinyasr doesn't touch.
- **Display growth hazard**: `.live-captions-box` has no max-height — today the 15 s window implicitly caps the box; a monotonic caption needs a display-tail cap (frontend).

## 1. Success criteria (observable, per symptom)

1. **Front-text survival**: dictate ≥60 s continuous speech → the caption's front never regresses; every word once displayed stays displayed (same or corrected text) until the recording ends. Log-wise: `[SEAM]` committed length is monotonically non-decreasing; the pre-fix pattern (text_len shrinking when speech > 15 s) disappears.
2. **No cool-animation replay storms**: on a line containing repeated words, only (a) genuinely-new tentative words mounting and (b) words crossing tentative→committed re-mount per tick. No whole-line blue→black replay per 900 ms event. New-letter latency unchanged (still ≤ ~1 interval + decode ≈ 1.2–1.5 s, measured via existing `[STREAM-CB]`/emit logs).
3. **Filler filter**: `filterStreamingText` strips at most the recording's opening 1–2 filler words, once; a word that survived one event is never eaten by a later event. A lone leading filler may blank the box transiently (<2 s) until the next words commit — accepted, documented.
4. **Window-edge stability**: a word straddling the window front never enters the display as a garbage/duplicated token; it commits with its previous full-context reading.
5. **Non-regressions**: final stop-time paste (full-buffer transcribe in `actions/transcribe.rs`), history, router mode, sherpa streaming path, and voice-insert splice behavior all unchanged. Cadence still ~900 ms fires (`[STREAM-CB]` interval histogram within ±10% of baseline). Decode scope still 15 s (deferred by design).

## 2. Design decisions (with rejected alternatives)

### D1 — Commit rule: **commit-at-exit, previous full-context reading, via wobble-tolerant overlap alignment** ("the seam")

The window keeps sliding exactly as today (zero decode-pipeline change). A new pure state machine maintains:

- `committed: Vec<String>` — append-only frozen words (per recording session).
- `open: Vec<String>` — the uncommitted display reading: an optional **carry** head (words that already exited the window but weren't confidently committed) followed by the fresh reading of the in-window audio.

**Per accepted decode** (`speech_len` = batch-buffer length at capture, `text` = raw decode text, tokenized on whitespace):

```
WOBBLE_SKIP_MAX = 3     MIN_MATCH_WORDS = 6     MAX_COMMIT_PER_TICK = 10     WEAK_RESET_TICKS = 3

cur_front = speech_len.saturating_sub(FALLBACK_WINDOW_SAMPLES)
if cur_front == 0:                                  // window not truncated — nothing can leave
    open = words; return Snapshot{ committed, tentative: open }

// 1) Wobble-skipped suffix–prefix match:
//    find (w, k) maximizing k, w ∈ 0..=WOBBLE_SKIP_MAX, such that
//    normalize(open[|open|-k ..]) == normalize(words[w .. w+k])      (word-normalized: lowercase,
//                                                                    strip trailing .,!?;: — mirrors
//                                                                    revise.rs normalize_word / frontend normalizeKey)
//    Rationale: prev reading = [leaving | shared], new reading = [shared' | new]; the shared reading is the
//    longest suffix of `open` matching a prefix of `words`. words[0..w] is the window-edge wobble zone.
if k >= MIN_MATCH_WORDS:
    align_cut = |open| - k                                    // carry + wobble + leaving words
    commit_j  = min(align_cut, carry + MAX_COMMIT_PER_TICK)   // CAP: bounds divergence over-commit
    committed.extend(open[..commit_j])
    open  = open[commit_j .. align_cut] ++ words[w ..]        // remaining carry prepended to fresh tail
    carry = align_cut - commit_j
else:
    // WEAK path (decode diverged mid-window): keep `open` (stale but visible — nothing is lost),
    // append only the genuinely-new tail: anchor = longest suffix of open (≤5 words) found as a
    // contiguous block in `words`; open ++= words after that block. No commit.
    weak_streak += 1; if weak_streak >= WEAK_RESET_TICKS { open = words; carry = 0; log RESET }
```

**Why this shape** (each failure bounded, nothing catastrophic):
- With agreement, the match is *long* (~14 s of shared reading) and the cut is exact; boundary wobble is absorbed by `w` and the wobble words commit from `open`'s **previous full-context reading** (fixes symptom 4 at its source — wobble never displays).
- Under-commit is **lossless**: un-committed exited words ride in `carry` (still displayed) and drain on later ticks — this dissolves the front-vanishing symptom even when estimates are wrong.
- Over-commit (mid-window divergence shrinks the match) is bounded by `MAX_COMMIT_PER_TICK` (≤10 duplicated words, ≤ ~2 ticks; `carry=0` drains) and logged as `[SEAM-CAP]` — the diagnostic for spurious anchors.
- Weak/diverged decodes freeze the tail (never blank — echoes the "empty reading is NoChange" learning-log lesson) and re-base after 3 ticks.
- The commit point tracks the window front, so the correction window stays the full ~15 s — mid-window corrections keep reaching the display exactly as today (the tentative region is the whole current reading).
- Speech-only audio (VAD gaps removed) is handled because the rule never converts samples↔words except as the per-tick cap; window slides on speech content are absorbed by the alignment itself.

**Rejected alternatives:**
- **LocalAgreement commit-on-two-agree (Telegram tinyasr rule applied mid-window)**: freezes words ~2 s after speaking, killing the 15 s correction ability mid-window that today's wholesale-replace display has; also still needs the same dedup trim at the seam. Rejected as the primary rule (adopted only implicitly — exit-time text has survived ~16 decodes).
- **Decode the leaving chunk separately** (Δ+context mini-decode per tick): converts the unknown word cut into an alignment anyway (no word↔audio timestamps), costs +15–20% decode time, and its reading has *worse* left context than the previous window reading we already have. Rejected.
- **Frontend-only merge**: the alignment would anchor on the *new payload's front* — precisely the wobble zone — the worst possible anchor; cannot fix window-edge damage or later reduce decode scope. Rejected.
- **Proportional/rate-estimate cut**: ±2 words per tick, permanent loss on under-commit, accumulates. Rejected as the cut (retained only as the per-tick cap shape).
- **Word timestamps from `transcribe-cpp` `Transcript.words`**: would make the cut exact, but requires threading timings through `TranscriptionManager::transcribe` — the file another session is editing right now, and Parakeet-GGUF word-row population is unverified. Deferred to an env-gated probe (§5).

### D2 — Event shape: **emit the existing `StreamTextEvent` from the fallback; stop emitting `partial-transcription`**

- `StreamTextEvent { committed, tentative, words: None }` emitted via its existing `tauri_specta::Event` impl (same pattern as `emit_stream_text` in transcription.rs — callable from audio.rs with **no changes to transcription.rs**; the event is already registered in the specta events builder and in `bindings.ts`).
- Frontend reuse for free: skip-guard, filler filter on the stable combined head, `buildCaptionSegments(committed, tentative)` + `assignCaptionKeys` → `c:/t:` keys. Committed is append-only ⇒ keys stable ⇒ no ordinal shifts ⇒ no mass remounts (symptom 2 fixed structurally); new words mount instantly as blue-hot tentative (the "fast feel" preserved), then cool once on commit.
- `partial-transcription` then has **zero emitters** → its listener is deleted (M3), eliminating the double-emission hazard by construction rather than by gating.
- Rejected: extending `TranscriptionOutput` (shared with final-transcription command results + bindings; tinyasr conflict zone); a new event type (new registration, new bindings, new listener — more surface for the same behavior).

### D3 — Frontend render: **keep the existing stream-text path; delete the dead partial path; cap the rendered tail**

- Keys/animation unchanged (D2 gives stable keys). The cool animation fires only on genuine `t:→c:` flips and revised-word remounts.
- **Display tail cap**: when committed grows past ~`MAX_DISPLAY_WORDS` (≈ 60 words / ~4–6 lines), slice the *rendered* segments/streamingText to the tail (after key assignment, so keys stay stable). Old text scrolls out of the box like Telegram/Apple; `committed` still accumulates invisibly. Without this, the overlay box grows unboundedly (verified: `.live-captions-box` has no max-height).

### D4 — Filler filter: **no logic change; semantics become correct by construction**

With a monotonic committed prefix, `combined = committed + tentative` always starts at the recording's true head, so `filterFillerWords` strips the same 1–2 opening words on every event — "at most once per committed prefix" (criterion 3). The current bug (each sliding window's mid-recording head gets eaten, progressively) cannot occur. Keep `filterStreamingText`/`filterFillerWords` and `buildCaptionSegments`' committedCount adjustment exactly as-is; verify via existing tests + a new regression test (repeated events with growing committed must not strip new heads).

## 3. Concrete change list (symbol-level)

### New — `src-tauri/src/fallback_captions.rs` (+ `src-tauri/src/fallback_captions_tests.rs`, `include!` pattern per `sherpa/protocol.rs` convention)
- `pub(crate) struct FallbackCaptionsSeam` — state: `committed: Vec<String>`, `open: Vec<String>`, `carry: usize`, `weak_streak: u32`, `prev_speech_len: usize`.
- `pub(crate) fn on_decode(&mut self, speech_len: usize, text: &str) -> SeamSnapshot` — the D1 algorithm; returns `SeamSnapshot { committed: String, tentative: String }` (words joined with single spaces).
- `pub(crate) fn reset(&mut self)` — clears everything.
- Helpers (private, each unit-tested): `tokenize(text) -> Vec<String>` (whitespace split, keep punctuation), `normalize_word(&str) -> String` (lowercase + strip trailing `.,!?;:`), `suffix_prefix_match(open, words, w) -> k`, `suffix_anchor_append(open, words)`, constants `WOBBLE_SKIP_MAX / MIN_MATCH_WORDS / MAX_COMMIT_PER_TICK / WEAK_RESET_TICKS / ANCHOR_MAX_WORDS(5)`.
- `[SEAM]`-tagged `debug!`/`info!` log lines: per-tick `dt_samples, k, w, commit_j, carry, committed_len, tail_len`; `[SEAM-CAP]` when the cap binds; `[SEAM-WEAK]` on weak path; `info!` on RESET. (Mirrors `[D4-TRACE]`/`[PASS-DIAG]` instrumentation style — this is the acceptance harness.)
- Pure module: no I/O, no Tauri types — tests script word sequences directly.

### `src-tauri/src/lib.rs`
- One line: `mod fallback_captions;` (additive; tinyasr also edits lib.rs — different lines, flag in commit message).

### `src-tauri/src/managers/audio.rs` (confined to the existing fallback region + reset hooks)
- `AudioRecordingManager` struct: add field `fallback_seam: Arc<Mutex<fallback_captions::FallbackCaptionsSeam>>` (next to `batch_buffer`).
- `AudioRecordingManager::new`: construct the seam; clone the Arc into the `on_audio` closure.
- In the `spawn_blocking` decode task (after `drop(guard)`, before the voice-insert block): replace the `partial-transcription` emit with:
  1. `let speech_len` — capture it in the `batch_buffer.lock()` block next to `window_tail` (buffer length at window capture; the buffer may grow during the decode).
  2. `let snap = seam.lock().on_decode(speech_len, &result.text)` — on the **raw** text (before voice-insert splicing, so alignment never sees token text). Lock is leaf-only (never held across the TM lock).
  3. Voice-insert: keep today's semantics — `note_display_chars` on the raw combined length, `splice_display` on `combined = committed + " " + tentative` (the existing "accepted clamp" caveat in the current comment carries over verbatim).
  4. Emit `managers::transcription::StreamTextEvent { committed, tentative, words: None }.emit(&app_handle)` — replacing `app_handle.emit("partial-transcription", &result)`. Update the `info!` emit log to `[SEAM] emit committed_len={} tentative_len={}`.
- `arm_capture()` (next to `self.batch_buffer.lock().clear()`): add `self.fallback_seam.lock().reset()`.
- `set_router_attached()`: add the same reset (a live-model↔fallback branch flip mid-session must not carry protocol state across models).
- **Unchanged (do not touch)**: `window_tail`, the three window constants, `STREAMING_INTERVAL_MS`, the in-flight claim/ordering, cancel checks, `StreamingSeamState::resolve`, `MIN_SPEECH_FRAMES_BEFORE_STREAMING`, the empty-text/`ModelNotLoaded`/`TranscriptionBusy` branches (empty text still emits nothing — "empty reading is NoChange").

### `src/overlay/hooks/useLiveCaptions.ts` + `src/overlay/lib/captionSegments.ts`
- **M2: no change required** (the stream-text listener already renders the new payload correctly).
- **M3**: delete the `partial-transcription` listener effect, `PartialTranscriptionEvent` import, `segmentsRef`, the segments-merge logic, and `setStreamingSegments` usage (grep `streamingSegments` consumers first — expected none render it; if any do, keep the state, stop feeding it). Delete `captionSegmentsFromText` from `captionSegments.ts` + its tests (provably dead: no emitter, and `TranscriptionOutput` never had a `segments` field).
- **M3**: tail cap — after `assignCaptionKeys(...)`, slice to the last `MAX_DISPLAY_WORDS` (60) segments; apply the same slice to `setStreamingText`'s value (keep both consistent). New helper `sliceCaptionTail(segments, max)` in `captionSegments.ts` + tests.

### Docs (M4)
- `DECISIONS.md`: ADR "Batch-fallback committed-prefix seam (commit-at-exit, wobble-tolerant alignment, StreamTextEvent reuse)" with Reconsider-when triggers (§5).
- `learning-log.md`: entry "Batch-fallback 15 s window dropped caption front + ordinal-shift remount storms" (problem → root cause → fix).
- This doc: update status to IMPLEMENTED per milestone.
- `EXPERIMENTS.md` / BLUEPRINT: measurement note + blueprint-keeper pass at session end.

### Explicitly NOT changed
`managers/transcription.rs` (incl. `TranscriptionOutput`, `StreamTextEvent`, `emit_stream_text`), `managers/model.rs`, `sherpa/*`, `actions/transcribe.rs`, `commands/*`, `voice_insert/*` semantics, `LiveCaptionsBox.tsx` render logic, `RecordingOverlay.css` animation/keyframe rules, `useOverlayState.ts` state shape, `useRouterPreview.ts`, history, i18n.

## 4. Milestone plan

### M1 — Pure seam protocol + tests (backend, no wiring)
**Scope**: `fallback_captions.rs` + `fallback_captions_tests.rs` + the `lib.rs` mod line. Temporarily `#[allow(dead_code)]` on public items until M2 wires them.
**Tests** (scripted word sequences — the fixtures are the spec):
1. `short_recording_never_commits`: speech_len < window across N decodes → open = words each time, committed empty.
2. `stable_slide_commits_leaving_words`: open `[A..H]`, words `[C..H X Y]` → commit `[A B]`, tail `[C..H X Y]`, snapshot text = `A B C D E F G H X Y` (monotonic growth).
3. `wobble_word_never_displays`: words `[Z C..H X]` (Z = garbage boundary re-decode) → w=1 match; commit `[A B]` from open's old reading; display contains neither `Z` nor a duplicate `B`.
4. `under_commit_carries_without_loss`: force cap binding (align_cut > carry + 10) → uncommitted exited words stay at open's head and appear in `tentative`; next tick's commit drains them; display never loses a previously-shown word.
5. `weak_match_freezes_but_appends_new_tail`: divergent mid-window reading → open unchanged, new suffix appended via the ≤5-word anchor; no blank, no commit.
6. `three_weak_ticks_rebase_tail`: reset keeps `committed`, rebases `open`.
7. `committed_is_append_only` (property-style loop over randomized sliding sequences with stable middles): committed never shrinks/rewrites; every displayed word survives.
8. `repeated_words_keep_keys_stable_after_commit` — emitted strings feed the frontend fixtures in M3.
9. `reset_clears_all`, `empty_text_is_nochange` (on_decode with empty text returns unchanged snapshot).
10. `cjk_runs_are_single_tokens` (documented limitation: alignment at whitespace-run granularity; display unaffected).
**Run**: `cargo test -p handy fallback_captions` + `cargo check`. **Commit**: `FEAT: fallback-captions seam protocol (pure state machine) + tests`.

### M2 — Wire the seam into the fallback emit (backend, ships symptoms 1/2/4)
**Scope**: audio.rs changes from §3 (seam field, `speech_len` capture, on_decode, StreamTextEvent emit, resets in `arm_capture`/`set_router_attached`, `[SEAM]` logs). `partial-transcription` emission stops here.
**Test plan**: `cargo check`; `cargo test -p handy` (full suite green). Real-session manual verification (existing logs — no new instrumentation beyond `[SEAM]`): dictate ≥60 s; then:
  - `[SEAM]` lines show `committed_len` monotonic, `k` typically dozens of words (this **measures the stable-middle assumption** — the plan's key empirical unknown), `w` mostly 0 with occasional 1–2, `carry` ≈ 0–3, `[SEAM-WEAK]` ≈ 0.
  - `[STREAM-CB]` fire interval histogram ≈ 900–1400 ms as before (cadence preserved; in-flight skips unchanged).
  - Front of the caption visually survives past 15 s (the user's core repro).
- EXPERIMENTS.md measurement step: record a tagged session (existing tagged-recordings flow); compare live caption tail at stop vs final paste (expected: tentative tail ⊆ final text modulo model re-decode; committed prefix may legitimately differ from final paste only in boundary words — document observed delta).
**Commit**: `FEAT: emit committed/tentative stream-text from batch fallback (caption front survives >15s)`.

### M3 — Frontend: dead-path removal + display tail cap
**Scope**: `useLiveCaptions.ts` partial-listener removal, `captionSegments.ts` `captionSegmentsFromText` removal + `sliceCaptionTail` addition, test updates in `captionSegments.test.ts` (add: tail cap keeps last N and preserves keys; growing-committed events never strip new heads via `filterStreamingText` regression fixtures mirroring M1 fixtures 2/3).
**Run**: `bun test src/overlay/lib/`, `bun run lint`, `bun run build`. **Manual**: long dictation — box caps at ~5 lines, new words keep mounting instantly, cooled words stay ink. **Commit**: `REFACTOR: remove dead partial-transcription caption path; cap rendered caption tail`.

### M4 — Filler + window-edge verification, measurement, docs
**Scope**: no new logic expected; verification + documentation. Confirm filler behavior (criterion 3) in a real session with an opening "Okay so…" and a mid-recording "…, like, …". Confirm no boundary-word garbage/duplication (criterion 4) via `[SEAM] w` distribution. Write ADR + learning-log; update this doc's status; blueprint-keeper at session end. **Commit(s)**: `DOCS: ADR + learning-log for batch-fallback caption seam`.

### M5 — Explicitly deferred (not in this change)
Open-tail decode-scope reduction (decode `[commit_point−pad, cur_len]` once seam stats prove stable — cuts per-tick cost ~linearly), and the word-timestamp probe: an **env-gated standalone test** (`src-tauri/tests/`, modeled on `sherpa_spike.rs`) invoking transcribe-cpp directly on a fixture wav, logging `timestamp_kind` + `words.len()` for Parakeet — if populated, a future change can make the commit cut exact. Both documented in the ADR's Reconsider-when.

## 5. Risks & simplification traps

- **The stable-middle assumption is unverified**: the whole alignment presumes consecutive Parakeet window decodes agree on the shared ~14 s (TDT greedy is causal; the reported symptoms are consistent with it). If false, `[SEAM-WEAK]`/`[SEAM-CAP]` rates expose it immediately; damage is bounded (frozen tail ≤3 ticks, ≤10-word transient duplication). **Do not tune the algorithm before reading a real session's [SEAM] stats.**
- **Committed text that turns out wrong is never repairable**: by design — the commit point tracks the window front, so committed words are ~15 s settled and have survived ~16 decodes (the Telegram "old + agreed" rule, implicit). The tail guard is structural (the window), not a tunable — resist adding extra hysteresis; it would shrink the correction window for no measured benefit.
- **Double-emission / listener fight**: eliminated by replacing the only `partial-transcription` emitter (D2). The residual hazard is a stale `partial` listener — removed in M3; between M2 and M3 it is inert (no emitters). Do NOT keep emitting both "for compatibility".
- **`streaming_decode_in_flight` / finalize / stop races**: unchanged guards own this. The seam lock is leaf-only and touched after the TM guard is dropped. A late post-`arm_capture` decode self-heals (cur_front==0 path re-bases `open`); cancel-flag discards most strays. Do not reorder the in-flight claim.
- **`live_captions_model` = batch id vs ""**: both route to the same main-TM fallback (verified in `resolve()` + `should_attach_router`); the seam works for both. A mid-recording branch flip resets the seam via `set_router_attached`.
- **Tinyasr conflicts**: zero edits to `transcription.rs`/`model.rs`; one additive `lib.rs` mod line; audio.rs edits confined to the post-decode emit block + two one-line resets. The audio.rs `on_audio` region is where tinyasr's router work *may* land next — keep the diff surgical and mention the coordination in commit messages. Rebase, don't merge blindly.
- **Simplification traps**: (a) don't "fix" the clock/anchors with sample↔word proportional math — rejected option, only the per-tick cap uses counts; (b) don't add per-word animation-delay cascades (CSS comment forbids — changing delays restart completed animations); (c) don't touch `assignCaptionKeys`/CSS — stable keys now come from the backend invariant; (d) don't strip the wobble-skip `w` — it keeps window-edge garbage out of both display and commit; (e) CJK alignment coarseness is accepted, not a bug to fix here.
- **Display cap vs. i18n/RTL**: slicing by word count is script-agnostic; RTL direction already handled by the box's `dir` attribute.
- **Unspaced-CJK granularity limitation** (deep review 2026-12-07): alignment is whitespace-token-granular, so real unspaced CJK/Thai-style decodes (whole window = ONE token) can never match nor anchor — `committed` stays empty and the display degrades to wholesale-replace with ~2-tick freezes (no garbling, asserted by `unspaced_cjk_degrades_gracefully`). Char-split alignment is the planned follow-up, not part of this change.

## 6. Open questions (defaults chosen)

1. **Delete the dead `partial-transcription` frontend listener in M3?** Default: delete (with `captionSegmentsFromText`).
2. **Live-dot**: the fallback will now light the "Live" indicator (it emits `stream-text-event`, which drives `streaming=true`). Previously the batch path never showed it. Default: accept.
3. **Display cap size**: ~60 words / ~5 lines at default scale — tune to taste after a long-dictation session.
4. **M5 probe priority**: run the word-timestamp probe now (cheap, env-gated, conflict-free) or leave until the seam proves stable in real sessions? Default: leave.

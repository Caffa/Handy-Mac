# Architecture Decisions

## 2026-12-11: Voice-insert final paste resolves a mid-word press after the word in progress

### Status

**Accepted** — commits 46e816d4 (word-end snap in `snap_to_word_boundary`) + 1c7d0a8d (word-granularity flag + after-the-word rule in `token_fraction`).

### Context

After the 2026-12-08 word-timeline fix, a press whose clip anchor landed INSIDE a word's audio span still spliced the token mid-word: `token_fraction` interpolated the press to a character strictly inside the containing span's char range — it can never resolve past the span it lands in — and `snap_to_word_boundary`, the only recovery, scanned just 5 chars forward for whitespace, so any word with more than 5 characters remaining (or end-of-text) kept the raw mid-word index. Runtime evidence (Parakeet TDT final): press 25256 ms resolved to span 45/45 ("selling?") at char 226/232, splicing "…se [[Link]] lling?" where the paste belonged after "selling?". Live placement was already correct for a structural reason: `resolve_placement` uses a different rule — the last word with `start_ms <= anchor` wins and the token goes to its `char_end`, so mid-word presses land after the word in progress. Clocks were consistent (press anchor and word timeline share the processed-clip clock); the flaw was purely the resolution rule.

### Decision

- **Word-granularity flag on the final timeline** (`AudioChunkSpan.word_granularity`, set in `tile_timed_rows`): a row is a word row when its TRIMMED ROW TEXT has no internal whitespace AND the script spaces its words — unspaced-script rows (a whole CJK or Thai sentence is one whitespace-free row, detected via `chunking::is_unspaced`) are NOT flagged and keep proportional interpolation. Model word timestamps and single-word segment rows count; multi-word segment rows and whole-chunk fallback spans stay unflagged. The span's char range includes the leading separator, which rides with the following row.
- **After-the-word rule in `token_fraction`**: for a flagged span, a press with `press_ms >= span.audio_start_ms` resolves to `span.char_end` (after the word in progress); a press in the pause before it resolves to `span.char_start` — the separator riding with the row, i.e. after the previous word, identical to the live rule's gap behavior. Unflagged spans keep intra-span interpolation.
- **Word-end snap backstop** (`snap_to_word_boundary`; `splice_tokens_with_timeline` is its only caller, so this stays final-path-only): when the 5-char whitespace scan fails and the raw index sits strictly inside an ASCII word/punctuation run (a word character continues to its left), walk forward up to `WORD_END_SCAN` (16) chars to the run's end — next whitespace or end-of-text — and insert there. CJK runs bail to the raw index (deliberate no-op, pinned by the CJK test), as do runs that do not terminate within the window (URLs).

### Reconsider when

- **Whisper-final users** (multi-word segment rows) still ride interpolation + the snap backstop, so a press can land one word off inside a long segment. If they report residual placement errors, request word-or-finer timestamps from the whisper backend and let `tile_timed_rows` flag them — the splice needs no further change.
- **A press at a word's exact audio start** now resolves after that word (live parity). If presses at exact boundaries start misplacing one word forward, tighten the branch to `press_ms > span.audio_start_ms`.
- **Live-as-final mode** (`live_captions_as_transcription`) still has no timeline (`LiveFinalOutcome::LiveText` yields `chunk_timeline: None`) and rides the linear clip fraction — carry-over of the existing reconsider bullet below; the fix there is flowing `stream_anchor_ms` + `DisplayBase` words into the final splice.

## 2026-12-11: Voice-insert live placement maps presses through stream word timings

### Status

**Accepted** — the live-placement fix for "insert lands at the front of the live captions". Final-paste path, HTTP server, and frontend untouched.

### Context

Voice-insert presses landed at the FRONT of the live captions while the final paste was correct. Root cause: live placement positioned tokens by the committed-prefix char meter (`chars_anchor`), but streaming engines (tinyasr, sherpa) commit text only at sentence ends — during fluent dictation the whole open sentence lives in the tentative tier and the meter lags the visible text (often 0). The final path was already exact: it maps audio-time `clip_anchor_ms` anchors through the final model's word timeline (`token_fraction` + `tile_timed_rows`, ADR 2026-12-08). The live path simply had no equivalent of that mapping. This corrects the 2026-12-08 belief that "live captions were exact because they splice at display-time char anchors" — that held only for whole-blob coordinates (batch fallback) or presses at the visible end.

### Decision

- **A new press anchor, `stream_anchor_ms`**: raw 16 kHz samples fed to the live-captions router while armed, converted to ms — the same audio clock `StreamWordTiming::start_ms` lives on. Counted in `raw_router_feed` after the armed rising edge (`CaptureControl.stream_fed_samples`, reset in `arm()`), read in the registry exactly like `clip_anchor_ms` (gated on armed). It is the ONLY valid anchor for live placement: the wall-clock `ms_anchor` includes the begin→arm hold (up to 2 s off), and `clip_anchor_ms` runs on the VAD-processed clip (non-linear, silence dropped).
- **`splice_display_with_words`** (`voice_insert/live_placement.rs`): tiles the word timings against the committed+tentative display pair (mirroring `tile_timed_rows`: blank words dropped, split by the tentative flag, whitespace skipped at the cursor, exact trimmed match at the cursor — never substring search; unexplained trailing text rejects), then places each token after the last word whose `start_ms <= stream_anchor_ms` (inclusive boundary; mid-word presses land after the word in progress; an anchor before every word lands at the front of the first word's tier). Tokens apply per tier in click order (`index = min(len).max(copied)` so order wins on regression); the join tidy is the shared `insert_token_at`. Tokens without a stream anchor keep the legacy committed-meter placement.
- **Byte-identical fallbacks**: no tokens → inputs unchanged; no words, empty words, or a tiling mismatch → `(splice_display(committed, tokens), tentative)` exactly as before. `splice_display` stays for the batch-fallback path (whole-blob coordinates, no timings) and is now documented as the no-timings legacy path.
- **The cached display base carries the timings** (`DisplayBase`): `note_display_base` now takes `Option<&[StreamWordTiming]>`, so the press refresh (`record_token_with_refresh`) and every later streaming emission run the same word-timed splice over the same raw base — a tentative→committed promotion re-resolves to the same word, and one debug line at the press logs the four anchor numbers only (never token text).

### Reconsider when

- **The Chinese script preview conversion diverges word text from display text** (`PreviewScript::convert` rewrites committed/tentative but not `word.text`): tiling mismatches and live placement silently degrades to legacy front-placement. If CJK users report this, convert word texts the same way before tiling.
- **Engines that emit no word timings for streaming** (transcribe-cpp streams): they keep legacy placement by design; if one gains timings, they get exact placement for free.
- **Live-as-final mode is enabled** (`live_captions_as_transcription`, exists today, default off): the live text becomes the paste, so `stream_anchor_ms` would need to flow into the final splice (it is currently live-display-only and ignored by `token_fraction`).

## 2026-12-08: Voice-insert final placement uses final-model word timestamps (intra-chunk timelines)

### Status

**Accepted** — commits db364907 (single-transcript timelines), 00cff7c0 (multi-chunk refinement), e2489a41 (legacy warn), e6ac6d9e + 390d8b1a (immediate caption refresh on insert).

### Context

Insert presses arrive in audio time, but before this change a single-transcript (non-chunked) run had no timeline at all: `join_chunks_with_spans` returned `chunk_timeline: None`, so the splice placed the token at the press's *linear audio fraction* of the final text's char length. With long pauses in the dictation (thinking time mid-recording), a press fired during a pause mapped to a far-too-early char — a press at 1.3 s of a 20 s clip landed inside the first word even though four words had already been spoken. The live captions, meanwhile, already showed the token at the right spot (display-time anchors are exact); the final paste disagreed with what the user saw. Separately, inserting a token produced no caption update until the next engine emission, so on a quiet pause the overlay could sit without ever showing the insert.

### Decision

- **`transcript_spans` builds per-word/per-segment spans for ALL runs** (`managers/transcription.rs`): the final model's own word timestamps (Parakeet TDT emits real word times; Whisper fills SEGMENT rows) tile the transcript text exactly — a row's char range starts at the previous row's end, so separator whitespace rides with the following row and a press landing before a word resolves to the separator, never past it. Audio ends stay monotonic with positive width (TDT zero-duration rows exist). Any untimed family, blank-row shape, or text/timestamp mismatch degrades to the old whole-span fraction (`None`), with one `debug!` naming the timestamp kind and kept-row count.
- **Multi-chunk runs refine per chunk**: each chunk's word spans keep their intra-chunk audio times (offset by the chunk's clip start) and nest inside the chunk's joined-text char range; untimed chunks keep their whole-chunk span.
- **Legacy warn when no timeline and no clip anchor**: `token_fraction` warns once per token per final splice (naming `clip_anchor_ms`, `total_clip_ms`, timeline presence) when placement rides the display-meter fractions. Priority chain order unchanged.
- **Registry caches the raw display base; the server re-emits on insert**: the emit paths (`emit_stream_text`, the batch-fallback closure) hand `note_display_base` their raw pre-splice committed/tentative pair; `record_token_with_refresh` pushes the token and re-splices the cached base under one lock, and `AppInsertDeps::record_token` emits `StreamTextEvent` with the refreshed text immediately (nothing without a cached base). The base is never spliced text — splicing is re-derivable from raw, not the reverse, so tokens cannot double-insert.
- **Accepted approximation:** fraction transfer across LLM rewrites is unchanged — spans are built on the pre-rewrite text and `token_fraction` still normalizes against the last span's `char_end`.

### Reconsider when

- **Live-as-final mode returns** (live captions becoming the pasted text): it is still linear — its emission path has no model timestamps to tile, so it keeps the display-meter anchors.
- **Untimed final models** (Moonshine, SenseVoice, Canary, Voxtral, Qwen3 — all-zero rows): they degrade to the old whole-clip fraction by design; if any gains timestamps, its spans come for free.
- **QA findings** on separator tiling or multi-chunk char offsets (e.g. phantom-slot ±1 shifts at chunk boundaries interacting with per-word spans) — revisit the charging rule in `tile_timed_rows`.

## 2026-12-08: Post-process seam returns Option<String> — fallback at the overwrite site, not an outcome enum

### Status

**Accepted** — commits 07e76c7f (blank-rescue, upstream 889fca0d) and the sync-2026-12 adoption of upstream b99b9af2's seam, refactored to the fork's shape.

### Context

Upstream b99b9af2 models post-processing as a `PostProcessOutcome` enum at the `process_transcription_output` call site. The fork's seam instead returns `Option<String>` (`actions/post_process.rs`): the LLM step yields `Some(text)` or `None`, where `None` covers every "no usable reply" case — a reply that is blank once cleaned, and a reply that never arrives (the whole step is bounded by `POST_PROCESS_TIMEOUT` and the timeout arm returns `None`). The fork also already distinguished "nothing to process" from "processing failed" for the notices framework, which an outcome enum would have had to encode as variant identity.

### Decision

- **The seam returns `Option<String>`; blank, timeout, and `None` all fall back to the original dictation at the overwrite site** (`final_text = processed_text` runs only on `Some`). The dictation always pastes; no failure mode can blank the user's text.
- **blank=skipped vs timeout/empty=failed is distinguished by the `post_process_failed` bool computed inside `process_transcription_output`**: `!is_blank_transcription(&final_text) && processed.is_none()` — a blank input means there was no speech to process (not a failure), anything else that yields nothing is a failure the user hears about via the notices framework. `ProcessedTranscription` carries both the bool and the doc comment explaining the fold.
- No fork code constructs upstream's enum; the bool is the only skip/fail signal consumers (`actions/transcribe.rs`, `managers/transcription_jobs.rs`) see.

### Reconsider when

- Upstream's `PostProcessOutcome` gains fork-relevant variants (e.g. distinguishable retryable-vs-permanent failures, or a "used fallback" state history needs) — then re-fold the bool into an enum at the seam, not before.

## 2026-12-08: Error-surface boundary — notices, sonner toasts, error_events, and the overlay never mix

### Status

**Accepted** — notices framework from upstream b99b9af2 (commit 0f35e0b4), fork divergence documented in AGENTS.md "Error notices". This ADR pins the whole boundary in one place.

### Context

Handy has four places a failure can appear: the notices framework (`src-tauri/src/notices.rs` + `NoticePanel.tsx` + `lib/notices.ts`), sonner toasts, the legacy `error_events.rs` event channel, and the recording overlay. Upstream b99b9af2 renders dictation notices in the overlay; the fork deliberately diverges — the overlay's visibility is owned by the `AppState` machine (`transcription_coordinator.rs`), and injecting transient error UI there breaks the pure Idle=hidden rule. Without a written boundary each new error re-litigates which surface to use.

### Decision

- **Notices = async backend failures** (dictation, file jobs, model loads): Rust sends `NoticeCode`s, never display strings; one notice per `NoticeSource`, a newer replaces the older, and the notice ends when the source next succeeds (`notices::clear` before raising within a session) or the user dismisses it. They surface in the main window and the tray — **never in the overlay**.
- **Sonner toasts = user-initiated settings-window actions only** (the fork boundary: upstream's overlay-notice behavior is not adopted).
- **`error_events.rs` stays wired only at its 5 pre-existing sites and gains none** — new errors go through `notices::raise` (a few lines, no new UI).
- **The router keeps its macOS notification beside notices** — router results are already delivered via notification, and that delivery channel is orthogonal to failure reporting.

### Reconsider when

- A fourth surface becomes necessary (e.g. tray-only silent reporting) or upstream unifies its error surfaces — re-derive the boundary then; until then every new failure maps to `notices::raise` by default.

## 2026-12-08: Transcription jobs vs retry worker — two queues by design, do not merge

### Status

**Accepted** — transcription_jobs.rs added in the 2026-12 sync cycle (commit fb8dc86d, upstream 73c09585); retry_worker.rs predates it (commit df3f8949).

### Context

After adopting upstream's file-transcription feature the codebase holds two async transcription queues: `managers/transcription_jobs.rs` (file transcription + manual retry, added P6) and `managers/retry_worker.rs` (automatic dictation retry). They look like duplicates; merging them was considered during the sync and rejected because their concurrency contracts differ. The risk of a future "cleanup" merge is real, so the separation is recorded as a decision.

### Decision

- **`transcription_jobs.rs` = file-transcription + manual retry queue with per-chunk `TranscriptionManager` locking**: a job holds the manager only for the chunk it is decoding, so dictation yields are never blocked for more than one chunk — the locking granularity is the load-bearing property, not an implementation detail.
- **`managers/retry_worker.rs` = automatic dictation retry**: a separate mechanism with its own trigger model (background worker retrying failed dictations), untouched by the sync cycle.
- **Do not merge them.** Different triggers (user-initiated file jobs/manual retries vs automatic background retries), different lifetimes, and the per-chunk locking contract would be the first casualty of a unified queue.

### Reconsider when

- Upstream unifies the two queues (or a refactor makes per-chunk locking impossible to maintain) — then re-derive the concurrency contract for the merged shape before adopting.

## 2026-12-07: Bottom-anchored overlay window — pill glued to the screen, captions grow upward

### Status

**Accepted** — commits e4994950 (overlay_window_y extraction), 74f7a726 (Bottom anchor), 8a754d1d (frontend flip). macOS-only.

### Context

In `OverlayPosition::Bottom|None` the top-anchored 280·s live-captions window spilled below the screen: the caption box (window-relative top 80·s) rendered ~11·s px BELOW the screen bottom edge — invisible. Growth made it worse.

### Decision

- **`overlay_window_y` (src-tauri/src/overlay.rs) pins the window's BOTTOM edge at the constant `W_b = y0 + 280·s` for live-captions geometry** (`y = W_b − actual_height`): the pill is pixel-invariant across window heights, growth moves only the top. The router preview canvas (confirming/processing) keeps the legacy top-anchored y0; the live-captions-geometry flag derives from the same `is_router_preview_state` predicate the height decision uses, so y and height cannot disagree.
- **The frontend flips for Bottom|None** (`.overlay-position-bottom`): pill container `bottom: 216·s` — screen rows [y0+4·s, y0+64·s] for ANY height, exactly the base-geometry rows — caption box `bottom: 292·s` (16·s gap above the pill, same as Top's gap). Router tall states and non-macOS never flip (`shouldFlipPillForBottom`, `useOsType`).
- **The caption grow hook reserves the box's window-edge offset in both layouts** (`boxReservePx` in useCaptionPanelGrow; `computeCaptionWordCap`'s `reservedPx`): 292·s when bottom-anchored (`CAPTION_BOX_BOTTOM_OFFSET_PX`) so the request is `measured + 292·s + 32·s`, and 80·s when top-anchored (`CAPTION_BOX_TOP_OFFSET_PX`) — the top layout changed in commit 5201c905, which fixed a 48·s (≈2 line) clip of the box bottom. Former `bottomReservePx` reserved only the bottom case (top passed 0).

### Reconsider when

- OVERLAY_PILL_HEIGHT or the pill container height (60·s) changes — the 216·s / 292·s constants and `y0`'s `(OVERLAY_PILL_HEIGHT + 4.0)·s` all encode it; recompute from the CSS container rows.
- The caption box's base-geometry top offset (80·s) or the base window height (280·s) changes — `W_b = y0 + 280·s` and the grow hook's default `reservedPx = 80` encode them.
- The overlay ever needs to run its Bottom layout on Windows/Linux — the frontend flip is macOS-gated and the Rust bottom-anchor is now macOS-gated with it (`live_captions_window_y`, non-mac keeps the legacy top-anchored y0); drop the `useOsType` gate and the Rust `#[cfg]` pair together and re-verify the GTK layer-shell anchor interplay first.

## 2026-12-07: Batch-fallback committed-prefix seam — commit-at-exit alignment; StreamTextEvent reuse for the Parakeet window path

### Status

**Accepted** — live-session verification pending (≥60 s dictation, read `[SEAM]` stats). Commits 41e87fd6 (M1 pure protocol + fixtures), 7ee6b80c (M2 fallback wiring), ccc75bc4 (M3 frontend dead-path removal + tail cap). Plan: `research/batch-fallback-caption-seam-plan.md`.

### Context

Parakeet TDT v2 is batch-only in transcribe-cpp (`supports_streaming: false`), so its live captions run on the batch-fallback path in `AudioRecordingManager::new` (`window_tail` 15 s re-decode every 900 ms, introduced by 0ac03a2d). Each tick emitted the ENTIRE window transcript as a flat `partial-transcription` string that the frontend wholesale-replaced. Consequences: the caption front vanished once speech exceeded 15 s (older text is in no future partial); content+occurrence keys (the 2026-12-05 fix for whole-buffer re-decodes) shifted ordinals for repeated words on every window slide → mass span remounts → the 700 ms `caption-word-cool` animation replayed blue→black across the line per tick; `filterFillerWords` re-stripped a leading filler from each new sliding head. The sherpa path already solved this shape of problem with a committed/tentative protocol (`sherpa/protocol.rs`).

### Decision

- **Commit-at-exit with wobble-tolerant alignment** (pure module `src-tauri/src/fallback_captions.rs`, state machine `FallbackCaptionsSeam::on_decode`): consecutive window decodes share a long stable middle, so the longest suffix-of-open ↔ prefix-of-words match (word-normalized) is the alignment; words that left the window commit from their PREVIOUS full-context reading, window-edge wobble (≤ `WOBBLE_SKIP_MAX = 3` words) is skipped and never displayed. Under-commit is lossless (uncommitted exited words ride in `carry` and drain), over-commit is capped (`MAX_COMMIT_PER_TICK = 10`, logged `[SEAM-CAP]`), diverged decodes freeze the tail (never blank) and rebase after `WEAK_RESET_TICKS = 3` (`[SEAM-WEAK]`). `MIN_MATCH_WORDS = 6`.
- **The commit point tracks the window front, so the correction window stays the full ~15 s** — committed words have survived ~16 decodes (the Telegram "old + agreed" rule, implicit). No extra hysteresis knob: the window IS the guard.
- **The fallback emits the existing `StreamTextEvent { committed, tentative, words: None }`** instead of `partial-transcription` (whose sole emitter this was). The frontend's stream-text path — content keys, blue→ink cool-once, filler filter on the stable combined head — works unchanged; `partial-transcription`'s dead listener and `captionSegmentsFromText`/`p:` key namespace are deleted. Zero edits to `managers/transcription.rs`/`managers/model.rs` (tinyasr sessions active there).
- **60-word rendered tail cap** (`sliceCaptionTail` after `assignCaptionKeys`, streamingText rebuilt from the sliced tail when the cap binds): the box has no max-height and previously relied on the 15 s window as an implicit cap; `committed` keeps accumulating invisibly on the backend.

### Reconsider when

- Real-session `[SEAM-WEAK]`/`[SEAM-CAP]` rates are high: the stable-middle assumption (consecutive Parakeet window decodes agree on the shared ~14 s) is failing — do NOT retune constants before reading a real session's stats; first try word timestamps.
- transcribe-cpp `Transcript.words` timestamps get threaded out (M5 probe: env-gated `tests/` spike): the alignment cut becomes exact and the wobble/anchor machinery can shrink.
- Per-tick decode cost matters: decode only `[commit_point − pad, live edge]` (M5 deferral) — the seam makes the commit point explicit, so the open-tail scope reduction becomes safe.
- A streaming-capable Parakeet export becomes viable (today `parakeet-unified-en` RTF 1.4–2.0): route it through `should_attach_router` instead of the seam.

## 2026-12-07: tinyasr experimental live engine — GPL accepted for private fork; id-gated parallel slot; weights runtime-downloaded, never redistributed

### Status

**Accepted** — experiment track. Commits e1ce3191 (T1+T2 engine wrapper), fbe0465c (T3 registry), 5cd16918 (T4 bundle download/delete), 9e5a296b (T5 model slot), d5605ab7 (T6 stream worker), 83e4e00b (T7 spike).

### Context

The live-captions cadence work ([live-stream-primary ADR](#2026-12-07-live-stream-primary-display-re-decode-passes-revise-committed-only)) pointed at chunk-cadence emission as the quality lever; Telegram's `tinyasr` crate ships an EN pack with ~320 ms chunks, end-of-turn freezing, and a committed/tentative event stream — measured RTF 0.195 and exact-transcript accuracy on our doubled zipformer clip (see `tests/tinyasr_spike.rs`). But: the crate is GPL-3.0-or-later (Handy is MIT), the weights are GPL-licensed model packs hosted in the upstream repo, and the engine is a third streaming backend alongside transcribe-cpp workers and the sherpa engine.

### Decision

- **GPL accepted for this private fork only.** The `tinyasr` crate links into the binary, which carries GPL obligations for any distribution of this branch. No upstreaming of any tinyasr-touching commit; release builds must not include it until a license decision changes. This is a user-approved private-fork experiment.
- **Id-gated parallel slot, not a third backend path.** The engine owns `tinyasr_engine: Arc<Mutex<Option<TinyasrStreamModels>>>`, structurally parallel to `sherpa_engine`; dispatch (`load_model`, stream worker) is a pure id-prefix check (`dkaraush/tinyasr-` via `is_tinyasr_model`, macOS-gated like the module). The families are disjoint prefixes, so exactly one of the two slots can hold a model, and every load path cross-clears the other slot. No sherpa file changes beyond the single cross-clear line in `load_sherpa_model`; transcribe-cpp paths are untouched.
- **Weights are runtime-downloaded, never redistributed.** The registry entry points at the upstream repo's raw URLs (commit-pinned e4faba5; primary sha256 recorded, bundle byte-count verified); no `.tzf`/`.gz` binary ever enters the repo, releases, or the DMG.
- **Session borrow discipline:** `tinyasr::Session<'m>` borrows `&'m Models`, so the slot holds models only; the worker builds a per-stream session and drop-and-recreate (no in-place reset exists) is the documented recycle pattern. All Event→display mapping stays in `TinyasrTracker` so the preview pipeline is shared with sherpa unchanged.
- **URL-source bundle download:** the VAD pack is fetched via `derive_bundle_url` (trailing-filename swap on the primary URL, same cancel token, `.partial` + content-length check, no sha — bundle integrity is pinned by the commit revision in the URL); `delete_model` loops every pack file + partial via the T3 `model_files` helper.

### Reconsider when

- The experiment fails Handy's tagged-data scoring (EXPERIMENTS.md flow) or upstream abandons the crate: drop the registry entry + slot (revert commits above; no shared file was restructured for it), keeping the sherpa pipeline untouched.
- A Handy release line wants tinyasr: resolve the GPL question first (dual-build without the crate, or license purchase/replacement) — do not distribute the current branch.
- tinyasr gains a reset/timeline API or an owned-Session constructor: revisit the drop-and-recreate recycle (a warm in-place session could cut the per-stream tracker rebuild).
- Thread pool (`TINYASR_NUM_THREADS = 2`) or re-decode pacing measurably differs on ARM vs the spike numbers: retune from spike evidence, not intuition.

## 2026-12-07: Live-stream-primary display; re-decode passes revise committed only

### Status

**Accepted** — supersedes "Reach-bounded open-word install for re-decode passes" and "Re-decode pass owns display cadence; pass tail pad ≥ encoder ChunkSize" (both 2026-12-07, below). The 1.5 s pass tail pad stays (passes must still decode through the live edge to see settled committed audio); what changes is WHO owns the open segment.

### Context

Despite the reach-bounded install, mid-speech captions still advanced only at harvests ([PASS-DIAG] traces: identical-snapshot runs, commit-clustered 2-6 word jumps, 2.1-2.4 s emission dt). Verified root cause (plan §1, `research/pass-stall-and-model-swap-plan.md`): the pass-primary design made display growth depend on pass merges. (i) The retire rule (`tokens_consumed = usize::MAX` between first pass and next harvest) silenced live ingest, so the display was 100% pass-driven between harvests. (ii) Additions were classified committed by comparing PASS-clock times against the frozen LIVE-clock boundary `segment_offset_ms`. (iii) The hysteresis streak structurally starved while speech continued: each pass added another committed-classified addition to the proposed COMMITTED REGION, the region text never stabilized, `stable` stayed false, and deferred passes dropped the committed-classified part of `new_tail` on install.

### Decision

- **The live stream owns the open segment** (commit 902e811c): `ingest()` folds tokens at the model's chunk cadence; `tokens_consumed` is never retired by a pass. Display cadence = model chunk cadence (~1.28 s Kroko, ~320 ms on the new Zipformer EN 320 ms model). The Kroko-cadence trade is accepted: between commits, Kroko's display steps at ~1.28 s instead of the pass-smoothed ~300 ms — the 320 ms model is the cadence fix, not a Kroko retune.
- retired 2026-12-08 — ALL-CAPS output (LibriSpeech corpus); tinyasr adopted instead
- **A pass is a committed-territory reviser only**: `revise_window` aligns candidates against the committed window words alone; open-classified candidates (start ≥ `segment_offset_ms`) are dropped, never installed or deferred. Hysteresis (2-pass streak), live-edge guard (1.5 s), silent deletion, and the straddler retry are unchanged for committed rewrites. Deferred passes touch nothing.
- **`ReviseOutcome::TentativeReplaced` is deleted** (no frontend consumers): a pass that does not revise committed words is `NoChange`.
- **The cross-clock boundary stays approximate by design** (fed−640 clamp, plan §4.3): a boundary word's worst case is keeping its live reading until a post-harvest revision — suppression is structurally impossible. Do not retune the clocks in this design.
- **Contract re-pinned by tests**: `revise_live_primary_tests.rs` (open words verbatim under covering passes, live growth continues between passes, open-classified additions dropped), flipped `revise_tests`/`revise_policy_tests`, and the env-gated `sherpa_protocol` cadence gates re-paced to chunk cadence (commit 958e7739; verified both models: Kroko 2 events/1200 ms gaps, Zipformer 10 events/400 ms gaps). The [PASS-DIAG] instrumentation stays as the post-fix acceptance harness: identical-snapshot lines should sit at ≈0 in real sessions.

### Reconsider when

- A real post-fix session still shows identical-snapshot runs or stalled growth: the next suspect is live-stream rescore instability (the live cumulative hypothesis rewriting already-folded words — the original retire rationale); add a [LIVE-DIAG] log of `ingest()` fold counts before touching the design.
- The ~1.28 s Kroko between-commit cadence is judged unacceptable in practice: revisit a pass-driven smoothing mode for Kroko specifically (open question in the plan), or steer users to the 320 ms model.
- Committed-revision streaks of `CommittedRevised` pile up in real logs (boundary misclassification batches): re-derive the 640 ms `CHUNK_LATENCY_MS` approximation against the misbehaving model.

## 2026-12-07: Reach-bounded open-word install for re-decode passes

### Status

**Accepted**

### Context

On Dec 6 live captions silently deleted freshly-spoken words ("managed", "hungry"): a pass reading that reached LESS far than the live ingest had already displayed wiped those words. Root cause: both install sites (`replace_tentative_only` and `revise_with_committed` in `sherpa::revise`) replaced the whole tentative word list UNGATED, and a pass reading's reach legitimately lags the live display edge — live ingest emits on the Kroko chunk burst (~1.41 s of buffered audio), while a pass's reading ends where its decode reached, up to a chunk behind. The staleness gate could not catch this: the pass was fresh (its window end trailed the live edge within tolerance), it simply decoded less deeply than the display edge. Wholesale replacement was safe in the equal-reach world but wrong the moment pass reach and live display edge diverge.

### Decision

- **Install is reach-bounded** (commit this ADR): both pass-install sites replace only open words within the reading's coverage — `[base, last candidate word start + REVISION_REACH_TOLERANCE_MS (250 ms)]` — and retain open words beyond the reach limit. Retention is recomputed per pass; a later pass with longer reach (or the covering pass at the new 1.5 s tail pad) replaces the retained words when its reading covers them. The tolerance absorbs timing skew between the pass clock and the live word clock; `rebuild_tail_ends` heals the two splice junctions (ends are derived data, starts are the invariant).
- **Total ingest retirement is deliberately kept** (`tokens_consumed = usize::MAX` at install): the live cumulative hypothesis is NOT append-only (sherpa can rescore or rewrite already-ingested words), so folding live tokens on top of installed pass words risks duplication; beyond-reach retention already preserves the words retirement would have deleted, and pass cadence (~300 ms) drives display freshness.
- **The contract is pinned by tests**: `revise_reach_tests.rs` covers the subsumption and revision paths — beyond-reach retention, junction healing, reach-limit boundary (word start at/beyond the limit), empty-reading no-op, and committed-region interaction.

### Reconsider when

- A model with a larger encoder chunk ships: reach lag grows with chunk size, so `REVISION_REACH_TOLERANCE_MS` must be re-derived against the new chunk burst (the invariant is "tolerance ≥ one worst-case pass-behind-display gap", not the 250 ms constant).
- Cross-clock skew > 250 ms between pass readings and live word times is observed. The failure signature is DIFFERENT from the deletion bug: too much tolerance duplicates words at the splice junction (a retained word overlapping the reading's last word), never silently deletes.

## 2026-12-07: Re-decode pass owns display cadence; pass tail pad ≥ encoder ChunkSize (T)

### Status

**Accepted**

### Context

The Kroko EN streaming encoder ships `T = 141` frames / `decode_chunk_len = 128` frames at a 10 ms frame shift: a decode only fires while `frames_ready > last_block_start + ChunkSize` (~1.41 s buffered) and each decode advances the cursor by 1.28 s of new audio (`online-recognizer-transducer-impl.h`, sherpa-onnx v2.0.3). The live decoder therefore yields new tokens in one burst per ~1.28 s of speech. The M3 re-decode pass (300 ms cadence, authoritative full-context reading of the ≤15 s rolling window applied via `revise_window`) was supposed to smooth this, but its tail pad was 0.5 s — sized for finalize-style "don't lose the last words", not for decoding THROUGH the live edge: at the worst mod-128 block alignment a pass needs pad ≥ ChunkSize (T ≈ 1410 ms) + feature-window margin, and 0.5 s covered only ~29% of alignments, so pass readings mostly ended at the live decoder's last chunk and display cadence stayed quantized to the encoder's steps (measured: exactly one tentative growth event on the 3.85 s test wav). Second finding: the revision hysteresis compared whole-window candidate texts across passes; with a live-edge-reaching pad every pass's open tail grows, which pinned the streak at 1 and starved mid-speech committed corrections. Analysis: `research/kroko-live-caption-cadence-investigation.md`.

### Decision

- **The re-decode pass owns display cadence.** `PASS_TAIL_PAD_SECONDS = 1.5` (commit dfb03d89) tails every pass (threaded and sync fallback): pad ≥ encoder ChunkSize (T) + margin, so every pass decodes through the live edge and display advances at the pass cadence (~300 ms + decode) regardless of the model's internal chunking. Finalize keeps its own `TAIL_PAD_SECONDS = 0.5` — it is paste-adjacent and display-only, not cadence-bearing.
- **Hysteresis measures committed-region stability** (commit 08373531): the `REVISION_STABLE_PASSES` streak compares the proposed committed region only (`new_tail[..new_tail_committed_count]`), never the whole reading — open-tail growth between passes must not reset it.
- **The contract is pinned by tests** (commit a1ac65b8): unit tests for the hysteresis scope; integration cadence assertions (≥ 6 post-cold-start tentative growth events, max fed-audio gap ≤ 900 ms, live-edge lag ≤ 1200 ms). The integration feed loop is paced ≈ realtime because the pass freshness gate is audio-space — a tight loop outruns pass decodes ~50× and drops every pass as stale, silently skipping the pass path (which is what happened across the pass feature's whole test history: 0 passes applied per run).
- **Traceability** (commit f51add14): `logging::mono_ms()` stamps stream emissions (`t=+…ms dt=…ms`) and pass applies/drops with sub-second precision, since file log timestamps are second-resolution.

Measured (Kroko test wav, env-gated `sherpa_protocol`): pre-fix 1 tentative growth event (encoder cold-start burst at fed 1500 ms, first word shown ≈ 1500 ms late); post-fix 9 post-cold-start growth events, max gap 600 ms, first word displayed at fed ≈ 400 ms, live-edge lag ≈ 0 ms, stream RTF 0.83, with all prior legality/feed-budget/prefix/recycle assertions unchanged.

### Reconsider when

- A model with different encoder geometry ships (different T, decode_chunk_len, or frame shift): re-derive the pad bound — the invariant is `pad > ChunkSize (T) + feature-window margin`, not the 1.5 s constant. A smaller-T Kroko export (typical streaming zipformer2 exports use T = 32 / shift = 8 → 80 ms steps) would let the pad shrink, shortening passes and tightening the freshness margin.
- Pass decode wall time grows so ~2× decode staleness routinely exceeds `PASS_STALENESS_TOLERANCE_MS` (450 ms): most passes would drop and cadence degrades back toward burst behavior — lengthen the tolerance or shrink `SCRATCH_CAP_SAMPLES`.
- Real-dictation churn complaints from the faster display (the pass now rewrites the tentative every ~300 ms): raise `EMIT_MIN_WALL_INTERVAL_MS` or emit only when a pass actually changed text more than the throttle floor.

## 2026-12-06: Off-thread sherpa re-decode passes with gated result application

### Status

**Accepted**

### Context

The 2026-12-05 sherpa ADR ran the periodic full-context re-decode pass synchronously inside `SherpaEngine::feed`: every 300 ms of fed audio, the feed thread decoded a ≤15 s window before returning. On the Kroko EN model that blocked a feed for up to ~500 ms (1 ORT thread), starving live-caption ingest mid-sentence — visible as captions freezing in bursts. Raising the intra-op thread pool (`SHERPA_NUM_THREADS = 4`, commit eab263f2) shrank but did not remove the stall (122 ms max). Moving the decode off the feed path creates the classic async-revision hazards: results arrive late (possibly after the window's audio has aged past the live edge), arrive after a session recycle, and arrive after an endpoint harvest has rebased the segment clock.

### Decision

`SherpaEngine` hands window snapshots to a session-lifetime pass thread (`sherpa::redecode::RedecodeRunner`) and applies completed readings at a later feed under pure `pass_decision` gates (commit ef714d8d):

- **State ownership**: the pass thread owns ONLY an `Arc<OnlineRecognizer>` clone plus job/result channels — it produces a raw `SegmentResult` and never touches `StreamProtocol`. All protocol mutation (revise + snapshot synthesis) happens on the feed caller's thread, so the protocol stays single-threaded by construction. The engine owns the `Arc`; the thread's clone keeps the model alive only until the engine drops and the channel closes (bounded by one in-flight pass's decode), preserving the drop-as-cancel path.
- **Versioning rules**: every job carries a monotonic `seq` from `pass_seq`, which is NEVER reset across session recycles. Exactly one pass is in flight (`pass_in_flight`); a completed result applies only when `seq == pass_in_flight` and `seq > last_applied_seq` (defensive floor), so pre-recycle leftovers and duplicates are dropped by construction. In-flight gating subsumed the old `skip_next_redecode` budget backoff: a cadence slot due while a pass runs resets the counter and waits instead of skipping.
- **Freshness gate** (`PASS_STALENESS_TOLERANCE_MS = 450`): a result whose window end trails the live fed-sample edge by more than the tolerance is dropped. This is load-bearing, not cosmetic: `revise_window` replaces the tentative wholesale assuming the pass saw audio up to the live edge, so a stale application DELETES words spoken after the snapshot and leaves live ingest retired until the next pass — visible flicker. Slow passes are dropped and re-launched, never applied late.
- **Harvest gate**: an endpoint harvest since launch rebased the segment clock the reading was aligned against; its result is dropped (`harvested_since_launch`).
- **Emit throttle**: tentative-only emissions now need both the sample-space floor (~100 ms of audio) and an 80 ms wall-clock floor (`EMIT_MIN_WALL_INTERVAL_MS`), so a completed pass cannot burst-emit for already-fed audio; committed changes bypass both.
- **Fallback**: if the pass thread could not spawn (or died), `launch` fails on send and the engine degrades to the kept synchronous `run_redecode_pass` — re-decodes still happen, just blocking.
- Keep-warm interplay: finalize recycles the engine in place (commit d16a9a19); recycle clears the launch slot and harvest flag but keeps `pass_seq`/`last_applied_seq` monotonic across sessions.

Measured on the Kroko test wav: average feed wall 21 ms → 1 ms, max single feed 122 ms → 30 ms; integration test asserts max single-feed < 150 ms.

### Reconsider when

- Pass wall time grows past `PASS_STALENESS_TOLERANCE_MS` (450 ms) routinely on longer windows — most passes would be dropped and re-launched, wasting the pass thread; raise the tolerance (accepting more flicker risk), shrink `SCRATCH_CAP_SAMPLES`, or move the apply gating to per-window diffing instead of wholesale replacement.
- Drops become the dominant outcome in real dictation (watch the `sherpa re-decode pass N dropped` debug logs): the freshness/harvest gates firing constantly means the 300 ms cadence is unrealistic for the machine — lengthen `REDECODE_INTERVAL_SAMPLES` or gate launches on measured pass duration.
- A second concurrent session ever shares one recognizer (not possible today: one engine per session slot) — the single-in-flight rule and the `Arc` handshake must be re-audited.

## 2026-12-05: In-process sherpa-onnx streaming engine behind the live-captions seam

### Status

**Accepted** (experimental)

### Context

The Telegram-style word-cooling live captions shipped in Phase 1 (word-level segmentation of committed/tentative strings) still drew text from the batch Moonshine engine's partial events, which carry no word timings and finalize only at stop. The research phase (research/sherpa-onnx-phase2-feasibility.md + sherpa-onnx-api-and-models.md) established that the official `sherpa-onnx` Rust crate (Apache-2.0, pinned `=2.0.3`) with the Kroko EN streaming Zipformer could run in-process — no `engine_supervisor` process family — replicating tinyasr's committed/tentative protocol including per-token timestamps and silence-rule endpoints. Open questions at decision time: binary size (static onnxruntime), the crate's youth (exact pin mandatory), Kroko weight licensing (CC-BY-SA prose, no license artifact — kept as a flagged caveat, not a blocker for an experimental entry), and macOS-only linkage.

### Decision

Kroko EN streams through a second engine slot inside `TranscriptionManager` (macOS-gated `sherpa` module), never touching `self.engine` (the transcribe-cpp supervisor) — every Moonshine path is byte-identical and branch points are bundle-gated (`ModelManager::is_sherpa_model`):

- **Seam reuse**: the existing `StreamRouter`/`StreamCmd` channel feeds 16 kHz PCM to the in-process `SherpaEngine`; live-captions selection and finalize/cancel handshakes are unchanged.
- **Protocol**: app-owned committed/tentative state machine (`sherpa::protocol`, unit-tested via a mocked `SegmentSource` — no ONNX). Endpoint rules 2.4/1.0/15 s; harvest-then-`recognizer.reset`; absolute word times from an app-side sample clock rebased at every reset (the crate's `start_time` restarts per segment — verified empirically).
- **Re-decode**: every 300 ms the open sentence's ≤15 s scratch buffer is re-decoded on a fresh stream (0.5 s tail padding mandatory) and its words AUTHORITATIVELY replace the tentative. Committed is no longer append-only (amended 2026-12-05, commits d7a3d284 → b1434df1): each pass may rewrite committed words whose audio lies inside the last ~15 s of fed audio (`revise_window`), guarded by hysteresis — a rewrite applies only after `REVISION_STABLE_PASSES` (=2) consecutive passes propose the same reading, and only for words at least `REVISION_LIVE_EDGE_GUARD_MS` (=1500 ms) behind the live edge; word identity is keyed on a normalized form (lowercase + trailing punctuation stripped) so agreeing words keep their original timings (minimal churn). Words beyond the horizon are frozen. An empty or malformed pass reading is NoChange: it neither wipes the tentative nor deletes committed words.
- **Scope**: Kroko is live-captions-only — main-model surfaces filter it (store-level id-prefix filter until bindings regenerate) and the batch path fails fast with a clear error; the tray menu filter is known follow-up work. Stream text stays display-only; the final paste remains the Moonshine batch path.
- **Events**: `StreamTextEvent` gained an additive `words` payload (omitted for transcribe-cpp streams and whenever voice-insert tokens are active — splicing shifts the coordinates timings refer to).

### Reconsider when

- The engine shows instability in real dictation (crashes, endpoint misfires) — the Moonshine live path is untouched and the entry can be pulled by removing the model registration.
- Real-dictation churn complaints: committed captions visibly rewriting during the ~15 s window (raise `REVISION_STABLE_PASSES`, or revert to append-only committed).
- Re-decode cost overruns: the rolling window now carries previous sentences, so the average pass decodes more audio; an overrunning pass degrades revision cadence via the existing backoff (one skip per exceeded 300 ms slot). The ≤15 s cap is intentionally left unshrunk — reverting committed to append-only is the escape hatch.
- Non-macOS demand appears (Windows/Linux builds would need the crate's shared-feature audit or an engine_supervisor port).
- Kroko licensing resolves (or doesn't) — the Apache-2.0 `en-2023-06-26` fallback model family stays documented as the clean-license swap.
- A settings toggle is wanted to hard-disable the sherpa code path (`sherpa_enabled()` placeholder already exists).

## 2026-11-23: Reaction-time floor and stop-press grace in the hotkey state machine

### Status

**Accepted**

### Context

A user dictating with a 3-key chord in hold-or-toggle mode hit two reaction-time collisions in `CoordinatorCore::process_command` (src-tauri/src/transcription_coordinator.rs). First, an accidental second press within ~the same second of starting a recording stopped it and pasted garbage: with tap-to-lock, the release locks the session on and the second (typically 150-350ms later, the human double-tap interval) is a stop press. Second, her slow chord tap dwell (300-400ms) exceeded the stored 300ms hold threshold, so the release she meant to lock the recording on was classified as a hold and stopped it. The tap/hold boundary and the "any press stops" rule both sit at times shorter than deliberate-multi-key-chord human timing, with no hysteresis separating fumbles from intent.

### Decision

Two pure timing fields on `CoordinatorCore` (tests mutate them directly; no settings surface, no UI):

- **Tap hysteresis floor `min_tap_window` (default 450ms, `DEFAULT_MIN_TAP_WINDOW`).** The effective tap threshold for hold-or-toggle releases is `hold_threshold.max(min_tap_window)`, applied at both release-resolution sites (the live hold-release arm and the busy-window release resolution against `PendingPress.pressed_at`). Releases below the floor lock the recording on; releases at/after it stop the session PTT-style. PushToTalk short-circuits before this check and is untouched.
- **Stop-press grace `stop_press_grace` (default 500ms, `DEFAULT_STOP_PRESS_GRACE`).** A keyboard (`external: false`) press on the recording's own binding while `Stage::Recording.started_at.elapsed() < grace` is swallowed (`info!` log) and the recording continues in its current locked/unlocked state, covering tap-locked HoldOrToggle sessions and Toggle stops. The grace is measured from `started_at`, the immutable wall-clock recording start, not from `since`: the loop slides `since` forward on every wake while audio is recent (VAD-based silence deadline), so measuring from `since` would re-arm the fumble window mid-session and swallow a genuine stop press landing soon after a 30s timer wake. `started_at` is set at every session-start path (Idle press-start, busy-window drain-start anchors to the pending press's real `pressed_at`, drift recovery anchors to recovery time) and carried unchanged through the VAD slide and tap-lock. Extended into the busy window: a keyboard press2 that would `Forget` a pending press within the grace is treated as `Ignore` so the pending press survives; external and late press2 keep exact old `Forget` behavior (toggle parity, upstream c6fa60da).

Exemptions remain byte-for-byte: `external: true` inputs, cross-binding stop presses, `Command::Cancel`, `StopIfRecording`, and `try_recover_stop`. Escape-cancel remains the instant abort hatch for either knob being wrong. `DEBOUNCE` (30ms, key-repeat protection) is unchanged and semantically separate from both.

### Reconsider when

- Users report deliberate stop presses being ignored (the grace eating intentional quick stops) — shorten `DEFAULT_STOP_PRESS_GRACE`, or re-examine whether fumble protection needs to be a setting.
- PTT-hold users feel short holds locking instead of stopping — the floor may need to apply only when the configured hold threshold is below it, or `min_tap_window` needs a settings surface.

## 2026-11-23: Retain selected microphone preference when it disconnects, auto-reselect on reconnect

### Status

**Accepted**

### Context

USB docks, sleep-wake, and hub power events can make the user's chosen input microphone disappear briefly. Previously Handy erased `selected_microphone` from settings the moment the device could not be enumerated, falling back to the system default. The 2-second device monitor already detects reconnects and rebuilds the stream, but because the preference was already cleared, the rebuild stayed on the default microphone.

### Decision

Always retain the user's selected microphone preference when it is temporarily absent. `managers/audio.rs::resolve_microphone_device()` still falls back to the system default for recording, but no code path writes `selected_microphone = None` on fallback. The frontend shows the retained choice as a disabled dropdown option with a tooltip explaining it will be used again when it reconnects. The cache-hit fast path is preserved so on-demand recording starts skip an extra device-list round-trip. A single `warn!` is emitted the first time a given absent microphone is encountered; subsequent opens while the same mic is absent log at `debug` to avoid per-dictation warn spam.

Auto-reselect behavior depends on microphone mode:
- In always-on or BT-output keep-alive mode, the 2-second device monitor calls `invalidate_device_cache()` + `restart_microphone_if_needed()` on reconnect, rebuilding the standing stream on the selected mic within ~2 seconds.
- In on-demand mode, `restart_microphone_if_needed()` does not hold the stream open; the next recording will re-resolve the preference and pick up the reconnected mic automatically.

### Reconsider when

- Users request an opt-in "revert to default when selected mic disconnects" setting.

## 2026-11-21: Bluetooth input devices never hold a standing stream

### Status

**Accepted**

### Context

With an always-on mic (or the BT-output keep-alive), the fork held a standing record session open 24/7. When the input device is AirPods/Beats, that held session is exactly what makes macOS reroute every stem press into a mute command aimed at Handy: `audioaccessoryd` → `audiomxd toggleInputMuteForRecordingProcess:` fails (no `AVAudioApplication` handler), and the user gets the "Cannot Control Mic with AirPods …" rejection banner + chime attributed to Handy, on every press (upstream issue cjpais/Handy#2045). The held mic also pins the headset in HFP call quality all day and mutes AVRCP media-key delivery. Product-category consensus (Sprecho, Epilude, Typeflux, MacParakeet) is to never hold a BT headset mic open. Full mechanics: research/airpods-cannot-control-mic-alert-hfp-mechanics.md.

### Decision

All hold/open/keep decisions route through one pure predicate, `should_hold_standing_stream(is_always_on, bt_keep_alive, bt_input)` in `managers/audio.rs`: hold only when (always-on or BT keep-alive) AND the input device is not Bluetooth (name-classified via the existing `is_bluetooth_device_name` heuristic, selected device first, then host default — `audio_toolkit::is_bluetooth_input_active`). `wants_stream_held_open()` consumes it everywhere: startup deferred open, liveness monitor self-heal/zombie branches, `wants_standing_capture`, `update_mode`, `recreate_recorder`, stop/cancel dispositions (shared `settle_stream_after_stop`), cancel-timeout recovery, and `restart_microphone_if_needed` (which now stops stray streams instead of reopening). A Bluetooth input never holds the stream; always-on mode with BT input silently behaves as on-demand (hotkey still opens per dictation). As a belt-and-suspenders for presses that reach us while a recording IS active, the `AVAudioApplication` input-mute handler (`mic_mute_gesture.rs`, macOS 14+) treats the gesture as stop-and-transcribe and returns "handled" so the rejection banner never plays.

Known pre-existing quirk (not fixed here): mid-session default-device flips during the A2DP↔HFP transition keep the same device and only change its format, so no input device-list change fires and the standing stream is not rebuilt (Biscotti #88; research memo §2).

### Reconsider when

- Apple ships a mic fast-wake/standby API (removing the need to choose between open-on-demand latency and holding BT in HFP).
- Users report the on-demand BT open latency (~0.4–2 s HFP switch) as worse than the stem-control loss.

## 2026-12-04: Deterministic splice-point tidying (voice-insert joins)

### Status

**Accepted**

### Context

The voice insert API splices tokens into transcription text via `voice_insert::splice` (`splice_tokens` for final text, `splice_display` for live captions). Dictated audio carries sentence-break artifacts around the insertion points: the dictation's own full stop survives on one or both sides of the token, producing `…as I said in.[[Novel Draft]] and later…`, `…see also [[Research Notes]]. and later…`, `…the [[Map]] , which…`. The pre-tidy pad rules always emit a space before the token and one after when the next base char is non-whitespace, so a punctuation run in the base lead renders detached (`]] . and`, `]] , which`). LLM post-processing must never see token text (it would rewrite it), and a settings surface or LLM pass for cosmetic joins is disproportionate — so the fix must be deterministic, join-local, and computed inside the splice itself.

### Decision

A conservative, token-aware, punctuation-aware tidy lives in `splice.rs`'s shared `insert_token_at`, applied identically by both splice targets. The join continuation (the base's leading whitespace/punctuation run and the word after it) is parsed once per insertion into a `JoinContinuation` and drives both rules; everything operates in base-space char indices via the copy cursor, so anchor math (`snap_to_word_boundary`, fraction computation) is untouched.

| Join situation | Pre-token side | Post-token side |
|---|---|---|
| Sentence continues (following word lowercase, or token's first alphanumeric lowercase) | Sentence-final run + its trailing whitespace stripped from the output tail; pad re-adds exactly one space (`in.` → `in `) | Whole punctuation run demoted to exactly `, ` (`]] . and` → `]], and`) |
| Sentence-final run, NOT continuing (capital/digit/punct-first word, or end of text) | Untouched | Run attached verbatim to the token, zero space before, one space after if content follows (`[[X]] . It` → `[[X]]. It`) |
| Lone `,` `;` `:` run (no sentence-final mark) | Never stripped (comma-only runs stay even when the gate is true) | Attached ungated: `,` + one space (`[[Map]] , which` → `[[Map]], which`) |
| Whitespace-only lead | Strip still applies when the gate is satisfied by lowercase token text, even though the lead carries no punctuation (base `It is. And then` + lowercase token strips the period); otherwise untouched | Pre-existing pad rules, verbatim; cursor not advanced |
| Newline (or U+2028/U+2029) in lead, or unparseable | Bail: untouched | Bail: pre-existing pad rules, verbatim; cursor not advanced |

Char sets mirror the `opens_sentence` precedent in `audio_toolkit::text` (sentence-final = `.` `!` `?` `…`; join punctuation adds `,` `;` `:`), as local helpers — the precedent is word-scoped and private.

Invariants (each pinned by tests):

- **Token text is never mutated.** The strip's backward scan carries a base-run boundary (the output offset where this insertion's freshly copied base segment begins) and never crosses it, so a token ending in its own punctuation (`[[X1]].`) survives a later same-anchor insertion untouched. Case is read for the gate, never written — capitalization is explicitly out of scope.
- **Byte identity without tokens.** Empty token lists return the base unchanged; every pre-existing splice test traces byte-identical because the tidy only activates on a parsed punctuation run.
- **Genuine sentence boundaries are preserved.** `…back to [[Zettelkasten]]. It anchors…` keeps its period and capital; both tidy rules are gated off by a capital continuation.
- **Cursor discipline.** The post-rule advances the copy cursor exactly to `lead_end` (advancing less re-copies the run; more eats text), and the pre-strip touches only output already accounted for by the cursor, so the remainder pass never duplicates stripped text. Pad-or-emission is one atomic decision — never push a pad and then decide, which is how the `]] ,` artifact was born.

Out of scope, kept verbatim by design: fullwidth/CJK punctuation (`。，！…` — not in the char sets, so CJK joins are structural no-ops), capitalization of continuations, multi-char runs with no sentence-final mark (e.g. `,,` — parse bails entirely), and any whole-string normalization pass (join-local only, never a regex over the result).

`splice_display` inherits the tidy automatically via the shared `insert_token_at`. Accepted cosmetic nuance: during live captions the overlay may briefly show an untidied join that flips to tidied as the continuation text arrives — final output is what matters and it is deterministic.

### Reconsider when

- Users report the demotion eating meaningful punctuation (e.g. genuine ellipsis before a lowercase continuation) — add a connective-word list to the gate or narrow the demoted set.
- Users report the pre-token strip eating abbreviation periods (`Dr.`, `Mr.`, `e.g.`, `i.e.` followed by a lowercase word lose their final period when the gate is satisfied) — add an abbreviation whitelist to the strip.
- Tokens start arriving with prose-style content (not wikilinks) where a lowercase first letter does not imply continuation — gate on token shape.
- Phase 2 split-transcription lands (exact time placement) — the tidy stays valid (it is join-local) but its trigger points move.

## 2026-12-05: Voice-insert audio-time anchors

### Status

**Accepted**

### Context

Token splice positions were anchored on display-character fractions (`chars_anchor/total_chars`) metered in the overlay. Those fractions drift against the final text: LLM rewrites change the char count, chunked runs join transcripts with phantom separator slots, and empty chunks shift span offsets. The press position is only knowable in audio terms — how far into the recording the user pressed — so the anchor needed to move onto the audio timeline.

### Decision

- **Press anchors moved from display-char fraction to audio time.** While armed, the press position is read from `CaptureControl.processed` (samples processed so far). Resolution falls back in a chain: audio clip fraction → display-chars → wall-clock ms → 1.0 (append at end).
- **`CaptureControl` gained `final_clip_ms` and `leading_pad_ms`**, stamped by `stop_recording` (the finished clip's true length and any leading pad the chunk decoder applied) and reset in `arm()`.
- **`TranscriptionOutput` carries `chunk_timeline` (`#[serde(skip)]`)** — per-chunk audio-ms ranges plus char spans built on the pre-LLM-rewrite text. Fraction transfer across rewrites is an accepted approximation, including phantom-slot ±1 shifts and empty-chunk slot charging in `join_transcripts_with_spans`.
- **Timelines are built only for >40s chunked runs.** Single-chunk and padded short clips use the whole-run audio-fraction fallback instead. (Superseded 2026-12-08 — per-word timelines now cover ALL runs; see the 2026-12-08 ADR.)
- **Router splices only in plain-paste mode.**
- **Accepted layer inversion:** `managers/transcription` depends on the pure types in `voice_insert::splice` (timeline construction lives with the transcription pipeline; splice math stays pure and unit-testable).

### Reconsider when

- `TranscriptionResult` gains segment-level timestamps (then spans can be real, not slot-charged approximations).
- The `/insert` API gains a client-supplied timestamp (then the press position no longer depends on server-side processing counters).

## 2026-12-05: Voice-insert tokens persisted in history (delivered_text)

### Status

**Accepted**

### Context

The voice insert API splices tokens into the text that is actually pasted — strictly after LLM post-processing in dictation, and in the paste-fallback when no router script is configured — but `transcription_history.transcription_text` only ever stored the spoken transcription. After the paste, the history UI, its copy button, and its search all showed the token-free spoken text, so the `[[Target|Alias]]` the user actually delivered into their editor was unrecoverable from history. Retranscribe/regenerate (`update_transcription`) replaces the spoken text on retry, which would leave any stored pasted text stale.

### Decision

- **New nullable column `transcription_history.delivered_text` (Migration 13) — the final text as actually pasted, written only when tokens were spliced into it.** The dictation success path passes it at `save_entry_with_vad` (`actions/transcribe.rs`); the router no-router fallback calls the new `update_delivered_text` after computing the pasted text (`actions/router.rs`). Every other path stores NULL: router-configured mode (it delivers token-free text — Phase-1 limitation, unchanged) and all failure paths (nothing was pasted).
- **Retranscribe/regenerate clears it.** `update_transcription` sets `delivered_text = NULL` in its UPDATE: the retried transcription has not been spliced or pasted yet.
- **History shows the delivered text when present, as raw literal wikilink text** (`delivered_text ?? transcription_text` for display and copy; search matches either text). Styled/clickable token rendering is deferred — the raw `[[Target|Alias]]` literal is shown for now. Ground-truth editing stays anchored to `transcription_text` (ground truth = what was spoken, not injected tokens).

### Reconsider when

- Styled/clickable token rendering in history is requested.
- Retry should re-splice tokens into the retranscribed text (today the retry clears `delivered_text`).
- Phase 2 exact placement lands (split transcription changes what "delivered" means per entry).
- Router-configured mode starts splicing tokens (then its save should write `delivered_text` too).

## 2026-11-16: Voice insert API (localhost HTTP → live-token splice into transcription)

### Status

**Accepted** (Phase 1)

### Context

External tools (scripts, an eventual Obsidian plugin) need to inject text into an ongoing dictation — e.g. drop a wikilink `[[Char - Alice|Alice]]` into the transcript at the right moment without the user typing it. Final transcription in Handy is whole-audio re-transcription producing a flat string (no timestamps), and live captions are display-only previews with two backend paths: the streaming path (append-only committed prefix) and a 2.5s batch fallback whose rewrites are non-monotonic (VAD drops silence), so anything "inserted into the display" once gets wiped by the next rewrite.

### Decision

- **Transport: localhost-only, hand-rolled HTTP/1.1 parsed with `httparse`** (the only new dependency). Bind 127.0.0.1 only, one request per connection (`Connection: close`, no keep-alive), `Transfer-Encoding` rejected with 501, per-request handling panic-isolated via `catch_unwind` → 500. `tiny_http` is unmaintained; axum/hyper drag a server framework in for three endpoints (POST /insert, GET /state, GET /health). Auth is a bearer token (sha256 over pid + clock nanos + counter, persisted in settings, mirrored into a shared `Arc<RwLock<String>>` so regeneration applies without restart). The server gates on `AppState::Recording` only — Confirming/UsbCycling answer 409. A bind failure logs and continues app startup; the server never blocks boot.
- **Registry keyed by `SessionId`, owned outside the coordinator.** `VoiceInsertRegistry` is managed Tauri state beside `SessionTracker`; the actions hook `begin`/`finalize`/`take_final` into the recording lifecycle and the coordinator never learns about it. `begin` replaces any previous Active wholesale — self-cleaning on cancel/timeout/USB-cycle; no teardown path to forget.
- **Splice strictly AFTER `process_transcription_output`.** The LLM post-process and Chinese-variant conversion run on the raw transcription and never see token text, so they cannot rewrite, translate, or "clean" it. History entries stay token-free. (Superseded 2026-12-05 — delivered_text; see the 2026-12-05 ADR.) Known intentional behavior change: a recording with tokens but no speech still pastes (the dead-mic skip is bypassed when tokens exist).
- **Phase 1 anchors are approximate fractions**: char fraction against the display meter's monotonic max (batch-fallback lengths are non-monotonic, so the meter takes a max), falling back to elapsed-time fraction when no display text was seen, word-boundary-snapped (5-char forward scan, CJK-safe by char indexing). Every live-captions emission re-splices from the same base string (`splice_display` at `min(chars_anchor, len)`), which defeats the 2.5s rewrite without any frontend state.
- **Colored alias display is frontend-only.** Live captions render `[[Target|Alias]]` as a colored inline `Alias` (indigo accent, brackets stripped); the final pasted text keeps the full wikilink syntax.

Split-transcription — transcribe the audio before and after each token's time anchor separately and join with the token, giving exact placement — is the planned Phase 2 follow-up once timestamps are available in `TranscriptionResult`.

### Reconsider when

- The Phase 2 Obsidian plugin lands (its real usage decides whether /insert needs batching, a queryable token list, or structured anchors).
- Timestamps appear in final transcription output (switch the splice from fraction anchors to exact time placement via split-transcription).

## 2026-11-14: Hotkey start holds up to 300ms for a standing-stream rebuild (bounded, lock-free) instead of arming an empty pre-buffer on-demand sink

### Status

**Accepted**

### Context

When the always-on ("standing") mic stream is rebuilding after a system wake, input device change, or USB-watchdog cycle, a hotkey press during the rebuild window fell to the on-demand path and armed with an empty pre-hotkey buffer — the first syllable's lead-in was clipped from the raw WAV (observed reopen latency: ~110–230ms).

### Decision

`try_start_recording` calls `hold_for_standing_rebuild` before taking any lock: a bounded, lock-free hold (10ms polls, 300ms budget) gated by the pure predicate `should_hold_start_for_standing_rebuild` (standing wanted + stream down + `standing_down_epoch_ms` stamped within the last 2s). If the standing stream comes back, it is armed with its pre-buffer intact; on deadline the existing on-demand path runs unchanged. Every `standing_active` teardown goes through `mark_standing_down` so the down-stamp is never missed, and `begin_armed` emits INFO/WARN (`ARM-RACE`) drain diagnostics. No mutex is held across the wait — the hold reads atomics and instant mutex reads only, so concurrent stop/cancel is never blocked.

Known limitation: a zombie standing stream that never tears down (still delivering digital silence) never stamps the down-epoch and is not caught by the hold — it stays `should_abort_dead_recording`'s domain (zero-RMS abort + USB cycle). Additionally, `epoch_ms()` is SystemTime-based and non-monotonic — a clock step can cause a spurious ≤300ms hold (backward step) or skip the hold for one press (forward step >2s); consistent with existing `epoch_ms()` usage elsewhere.

### Reconsider when

- Rebuild times shrink materially (the 300ms budget and 2s recency window become dead weight — tighten or remove the hold).
- Users report post-wake hotkey press latency (the hold is felt; consider lowering the budget or gating on a readiness signal instead of polling).

## 2026-11-09: USB watchdog smart-ignores Bluetooth devices by name heuristic

### Status

**Accepted**

### Context

Bluetooth headsets (AirPods etc.) that expose an input device flap on connect/disconnect. The USB watchdog treated those flaps and any subsequent dead-looking recording exactly like USB dock flaps: it armed the one-shot wake bypass and attempted uhubctl power cycles that could never succeed ("device not found in USB tree") because Bluetooth devices do not appear in the USB tree.

### Decision

Classify devices by name only, using the existing `is_bluetooth_device_name` heuristic (substring/startswith match on AirPods/Beats/WH-/WF-/JBL/Bose/Jabra/Marshall/Galaxy Buds/FreeBuds/Bluetooth — the same logic already used for the BT output keep-alive). A POSITIVE match on (a) the configured watchdog device name or (b) the attempted/selected input mic name skips all watchdog accounting, bypass arming, wake probing, and power cycling. Empty, "Default", or unrecognized names keep the previous path exactly.

Guard-before-probe invariant: every skip happens as the first statement of the entry point, before any counter write, event emission, or uhubctl invocation — so a BT device costs zero subprocesses and zero events.

### Reconsider when

- CoreAudio transport-type detection becomes reliably available from Rust (kAudioDevicePropertyTransport) — replace the name heuristic with the authoritative transport classification and delete the substring list.
- The heuristic misfires in practice (e.g. a USB device whose marketing name contains "Bose"/"JBL", or a BT mic named something not in the list) — either extend the list or wire in the transport probe for the ambiguous case only.
- A user legitimately wants wake/flap cycling for a device whose name the heuristic considers Bluetooth (they would need a setting; deliberately not added now to keep scope minimal).

## 2026-06-25: Spelling Dictionary Source for US-to-British Conversion

### Status

**Accepted**

### Context

The Handy app provides US-to-British English spelling conversion for speech-to-text transcriptions. The previous implementation used the `varcon` crate (v1.0.5), which is based on the VARCON project (v2020.12.07).

### Problem

The varcon-based solution had several issues:

1. **Archaic spellings**: Varcon contains outdated British spellings like "waggon" (modern British uses "wagon") and "instal" (incorrect - both variants use "install")

2. **Semantic ambiguity errors**: Varcon suggests converting words like "check" → "cheque", "tire" → "tyre", "program" → "programme" without considering context. In British English:
   - "check" (verify) and "cheque" (payment) are different words
   - "tire" (weary) and "tyre" (wheel) are different words
   - "program" (software) and "programme" (TV show) are different words

3. **Manual maintenance burden**: Required constant manual curation of an exclusion list to remove problematic entries

4. **Stale upstream**: Last updated in 2020, no recent maintenance

### Decision

Replace varcon with two swappable dictionary sources:

1. **DWYL Dictionary** (default) - Curated list from [dwyl/english-words](https://github.com/dwyl/english-words)
   - ~180 common spelling pairs
   - Human-curated, less noise
   - Well-maintained (12k+ stars)
   - Excludes archaic spellings by design

2. **CSpell Dictionary** - Extracted from [CSpell dictionaries](https://github.com/streetsidesoftware/cspell-dicts)
   - More comprehensive coverage
   - Actively maintained (1.5M+ weekly downloads)
   - SCOWL-based filtering excludes archaic words
   - Community-maintained upstream

### Exclusions Applied to Both Dictionaries

Both dictionaries explicitly exclude:

| US Word | UK Word   | Reason                                   |
| ------- | --------- | ---------------------------------------- |
| check   | cheque    | Semantic ambiguity (verify vs payment)   |
| tire    | tyre      | Semantic ambiguity (weary vs wheel)      |
| program | programme | Semantic ambiguity (software vs TV show) |
| catalog | catalogue | Computing context prefers "catalog"      |
| dialog  | dialogue  | Computing context prefers "dialog"       |
| wagon   | waggon    | Archaic - modern British uses "wagon"    |
| install | instal    | Incorrect - both variants use "install"  |

### Implementation

- Created `src/audio_toolkit/spelling_dictionaries.rs` module
- Defined `SpellingDictionary` enum with `Dwyl` and `Cspell` variants
- Both dictionaries use static `HashMap` for O(1) lookup
- Added `spelling_dictionary` setting to `AppSettings`
- Removed varcon dependency from Cargo.toml

### Consequences

**Positive:**

- No more manual exclusion list maintenance
- Archaic spellings excluded by upstream filtering
- User can switch between dictionaries via settings
- Smaller codebase (removed ~100 lines of exclusion logic)

**Negative:**

- Less comprehensive than varcon's 10,000+ clusters
- Need to update dictionaries periodically from upstream

**Neutral:**

- Performance unchanged (both use HashMap lookup)
- Same conversion logic for plurals/past tense/-ing forms

### Alternatives Considered

1. **nspell + wooorm/dictionaries**: Would require runtime dictionary comparison, slower startup
2. **Custom curated list**: Maintenance burden moved to us
3. **Keep varcon with more exclusions**: Ongoing maintenance, doesn't solve staleness

### References

- Research document: `/research/us-british-spelling-conversion-solutions.md`
- DWYL source: https://github.com/dwyl/english-words/blob/master/uk-us-dict.txt
- CSpell dicts: https://github.com/streetsidesoftware/cspell-dicts

# Plan: Live-Captions Pass Stall Fix + Zipformer EN 320ms Streaming Model

Status: COMPLETE (planning only, no implementation). Session date: 2026-12-07.
Branch: feature/voice-insert-api @ 7629a5ab. Repo: /Users/caffae/Local-Projects-2026/Handy-Fork/stable-handy.

## Reading order
1. Workstream 1 root cause (verified against code + real-session traces)
2. Workstream 1 fix design + division of labor (section 2)
3. Workstream 2 model addition
4. Commit split, tests, risks

---
## 1. Workstream 1 — verified root cause

### 1.1 Code-path verification (symbols, files)

**Clocks (3 of them, cross-compared in the merge):**
- LIVE clock: `StreamProtocol::word_start_ms` (protocol.rs) = `segment_offset_ms + round(ts*1000)`; `segment_offset_ms` set only in `harvest()` = `fed_ms − CHUNK_LATENCY_MS(640)` clamped `.max(self.last_word_ms)`.
- PASS clock: `parse_candidates(segment, base)` (revise.rs) maps fresh-stream window-relative ts to `base + ts`; `base = max(window_start_ms, frozen_floor)` = `window_start_ms` in practice (frozen_floor < window_start by `partition_point`), `window_start_ms = scratch_start_sample*1000/16000` (engine.rs `apply_pass_result`).
- FED clock: `fed_samples` → `fed_ms` (engine.rs feed / revise.rs `live_edge_ok`).

**(a) Addition classification — VERIFIED cross-clock comparison.** `revise_with_committed` (revise.rs ~line 337-347): a candidate beyond the agreement (pure addition, `offset >= divergent_old_count`) classifies COMMITTED iff `candidate.start_ms < self.segment_offset_ms` — a PASS-clock time compared against a LIVE-clock boundary that is frozen between harvests and itself approximate (`fed−640`, clamped by `last_word_ms` which mixes clocks: pass-installed words update `last_word_ms` too, e.g. `replace_tentative_only`/`revise_with_committed` both do `last_word_ms.max(...)`).

**(a) Deferral drop — VERIFIED.** When the rewrite is deferred (`applied == false`), `open_half = new_tail.split_off(new_tail_committed_count)` installs only the OPEN-classified part; the committed-classified additions live in the discarded `new_tail` — dropped from the display on EVERY deferred pass. Old display text stays → identical snapshot.

**(a) Hysteresis starvation — VERIFIED (the decisive arithmetic).** Policy gate (c) (revise.rs ~397-416) compares the proposed COMMITTED REGION = `new_tail[..new_tail_committed_count]` — which INCLUDES all committed-classified additions. While speech continues, each pass adds another committed-classified addition → proposal text grows → `pending.texts == committed_texts` fails → streak pinned at 1 → `stable` never true → NEVER applied mid-speech. The module doc's own invariant ("open-tail growth does not reset the streak") is violated by committed-REGION growth. The freeze ends only when additions stop growing for 2 consecutive passes (speech pause) or a harvest rebases the clock and un-retires live ingest.

**(c) Retire rule — VERIFIED.** `replace_tentative_only` and `revise_with_committed` both set `tokens_consumed = usize::MAX`; `harvest()` resets it to 0. Between the first pass and the next harvest, `ingest()` folds nothing (`skip(usize::MAX)`) — display is 100% pass-driven. Rationale (code comments): the live cumulative hypothesis is not append-only (sherpa rescoring), and a replaced open half invalidates the cursor → folding would duplicate words (double-counting). Cost: any pass-side suppression persists until the next commit.

**(b) Window freshness — VERIFIED NOT the bug.** `feed()` extends `scratch` per chunk, trims at `SCRATCH_CAP_SAMPLES` (15 s) advancing `scratch_start_sample`; `PassJob.window = self.scratch.clone()` at launch (ends at fed-at-launch); `pass_decision` staleness gate ≤450 ms; real session: 232 applied / 9 dropped. Passes contain the newest audio.

**(d) `revise_with_committed` gates — VERIFIED.** `first_revisable` = first committed word `start_ms >= window_start_ms` (older = frozen forever); `frozen_floor` = last frozen word's start; empty-reading → NoChange; no revisable committed → `replace_tentative_only`; alignment = positional `normalize_word` (lowercase, trailing punctuation stripped) with ONE straddler retry when the window front clips a frozen word; policy = `committed_changed && stable(2 passes) && live_edge_ok(1.5 s)`; deferred → open half installed, committed part dropped; applied → truncate+extend committed. Deletions are silent (Telegram-style).

### 1.2 Real-session traces (current log, ~/Library/Logs/com.pais.handy/handy.log — note: the cited 18:31–18:33 UTC session has rotated out; log now starts 18:42)
- 18:46 run: mid-phrase pass growth IS healthy (seq 457–465: open 3→8, one word-group per pass); x7 identical (seq 467–473) with `committed=8 open=0` = inter-phrase SILENCE (benign); commit dump at harvest; post-commit resume burst seq 475–479 open 0→3→4→5→7→9 (= "jumps of 2-6" clustered at commits).
- 19:19 run: same shape; `CommittedRevised` ("to"→"Full") applied ~0.8 s after a harvest = hysteresis correction post-commit; emission dt 2153/2179/2198 ms = phrase + ENDPOINT_RULE2 (1.0 s) harvest pacing.
- Interpretation: the x9/words=37 runs match the verified starvation mechanism (display frozen while passes re-propose growing committed additions; released only at harvest when `tokens_consumed=0` lets live ingest dump the backlog). Tail "it it" with open≈0 is consistent with `pass_tail_text` topping up from COMMITTED when open is short.

### 1.3 Root-cause statement
The pass-primary design (retire rule) makes display growth depend on pass merges; the merge suppresses new words via (i) cross-clock committed classification of additions against a frozen, clock-mixed boundary and (ii) a hysteresis streak that structurally starves while speech continues (proposal grows every pass). Net effect: mid-speech the display advances only at harvests (live-ingest dump + commit), i.e. the observed commit-clustered 2-6 word jumps, 2.1-2.4 s emission dt, and identical-snapshot runs.

---
## 2. Workstream 1 — fix design: live-stream-primary, passes-as-revisers

### 2.1 Division of labor (target state)
- **Live stream owns the OPEN segment.** `ingest()` folds new tokens as the model emits them (320 ms chunk cadence on the new model; ~1.28 s on Kroko). Display cadence = model cadence, not pass cadence.
- **Passes revise COMMITTED territory only.** A pass reading is used exclusively for words whose audio predates the open segment: candidates classified against the same boundary (`segment_offset_ms`), but OPEN-classified candidates are now IGNORED (the live stream owns that audio and is already displaying its own reading) instead of replacing the open half.
- **The retire rule is removed from the pass paths.** `tokens_consumed` keeps counting live tokens; passes never touch the open half so they cannot invalidate the cursor. Double-counting is prevented by construction: live tokens only append within the live cumulative hypothesis (cursor monotonic); pass candidates ≥ boundary are dropped (never folded), pass candidates < boundary revise words the live stream will never re-emit (that hypothesis was reset at the harvest that committed them).
- Corrections of fresh (un-committed) words are accepted as delayed: they land post-harvest via the committed revision path (hysteresis) — this is the Telegram model and matches observed `CommittedRevised` behavior ("to"→"Full", 18:46 trace seq 179).

### 2.2 Minimal code changes (files/symbols)
1. `src-tauri/src/sherpa/revise.rs` — `revise_window`: add the live-primary mode.
   - Keep `first_revisable`/`frozen_floor`/`base`/`parse_candidates` exactly as-is.
   - New tail merge: align candidates against the COMMITTED window words ONLY (`old_tail = committed_words[first_revisable..]`; drop the `replace_zone` chaining). Additions beyond agreement classify committed iff `candidate.start_ms < self.segment_offset_ms` (unchanged rule, now harmless: misclassified-OPEN additions are dropped, not deferred). Apply gate unchanged (`committed_changed && stable && live_edge_ok`); deletions silent; `rebuild_tail_ends(first_revisable)` unchanged.
   - REMOVE: `open_replacement_zone` usage, `retained_head/retained_tail` splicing, and the `self.tokens_consumed = usize::MAX` + `pending_word_start_ms = None` writes in BOTH `replace_tentative_only` and `revise_with_committed`.
   - `replace_tentative_only` becomes a no-op passthrough (`NoChange`) in live-primary mode — passes do nothing while no committed word is revisable (session start until first harvest): correct Telegram behavior.
   - Keep `ReviseOutcome` variants (CommittedRevised still emitted; TentativeReplaced only retained for API compat or replaced by NoChange — decide at implementation, prefer deleting the variant and its engine.rs match arm).
2. `src-tauri/src/sherpa/protocol.rs` — `harvest()` unchanged (rebase + `tokens_consumed = 0` is now just the natural segment boundary, not an un-stall event). `ingest()` unchanged.
3. `src-tauri/src/sherpa/engine.rs` — `apply_pass_result`/`run_redecode_pass` call the revised `revise_window` unchanged (signature may stay). Instrumentation log lines unchanged — they become the post-fix verification signal. The "identical snapshot" debug line stays.
4. Update the module docs (protocol.rs header clock model note, revise.rs header, engine.rs M3 paragraph) to describe the new division of labor; doc-status conventions require it.
5. Tests to update: `revise_tests.rs`, `revise_policy_tests.rs`, `revise_reach_tests.rs` — every test asserting open-half replacement/beyond-reach retention/ingest retirement flips to: pass leaves open words untouched; committed revision still gated. Keep deletion-semantics tests (silent deletion) and the straddler-retry test.

### 2.3 Why this fixes each observed symptom (arithmetic)
- Identical-snapshot runs → passes no longer produce open-half replacements; a pass either revises committed (rare, gated) or is a NoChange. Expect ≈0 identical lines (a NoChange pass doesn't reach the log line — `changed=false`).
- Commit-clustered jumps → live ingest grows the display continuously; the harvest moves open→committed (text-neutral in the joined snapshot apart from the commit flash), so no 2-6 word dump.
- 2.1-2.4 s emission dt → display cadence becomes the model chunk cadence (~320 ms with W2's model; ~1.28 s on Kroko live + commit flashes), not harvest pacing.
- Starvation: structurally impossible — the proposal can only contain committed revisions of OLD words, which stabilize across passes once the audio settles; no accumulating additions enter the committed region (boundary-adjacent misclassifications are dropped, not queued).

### 2.4 What is preserved (no-regression checklist)
- Committed stability: hysteresis (REVISION_STABLE_PASSES=2) + REVISION_LIVE_EDGE_GUARD_MS unchanged for committed rewrites.
- Deletion semantics: silent deletion of committed words within the window, unchanged.
- Voice-insert anchoring: `voice_insert/` consumes NO word timings (grep: no `WordTiming`/`StreamWordTiming` in voice_insert/*); paste is the batch path (`finalize` → `drain_open_into_committed` → full text). Display-only change — safe.
- Window freshness (b): scratch sliding verified correct — untouched.
- Pass gates (redecode.rs): untouched.
- Emit throttles (engine.rs): untouched; live growth at 320 ms chunks passes the 100 ms-audio/80 ms-wall floors.

---

## 3. Workstream 2 — add "Zipformer English (Fast Streaming)" (320 ms chunks)

> Note (2026-12-08): §3 shipped then removed (retired 2026-12-08); `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` is no longer offered in the app catalog (ALL-CAPS output, LibriSpeech corpus), tinyasr adopted instead. Treat as historical.

### 3.1 Verified facts (research/sherpa-onnx-streaming-en-small-chunk-models.md)
- Model: `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` (HF), Apache-2.0.
- Files: `encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx` (~68 MB), `decoder-epoch-99-avg-1-chunk-16-left-128.onnx`, `joiner-epoch-99-avg-1-chunk-16-left-128.onnx`, `tokens.txt`.
- `model_type=zipformer2`, `decode_chunk_len=32` → 320 ms live cadence — SAME model_type as the current Kroko entry → identical `SherpaEngine` code path, no engine config change.
- WER 3.06/7.79 (test-clean/other, 320 ms, greedy); RTF ~0.06–0.08 @2 threads on mac → fine with SHERPA_NUM_THREADS=4. Caveat (documented): LibriSpeech-only training — weaker on in-the-wild speech than 2023-06-21 (candidate 2); keep Kroko selectable (the entry is additive).

### 3.2 Critical implementation constraint (verified in code)
- `SherpaEngine::new` (engine.rs `resolve` closure, ENCODER_FILE/DECODER_FILE/JOINER_FILE/TOKENS_FILE) expects canonical `encoder.onnx`/`decoder.onnx`/`joiner.onnx`/`tokens.txt` in the bundle dir.
- `ModelManager::get_model_path` (model.rs ~2146) returns, for HF bundles, the HF-cache DIRECTORY containing the primary file; the engine then resolves canonical names inside it. Kroko's HF repo literally names its files `encoder.onnx` etc. — the new repo does NOT (long epoch-named files). **A plain registry mirror would download fine and then FAIL to load.**
- Fix (minimal, engine-side): extend `resolve` to accept the canonical name first, else a unique `encoder*.onnx` / `decoder*.onnx` / `joiner*.onnx` prefix match in the dir (`tokens.txt` is exact in both repos). No download-logic or `get_model_path` changes.

### 3.3 Ordered steps
1. `src-tauri/src/managers/model.rs` — add the entry immediately after the Kroko insert (~line 866), same `#[cfg(target_os = "macos")]` block:
   - id: `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26`
   - name: `"Zipformer English (Fast Streaming)"`, description mirrors Kroko's ("Experimental streaming engine (English) — 320 ms chunks").
   - `filename`: `"encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx"`; `bundle_files`: the long decoder/joiner names + `"tokens.txt"`.
   - `source`: `ModelSource::HuggingFace { repo_id, revision }` — pin the repo commit SHA at implementation time (Kroko precedent, model.rs comment ~835).
   - `size_mb: 68`; `accuracy_score: 0.65` (same provisional policy as Kroko — WER unpublished for Handy's data; measure via EXPERIMENTS.md before promoting); `speed_score: 0.9`; `supports_streaming: true`; `supported_languages: ["en"]`; `supports_language_selection: false`; `supports_language_detection: false`.
   - Keep the Kroko entry untouched (both selectable).
2. `src-tauri/src/sherpa/engine.rs` — `resolve` closure: canonical-name-first, else unique prefix glob (see 3.2). Update the const docs to mention the fallback.
3. Frontend — data-driven, NO hardcoded names exist (grep verified; `ModelsSettings.tsx` filters on `model.supports_streaming` from the backend registry; only a comment mentions Kroko in `modelStore.ts`). Step: verify the new model appears in the settings list + model dropdown and is downloadable/loadable; add an i18n key ONLY if a new UI badge is introduced (model name/description are backend strings, not i18n keys — `src/i18n/locales/en/translation.json` needs no change for a pure registry addition).
4. `src-tauri/tests/sherpa_spike.rs` — env-gated harness already takes `HANDY_SHERPA_MODEL_DIR` (expects `encoder.onnx` names — the glob fallback in step 2 makes the spike work directly on the HF cache dir) and asserts RTF < 1.0. Add a cadence assertion: per-chunk decode timing output already prints per-chunk timings; assert median inter-emission ≤ ~400 ms with the new model (320 ms cadence) vs ~1280 ms with Kroko — gate behind the same env vars so CI stays green without models.

### 3.4 Verification
- `HANDY_SHERPA_MODEL_DIR=<hf-cache-dir-of-new-model> HANDY_SHERPA_TEST_WAV=<wav> cargo test -p handy --test sherpa_spike -- --nocapture` → RTF + cadence numbers recorded in the plan/commit message.
- Real-session check after both commits: [PASS-DIAG] lines show live growth between passes; identical-snapshot lines ≈ 0; emission dt ≈ chunk cadence.

---
## 4. Commit split, tests, risks

### 4.1 Commit split (order matters — stall fix first)
1. `FEAT: live-stream-primary sherpa display; passes revise committed only` — W1 code + test updates + doc updates. Verify: `cargo check`, `cargo test -p handy sherpa` (protocol/revise suites), `bun run build`.
2. `FEAT: add Zipformer English (Fast Streaming) 320ms model` — W2 registry entry + engine glob fallback + spike cadence assertion.
3. (Optional follow-up commit) `TEST: record spike RTF/cadence numbers for both streaming models` after a real run.

### 4.2 Test plan
- Unit: revised revise tests (committed-only revision, no open-half writes, no cursor retirement); protocol tests untouched pass.
- Env-gated: sherpa_spike with both models (Kroko regression + new model cadence/RTF).
- Manual/real-session: dictate continuous speech ≥ 30 s; grep handy.log for [PASS-DIAG]: expect per-chunk live growth, `identical snapshot` ≈ 0, commit flashes only at endpoints; confirm deletions still apply mid-window and voice-insert paste unchanged.

### 4.3 Risks & traps
- **Two previous "should work per math" fixes failed in real sessions.** This plan's W1 change is architectural (who owns the open half), not another arithmetic tweak — the suppression paths being removed are verified in code and the failure mode (pass-side suppression of live growth) is structurally eliminated rather than retuned. STILL: validate against a real session before closing; the instrumentation at 7629a5ab is the acceptance harness (log expectations in 3.4/4.2).
- **Honest gap**: the exact trigger of the x9 runs in the 18:31 session could not be re-verified from logs (rotated; current log starts 18:42). The verified suppression inventory (§1.1) covers every code path that can hold back words between harvests; if a real post-fix session still shows identical-snapshot runs, the next suspect is live-stream rescore instability (the live cumulative hypothesis rewriting already-folded words — the original retire rationale), which would need a [LIVE-DIAG] log of `ingest()` fold counts.
- **Cross-clock boundary stays approximate** (fed−640 + clock-mixed `last_word_ms` clamp): misclassified boundary-adjacent candidates are now dropped instead of deferred — worst case a boundary word keeps its live reading until post-harvest revision. No suppression possible; do NOT "fix" the clock in this change (scope creep; separate decision).
- **Kroko live cadence is ~1.28 s** — with live-primary, Kroko's display cadence degrades to chunk cadence between commits (previously passes smoothed it at ~300 ms). This is the intended trade (W2's 320 ms model is the fix for cadence); document it in the model description and DECISIONS.md.
- **Deferred-revision starvation regression risk**: committed-region proposals can still grow if a pass misclassifies MANY old-adjacent words as committed additions (e.g., after a boundary shift). Mitigation already in design: additions classified committed require `start < segment_offset`; a boundary word's misclassification batch is bounded by the ~640 ms approximation window. Watch [PASS-DIAG] outcome=CommittedRevised streaks in real sessions.
- **HF revision pin**: resolve and pin the repo SHA at implementation time; unpinned 'main' can move weights (Kroko precedent comment, model.rs ~835).

### 4.4 Open questions for the orchestrator/user
1. Accept the Kroko-cadence trade (live-primary makes Kroko's between-commit display step at ~1.28 s) or also keep a pass-driven smoothing mode for Kroko behind the existing setting?
2. Should `ReviseOutcome::TentativeReplaced` be deleted or retained for API compatibility (bindings.ts/frontend match arms may reference it — check `src/bindings.ts` consumers during implementation).

---
title: Handy (stable fork)
one_liner: Pamela's working fork of Handy, the free offline speech-to-text Mac app, carrying local fixes for live captions, overlays, and mic watchdogs.
status: active
updated: 2026-12-07
discord_channel: https://discord.com/channels/1529123294631166223
---

## Where it stands

- Live-captions router-mode fix complete — root cause found and fixed (1ac9362e + d4c91f4e on `feature/voice-insert-api`, pushed; branch tip): `TranscribeWithRouterAction::start` (src-tauri/src/actions/router.rs) never kicked the dedicated live-captions TranscriptionManager, so router dictations showed live captions in immediate mode only and never finalized the stream, leaving parked audio that the NEXT normal recording replayed as stale captions. Router start now spawns the same [START-KICK] thread as immediate mode (clear_streaming_cancel → initiate_model_load_for → start_stream), gated by `live_captions_kick_target()` → `should_attach_router` so there are no double captions, and router stop calls `detach_finalize_stream()` immediately before `cancel_stream()` (d8d6139f), which becomes an intentional no-op flag-clear; the warm-engine finalize discard (e8416072) and post-close emission suppression (a8e5d2de) harden the edges. 836 lib tests green, deep review APPROVE with doc nits fixed. Pending: human live-mic QA of router-mode captions + the joint router→normal transition.
- On branch `feature/voice-insert-api` (tip d4c91f4e, pushed): the voice-insert API keeps voice-insert tokens in history via the nullable `delivered_text` column (Migration 13, ADR 2026-12-05 superseding the old "history stays token-free" decision), with deterministic punctuation tidying at splice joins; token anchoring is now audio-time (press position in the VAD-processed clip buffer, chunk-span mapping on >40s runs, fallback chain clip-fraction → display-chars → wall-ms), replacing the Phase-1 display-char fractions that made tokens land systematically late.
- Live-captions cold-start fixes (bfd4150b) + pre-buffer parking complete (456a3aba): a configured-but-unloaded live-captions model now reloads on stream start (bounded 10 s wait + one re-resolution, `resolve_stream_model_id` requires the loaded id to match the configured model) instead of silently degrading to the 2.5 s whole-recording batch re-decode; feeds that arrive during model load buffer in a 30 s-capped ring and replay in order (no more dropped first words); the batch fallback itself re-decodes a rolling 15 s window every 900 ms behind an in-flight guard, and its caption words use content+occurrence keys so the blue word-cooling no longer re-flashes the whole line. The arm-vs-stream race is fixed at the root (ba0242dc → 456a3aba): `StreamRouter::feed` previously dropped pre-buffer lead-in frames arriving before the router channel opened — frames are now parked in a capped drop-oldest FIFO at `raw_router_feed` and replayed on open, the parked buffer is reconciled at session edges (`AudioRecordingManager::reconcile_stream_session`, 50ms bounded try-lock, `begin_session` at the arm chokepoint), and the seam attaches only when `router_attached`, ending batch-config parking churn. Status: fixed and verified (stream_router 6/6, capture_sink_preroll real-ordering regression + concurrent-interleave test 10/10 clean, no flip-before-drain mutants). Joined-words defect (D4) SOLVED (c7df48ee, 2026-12-06): the real-session capture (recording 59944, `[D4-TRACE]` logs) proved the root cause — the Kroko sherpa vocab lacks word-initial pieces for many words (no `▁j`, no `jewel*`), so words like "jewelry" tile as `▁a` + standalone `▁` marker (token id 13) + bare pieces, and both token→word folding sites (`StreamProtocol::ingest` in src-tauri/src/sherpa/protocol.rs, `parse_candidates` in src-tauri/src/sherpa/revise.rs) dropped the standalone `▁` and glued the bare pieces onto the previous word ("ajewelry", "giveschunks"; finals were always clean on the separate Parakeet batch path). Fix: a standalone `▁` now records a pending word start (earliest wins via get_or_insert) in both folding sites, the next bare piece materializes a new WordTiming at the marker's ts, a word-initial piece supersedes the pending marker, and the marker is cleared at harvest + both revise retirement sites but preserved on NoChange paths; 5 regression tests incl. the exact jewelry tile sequence, 35 sherpa + 817 full lib tests green, deep review APPROVE. research/d4-joined-words-live-captions.md → SOLVED — the old VAD-silence-stripping-in-batch hypothesis was wrong and is retired, and prior repro/tests were clean only because every fixture used `▁`-prefixed tokens so the standalone-`▁` spelling never appeared (lesson: fixtures must cover the vocab's actual tile shapes). Word-deletion defect (follow-on to D4) SOLVED (029de6c7, 2026-12-07): forensic reconstruction (original log window lost to rotation; mechanism proved by code trace + history.db decoder-truth + the cadence doc) showed re-decode passes replaced the whole tentative word list ungated at both install sites (`replace_tentative_only` and `revise_with_committed`'s open-half install), so words spoken beyond a pass reading's decode reach ("managed", "hungry") were silently deleted and un-restorable until the next pass. Fix: reach-bounded merge — passes replace only open words within [base, reach + `REVISION_REACH_TOLERANCE_MS` 250] and retain the rest (a covering pass replaces them later); junction end_ms bridged at the spliced index; total ingest retirement kept by design (live hypothesis not append-only). 8 regression tests incl. a junction count-mismatch test (regression-proved); 45 sherpa + 827 full lib tests green; analytic FAIL→fixed→deep review APPROVE. ADR in DECISIONS.md; reconsider when a larger-encoder-chunk model ships or >250ms cross-clock skew appears (symptom would be duplicated junction words, not deletions).
- sherpa-onnx streaming engine built end to end (M1–M4, commits d7fd6e21 → 865bfed1): in-process Kroko EN Zipformer (pinned HF revision) behind the existing live-captions seam, Telegram-style committed/tentative protocol with per-word timings and a 300ms authoritative re-decode pass; committed words are now revisable within the last ~15 s window (d7a3d284 → 70c50293): each pass may rewrite the revisable tail under hysteresis (2 stable passes, 1500 ms live-edge guard), so early captions can self-correct; cost note: the rolling window now carries previous sentences so passes decode more audio on average, and overruns degrade revision cadence to ~600 ms via the existing backoff (the ≤15 s cap is intentionally NOT shrunk); Kroko is live-captions-only (main-model surfaces filter it + a clear batch-path guard); word timings drive caption segments with `tentative` flags and carry `startMs`/`endMs` for a future glide animation. Latency pass (eab263f2 → c546cae4): recognizer `num_threads` 1→4 (Kroko re-decode passes ~2-3x faster); re-decode passes moved off the feed path onto a `RedecodeRunner` thread sharing the `Arc<OnlineRecognizer>` behind seq/freshness/harvest gates + sync fallback with an 80ms wall-clock emit floor — measured avg feed 21ms→1ms, max 122ms→30ms; final paste unblocked from live-captions finalize (detached background waiter, engine kept warm, `start_stream` bounded 2s closing-worker wait). Measured: spike RTF 0.031 (live-only) / 0.4143 stream incl. re-decodes, 22ms avg feed wall, +24.6 MB debug binary, 763 lib tests green. Moonshine paths byte-identical.
- Telegram-style word-cooling live captions shipped in the recording overlay (105cacc5 + baedafde): word-level caption segmentation (CJK per-char) in src/overlay/lib/captionSegments.ts, a CaptionSegment pipeline through useLiveCaptions, per-word spans in LiveCaptionsBox with a tentative blue glow and 700ms run-once cool animation; routing-mode and prefers-reduced-motion opt-outs. Review verdict ship-safe.
- Research verdict on Telegram's new live dictation (13eb2723, fd56996a): its edge is the streaming committed/volatile protocol plus training data, not the model — Handy's Moonshine Small is more accurate than Telegram's on-device tinyasr engine.
- Phase-2 streaming feasibility documented (36fc1c22): a sherpa-onnx (official crate, Apache-2.0) streaming-Zipformer backend with the Kroko EN model (weights CC-BY-SA caveat) could replicate tinyasr's protocol incl. word timestamps + endpoint detection — now built, see the sherpa bullet above.
- Awaiting Pamela's runtime checks: the sherpa Kroko engine end to end in-app (download via Live Captions dropdown → select → record; needs one `tauri dev` run to regenerate bindings.ts first), captions working on "Same as main transcription model" without a restart, short live-captions recordings keeping their first words (pre-buffer parking fix), delivered-text history display/copy/search, word-cooling live captions, the Cmd+Escape overlay fix, fuzzy word replacements, AirPods mute-gesture fix, delayed-paste web-field detection, and voice-insert link placement at the press pause (needs a rebuild via scripts/build-reinstall.sh). Next: rebuild + reinstall, then the sherpa/runtime smoke pass; deferred: audio_committed_ms finality horizon, optional committed-word watermark keying to avoid token-splice re-cool.

## Log

### 2026-12-07 — Router-mode live captions: missing stream start-kick root cause fixed

Found the real root cause of the router-mode live-captions bug: `TranscribeWithRouterAction::start` (src-tauri/src/actions/router.rs) never kicked the dedicated live-captions TranscriptionManager, so live captions streamed in immediate mode but never in router mode, and router stop never finalized the stream either. Fix commit 1ac9362e (+107, router.rs only) adds a spawned-thread [START-KICK] mirror of transcribe.rs (clear_streaming_cancel → initiate_model_load_for → start_stream) gated by a new `live_captions_kick_target()` that delegates to `should_attach_router` — the same capability source as immediate mode, so no double captions — and the stop path now calls `detach_finalize_stream()` immediately before the concurrent agent's `cancel_stream()` (d8d6139f), which becomes an intentional no-op flag-clear; 4 unit tests included. Doc commit d4c91f4e fixed the now-false d8d6139f comment block (the finalize-before-cancel ordering is load-bearing), corrected a test rationale, and added a learning-log entry. Verified: cargo check/fmt/test green (full lib 836 passed), bun run build green, review pre-gate PASS, analytic review PASS, deep review APPROVE with the LOW/NIT doc nits fixed in d4c91f4e; one pre-existing unrelated failure remains (`cargo test --doc` fails on a noise_suppression.rs:56 doctest missing imports). Two other agents landed the concurrent complementary fixes on the same branch (d8d6139f router.rs stop clear; e8416072 + a8e5d2de stream-worker cancel + late-emission suppression in transcription.rs). Pending: human live-mic QA of router-mode captions and the joint router→normal transition. Process lesson, also in learning-log.md: concurrent agents on a shared tree stashed each other's work mid-build — commit first, keep edits small and atomic.

Next: Pamela live-mic QA of router-mode captions, then re-test the joint router→normal transition.

https://discord.com/channels/1486966847810043924/1579328717249843241

### 2026-12-07 — Router-mode live-captions stale-replay bug fixed

Diagnosed a live-captions bug where router-mode transcriptions never opened or cleared the live-captions stream, so the routing dictation's audio stayed parked in `StreamRouter::parked` and the NEXT normal recording replayed it as stale caption text. Fixed and hardened on `feature/voice-insert-api` with three commits pushed to origin (d8d6139f router stop now clears parked live-captions audio via `cancel_stream`; e8416072 the sherpa engine discards its finalize before reinsert on stream cancel/closed channel, so no text state rides the warm engine; a8e5d2de stream-text emissions gated on `StreamRouter::is_open()`); a concurrent session landed the complementary fix 1ac9362e ("kick live-captions stream at router start and finalize at stop") on top, so router dictations now show live captions AND stop clears/finalizes the stream — branch tip 1ac9362e, all pushed. Review pipeline: review pre-gate PASS, analytic review PASS, deep review APPROVE, with three open nits — the transcribe-cpp one-in-flight-feed emission window is theoretically open but acceptable, the inline `live_tm.lock()` in router stop could move to a detached thread like TranscribeAction does, and a8e5d2de's suppression drops trailing display captions on every normal stop (replaced by the batch text — intentional).

Next: optionally move the router-stop inline `live_tm.lock()` to a detached thread like TranscribeAction does.

https://discord.com/channels/1486966847810043924/1579181844451295243

### 2026-12-07 — Live-captions overhaul: live-stream-primary display + Zipformer fast-streaming model

Root-caused why mid-speech caption growth still stalled after the cadence fix: the pass-retire rule (`tokens_consumed` retirement) made the display 100% pass-driven, and cross-clock classification plus revision-hysteresis pinning starved live growth between passes — evidence from the real-session capture: 232 applied passes, 35 identical-snapshot runs (up to x9 consecutive), and 2.1-2.4 s emission gaps. Fix (commits 902e811c, 4572484b, 958e7739, 2ccc603c, 8a16f298, 7eef7917, pushed): live-stream-primary display — the live decode drives the display directly and passes revise the committed region only, so passes can no longer retire or suppress live ingest; plus a new "Zipformer English (Fast Streaming)" 320ms-chunk model (RTF 0.0481, median emission 300 ms vs Kroko's 1300 ms), a segment-boundary straddler guard so committed-classified additions near a rule3 cut can't duplicate live re-emit, and Kroko cadence-gate headroom against empty emissions. Deep review of the overhaul (research/live-primary-deep-review.md, verdict APPROVE): straddler duplication bounded ≤1 word per 15 s of continuous speech, no open-word deletion or cursor double-count paths remain, resolver edge cases fail loud not silent. Follow-ups: EXPERIMENTS accuracy measurement for the new model (provisional accuracy 0.65), live-session validation of per-chunk growth.

Next: run the EXPERIMENTS accuracy pass on the Zipformer fast-streaming model and validate per-chunk growth in a live session.

https://discord.com/channels/1486966847810043924/1578995013260550269

### 2026-12-07 — Kroko caption-cadence fix: the re-decode pass drives display cadence, not encoder chunks

Root-caused why Kroko live captions updated in ~1.28 s bursts with long stalls despite the 300 ms authoritative re-decode pass: live token emission is quantized by the encoder's ONNX chunk (ChunkSize T=141 ≈ 1.28 s per emission burst), and the passes kept stopping short of the live edge — the 0.5 s tail pad covered only ~29% of block alignments, so each pass re-decoded stale audio while new words waited for the next encoder burst. Fix, measured and verified (commits dfb03d89, 08373531, a1ac65b8, f51add14, f23e0a0b, pushed): `PASS_TAIL_PAD_SECONDS` 0.5 → 1.5 s so every pass decodes through the live edge and drives the display (dfb03d89); revision hysteresis narrowed to measure committed-region stability instead of whole-window drift (08373531); integration tests assert the display advances with pass cadence + pacing (a1ac65b8); `[D4-TRACE]` logging now carries ms-precision `t=`/`dt=` mono timestamps for future traces (f51add14); learning-log entry + DECISIONS ADR ("re-decode pass owns display cadence; pass tail pad ≥ encoder ChunkSize") + research/kroko-live-caption-cadence-investigation.md (f23e0a0b). Measured: 9 display growth events (was 1), max caption gap 600 ms (was ~1280+ ms), first word fed at 400 ms (was 1500 ms), live-edge lag ≤ 0 ms. Follow-up candidates from deep review: hysteresis streak reset on window-front freeze, stale-drop fallback when passes freeze the tentative, engine.rs split (>500 lines).

Next: rebuild + reinstall (scripts/build-reinstall.sh), then Pamela runtime-checks Kroko caption cadence in daily dictation.

https://discord.com/channels/1486966847810043924/1578995013260550269

### 2026-12-06 — Sherpa live-captions latency pass: threaded re-decodes + unblocked final paste

Tackled the sherpa Kroko engine's latency pain points in three moves (commits eab263f2, d16a9a19, ef714d8d, 55f78b81, 10a338f3, c546cae4, pushed): the recognizer now runs 4 intra-op threads instead of 1, making Kroko re-decode passes ~2-3x faster; the 300ms authoritative re-decode passes no longer run on the audio feed path — a dedicated `RedecodeRunner` thread shares the `Arc<OnlineRecognizer>` behind seq/freshness/harvest gates with a sync fallback and an 80ms wall-clock emit floor, dropping measured avg feed wall from 21ms to 1ms and max from 122ms to 30ms; and the final paste no longer blocks behind live-captions finalize — a detached background waiter handles it while keeping the engine warm, with `start_stream` bounded to a 2s closing-worker wait. Cleanup follow-ups: dead `skip_next_redecode` removed and `reinsert_sherpa_engine` invariant docs corrected (10a338f3); the transcription mock now mirrors `chunk_timeline` so the CI mock-swap check compiles again (c546cae4) — this was the known failure noted in the pre-buffer log entry below. Design recorded in learning-log.md + DECISIONS.md ADR (55f78b81).

Next: rebuild + reinstall (scripts/build-reinstall.sh), then runtime smoke of the sherpa engine with the latency work.

https://discord.com/channels/1486966847810043924/1578995013260550269

### 2026-12-06 — Live-captions pre-buffer fix completed: stream frame parking + session-edge reconcile

Root-caused why live captions still lost the transcription pre-buffer lead-in: when recording arm beat the StreamRouter channel opening, `StreamRouter::feed` silently dropped the lead-in frames onto a closed channel (the channel only opened on the START-KICK thread after contended locks). Fix, status fixed and verified (commits ba0242dc, 41a248fa, 468aa6a1, 7299403a, 456a3aba, pushed to origin): closed-channel stream frames now park in a capped drop-oldest FIFO at the `raw_router_feed` seam and replay in order on channel open (cleared in `take()`/`clear()`, new `begin_session()`), and `AudioRecordingManager::reconcile_stream_session` reconciles parked audio at session edges with a 50ms bounded try-lock calling `begin_session` at the arm chokepoint — the router seam now attaches only when `router_attached`, which kills batch-config parking churn and the stale-replay hole found in deep review. Verification: stream_router 6/6, capture_sink_preroll real-ordering regression, ring_push 3/3, and the threaded interleave test `stream_router_concurrent_fast_path_never_interleaves_replay` 10/10 clean (empirically kills the flip-before-drain mutation); cargo check/fmt/clippy clean for new code, bun run build green. Known pre-existing and untouched: the CI mock-swap check fails at base HEAD (TranscriptionOutput chunk_timeline drift) and there are minor clippy warnings.

Next: rebuild + reinstall (scripts/build-reinstall.sh), then confirm short recordings keep their first words in live captions.

https://discord.com/channels/1486966847810043924/1578980905530294283

### 2026-12-06 — Blank live captions after switching to "Same as main transcription model", fixed

Diagnosed Pamela's report that live captions showed nothing after picking "Same as main transcription model" in the Live Captions dropdown (stored as `live_captions_model = ""`). Live handy.log + settings-store forensics (mechanic pass) ruled out her literal description — the store held `""`, not Parakeet — and pinned two real defects: the installed binary still predated the 2026-12-05 cold-start fixes (feed-drop lines still present), and after the model change the next recordings got no captions at all. Root cause (explore trace): `CaptureControl.router_attached` was an immutable bool frozen at `AudioRecordingManager::new` from the then-current setting; switching to `""` in-process never updated it, so the batch-fallback gate (`if capture.router_attached { return; }`) stayed closed until app restart; a second frozen flag (`StreamingSeamState.use_live_model`) would also have misrouted fallback decodes through the live TM. Fixes (commits 932fa1d6, b9574715, 690fd1ca, cc98d72f, 02e3794c, pushed): `router_attached` is now an AtomicBool with `set_router_attached()` (store + `refresh_standing_capture()`, mirroring `set_streaming_enabled`), synced by `change_live_captions_model_setting`; the streaming seam re-reads the flag per resolve with a branch-aware `Mutex<Option<(branch, SeamHandles)>>` cache (a model switch re-resolves instead of serving the wrong TM/cancel flag); any non-streaming-capable stored model is treated as main-model mode with a warning at setting-change, kick, and construction (registry is the single governing capability source — the ctor's catalog-only snapshot is provisional and re-synced in `initialize_core_logic` after `ModelManager` is managed; deep review caught that the catalog-only ctor had regressed custom catalog-absent streaming models into double-caption recordings); the dropdown now honestly renders a stored non-streaming id as "{id} (not a streaming model — using main model)" (new i18n keys) instead of the misleading Moonshine placeholder that motivated the switch. Verified: cargo test --lib 801 passed, bun run build + frontend helper tests + i18n coverage green; analytic PASS, deep review REQUEST-CHANGES (capability-source divergence) → 02e3794c fixed, delta analytic PASS (SKIP deep). Accepted bounds: mid-recording setting flips are bounded to that recording; ctor snapshot is provisional for custom catalog-absent ids until the re-sync; runtime flag-flip has no automated test (no AppHandle in harness). Note: the installed /Applications build still predates ALL of the 2026-12-05 + 2026-12-06 fixes — build-reinstall required.

Next: rebuild + reinstall (scripts/build-reinstall.sh), then verify captions work on "Same as main" without restart, and (with the sherpa Kroko model) that short recordings keep their first words.

https://discord.com/channels/1486966847810043924/1578786571493187836

### 2026-12-05 — Live-captions cold-start fixes (silent fallback, dropped feeds, fallback churn)

Diagnosed Pamela's complaints (caption text updating slowly in big jumps, joined words): the streaming pipeline recon plus live handy.log showed the dedicated live-captions model (sherpa Kroko) silently degrading to the 2.5 s whole-recording batch re-decode — once when `get_current_model()` returned empty after the 5-min idle unload ("Live preview: model '' is not a loaded transcribe-cpp model", 15× in one 40-minute window today) and once per session start when 89 raw audio feeds were dropped during the ~1.2 s model load ("dropping feed received before model loaded"). The lost-feed window eats the first words of a stream and is the leading suspect for the joined-words symptom. Fixes (commits 1e96f39e, 35986488, 0ac03a2d, 15b7e533, 6823fb82, 07fb5ddb, 2f945c22, 551b0e6c, bfd4150b, pushed): pre-load feeds buffer in a 30 s-capped `VecDeque` (`ring_push`) and replay in order on stream start (both transcribe-cpp and sherpa workers); when the live model is unloaded but configured, `run_stream_worker` does a bounded (10 s) reload + one re-resolution instead of silent batch fallback (`resolve_stream_model_id` requires loaded id == configured; any remaining fallback warns with the model name); the batch fallback re-decodes only a rolling 15 s window every 900 ms (was the full buffer every 2.5 s, O(n²)) behind an AtomicBool in-flight guard (claim moved after the emptiness check, `StreamingDecodeGuard` sole resetter); the fallback caption branch uses content+occurrence-ordinal word keys so the blue word-cooling no longer re-flashes the whole line. D4 (joined words) instrumented, not fixed: `[D4-TRACE]` repr logging at emit_stream_text / StreamText::full / final join + offline two-clause repro (src-tauri/tests/d4_joined_words_repro.rs) ran clean on sherpa and whisper-small batch; no Parakeet GGUF exists on this machine, so the VAD-silence-stripping hypothesis is untested (research/d4-joined-words-live-captions.md). Verified: cargo test --lib 797 passed, bun run build + frontend key tests green; analytic gate PASS (one style defect), deep review REQUEST-CHANGES → bfd4150b fixed all four items (including correcting the reviewer's wrong premise on the in-flight flag), delta analytic PASS (deep-review SKIP). Accepted bounds: Finalize during the ≤10 s reload wait answers after the wait; fallback partials cover the last 15 s only (display-space; final paste uses audio-time anchors, unaffected). Not run: scripts/build-reinstall.sh — fixes are not live in the installed app yet.

Next: rebuild + reinstall, then dictate (a) right after a 5-min idle (cold-start reload path) and (b) during a long dictation; if a joined-words case appears, capture [D4-TRACE] logs to pick the fix site.

https://discord.com/channels/1486966847810043924/1578786571493187836

### 2026-12-05 — Voice-insert audio-time anchors (Phase-1 lateness fixed)

Diagnosed the Link-Dictate-Co complaint that tokens land past the pre-press silence: `/insert` was stamped at HTTP arrival and placed by a fraction of the live-caption display char meter whose denominator froze before the final caption segment commits, so silence was irrelevant to the fraction math (press registration itself is fast; the only plugin lag path is a 409-queue retry stamping up to 2 s late — needs a client timestamp in the API contract, still open). Fix (commits e0ad2914, 025b13a8, 5a1a12a1, pushed to origin): the press is anchored to its sample position in `CaptureControl.processed` while armed; `stop_recording` stamps `final_clip_ms`/`leading_pad_ms` atomics (reset in `arm()`) and `registry.finalize` freezes them; >40 s chunked runs map the press through per-chunk sample×char spans built on the pre-rewrite joined text (phantom-slot map with empty-run charging); fallback chain clip-fraction → legacy chars → wall-ms → 1.0 keeps capture-less flows byte-identical. Verified: 914 tests green (voice_insert 70, chunking 10, splice 46, lib 790), analytic review PASS, deep review SHIP (locking order, pad math, <1 ms rounding drift, legacy regressions all sound). ADR "2026-12-05: Voice-insert audio-time anchors" in DECISIONS.md. Accepted approximations: fraction transfer across LLM rewrites, ≤1 char phantom shifts. Runtime verification pending an app rebuild.

https://discord.com/channels/1486966847810043924/1578750823121297549

### 2026-12-05 — sherpa-onnx streaming engine (Kroko) built M1–M4

Built the in-process sherpa-onnx streaming engine (official Rust crate, pinned `=2.0.3`, statically linked — archive sha256 manually verified since the build script checks nothing) with the Kroko EN streaming Zipformer (HF revision pinned to `572aaf4e`, fp32 ~71 MB) behind the existing live-captions `StreamRouter`/`StreamCmd` seam (commits d7fd6e21, 0e4e7f8d, 0203150a, e44323aa, 49748602, 865bfed1, all pushed). Telegram-style protocol: committed prefix revisable within the ~15 s window + volatile tentative suffix with per-word timings, endpoint rules 2.4/1.0/15 s, and a 300 ms authoritative re-decode pass over a ≤15 s scratch buffer (fresh stream + 0.5 s tail padding — without padding the final words are lost, spike-verified). App-side sample clock rebased at every reset (the crate's `start_time` restarts per segment — doc §2.4 was wrong). Measured on this Mac: spike RTF 0.031 live-only, 0.4143 stream incl. re-decodes, 22 ms avg feed wall, +24.6 MB debug binary (static onnxruntime + sherpa core). Kroko is live-captions-only: main-model store filter + tray gap noted + a clear batch-path guard. 763 lib tests green (13 protocol tests with a mocked `SegmentSource`, no ONNX), env-gated spike + protocol integration tests green, Moonshine paths byte-identical. ADR + learning-log entries added.

Revision added on top (commits d7a3d284, cf70ec9b, 547368b1, b1434df1, 70c50293): committed words are no longer append-only — each re-decode pass may rewrite the revisable committed tail (`revise_window`) under hysteresis (`REVISION_STABLE_PASSES`=2 same reading, `REVISION_LIVE_EDGE_GUARD_MS`=1500 ms behind the live edge, normalization = lowercase + trailing punctuation stripped; empty pass readings are NoChange, never deletes). UX contract: committed text is final once it leaves the last ~15 s. Known cost: the rolling window now carries previous sentences, so passes decode more audio on average and overruns degrade revision cadence to ~600 ms via the existing backoff — the ≤15 s cap is intentionally NOT shrunk. Integration test updated to assert the revision invariants (append vs in-horizon rewrite, monotonic starts, pass durations logged; on the Kroko wav: 69 feeds / 4 snapshots / 1 commit / 0 revisions, RTF 0.66).

Next: real-app smoke test (first `tauri dev` regenerates bindings.ts; download Kroko via the Live Captions dropdown, select, record), a multi-sentence test asset for harvest→re-decode cycling, then the caption word-glide animation using the carried `startMs`/`endMs`.

https://discord.com/channels/1486966847810043924/1578670295248543774

### 2026-12-05 — Telegram-style word-cooling live captions + streaming ASR research

Researched how Telegram's new live voice dictation works — an on-device tinyasr engine feeding a committed/volatile transcript protocol — and compared its models against Moonshine/Whisper/Kroko: the edge is the streaming protocol and training data, not the model, and Handy's Moonshine Small is more accurate (research/telegram-live-dictation-mechanism.md, research/tinyasr-vs-moonshine-models.md; commits 13eb2723, fd56996a). Then built that protocol's word-cooling effect into the recording overlay (commits 105cacc5 + baedafde): word-level caption segmentation including CJK per-char and token sentinels in new src/overlay/lib/captionSegments.ts, a CaptionSegment pipeline through useLiveCaptions/useOverlayState, and per-word spans in LiveCaptionsBox with a tentative blue glow plus a 700ms run-once cool animation; routing-mode and prefers-reduced-motion opt-outs, token styling fixed on the batch fallback path, analytic + deep review verdict ship-safe.

Next: Phase 2 — sherpa-onnx streaming Zipformer backend with the Kroko EN model replicating tinyasr's protocol (feasibility in research/sherpa-onnx-phase2-feasibility.md, commit 36fc1c22: 1–2 weeks prototype, 3–4 to parity); deferred: audio_committed_ms finality horizon, optional committed-word watermark keying to avoid token-splice re-cool.

https://discord.com/channels/1486966847810043924/1578670295248543774

### 2026-12-05 — Voice-insert tokens persisted in history (delivered_text)

History now keeps what was actually pasted when voice-insert tokens were spliced in (commits 7084af1a, bb0cd0f1, 61680c9f, 08b30684, pushed to origin): Migration 13 adds the nullable transcription_history.delivered_text column, written by the dictation success path at save time and by the new update_delivered_text in the router no-router fallback, cleared to NULL by retranscribe/regenerate, and NULL everywhere nothing was spliced (router-configured mode stays token-free — Phase-1 limitation unchanged). The history list, copy button, and search now use delivered_text ?? transcription_text, rendering raw [[Target|Alias]] literals (styled token rendering deferred). DECISIONS.md gained the 2026-12-05 ADR superseding the old "History entries stay token-free" decision. Verified: 748 lib tests pass including 2 new history tests (round-trip through a production-backed SELECT, retranscribe clears delivered_text), clippy warning profile byte-identical to baseline, cargo fmt clean, bun run build green; the single cargo-test doctest failure (noise_suppression.rs) is pre-existing on the branch baseline. Analytic review verdict PASS.

Next: Pamela dictates with tokens inserted and confirms history shows, copies, and searches the delivered wikilink text.

https://discord.com/channels/1486966847810043924/1578442679707238505

### 2026-12-04 — Deterministic punctuation tidying at voice-insert splice joins

Spliced voice-insert tokens now get the surrounding punctuation tidied deterministically (src-tauri/src/voice_insert/splice.rs, commits cd2cc4af, 68271222, 727af644, pushed to origin): a gated pre-token strip and post-token demote of sentence-final punctuation runs, ungated attach of kept punctuation to the token, with the gate checking whether the following base word or the token's first alnum char is lowercase, a line-break bail, and byte-safe truncation via char_indices. Token text is never mutated and no-token output stays byte-identical; follow-up review commits skipped the demote comma when the token carries its own sentence-final punctuation and added a U+2028/U+2029 bail. Verified: 39 splice tests (25+ new), full voice_insert suite 59 green, cargo fmt/clippy clean for the file, bun run build green; ADR "2026-12-04: Deterministic splice-point tidying" added to DECISIONS.md plus a learning-log entry.

Next: Phase 2 — exact token placement via split transcription.

https://discord.com/channels/1486966847810043924/1578348277961588849

### 2026-12-01 — Invisible overlay blocks clicks after Cmd+Escape cancel, fixed

Fixed the bug where the hidden overlay panel kept swallowing clicks after cancelling with Cmd+Escape (commit 3c41d46f, pushed to origin): the transcription coordinator now calls overlay::force_hide_recording_overlay on Command::Cancel, Command::ProcessingFinished, and the START-ROLLBACK path in start(), panic recovery clears active_use before the guarded hide, overlay.rs hide functions re-arm the panel's click-through (set_ignores_mouse_events(true)) before concealing, force_hide resets OVERLAY_CAN_BECOME_KEY, and utils.rs cancel_current_operation also cancels pending delayed pastes. Root cause and fix recorded in learning-log.md. Verified: cargo check clean, 719 lib tests pass, bun run build passes.

Next: Pamela confirms clicking into other apps works normally right after a Cmd+Escape cancel.

https://discord.com/channels/1486966847810043924/1576906491561254984

### 2026-11-23 — Fuzzy fallback for word replacements

Exact Replacements mode gained a fuzzy fallback tier in `apply_word_replacements` (audio_toolkit/text.rs, commit 18849f69, pushed to origin): 1–3-word transcript n-grams are fuzzy-matched against replacement correction strings of ≥8 normalized ASCII chars using the existing find_best_match scoring (normalized Levenshtein plus a Soundex ×0.3 boost), with the acceptance threshold from settings.word_correction_threshold (default 0.18). Motivation: Parakeet kept mishearing the proper noun "Zettelkasten" as "Zattell Casten"/"Zettel Casten"/"Zattel Casten" and exact-match replacements could never catch every variant — one table entry now fixes all of them at the default threshold. Verification: 18 apply_word_replacements tests pass (12 migrated + 6 new), 303 text::tests pass, clippy clean apart from pre-existing warnings, review verdict PASS.

Next: Pamela confirms "Zettelkasten" corrections hold up in daily dictation at the default threshold.

https://discord.com/channels/1486966847810043924/1574324092742533212

### 2026-11-23 — Reaction-time fixes for hotkey tap and stop presses

Fixed late reactions to the record hotkey in transcription_coordinator.rs: releases now keep a 450ms minimum tap window at both release sites (396e37c7), and a 500ms grace window swallows a same-binding keyboard stop press right after recording starts — external triggers, cancels, and other bindings still stop normally (b407836b). A review pass caught the grace being measured from the VAD-slid timestamp; it now measures from the immutable recording start (f900ae50). The decision is recorded in DECISIONS.md and learning-log.md (2187a2a7), coordinator tests grew from 65 to 80, and all commits are pushed. Two pre-existing bugs surfaced in review but were left as follow-ups: the VAD slide makes the 300s silence timeout and 30s warning unreachable in the live loop, and live hold-release tap/hold detection measures held time from the slid timestamp.

Next: fix the two surfaced VAD-slide timing bugs.

https://discord.com/channels/1486966847810043924/1574339605677871137

### 2026-11-23 — Mic retention across fallback

Fixed selected-mic loss on fallback: deleted persist_default_microphone_after_fallback in managers/audio.rs — it rewrote selected_microphone to the default whenever the chosen mic was absent, so the user's pick now survives until the device returns. Mic resolution split into resolve_microphone_device_pure + cached_resolution helpers with unit tests, the cache-hit fast path was restored, and the absent-mic warning is rate-limited (commits b87c62f5, 6f527e86, 0a746ca4, 251a3616, a636ba86, pushed on feature/voice-insert-api). Frontend: MicrophoneSelector.tsx shows the retained-but-absent mic as a disabled dropdown option (new i18n key settings.sound.microphone.unavailable); docs updated in learning-log.md, research/usb-watchdog-wake-recovery.md fallback-masking note, and a DECISIONS.md ADR.

Next: Pamela verifies the retained mic re-selects itself when it reconnects in daily dictation.

https://discord.com/channels/1486966847810043924/1574296533216530456

### 2026-11-21 — AirPods mute-gesture fix

Fixed "Cannot Control Mic with AirPods Pro" (upstream issue cjpais/Handy#2045): macOS's audioaccessoryd reroutes AirPods stem presses as mute commands to whichever app holds a record session, so the media controls stopped working while Handy ran. Fix B (8b8d0ea5 + 268e50b3) stops Bluetooth input mics from ever holding a standing stream — a `should_hold_standing_stream` predicate is applied at all 12 stream lifecycle sites including settings-driven reopens; Fix A (7515fcc4) adds mic_mute_gesture.rs, registering `AVAudioApplication.setInputMuteStateChangeHandler` once at startup so a stem press during recording routes to Command::StopIfRecording (stop-and-transcribe). Commits pushed; 696 lib + 59 integration tests pass; app rebuilt and reinstalled to /Applications/Handy.app via scripts/build-reinstall.sh with handler registration confirmed in live logs. Mechanics memo saved at research/airpods-cannot-control-mic-alert-hfp-mechanics.md.

Next: Pamela confirms AirPods stem presses work normally again and stop dictation during recording.

https://discord.com/channels/1486966847810043924/1573606590282600479

### 2026-11-20 — Browser text-field fix for delayed paste

Fixed delayed-paste detection failing in browsers: ax_focus.rs only descended one level under an exact AXWebArea top role (the Electron fix), while browsers expose wrapper chains like AXGroup→AXScrollArea→AXWebArea→AXTextArea, so web text boxes were classified NotEditable and the paste never fired (300s timeout). Commit 4fb6fe09 makes read_focused_element walk the focus chain recursively (depth cap MAX_AX_FOCUS_DEPTH=5, chain ≤6, cycle-guarded via pointer equality + CFEqual — AXUIElementEqual is not exported by modern HIServices, verified) and resolve_editability decides from the whole role chain, with unreadable/depth-capped ends falling back to Unknown so the paste fires immediately at arm; commit 1e9ffb48 cfg-gates the new types for non-macOS compile. Reviews: analytic pass caught the cfg bug, deep FFI pass verdict SOUND (all exit paths zero-leak, ABI bool correct, no double-release); pending_paste tests 15/15, cargo check/clippy/fmt clean, bun build green, both commits pushed. Runtime verification by Pamela is still pending — build-reinstall.sh was running at session end.

Next: Pamela runtime-verifies delayed paste in a browser text box and Discord after the reinstall.

https://discord.com/channels/1486966847810043924/1573165889254072411

### 2026-11-18 — Delayed paste crash + recognition fixes

The first field test of delayed paste surfaced two bugs, both fixed in commit 19f6668e (pushed): Handy crashed (EXC_BREAKPOINT, `_dispatch_assert_queue_fail` via TSMGetInputSourceProperty) because enigo 0.6.1's TIS/TSM calls assert the main queue on modern macOS and the delayed fire ran on a background watcher thread — the fire path now dispatches onto the main thread; and in Electron/chat apps (Discord, verified live) the focused element resolves to role AXWebArea rather than AXTextField, so ax_focus.rs now reads the role of a one-level nested AXFocusedUIElement inside web areas. Launcher windows that expose no pasteable roles (Alfred, Alfred-Preferences, Raycast, Spotlight) are covered by a PASTE_ANYWHERE_BUNDLE_IDS whitelist: paste immediately when the launcher was focused at arm time and an editable field is focused at fire time. Pending_paste tests 9/9, cargo check clean, bun build green; the crash fix is not yet runtime-verified by Pamela.

Next: rebuild + reinstall (scripts/build-reinstall.sh) and re-test the crash scenario in Discord.

https://discord.com/channels/1486966847810043924/1572247541817544865

### 2026-11-17 — Delayed paste feature

Added "Delayed paste" to `feature/voice-insert-api` (4 commits pushed to origin): when the focused element isn't an editable text field (checked via new macOS Accessibility FFI in ax_focus.rs, extracted from clipboard.rs), the transcription stays on a concealed clipboard and auto-pastes the moment an editable field is focused (250ms poll, 300s timeout, single slot, manual paste disarms it); the toggle lives in Settings→Advanced→Output and it's on by default. Two review-fix commits hardened the flow — peek instead of take for the frontmost app, pending survives busy states, arm probe moved to a helper thread — and corrected a generation-counter off-by-one that made armed pastes never fire. cargo check, pending_paste tests 7/7, and the full lib suite (682 passed / 0 failed) are green; no runtime testing by an agent — Pamela will verify manually with the installed app.

Next: manual runtime check of delayed paste in daily dictation.

https://discord.com/channels/1486966847810043924/1572247541817544865

### 2026-11-17 — Pre-existing lib tests fixed

Fixed the 4 pre-existing `cargo test --lib` failures on `feature/voice-insert-api` (e5a6de20): the three history tests were failing because the `setup_conn()` fixture hardcoded a stale `CREATE TABLE transcription_history` from before the `file_name_vad` migration (fixture now wired to the real MIGRATIONS chain) plus a trailing-space assertion artifact from f9aa0459; the shortcut-conflicts test was a production-behavior bug from 011fe1b1 where three reserved-shortcut lists had cfg-gated duplicates, leaving the Windows/Linux lists empty on macOS (populated lists ungated, empty stubs removed, `detect_conflicts()` behavior unchanged). Suite now 676 passed / 0 failed / 19 ignored; both root causes logged in learning-log.md.

Next: Phase 2 — exact token placement via split transcription.

https://discord.com/channels/1486966847810043924/1571704447476834335

### 2026-11-16 — Live-captions pre-buffer fix

Fixed live captions sometimes clipping the front of an utterance: the always-on pre-buffer drained at arm time (`begin_armed` in src-tauri/src/audio_toolkit/audio/sink.rs) was never forwarded to the live-captions `StreamRouter` seam (`on_raw_frame`), so streaming partials missed ~1s of audio that was present in the final transcript. Commit 37560c58 (pushed to origin/feature/voice-insert-api) forwards the drain to `on_raw_frame` and moves armed-edge detection in `CaptureSink::process_chunk` above the raw-seam feed so frames arrive in order; regression test src-tauri/tests/capture_sink_preroll.rs proves the drain-before-arming-chunk ordering and fails on the old code. Reviewer confirmed no regressions — the streaming final is display-only, the authoritative transcript still comes from the batch transcription.

Update 2026-12-06 (final state, fixed and verified): the pre-buffer loss had a deeper root cause — `StreamRouter::feed` silently dropped lead-in frames on the closed router channel when recording arm beat the channel opening. Final fix state is frame parking (capped drop-oldest FIFO at `raw_router_feed`) + replay on open + session-edge reconcile (`AudioRecordingManager::reconcile_stream_session`, 50ms bounded try-lock) + seam attachment gated on `router_attached` (commits ba0242dc → 456a3aba); see the 2026-12-06 log entry above.

Next: Phase 2 — exact token placement via split transcription.

https://discord.com/channels/1486966847810043924/1571704447476834335

### 2026-11-16 — Voice insert API Phase 1

Built Phase 1 of the voice insert API on branch `feature/voice-insert-api` (base ee2bb114, 9 commits pushed to origin): an opt-in localhost HTTP API (127.0.0.1:48213, bearer token stored in settings) accepts a text token from an external process during an active recording, splices it into the final transcription at an approximate click-time anchor after LLM post-processing, and mirrors it into live captions immediately with alias-rendered coloring. New voice_insert Rust module (splice.rs, registry.rs, server.rs using httparse), a VoiceInsertApi card in the Integrations settings pane, scripts/test-voice-insert.sh, and an ADR in DECISIONS.md. Two review passes produced hardening commit a30688b7 (recording-gate, meter race, token cap 256→413, socket timeouts, parking_lot swap); 32 voice_insert tests pass with cargo/clippy/fmt/build at baseline, and the planned Obsidian plugin will be a thin client over Handy's API rather than bundling its own STT.

Next: Phase 2 — exact token placement via split transcription, then the Obsidian "Link Dictate Co" plugin.

https://discord.com/channels/1486966847810043924/1571480114150117437

### 2026-11-15 — Missing first syllable fix

Investigated reports of the first syllable missing from raw recordings; waveform forensics over 300 recent WAVs ruled out chunking, VAD trimming, and pre-buffer drain bugs (292/300 have the full 1s lead). Root cause: hotkey presses landing during the standing-stream rebuild window (sleep/wake, device change, USB watchdog) fell to the on-demand path with an empty pre-buffer. Added a bounded lock-free 300ms hold at the top of try_start_recording (should_hold_start_for_standing_rebuild / hold_for_standing_rebuild, epoch-stamped CaptureControl, ARM-RACE instrumentation) plus a publication-order fix stamping the down-epoch before clearing the flag; cargo fmt/clippy/check clean and 640 lib tests pass.

Next: confirm first words come through intact in daily dictation after sleep/wake and device swaps.

https://discord.com/channels/1486966847810043924/1571160823752163400

### 2026-11-14 — British spelling dictionary purge

Purged the US→British spelling dictionary (DWYL_DICTIONARY in audio_toolkit/spelling_dictionaries.rs) that mistranscribed "reflections" as "Reflexions" — the root cause was dated British targets like reflection→reflexion applied post-transcription when convert_us_to_british is on. Removed 9 dated pairs, 8 identity no-ops, and 31 duplicate keys (329→284 entries), fixed a missing normalize→normalise, and added a regression test. Audit saved at research/british-spelling-dictionary-audit.md.

Next: run convert_us_to_british on real dictation and check for remaining odd swaps.

https://discord.com/channels/1486966847810043924/1571176896878743584

### 2026-11-12 — Live captions + overlay click-through fix pass

Fixed the "live captions don't show" complaint: streaming states resolve lazily on frame delivery, overlay click-through persists through non-interactive states, and the streaming seam's TM lock is non-blocking. Ran plan, implementation, deep correctness review, and a plan-compliance review in one session.

Next: watch live captions in daily use for regressions.

https://discord.com/channels/1529123294631166223/1570274938374328332

### 2026-11-11 — Word-form trailing point

Kept the trailing spoken point in word form unless a number word follows.

### 2026-11-10 — Wake observer safety

Wake observers now dispatch off the main thread, fixing a display-wake segfault, and stopped miscasting the Arc::into_raw pointer as &Arc.

### 2026-11-09 — Bluetooth mic watchdog rework

Bluetooth mic flaps and failures stay out of USB watchdog accounting; the watchdog device is ignored in power-cycle entry points and wake-recovery USB probing, with liveness zero-RMS gating adjusted. Bluetooth smart-ignore documented in the learning log and DECISIONS.

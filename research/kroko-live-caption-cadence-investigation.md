# Kroko Live-Caption Cadence Investigation — "updates in chunks of words"

**Date:** 2026-12-06 · **Branch:** feature/voice-insert-api · **Read-only investigation**
**Symptom:** Kroko English Streaming live captions update in bursts of several words with visible lag; Telegram's live dictation feels much faster. Engine bench (feed avg 1 ms, max 30 ms) shows compute is not the bottleneck.

---

## TL;DR — Root cause is the model's encoder chunk, not the app

The Kroko encoder ONNX ships **`T = 141`, `decode_chunk_len = 128`** (read from the local model file's embedded metadata). sherpa-onnx maps these to `ChunkSize()`/`ChunkShift()`:

- A decode only fires once **1410 ms of feature frames** are buffered beyond the processed cursor (`IsReady` in `online-recognizer-transducer-impl.h`: `num_processed + ChunkSize < NumFramesReady`).
- Each decode advances the cursor by **1280 ms** of new audio → in steady state, **new tokens appear in one burst per ~1.28 s of speech**, ~1.3–1.5 s behind the speaker.
- Everything else in Handy's chain (32 ms recorder chunks, 1 ms feeds, 100 ms/80 ms emit throttle, no frontend debounce) adds **<150 ms combined**.
- Telegram's tinyasr re-decodes its open sentence **every 0.32 s of new speech** — 4× finer granularity. Their speed is cadence, not raw compute (see `research/telegram-live-dictation-mechanism.md`).

The app cannot change `decode_chunk_len` from the feed path — it is baked into the ONNX export. Feeding smaller chunks does not help (verified by the engine: feeding is already 32 ms).

---

## 1. Recorder chunk size — 512 samples = 32 ms (NOT the problem)

**Crate:** `handy-recorder 0.1.0` (crates.io, checksum `4a734d6d…`)
Source: `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/handy-recorder-0.1.0/`

| Stage | Size / cadence | Evidence |
|---|---|---|
| Handy's requested `frames_per_chunk` | **512 samples = 32 ms @ 16 kHz** | `managers/audio.rs` `vad_frame_samples()` → Silero `frame_samples()` = 512 (`audio_toolkit/vad/silero.rs:107`; `vad/mod.rs:126` "512 samples = 32 ms for Silero v6.2"); wired at `managers/audio.rs:2517` into `microphone_config()` → `RecorderConfig { frames_per_chunk: Some(512), ..RecorderConfig::speech() }` |
| Delivery thread | wakes ≤ every **10 ms** (`CONSUMER_POLL_INTERVAL`), drains ≤ **50 ms** (`MAX_DRAIN_CHUNK`) per beat, resampler cuts **exact 512-frame chunks** | `capture/delivery.rs:17-18, 64, 262-280`; `capture/resampler.rs:7` |
| Sink call | `CaptureSink::process_chunk` = exactly one 512-sample chunk per call | `sink.rs:24-26` ("Exactly `frames_per_chunk` frames"), `audio_toolkit/audio/sink.rs:546` |
| Router | `on_raw_frame(real)` fires **per 32 ms chunk** → `raw_router_feed()` → `StreamRouter::feed(frame)` → one `mpsc::Sender::send(StreamCmd::Feed)` per chunk | `audio_toolkit/audio/sink.rs:576-579`, `managers/audio.rs:3048-3078`, `managers/transcription.rs:343-359` |
| Worker consume | `rx.recv()` → `sherpa_feed_and_emit(...)` per chunk, **no batching** | `managers/transcription.rs:1777-1796` (`run_sherpa_stream_worker`) |

So `SherpaEngine::feed` receives 16 kHz mono in 512-sample (32 ms) slices, ~31 feeds/s. This is fine.

## 2. Decode cadence inside `SherpaEngine::feed` — the bottleneck

`src-tauri/src/sherpa/engine.rs` (`feed`, line 252): poll finished passes → `stream.accept_waveform(16000, pcm)` → drain `while recognizer.is_ready(&stream) { recognizer.decode(&stream) }` (line 272-274) → re-decode launch slot → `poll(&mut protocol, &mut source)` (line 308) → throttle gates → `StreamSnapshot`.

**sherpa internal chunking (C++ side, prebuilt lib v2.0.3):**
- `IsReady`: `s->GetNumProcessedFrames() + model_->ChunkSize() < s->NumFramesReady()` — `sherpa-onnx/csrc/online-recognizer-transducer-impl.h` (tag v2.0.3).
- `DecodeStreams` reads `ChunkSize()` frames and advances `GetNumProcessedFrames() += ChunkShift()`.
- `ChunkSize() = T`, `ChunkShift() = decode_chunk_len` — both read from encoder ONNX custom metadata (`online-zipformer2-transducer-model.{h,cc}`; Kroko is `model_type = zipformer2`).

**Kroko model metadata (read from `tmp/sherpa-kroko/encoder.onnx`, verified 2026-12-06):**
```
model_type        = zipformer2
comment           = streaming zipformer2
decode_chunk_len  = 128        → ChunkShift = 128 frames = 1280 ms new audio per decode
T                 = 141        → ChunkSize  = 141 frames = 1410 ms encoder window
```
Consequences, measured against the code path:
- **First tokens after speech onset:** need ~1.41 s of audio buffered (plus 25 ms feature window rounding).
- **Steady state:** one decode per ~1.28 s of fed audio → `get_result().tokens` grows in bursts covering ~1.28 s of speech (≈4-6 words). Token timestamps are quantized to 40 ms (`frame_shift_ms=10 × subsampling_factor=4` in `GetResult`) — negligible.
- The official example's `chunk = 3200` (0.2 s feed chunk, `research/sherpa-onnx-api-and-models.md` §2.3) is the **caller's feed** chunk; it does not reduce encoder quantization.

**Tentative snapshot building** (`sherpa/protocol.rs`): `poll` → `ingest` folds not-yet-seen tokens (cursor `tokens_consumed`) into `open_words` → snapshot when `changed || harvested`. So text is emitted **per-feed whenever new tokens appeared** — but new tokens only exist after each ~1.28 s encoder step.

**Emit gates** (`engine.rs:70-79, 336-342`):
- `EMIT_MIN_INTERVAL_SAMPLES = 1_600` (100 ms of audio) **and** `EMIT_MIN_WALL_INTERVAL_MS = 80` (wall clock) apply to tentative-only changes; committed growth bypasses both.
- Committed grows only at endpoint harvests (`protocol.rs`: rule1 2.4 s / rule2 1.0 s silence / rule3 15 s).

**Re-decode passes (M3) — why they don't smooth the cadence:**
`REDECODE_INTERVAL_SAMPLES = 4_800` (300 ms), off-thread in `sherpa/redecode.rs`, freshness gate `PASS_STALENESS_TOLERANCE_MS = 450`. Real log: one pass per ~300 ms, 53→128 ms decode as window grows (3.1→6.5 s), all applied. But `revise_window` (`sherpa/revise.rs:145`) returns `NoChange` when the fresh full-context reading is **identical** to the current open words — and with only 300 ms of new audio in the window, it almost always is. Passes fix errors (log 15:38:00: "Oh, so" → "So domicile") but create no new material, so display cadence remains gated by the 1.28 s live decoder.

## 3. Emit chain granularity (all negligible)

| Stage | Cost |
|---|---|
| `sherpa_feed_and_emit` → `emit_stream_text` → `StreamTextEvent.emit(app_handle)` | Tauri event, per changed snapshot | `managers/transcription.rs:3322-3350, 3132-3171` |
| Frontend `useLiveCaptions.ts` `stream-text-event` listener | **No debounce/batching.** Skip-guard only drops byte-identical payloads; otherwise `setStreamingText` + `setCaptionSegments` + `setStreaming` → one React render per event | `src/overlay/hooks/useLiveCaptions.ts:270-349` |

## 4. Log paths + measurement

**File log:** `~/Library/Logs/com.pais.handy/handy.log` (tauri-plugin-log `TargetKind::LogDir`, file_name `handy`, 5 MB rotation KeepOne — `lib.rs:938-968`). Portable mode: `<data_dir>/logs/handy.log`.
**Structured JSONL:** `~/Library/Logs/com.pais.handy/handy-events.jsonl` (`logging.rs::init`, ISO-ms `ts`) — lifecycle events only, **no per-emission events**.

**Gating:** file target level = `settings.log_level` (atomic `FILE_LOG_LEVEL`, default Debug). `--debug` CLI flag (`cli.rs:28`) or Cmd+Shift+D debug-mode setting forces Trace (`lib.rs:1147-1151`). The lines below are `debug!` → already in the file by default.

**Measurable lines (all present, verified in the live log):**
```
[D4-TRACE] emit_stream_text committed="…" tentative="…" words=N     # every emission
sherpa re-decode pass N applied: M ms (window S samples)            # pass timing
sherpa re-decode pass N dropped: <reason>                           # freshness/harvest gate
[D4-TRACE] transcribe-cpp finalize full=… committed=… tentative=…   # transcribe-cpp path only
Live preview perf: … N frames fed, M updates emitted               # transcribe-cpp path only
Live streaming transcription started (model '…', backend '…')       # which engine served the session
```

**Grep patterns:**
```bash
grep "\[D4-TRACE\] emit_stream_text"  ~/Library/Logs/com.pais.handy/handy.log
grep "sherpa re-decode pass"          ~/Library/Logs/com.pais.handy/handy.log
grep "Live streaming transcription started" ~/Library/Logs/com.pais.handy/handy.log
```

⚠️ **Measurement gap:** handy.log timestamps are **second-resolution only** (`[2026-12-06][15:14:02]`) — sub-second inter-emission gaps can't be computed. Word-count deltas between consecutive `emit_stream_text` lines still show the burst size. To measure true gaps, add milliseconds to the log format (tauri-plugin-log custom formatter) or an emit-trace line printing `Instant::elapsed` millis.

**Already-measured from the 2026-12-06 15:34-15:38 session (bursts are real):**
```
15:35:43  tentative="Did you just"                                       words=3
15:35:45  tentative="Did you just say that because you did"              words=8   (+5)
15:35:48  …"buy Lily a house and"                                        words=13  (+5)
15:35:50  …"you didn't introduce her to your cousins,"                   words=20  (+7)
```
Note 15:36:17 `"I am not his mis"` → 15:36:19 `"…mistress. What kind of"`: a word arrives **split across two bursts** — the transducer's token stream advances mid-word exactly at the 1.28 s encoder boundary.

## 5. Comparison baseline (in-repo)

`research/telegram-live-dictation-mechanism.md` (2026-12-05): Telegram tinyasr (Rust, Zipformer2, int4 ~38 MB) **re-decodes the open sentence every 0.32 s of new speech** ("latency ≈ 0.32 s + decode"); word-final after 1.5 s + two agreeing re-decodes; UI colors words as they cool. Handy's protocol mirrors the finalized/volatile split; Handy's effective cadence is 1.28 s chunks vs Telegram's 0.32 s re-decode — a 4× display-latency deficit independent of compute speed.

## 6. Ranked causes of "chunks of words"

1. **Kroko encoder `decode_chunk_len = 128` (1.28 s) / `T = 141` (1.41 s)** — dominant. Every other stage is an order of magnitude smaller. Evidence: model metadata read from `tmp/sherpa-kroko/encoder.onnx`; `IsReady`/`DecodeStreams` in sherpa-onnx v2.0.3; burst pattern + mid-word splits in the live log; re-decode passes produce `NoChange` between bursts.
2. **Committed text only advances at endpoint rules (2.4 s/1.0 s/15 s)** — perceptual contributor: the stable ("black") prefix freezes even when words were known sooner; Telegram shows the same *protocol* but its 0.32 s re-decode makes the volatile tail track speech closely, so the freeze is less visible.
3. **Emit throttles 100 ms audio + 80 ms wall** — immaterial at a 1.28 s quantum, but caps the ceiling if cause 1 is ever fixed (would matter for a re-decode-driven display: pass cadence 300 ms − 53-128 ms compute → ~300-380 ms achievable, currently mostly NoChange).
4. **Recorder/delivery/frontend (32 ms chunks, 10 ms poll, no debounce)** — cleared; combined <150 ms.

### Fix directions (not implemented — read-only investigation)
- **Model-side:** use/prepare a Kroko export with small `decode_chunk_len` (typical streaming zipformer2 exports use T=32/shift=8 → 80 ms steps), or a second streaming model with fine chunks for captions while Kroko stays the dictation engine. `decode_chunk_len` is fixed at ONNX export time in icefall (`--chunk-size/--decode-chunk-len` at export), not configurable at runtime.
- **App-side (works with any model):** make the 300 ms re-decode pass drive the *display* the way Telegram does — its full-context reading of the ≤15 s window already rewrites `open_words` authoritatively (`replace_tentative_only`); today it emits only on text *change*. Always emitting the pass snapshot (bounded by the 80 ms wall throttle) would convert the 1.28 s token bursts into ~300 ms display refresh, matching Telegram's UX contract. Trade-off: renders every 300 ms even when idle-silent (empty-reading guard already prevents wiping).

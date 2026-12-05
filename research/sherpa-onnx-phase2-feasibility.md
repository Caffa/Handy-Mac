# sherpa-onnx Streaming Zipformer2 as a Phase-2 Dictation Backend — Feasibility Research

Researched 2026-12-05 from docs.rs (official `sherpa-onnx` Rust crate), k2-fsa/sherpa-onnx (GitHub + model-zoo docs), HuggingFace (Banafo/Kroko-ASR, csukuangfj repackages, Zengwei icefall checkpoints), icefall `egs/librispeech/ASR/RESULTS.md`, and github.com/dkaraush/tinyasr. English-only focus, macOS Apple Silicon target. Companion doc: `research/telegram-live-dictation-mechanism.md` (tinyasr protocol details).

## TL;DR

Feasible and cheap to try. sherpa-rs is **dead (archived)**; the **official `sherpa-onnx` Rust crate** (Apache-2.0, published by sherpa-onnx's lead author csukuangfj, v2.0.3 Nov 2026, ~1M downloads) is the integration path — it downloads a **prebuilt macOS-arm64 static lib** at build time (no cmake, no C++ toolchain work). Streaming token **timestamps are exposed** (`RecognizerResult.timestamps: Option<Vec<f32>>`), and **endpoint/EOU detection is built in** (`enable_endpoint` + rule1/2/3 + `recognizer.is_endpoint(&stream)`), which maps 1:1 onto the tinyasr committed/partial protocol. Recommended model to start: **`csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06`** (Kroko EN streaming, real-world-trained, fp32 encoder 70 MB; community weights **CC-BY-SA** — engine Apache-2.0) with **`sherpa-onnx-streaming-zipformer-en-2023-06-26`** (Apache-2.0, int8 encoder 68 MB) as the clean-license fallback. tinyasr itself is **GPL-3.0-or-later *including its model files*** — not usable in an MIT app. No Telegram paper/preprint exists. Estimated effort: **1–2 weeks for an in-process prototype behind a setting; 3–4 weeks to parity** (model download UX, USB-watchdog/sleep interplay, tests).

---

## 1. Rust integration path

### 1.1 sherpa-rs (thewh1teagle) — DEAD, do not use

- GitHub API: `"archived": true`, last push 2026-03-08, 313 stars, MIT, last release v0.6.8.
- README now says verbatim: "The upstream project **sherpa-onnx** now provides an official Rust API, so this repository is **no longer maintained**. Please use the official Rust bindings instead."

### 1.2 Official crate: `sherpa-onnx` on crates.io (the path)

Verified from docs.rs + crates.io API:

- **License Apache-2.0** (crate and native lib; sherpa-onnx repo itself is Apache-2.0, 16.4k stars, pushed same-day as research date).
- **Active**: first publish 2026-02-23, 35 versions, v2.0.3 published 2026-11-22, published by `csukuangfj` (Fangjun Kuang, sherpa-onnx maintainer). ~1.02M total downloads, 679k recent.
- **Zero build friction on macOS arm64**: "This crate now links statically by default. If `SHERPA_ONNX_LIB_DIR` is not set, the build script downloads a matching prebuilt `-lib` archive from GitHub releases" — for v2.0.3 that is `sherpa-onnx-v2.0.3-osx-arm64-static-lib.tar.bz2` (**21.1 MB compressed**, verified in release assets; `static-no-tts-lib` variant is 20.3 MB). Overrides: `SHERPA_ONNX_LIB_DIR` (local libs) or `SHERPA_ONNX_ARCHIVE_DIR` (vendored archive — use this in Handy's release CI for reproducible/offline builds). `shared` feature available if we prefer dylibs. onnxruntime is statically linked into these archives.
- **Streaming API** (verified in docs + `rust-api-examples/examples/streaming_zipformer_microphone.rs`):
  ```rust
  let mut config = OnlineRecognizerConfig::default();
  config.model_config.transducer.encoder = Some("encoder-...int8.onnx".into());
  config.model_config.transducer.decoder = Some("decoder-....onnx".into());
  config.model_config.transducer.joiner  = Some("joiner-...int8.onnx".into());
  config.model_config.tokens = Some("tokens.txt".into());
  config.enable_endpoint = true;
  config.decoding_method = Some("greedy_search".into());
  let recognizer = OnlineRecognizer::create(&config)?;
  stream.accept_waveform(16000, &chunk);
  while recognizer.is_ready(&stream) { recognizer.decode(&stream); }
  if let Some(r) = recognizer.get_result(&stream) { /* partial */ }
  if recognizer.is_endpoint(&stream) { /* commit + stream.reset() */ }
  ```
- **Token timestamps during streaming — CONFIRMED.** `RecognizerResult { text, tokens: Vec<String>, timestamps: Option<Vec<f32>>, segment: Option<i32>, start_time: Option<f32>, is_final: bool }` (source `online_asr.rs#437-444`). Timestamps are per-*token* (BPE), seconds, relative to `start_time`. Word grouping = concatenate tokens (leading-space convention, same as tdesktop `units()`). This is what the C API emits too (model-zoo JSON outputs show `"timestamps": [0.32, 0.64, ...]` per token).
- **EOU/endpoint — CONFIRMED.** `OnlineRecognizerConfig` has `enable_endpoint: bool` + `rule1_min_trailing_silence` (default 2.4 s after any audio), `rule2_min_trailing_silence` (1.2 s after *speech*), `rule3_min_utterance_length` (20 s hard cut) — all three tunable; `recognizer.is_endpoint(&stream)` flips true when a rule fires; canonical loop then commits the result and `stream.reset()`s the decoder state. This is exactly tinyasr's "end of sentence" concept, rule-based (silence-based) rather than tinyasr's learned end-of-turn head (no "…" head available).
- **Model loading**: plain file paths (no RemoteFile helper in the official crate — download-at-first-run is app-side, which Handy's `managers/model.rs` already knows how to do).
- **RTF on Apple Silicon**: no dedicated M-series benchmark found (flagged unverified). The model-zoo docs run on the maintainer's x86_64 Mac: `en-2023-06-26` int8 **RTF 0.062**, fp32 0.077; `en-2023-06-21` int8 0.062; small bilingual zh-en 0.028–0.038; `en-20M` 0.038 (all single/few threads, CPU). Projects ship the same models on Android phones and even ESP32-class MCUs (Kroko), so M-series Air/Pro CPU headroom should be comfortable; **measure on target hardware before committing**.
- **Direct C API + build.rs fallback**: not needed anymore for the happy path; it remains the escape hatch if the crate's static-link strategy fights Handy's codesigning/notarization (the shared/xcframework archives and `SHERPA_ONNX_LIB_DIR` exist precisely for that). Note sherpa-onnx publishes an official **Tauri examples** tree (`tauri-examples/` + docs section "Tauri Desktop Apps") — Tauri is a first-class consumer, though those examples use the JS side; our plan uses Rust in-process.

## 2. English streaming Zipformer2 models

All are zipformer2 transducers (encoder/decoder/joiner + tokens.txt), 16 kHz in, all expose token timestamps through sherpa-onnx streaming (timestamps come from the decoder, not the model — every sherpa-onnx online model emits them; the model-zoo JSON dumps show `"words": []` (empty — word-level times are NOT populated for these models, only token-level).

| Model | License | Size (encoder) | WER (greedy, chunked streaming) | Notes |
|---|---|---|---|---|
| **Kroko EN streaming** — `csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06` (HF) / `asr-models` GitHub release tarball (verified exists) | **CC-BY-SA** community weights (per Banafo/Kroko-ASR card: "Apache-2.0 engine. Models licensed separately (CC-BY-SA community or commercial OEM)"); HF metadata tag itself is messy (`license_name: test`) — flag | **fp32 70 MB** encoder (+0.6 MB decoder, 0.3 MB joiner, 6.3 KB tokens); no int8 in the repackage | Not published for the streaming community model (flag). Kroko's *offline XL* claims: mean WER 5.97 on seven public sets, SPGISpeech 2.99; marketing claims "beat Whisper v3-large at ~10× smaller" (r/LocalLLaMA launch post) | Trained by Banafo (kroko.ai) on real-world data; per-language community variants exist (EN/DE/ES/FR/IT/HE/NL/PT/SV/TR), ~156 MB fp32 `.data` weights in `Banafo/Kroko-ASR` (packaging is non-obvious — `decode_file.py` + gated companion repo; use csukuangfj's repackage instead). XL-EN-Offline is **gated**, "Kroko Community Model License 2.1", commercial use only below US$1M group revenue — avoid |
| `sherpa-onnx-streaming-zipformer-en-2023-06-21` (LibriSpeech+GigaSpeech, icefall `stateless7_streaming_multi`) | Apache-2.0 | int8 179 MB / fp32 337 MB | **2.47 / 6.13** (320 ms chunk, chunk-wise); 2.33/5.76 at 640 ms | Best published accuracy among EN streaming |
| `sherpa-onnx-streaming-zipformer-en-2023-06-26` (LibriSpeech, icefall `2023-05-17`) | Apache-2.0 (HF tag verified) | **int8 68 MB** / fp32 250 MB | **3.06 / 7.81** (320 ms); 2.81/7.15 at 640 ms | Good size/accuracy balance; docs RTF int8 0.062 |
| `sherpa-onnx-streaming-zipformer-en-20M-2023-02-17` | Apache-2.0 | ~"20M-param" tiny (Cortex-A7 class) | not published (much worse) | The "tinyasr-sized" fallback if download size dominates |
| `sherpa-onnx-streaming-zipformer-small-bilingual-zh-en-2023-02-16` | Apache-2.0 | small | n/a (zh+en) | chunk-size 64/96 subfolders; RTF 0.028–0.038 |

- **"amliboice"**: no such model/org found (searched HF API + web, zero hits) — presumed misremembering. The icefall-trained streaming zipformers above ARE the "icefall-trained" family.
- **CC-BY-SA caveat (weights only)**: attribution + share-alike applies to the weight artifact; redistributing CC-BY-SA *files* inside an MIT app is generally done (with attribution + license text) but it is a gray zone some projects avoid — legal review is a project decision, not covered here. Apache-2.0 icefall models have zero such ambiguity.

## 3. tinyasr provenance (facts only)

- **Weights: YES, published in-repo.** `github.com/dkaraush/tinyasr` `models/` contains git blobs (not LFS): `en-ru-uk.tzf.gz` (33.4 MB), `en-es-it-pt.tzf.gz` (32.2 MB), `uz.tzf.gz` (34.2 MB), `en-fa`, `en-km` (30.1 MB each), `ar` (31.3 MB), `id-ms` (31.3 MB), `fr-de` (32.3 MB), `zh` (37.2 MB), `tr-az`, `hi-mr-ur`, `pl-cs-sk` (~31–32 MB each), plus `tinylid.bin.gz` (3.9 MB language-ID), `tinypar.tpar.gz` (0.7 MB punctuation/caps?), `silero_vad.onnx.gz` (1.9 MB). 12 language packs incl. English inside `en-ru-uk`.
- **LICENSE: GPL-3.0-or-later, explicitly covering the model files.** README: "tinyasr, **including the model files in `models/`**, is licensed under the GNU General Public License v3.0 or later … If you distribute the app with this library or models … release source code of your app." GitHub sidebar confirms GPL-3.0. **This rules tinyasr out for MIT Handy** (both code and weights).
- **Benchmarks (their own README)**: EN in `en-ru-uk` (63 M params): FLEURS 7.62 WER beam-4 / 10.46 greedy-streaming; Common Voice 13.53 / 17.54. Comparable-to-worse vs LibriSpeech-trained icefall EN models on FLEURS, trained for real-world audio (YODAS v3, CC-BY-3.0).
- **Paper/preprint: none found.** Web searches for a Telegram/tinyasr paper return nothing relevant. tinyasr is an engineering artifact (Rust, zero-dep, int4 NEON/i8mm kernels) vendored into Telegram-iOS/Android/tdesktop; author `dkaraush` — affiliation with Telegram inferred from the vendoring (research doc above), not independently confirmed. Flagged.

## 4. Verdict — phase-2 recipe

**Crate**: official `sherpa-onnx = "2.0.3"` (default `static` feature; pin `SHERPA_ONNX_ARCHIVE_DIR` in CI). Drop-in Apache-2.0 alongside MIT.

**Model**: start with Kroko EN streaming repackage (real-world accuracy hypothesis) **and** `en-2023-06-26` int8 as the clean-license control; A/B them against Moonshine on Handy's tagged experiment data (`EXPERIMENTS.md` flow). Long-term: Kroko CC-BY-SA needs a license call; if rejected, icefall `en-2023-06-21` int8 (179 MB) is the accuracy ceiling under Apache-2.0.

**Protocol mapping (tinyasr → sherpa-onnx)**:

| tinyasr mechanism | sherpa-onnx equivalent |
|---|---|
| greedy streaming pass, partial text every 0.32 s | `accept_waveform` on our existing frame cadence → `is_ready/decode` → `get_result()` = **tentative/partial** (text + token timestamps) |
| committed words (black text) | endpoint rule2 tuned to ~0.8–1.2 s trailing silence → `is_endpoint()` true → emit **committed** event with words + times from the last result → `stream.reset()` |
| periodic full-context re-decode of the open sentence | **app-side**: keep the open sentence's f32 samples in a scratch buffer; every ~0.3–0.5 s re-decode that buffer on a second `OnlineStream` (same recognizer is fine — separate stream) and use it to *upgrade* the tentative tail. No engine support needed; it's ~150 lines + a worker thread |
| EOU / end-of-turn head ("…") | not available (rule-based silence only). Acceptable: our UI gates on mic release anyway |
| word start times | `result.start_time + result.timestamps[i]` per token; group tokens → words |
| int4 38 MB packs | no int4; int8 68–179 MB or fp32 70 MB downloads via existing model manager |

**Architecture**: in-process, no new `engine_supervisor` process family. Implement a second engine behind the existing transcription engine abstraction (`managers/transcription.rs` slot + a `SherpaStreamingEngine` next to the transcribe-cpp one); feed it from the existing 16 kHz frame path. **Keep Silero VAD for utterance gating but feed the recognizer continuous audio while recording** — endpoint rules need true trailing silence; pre-VAD-gated audio will starve rule1/2. Wire `app-state` events as today.

**Effort estimate**: crate + streaming loop + partial/committed events with token-timestamps, ~1–2 weeks incl. a settings toggle and model download entry. +1–2 weeks for the re-decode-upgrade loop, cancellation/USB-cycle/sleep-wake interplay, and experiment harness. Feature-freeze caveat: this is a new feature, not a bug fix.

**Risks (ranked)**:

1. **License of chosen weights** — Kroko community = CC-BY-SA (weights-only share-alike; attribution required), XL = gated proprietary. Icefall models = clean Apache-2.0 but LibriSpeech-flavored (accent/domain shift vs real dictation audio).
2. **Binary size**: static link adds onnxruntime + sherpa-onnx — compressed archive 21 MB, expected linked growth tens of MB (unverified exact; measure `tauri build` output). Two engines shipping simultaneously doubles model-download surface.
3. **Crate youth**: official binding is 9 months old, single-maintainer (though it's the sherpa-onnx lead, release cadence monthly, 1M downloads). API churn (0.1.x→2.0 in-year) — pin exact version.
4. **No learned EOU**: silence-rules only; mid-speech pauses >1.2 s commit early (tune rule2; tinyasr's 1.5 s + two-agree heuristic is reproducible app-side on top of committed events).
5. **No Apple Silicon RTF benchmark published** — measure first on M-series; worst case fall back to the 20M model.

**Unverified / open items**: M-series RTF (measure); Kroko streaming-community WER (never published); Kroko CC-BY-SA redistribution posture for an MIT app (needs a license decision); exact linked-size delta of the static archive; tinyasr author's Telegram affiliation (inferred only); whether Kroko's Banafo-repo `.data` files load in stock sherpa-onnx (use csukuangfj repackage instead — verified standard 3-file layout).

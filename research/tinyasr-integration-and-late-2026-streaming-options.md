# tinyasr standalone integration + the late-2026 streaming-ASR landscape + Apple's native route

Researched 2026-12-07. Extends `tinyasr-vs-moonshine-models.md`, `sherpa-onnx-streaming-en-small-chunk-models.md`,
`telegram-live-dictation-mechanism.md`, `apple-telegram-live-captions-cadence-comparison.md`.
New sources this pass: tinyasr repo via GitHub API (`models/` listing, `include/tinyasr.h`, `src/model.rs`,
`src/session.rs`, `src/lib.rs`, issues #2/#13/#14), crates.io API, the sherpa-onnx `asr-models` release asset
list, sherpa-onnx Nemotron + X-ASR docs pages, HF model cards, GNU GPL FAQ, Apple docs JSON.

## TL;DR (answer-first)

- **tinyasr's weights ARE publicly downloadable — no Telegram server needed.** All 17 `.tzf.gz` packs plus
  Silero VAD, the language-ID model and the `tinypar` paragraphing model live in `dkaraush/tinyasr/models/`
  on GitHub main (28.7–37.7 MB per pack). `messages.getTranscriptionModels` only *lists* packs for the client.
  The prior "weights gated behind Telegram" concern is **wrong** — the gate is GPL-3.0, not distribution.
- **tinyasr streams at 320 ms, not 640 ms and not 1.28 s.** Verified from source: the `.tzf` header stores
  `chunk=16`, `left_context=128`, and `Models::chunk_ms()` computes `chunk * 20` → **320 ms**; `session.rs`
  opens with "One streaming pass (320 ms chunks)". Each step consumes 64 feature frames (640 ms = chunk +
  one-chunk lookahead) and emits one 320 ms chunk. Same family as icefall's `chunk-16-left-128`
  (2.56 s left context).
- **The strongest new option is not tinyasr, Parakeet, or Apple — it's NVIDIA Nemotron cache-aware streaming**
  (now exported to sherpa-onnx int8 with **80 / 160 / 560 / 1120 ms** chunks for EN, and a **40-locale 3.5**
  model at **80/160/320/560/1120 ms**). English LS clean/other 2.32/4.84 at 1.12 s chunks, native
  punctuation+casing, same `OnlineRecognizer` transducer trio Handy already uses. Cost: 623 MB int8 encoder,
  RTF 0.16 on 1 x86 thread (docs log) → must be re-measured on M-series.
- **Parakeet TDT v1/v2/v3 is NOT streaming** and there is no ONNX export that streams; upstream said so
  (sherpa-onnx #2918). The community "streaming" wrapper is a 4 s sliding window. Not a candidate.
- **Apple's route is real but a hard macOS 26 floor**, Swift-only (`SpeechAnalyzer` is a Swift `actor`; no
  ObjC/C surface), needs an `AssetInventory` locale download + a Swift shim in the Rust build. No credible
  public latency measurement exists for `DictationTranscriber` on Mac.
- **License verdict:** private fork = fine (GPL only bites on conveying). Public distribution of a statically
  linked build = whole app GPLv3+, MIT is then gone. Upstreaming into MIT Handy = impossible without the
  copyright holder's permission. Only clean interop is a subprocess boundary.

## 1. Comparison table (English, streaming, on-device)

| Option | Engine / runtime | ENGLISH partial cadence achievable | WER (public) | Size | License | Integration effort (Rust/Tauri) |
|---|---|---|---|---|---|---|
| **tinyasr** `en-ru-uk` | own Rust int4 kernels, zero deps; C API staticlib + Rust crate | **320 ms** chunk (0.64 s window/step), re-decode of open sentence every 0.32 s | FLEURS-en 7.62 beam / 10.46 streaming; CV-en 13.53 / 17.54 | 31.9 MiB gz (46 MB loaded) | **GPL-3.0-or-later, models included** | Low-medium technically (crate or `.a` + header), **blocked commercially** |
| **Nemotron ASR Streaming EN 0.6B** | sherpa-onnx int8 (cache-aware FastConformer-RNNT) | **80 / 160 / 560 / 1120 ms** chunk exports | LS 2.32 / 4.84; AMI 11.73; GigaSpeech 9.66; TED-LIUM 3.50; VoxPopuli 7.97 (all @1.12 s) | encoder int8 **623 MB**, decoder 6.9 MB, joiner 1.7 MB | NVIDIA Open Model License (commercial + redistribution OK, custom terms) | **Low** — same API as Kroko (new model entry + `model_type` check) |
| **Nemotron 3.5 ASR Streaming 0.6B** | sherpa-onnx int8 (2026-06-11 exports) | **80 / 160 / 320 / 560 / 1120 ms** | FLEURS-en 7.91 @1.12 s w/ LangID | ~623 MB class | **OpenMDW-1.1** | Low (as above; docs page not yet written — verify CLI) |
| **k2 streaming zipformer en-2023-06-26** (left-128) | sherpa-onnx int8 | **320 ms** (`decode_chunk_len=32`) | 3.06 / 7.79 greedy streaming (LibriSpeech-trained → poor on real mic) | 68 MB int8 encoder | Apache-2.0 | **Lowest** — already the plan of record |
| **k2 en-2023-06-21** | sherpa-onnx int8 | 320 ms | **2.47 / 6.13** (Libri + GigaSpeech) | 179 MB int8 | Apache-2.0 | Lowest |
| **X-ASR zh-en** (streaming) | sherpa-onnx int8 | **160 / 480 / 960 / 1920 ms**, `punct` variants | 160 ms: LS 3.49 / 8.75, GS 10.32; 480 ms: 2.99 / 7.36, GS 9.70 | 134 MB int8 | **Apache-2.0** | Low; zh-en bilingual tokenizer |
| **Kroko EN (current)** | sherpa-onnx | 1280 ms | 3.94 / 9.17 (ESP32 paper, beam 4) | 70 MB fp32 | CC-BY-SA (metadata broken) | already integrated |
| **Apple DictationTranscriber** | macOS 26 Speech framework | undocumented; volatile results "almost as soon as spoken" | not published | 0 (system assets) | Apple SDK terms | **Medium-high**: Swift shim, `#available(macOS 26)`, asset reservations |
| **Parakeet TDT v1/v2/v3** | sherpa-onnx **offline** only; community sliding window | none — 1–4 s re-decode window | LS 1.93 / 3.59 (batch) | 0.6B | CC-BY-4.0 | Not viable for partials |
| **Moonshine v2 Small (Handy final pass)** | transcribe-cpp GGUF | 148 ms response latency (M3), provisional-state rewrites | LS clean 2.61 int8; OASR 7.84 | 123M | MIT | already integrated |
| whisper.cpp + LocalAgreement-2 | — | **3.3 s** measured (whisper_streaming paper) | ~8% OASR | large | MIT | wrong shape |

## 2. Q1 — tinyasr standalone feasibility

### 2.1 Repo state (as of 2026-12-07)
- Created 2026-11-09, `pushed_at` 2026-12-06T20:08Z, 236 stars, 25 forks, 6 open issues, not archived.
- Commits roughly daily; recent: Vietnamese pack (12-06), Korean pack (12-06), Slavic pack + "zapformers with
  slightly different arch support" (12-05), tinypar paragraph model (12-05), "fix bug of streaming words
  hanging after second pass" (12-02), ARM 32-bit kernels (12-02).
- **No releases, no tagged versions, no downloadable binaries.** Consume via `git` dependency or build the
  staticlib yourself. Bus factor 1 (dkaraush).

### 2.2 API shape — both Rust crate and C ABI, no FFI wrapper needed
- Rust crate: `tinyasr = { git = "https://github.com/dkaraush/tinyasr" }` — exactly what
  `FilJed/tiny-dictate` does (`Cargo.toml`, plus a checked-in prebuilt `libtinyasr.rlib`).
  `Models::load(Files{asr, vad})` → `Session::new(&models, &["en"], Options)` → `session.push(&[f32])` → events.
- C API: `cargo build --release --features c-api` → `libtinyasr.a` + `include/tinyasr.h` (API version 8).
  Functions: `tinyasr_load/set_para/set_threads/set_parallel_for/chunk_ms/lang_count/lang`,
  `tinyasr_session_new/push/finish/lang/free`, `tinyasr_file_*`. Events are JSON:
  `{"type":"commit"|"partial"|"replace"|"language"|"eou"}`, words carry `{text,start,end}`.
- Header is explicit about macOS: run on a high-QoS queue, `tinyasr_set_threads(m, sysctlbyname("hw.perflevel0.physicalcpu"))`
  or wire GCD `dispatch_apply_f` as the parallel-for. **Apple Silicon is a first-class target.**
- The model file is validated at load (wrong version/corrupt → NULL + reason), so a bad pack can't crash.

### 2.3 Weights — downloadable, but not regenerable
`models/` currently holds: `en-ru-uk`, `en-es-it-pt`, `en-fa`, `en-km`, `ar`, `id-ms`, `fr-de`, `hi-mr-ur`,
`pl-cs-sk`, `bg-sr-hr-bs-sl-mk`, `tr-az`, `zh`, `ko`, `vi`, `uz` (`.tzf.gz`, 28.7–37.7 MB), plus
`silero_vad.onnx.gz` (1.9 MB), `tinylid.bin.gz` (3.9 MB LID), `tinypar.tpar.gz` (0.7 MB paragraphing).
**No training code, no export script, no icefall recipe** → you cannot fine-tune, re-chunk, or generate a
custom pack. The `.tzf` is a custom int4 container (TZF3–TZF7) only tinyasr reads. (Third party `uz` pack was
co-trained with kotib.ai.)

### 2.4 Languages
No English-only pack: English ships inside `en-ru-uk` (63M params). 30+ languages across 17 packs, with
auto language switching and `Event::Language`. For an English-only product you'd carry ru+uk for nothing
(~32 MB total, fine).

### 2.5 Measured performance on Apple Silicon
- **No absolute RTF published anywhere** (repo, issues, blog posts). The only Apple number is in the header's
  threading note: "**Apple M5 Pro, 4 threads: ~2x on files, ~1.7x streaming**" — a speedup ratio, not a budget.
- Behavioural evidence: Telegram ships it on iPhone; the default `decode_rtf` budget is 0.1 and the re-decode
  pacing is designed to stay under ~1/3 of real time on slow devices. On an M-series Mac the *re-decode* cost
  is the thing to measure, not the streaming pass.
- Actionable: the repo has `sherpa_spike` infra; a tinyasr spike should log per-re-decode wall time and
  `tinyasr_chunk_ms()` on the target Mac before committing.

### 2.6 License, exactly
- `LICENSE` = GPLv3 text (35,149 B); README: "tinyasr, **including the model files in `models/`**, is licensed
  under the GNU General Public License v3.0 or later."
- **No dual license.** Asked directly (issue #14, closed): *"No. You are free to use them in commercial use,
  just release the source code of your app."*
- Handy's fork is **MIT** (`LICENSE`, "Copyright (c) 2025 CJ Pais"), `minimumSystemVersion: 13.4`.
  See §5 for what that means per distribution scenario.

## 3. Q2 — other open-source streaming ASR that beats 1.28 s granularity

### 3.1 (a) k2-fsa / pkufool small-chunk exports — still valid, still 320 ms
Unchanged from `sherpa-onnx-streaming-en-small-chunk-models.md`: every k2 streaming EN zipformer ships
`decode_chunk_len=32` → 320 ms. WERs 2.47–3.94 clean. **Caveat on the brief's "chunk-16-left-128 ≈ 640 ms":**
the 640 ms figure comes from counting the 64 feature frames consumed per step (chunk + 1-chunk lookahead);
the *emitted* shift is 320 ms (16 frames × 20 ms), which is what `tinyasr`'s `chunk_ms()` also reports.

### 3.2 (b) Parakeet TDT — no streaming export exists
- sherpa-onnx ships Parakeet TDT 0.6b v2/v3 as **offline** models only
  (`sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8`, `...-v2-fp16`).
- Maintainer/community answer on #2918 (Dec 2025): a real streaming Parakeet "would require significant
  changes to its architecture and ONNX export, which isn't covered by current export guides".
- Community workaround `dhyuk54/parakeet-streaming-onnx` (MIT, Apr 2026, 2 stars, Python): sliding window
  `chunk_secs=2.0 + right_context_secs=2.0` → **4 s default latency, configurable to ~1 s, "slow"**; the
  reporter of #2918 confirms pseudo-streaming is "slower along with the increasing of the buffer length".
- **The actual NVIDIA streaming answer is Nemotron** (cache-aware FastConformer-RNNT, below), not Parakeet.

### 3.3 (c) What's new in late 2026 — this is the real finding
**Nemotron ASR Streaming EN 0.6B** — `nvidia/nemotron-speech-streaming-en-0.6b`
- Cache-aware FastConformer-RNNT, 600M params, English, **native punctuation + capitalization**, ASRSet
  ~250 kHz hours, runtime-selectable chunk size: **80 / 160 / 560 / 1120 ms** (no retraining).
- sherpa-onnx int8 exports `2026-04-25`: `sherpa-onnx-nemotron-speech-streaming-en-0.6b-{80,160,560,1120}ms-int8-2026-04-25.tar.bz2`
  (plus the Jan-14 single export). Files for 560 ms: encoder.int8 **623 MB**, decoder.int8 6.9 MB,
  joiner.int8 1.7 MB, tokens 8.7 KB.
- WER @1.12 s chunks (HF card): LS clean **2.32**, other **4.84**, AMI 11.73, Earnings22 12.52, GigaSpeech 9.66,
  TED-LIUM 3.50, VoxPopuli 7.97, SPGI 2.97. Accuracy improves with chunk size (Apple-style tradeoff, published
  as a curve in the card).
- Docs decode log: 6.6 s audio, **1 thread, RTF 0.16** on a Mac. 4 threads should land ≲0.06 → real-time.
- License: **NVIDIA Open Model License** (commercial use and redistribution permitted under its terms; not
  Apache/MIT — read the terms before bundling).

**Nemotron 3.5 ASR Streaming 0.6B** — `nvidia/nemotron-3.5-asr-streaming-0.6b` (released 2026-06-04)
- 40 language-locales, language-ID prompt conditioning **or** auto-detect, punct+caps, chunks
  **80 / 160 / 320 / 560 / 1120 ms**.
- sherpa-onnx int8 exports `2026-06-11`, five chunk variants (incl. **320 ms**).
- FLEURS-en 7.91 @1.12 s (LangID mode); other locales 4.1–9.0.
- License: **OpenMDW-1.1** (Open Model Development Alliance; permissive, redistribution + commercial).
- Red flag: **no sherpa-onnx docs page yet** — the assets exist in the `asr-models` release but the docs only
  document the EN 0.6B. Verify the CLI/`model_type` against the release README before wiring it.

**X-ASR zh-en** — `Gilgamesh-J/X-ASR` (Apache-2.0, 238★, icefall/k2 + sherpa-onnx, SJTU/Fudan/HUST)
- Streaming zipformer transducer, **160 / 480 / 960 / 1920 ms** chunks, `punct` and `no-punct`, int8 134 MB.
- WER streaming (greedy): 160 ms LS 3.49 / 8.75, GigaSpeech 10.32; 480 ms 2.99 / 7.36, GS 9.70;
  960 ms 2.87 / 6.77; 1920 ms 2.75 / 6.33. Docs RTF 0.036 (1 thread, 10 s clip).
- Bilingual zh-en with free code-switching; English is first-class but the tokenizer is shared.
- **Shipping macOS dictation app "Vibe XASR" (macOS 15+, signed/notarized)** → integration on Mac is proven,
  and it's a direct Handy analogue (hotkey, live streaming typing, personal dictionary).

**Still nothing new for small English streaming zipformer:** the sherpa-onnx online-transducer docs page's
English entries remain 2023-06-26 / 2023-06-21 / 2023-02-21 / 20M / bilingual; 2025–2026 additions are
Bengali `bn-vosk-2026-02-09`, Chinese `zh-*` (incl. xlarge) and Kroko on HF. Nemotron + X-ASR are the new
latency story.

### 3.4 (d) Whisper / Moonshine streaming — cadence reality (accuracy secondary)
- **whisper_streaming (LocalAgreement-2)**: measured **3.3 s latency** on unsegmented long-form speech
  (Macháček et al., arXiv 2307.14743). Latency scales with the decode interval, so a 320 ms cadence is not
  reachable without shattering accuracy.
- **Moonshine v2 Small**: 148 ms *response latency* on M3 (paper Table 2) but "streaming" = provisional encoder
  states that get overwritten — the displayed text rewrites, which is the UX gap Handy already has. Keep it as
  the final/accuracy pass; it is not a cadence fix.

## 4. Q3 — sherpa-onnx Rust crate

- **2.0.3 is still current** as of 2026-12-07 (crates.io API: `max_version` = `newest_version` = `2.0.3`,
  published 2026-11-22, Apache-2.0, 35 versions, ~1.04M downloads, ~684k recent). No 2.0.4+ yet.
- The fork pins `sherpa-onnx = { version = "=2.0.3" }` (`src-tauri/Cargo.toml`) with the static prebuilt — fine.
- All candidates above are transducer trios (`encoder/decoder/joiner.onnx` + `tokens.txt`) consumed by the same
  `OnlineRecognizer` path as Kroko. Two things to verify per model: (i) `model_type` auto-detection for the
  NeMo exports (`nemo_transducer` vs `zipformer2`), (ii) feature config — Parakeet-family models are 128-bin
  mel; the docs example passes no `feature_dim`, so confirm the export embeds its own frontend (or pass
  `--feature-dim=128` equivalent in the Rust `FeatureExtractorConfig`).
- No version bumps or API breaks are needed for Nemotron/X-ASR: same crate, new model entry.

## 5. License nuance (one paragraph, per distribution scenario)

(a) **Private fork, never distributed** — GPLv3 imposes nothing: the FSF is explicit that "The GPL does not
require you to release your modified version, or any part of it. You are free to make modifications and use
them privately" (gnu.org/licenses/gpl-faq.html#GPLRequireSourcePostedPublic); GPLv3 §2 only regulates
*conveying*. Internal company use is included. So a private Handy fork can statically link tinyasr + bundle the
`.tzf` weights with zero obligations. (b) **Publicly distributed fork** (GitHub releases, DMG, App Store) —
"Linking a GPL covered work statically or dynamically with other modules is making a combined work based on
the GPL covered work. Thus, the terms and conditions of the GNU General Public License cover the whole
combination" (#GPLStaticVsDynamic), and "You cannot incorporate GPL-covered software in a proprietary system"
(#GPLInProprietarySystem). The whole app must then be conveyed under GPLv3+ (MIT notices preserved, but the
combined work is GPL), with complete corresponding source including the model files' source, and no extra
restrictions on the models. Static vs dynamic makes no difference. (c) **Upstreaming to MIT Handy** — not
possible without the copyright holder's permission: a GPL-only dependency would force the MIT project to GPL
on distribution, so a PR adding it can only land behind a non-default feature/optional subprocess. The two
clean escapes are (i) keep tinyasr out of the shipped binary entirely (protocol reference only), or
(ii) run it as a **separate process communicating over pipes/sockets** — the FSF's own arms-length/aggregate
criterion (#MereAggregation: "pipes, sockets and command-line arguments are communication mechanisms normally
used between two separate programs"). Neither escape changes that *distributing the `.tzf` weights* is
conveying GPL'd material, so a bundled-download flow still incurs GPL obligations on the weights themselves.

## 6. Addendum A1 — Apple native route, made actionable

- **Availability (macOS specifically):** Apple's docs metadata for `SpeechAnalyzer` (a Swift **`actor`**),
  `SpeechTranscriber` and `DictationTranscriber` all carry `introducedAt: 26.0` for **macOS**, iOS, iPadOS,
  Mac Catalyst, tvOS. **No back-deployment**: the metadata shows no `backDeployed` annotation, and the design
  is Swift-native — `SpeechAnalyzer` is an actor, the modules are Swift classes. There is **no Objective-C or
  C surface** (cuttledoc ADR-0007 states this explicitly and treats supporting older macOS as a permanent
  dual-path tax). Consequences for Handy: `minimumSystemVersion: 13.4` means an `#available(macOS 26, *)`
  branch + fallback engine, i.e. a two-engine product until the floor moves.
- **Assets:** you do not ship models. `AssetInventory.reserve(locale:)` (bounded by
  `maximumReservedLocales`), then `AssetInventory.assetInstallationRequest(supporting:).downloadAndInstall()`;
  assets persist across launches and are shared between apps, and the system may unsubscribe unused ones.
  Requires a stable bundle identity + a download/progress UI. `DictationTranscriber` "uses the same speech-to-text
  machine learning models as system dictation … does not support languages or locales that [system dictation]
  only supports via network access" — so it is on-device-only by construction.
- **Permissions:** the new framework has **no speech-recognition authorization surface** — no
  `NSSpeechRecognitionUsageDescription`, no `requestAuthorization` (contrast `SFSpeechRecognizer`, which keeps
  both). A live-mic transcribing app needs only microphone permission (`NSMicrophoneUsageDescription`); nothing
  further for audio the app already has. Telegram's "no permission prompt for dictation" claim is consistent
  with this. Flag: some adoption write-ups (and Apple's own sample) also request speech-recognition
  authorization — conflicting secondary sources; the authoritative signal is that no authorization API exists
  in the new symbols.
- **Latency on Mac: no credible public measurement.** Apple says volatile results arrive "almost as soon as
  they're spoken" (WWDC25 session 277); MacRumors' 2025 beta report says faster than Whisper; the only number
  in the public record is one dev-forum anecdote (~2.1 s end-of-audio → finalized, short clip, includes
  startup). Ignore the tamiz.pro "0.8–1.2 s / 96–98% WER" table — it is internally contradictory slop.
- **Usable from Rust/Tauri?** Yes, but only through a Swift shim: compile a small Swift static library/
  framework exposing a C ABI (swift-rs, or hand-written `@_cdecl` wrappers) that owns the
  `SpeechAnalyzer`+`DictationTranscriber` actor, bridges `AsyncSequence` results into callbacks, and handles
  asset download. Effort class: **medium-high** — a new toolchain in CI, new availability gates, new packaging
  concerns (the ADR's spike list: asset identity, reservation, code-signing for unbundled consumers), roughly
  the same order as adding a full new engine. Precedent: Telegram uses it only as a *stand-in* while a tinyasr
  pack downloads.

## 7. Addendum A2 — perception calibration (what bar the user is comparing against)

- **The reference is a ~0.3 s visual cadence with ~1.5 s word-finalization**, not sub-100 ms. Sources: tinyasr
  `session.rs` constants — `REFRESH = 5120` samples = **0.32 s** minimum re-decode interval, `PAUSE = 8` frames
  = 0.32 s pause threshold, `SURE = 1.5` s of audio required after a sentence end before freezing, `CTX = 4 s`
  left context, `CAP = 20 s`; plus the 320 ms streaming chunk (§2). Words stay "dimmed" for ~1.5 s by design.
- **No published tinyasr RTF or latency benchmark on Apple Silicon** — not in the repo, issues, or any blog
  post found. Only the M5 Pro threading ratio. Telegram reviewers describe "words appear as you speak"
  (news coverage of 13.3: hamidun, mykreatool) with no measured latency, and no complaint thread surfaced.
- **Market context (directional only):** Mac dictation vendors advertise median latency of ~70–90 ms
  (sayburst's page puts Parakeet v3 at 82 ms, Parakeet Ultra 69 ms, Whisper Turbo q5 at 320 ms) — vendor
  marketing, treat as a floor-of-the-market signal, not a peer-reviewed number.
- Handy's own measured behaviour (first word at 400 ms of speech, max display gap 600 ms, ~600 ms correction
  latency on committed words) is **already in the same class as tinyasr's 0.32 s policy**. The perceived gap
  is therefore most likely (i) Kroko's 1.28 s token burstiness underneath, and (ii) missing word-level commit/
  dim semantics — both fixable without changing engines.

## 8. Ranking — best fit for replacing/augmenting Kroko streaming

1. **Nemotron EN 0.6B @160 ms (or Nemotron 3.5 @320 ms if multilingual matters)** — the only option that
   gives sub-320 ms cadence *and* better WER than Kroko (LS 2.32/4.84 vs 3.94/9.17) *and* native punctuation
   *and* a commercial-friendly licence *and* the same `OnlineRecognizer` code path. Cost is 623 MB of download
   and 4× the per-chunk CPU; measure RTF on the target Mac first (x86 docs log says 0.16 @1 thread).
2. **k2 en-2023-06-26 int8 (320 ms, 68 MB, Apache-2.0)** — the zero-risk, 4× cadence improvement that needs
   only a model-catalog entry; accept LibriSpeech-only robustness, or use -06-21 (2.47/6.13) at 179 MB.
3. **tinyasr** — best end-to-end *protocol* (320 ms chunk + 0.32 s open-sentence re-decode + 1.5 s
   finalization + word end times + EOU head + punctuation + paragraphing, 32 MB, Apple-Silicon-tuned threading)
   and the only one that removes Handy's 300 ms full-window re-decode hack entirely. **But GPL-3.0 with no dual
   licence and no training recipe** → private fork only, or subprocess with IPC.
4. **X-ASR 480 ms (Apache-2.0, 134 MB, punct)** — good if zh-en code-switching is on the roadmap; English WER
   at 480 ms is 2.99/7.36, better than k2-06-26.
5. **Apple DictationTranscriber** — zero model download and free accuracy, but macOS 26 floor, Swift shim,
   unpublished latency, and no control over cadence. Best as an optional "system engine" tier or fallback.
6. **Parakeet / whisper / Moonshine streaming** — do not solve cadence. Keep Moonshine for the final pass.

## 9. Red flags

- **tinyasr weights are GPL-3.0** and the author refuses dual licensing; distributing them conveys GPL
  obligations. Also: no training/export pipeline published → no fine-tuning, no smaller chunk, no custom vocab.
- **tinyasr has no releases and one maintainer**; API version 8 already changed model-container versions
  (TZF3→TZF7) within a month. Pin a commit SHA.
- **Nemotron encoder is 623 MB int8** (3.5× the current Kroko bundle) and the licence is custom
  (NVIDIA Open Model License / OpenMDW-1.1), not Apache-2.0 — read the redistribution terms.
- **Nemotron 3.5 has no sherpa-onnx docs page yet** even though the release assets exist; verify `model_type`
  and feature config (Parakeet-family models are 128-bin mel) before wiring.
- **X-ASR WERs are author-reported** and there is no technical report yet ("coming soon"); bilingual tokenizer
  may hurt English-only formatting.
- **Apple path requires macOS 26** with no back-deployment; `minimumSystemVersion` is 13.4 today.
- **No Apple latency benchmark that survives scrutiny** exists for `DictationTranscriber` on Mac.

## 10. Not verified / follow-ups

- Absolute tinyasr RTF on this Mac (needs the local spike; log per-re-decode wall time + `chunk_ms()`).
- Whether tinyasr's `en-ru-uk` English-only cost (running 3 languages in the full pass when no LID gate) can be
  avoided — `tinylid.bin` exists but the gating path wasn't traced.
- Nemotron `model_type` / feature-dim wiring in sherpa-onnx Rust `OnlineRecognizer` (docs example omits both).
- Nemotron 3.5 chunk-320 English WER at LS (card only publishes FLEURS + a per-language figure).
- Whether Apple's `DictationTranscriber` accepts arbitrary `AVAudioEngine` buffers on macOS (iOS examples use
  a capture-device provider; docs list `analyzeSequence(from:)` for files/devices).

## Links

- https://github.com/dkaraush/tinyasr — README (WER table, licence), `models/` (17 `.tzf.gz` + VAD + LID + tinypar)
- https://github.com/dkaraush/tinyasr/blob/main/include/tinyasr.h — C API v8, macOS/GCD threading guidance, "Apple M5 Pro, 4 threads: ~2x files / ~1.7x streaming"
- https://github.com/dkaraush/tinyasr/blob/main/src/model.rs — "streaming: 32-frame chunks at 50 Hz (64 feature frames, 640 ms) with 128 frames of left context"
- https://github.com/dkaraush/tinyasr/blob/main/src/session.rs — "One streaming pass (320 ms chunks)", `REFRESH`=0.32 s, `SURE`=1.5 s, `CAP`=20 s, `CTX`=4 s
- https://github.com/dkaraush/tinyasr/blob/main/src/lib.rs — `chunk_ms() = chunk * 20`
- https://github.com/dkaraush/tinyasr/issues/14 — dual licence refused ("just release the source code of your app")
- https://github.com/dkaraush/tinyasr/issues/13 — desktop app `FilJed/tiny-dictate`
- https://github.com/FilJed/tiny-dictate — Rust desktop dictation on tinyasr (crate dep, bundled `.tzf`)
- https://crates.io/api/v1/crates/sherpa-onnx — 2.0.3 newest (2026-11-22)
- https://k2-fsa.github.io/sherpa/onnx/nemo/nemotron-streaming.html — Nemotron chunks + 623 MB encoder + RTF 0.16
- https://huggingface.co/nvidia/nemotron-speech-streaming-en-0.6b — WER table @1.12 s, NVIDIA Open Model License, chunk sizes
- https://huggingface.co/nvidia/nemotron-3.5-asr-streaming-0.6b — 40 locales, 80/160/320/560/1120 ms, OpenMDW-1.1, FLEURS WER
- https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models — `nemotron-*-2026-04-25`/`-2026-06-11`, `x-asr-{160,480,960,1920}ms-*-2026-06-05`
- https://k2-fsa.github.io/sherpa/onnx/x-asr/index.html — X-ASR streaming table, 134 MB int8, RTF 0.036
- https://github.com/Gilgamesh-J/X-ASR — Apache-2.0, WER rows, "Vibe XASR" macOS dictation app
- https://github.com/k2-fsa/sherpa-onnx/issues/2918 — Parakeet v3 cannot stream; pseudo-streaming is slow
- https://github.com/dhyuk54/parakeet-streaming-onnx — 4 s sliding-window wrapper (MIT, Apr 2026)
- https://arxiv.org/abs/2307.14743 — whisper_streaming LocalAgreement-2, 3.3 s latency
- https://developer.apple.com/tutorials/data/documentation/speech/speechanalyzer.json — `introducedAt 26.0` macOS, `actor`, no backDeployed
- https://developer.apple.com/tutorials/data/documentation/speech/dictationtranscriber.json — "same models as system dictation", on-device locales only
- https://developer.apple.com/tutorials/data/documentation/speech/assetinventory.json — locale reservation + `downloadAndInstall`
- https://blakecrosley.com/blog/speech-framework-vs-sfspeechrecognizer — SpeechAnalyzer needs mic permission only; SFSpeechRecognizer keeps its own authorization
- https://github.com/sebastian-software/cuttledoc/blob/main/docs/adr/0007-apple-silicon-macos-26-baseline.md — Swift-only, no ObjC/C interface, macOS 26 baseline; Swift shim required
- https://www.gnu.org/licenses/gpl-faq.html#GPLStaticVsDynamic · #GPLRequireSourcePostedPublic · #GPLInProprietarySystem · #MereAggregation

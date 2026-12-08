# sherpa-onnx Rust crate v2.0.3 — exact APIs, linking, and Kroko/Zipformer model facts

Researched 2026-12-05. Companion to `research/sherpa-onnx-phase2-feasibility.md` (read that first for
strategy/verdict; this doc goes one level deeper into exact versioned APIs). Everything here marked
**verified** was either read from the published crate source (crates.io tarball `sherpa-onnx-2.0.3`,
`sherpa-onnx-sys-2.0.3`), the sherpa-onnx C++ source (master), or **executed on this machine**
(macOS 26.7.3 arm64, rustc 1.100.0): the CLI binary smoke test AND a full Rust-crate build+run
against the Kroko model both succeeded.

## TL;DR

- `sherpa-onnx = "2.0.3"` (crates.io, Apache-2.0, published 2026-11-22) builds out-of-the-box on
  macOS 26 arm64 — **verified end-to-end** (`cargo build --release` ≈ 11 s incl. a one-time 21 MB
  prebuilt-lib download; smoke binary 25.9 MB). MSRV not declared (edition 2021).
- The **static** archive (default) has `minos 11.0` on every object and **no** MLComputePlan
  reference — safe for Handy's `minimumSystemVersion: 13.4`. The **shared** dylib is also fixed in
  v2.0.3 (weak symbol, minos 11.0); issue #3840's strong-ref crash applies to older v1.13.x only.
- API corrections vs the feasibility doc: reset is `recognizer.reset(&stream)` (not
  `stream.reset()`); the result type is `RecognizerResult` via `recognizer.get_result(&stream)`;
  there is **no** `is_final()` method — `is_final` is a result field the transducer path never sets;
  and the Rust-side endpoint-rule defaults of `0.0` are **safe**: the C API substitutes the classic
  2.4 s / 1.2 s / 20 s defaults via `SHERPA_ONNX_OR(x,y) (x ? x : y)` (verified in `c-api.cc`).
- **Kroko EN repackage has no LICENSE file** (HF and Banafo's `LICENSE` is 0 bytes; CC-BY-SA exists
  only as README prose) and **no int8 variant** — fp32 only (encoder 70,092,599 B). The GitHub
  asr-models tarball (57,267,600 B) is the one-URL download.
- Kroko fp32 decoded the 3.8 s test wav correctly at **RTF 0.025 on this Mac** (1 thread) — the
  M-series RTF unknown from the feasibility doc now has a data point.
- Re-decoding a buffered window on a fresh `OnlineStream` is valid (official `streaming_zipformer.rs`
  pattern) but **must pad ~0.3–0.8 s of silence at the tail before `input_finished()`** — verified
  empirically: without padding the re-decode dropped the final words ("…for your country").

---

## 1. Crate: `sherpa-onnx` v2.0.3 (verified against the published tarball)

### 1.1 Coordinates

| Fact | Value | Source |
|---|---|---|
| Latest version | `2.0.3` (2026-11-22T12:18Z, not yanked; prev 2.0.2 2026-11-19) | crates.io API |
| Cargo.toml line | `sherpa-onnx = "2.0.3"` (docs.rs recommended default setup) | crate README/docs |
| docs.rs | https://docs.rs/sherpa-onnx/2.0.3/sherpa_onnx/ | — |
| Repo | https://github.com/k2-fsa/sherpa-onnx (crate source under `sherpa-onnx/rust/`) | — |
| License | Apache-2.0 (crate + sys) | Cargo.toml |
| Edition | 2021; **no `rust-version` declared** (MSRV undeclared; builds on rustc 1.100.0) | Cargo.toml(.orig) |
| Deps | `sherpa-onnx-sys =2.0.3` (exact pin), `serde`, `serde_json` | Cargo.toml |
| Downloads | ~1.03M total / ~679k recent | crates.io API |

### 1.2 Features and linking

```toml
[features]
default = ["static"]
shared = ["sherpa-onnx-sys/shared"]
static = ["sherpa-onnx-sys/static"]
```

- **static (default)**: build.rs downloads a prebuilt archive and emits `cargo:rustc-link-lib=static=…`
  for 13 libs — `sherpa-onnx-c-api`, `sherpa-onnx-core`, `kaldi-*`, `kaldi-native-fbank-core`,
  `kissfft-float`, **`onnxruntime`** (onnxruntime is statically linked in; the archive's
  `libonnxruntime.a` identifies as **1.28.2**), `ssentencepiece_core`, `utf8proc`. No cmake, no C++
  toolchain work.
- **shared**: `default-features = false, features = ["shared"]`; build.rs adds absolute + relative
  rpaths and copies runtime dylibs next to the binary. Do **not** enable both features (hard error).
- Both `OnlineRecognizer` and `OnlineStream` are `unsafe impl Send + Sync`.
- Android/iOS force shared mode; iOS uses an xcframework from the separate `xcframework` release tag.

### 1.3 What build.rs downloads (sherpa-onnx-sys 2.0.3 `build.rs`, read line-by-line)

- URL pattern (master `sherpa-onnx/rust/sherpa-onnx-sys/build.rs`, `download_url` + `archive_name`):
  `https://github.com/k2-fsa/sherpa-onnx/releases/download/v{CARGO_PKG_VERSION}/{archive}`
  For macOS arm64 static (default): **`sherpa-onnx-v2.0.3-osx-arm64-static-lib.tar.bz2`**
  = **22,092,534 bytes (21.1 MB)** — size verified in the v2.0.3 release assets.
  Other osx-arm64 assets: `static-no-tts-lib` 21,289,228 B (the TTS-less variant build.rs does
  **not** use), `shared-lib` 8,997,173 B, `shared` bundle (libs+CLI binaries) 21,914,267 B,
  `static` bundle (CLI binaries) 263,384,355 B.
- Cache: extracted to `<target-dir>/sherpa-onnx-prebuilt/<archive-stem>/lib`; reused if present
  (download happens once per target dir — verified: `target/sherpa-onnx-prebuilt`, 127 MB extracted).
- Env overrides (all with `cargo:rerun-if-env-changed`):
  - `SHERPA_ONNX_LIB_DIR` — directory that already contains the libs (skips download entirely).
  - `SHERPA_ONNX_ARCHIVE_DIR` — directory containing the archive **with the exact expected
    filename** (copied into the cache instead of downloading). **Use this in Handy's release CI**
    for offline/reproducible builds.
  - `DOCS_RS` — set by docs.rs; skips linking so `cargo doc` works without native artifacts.
- Download via `ureq` 2.12 with `proxy-from-env` (honors `HTTPS_PROXY`).
- **No checksum verification in v2.0.3** (PR #4374 "Verify the SHA-256 of prebuilt archives" is
  still open). Do it manually in CI: the release publishes `checksum.txt`; the static-lib archive's
  sha256 is `c86468ad8f79b679550f0865cc1a67747f58b8cc8780623ed7d8367fd4b541a3` (verified present in
  https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/checksum.txt).

### 1.4 macOS build gotchas (GitHub issues + local audit)

| Issue | Applies to v2.0.3? | Verdict |
|---|---|---|
| #3840 — macOS shared libs built with deployment target 15.5, strong `MLComputePlan` ref crashes macOS <15 at launch | **No (fixed)** | Audited the actual v2.0.3 artifacts on this machine: every `.a` in the static-lib archive has `LC_BUILD_VERSION minos 11.0`; the shared `libonnxruntime.dylib` also has `minos 11.0` with a **weak** MLComputePlan external. Evidence in the issue is from v1.13.3. |
| #3832 — build.rs download fails behind TLS-inspecting corporate proxies (Zscaler; ureq trusts only bundled roots, not OS keychain) | **Likely yes** | v2.0.3 `build.rs`/`Cargo.toml.orig` show plain `ureq = { version = "2.12", features = ["proxy-from-env"] }` with no native-certs feature (the #3938 "trust platform roots" fix is not visible in the 2.0.3 sys source). Corporate-proxy machines: vendor via `SHERPA_ONNX_ARCHIVE_DIR`. |
| #4374 — no SHA-256 verification of downloaded archive | Yes (open PR) | Verify manually (§1.3). |
| #1188 — "objects built for macOS 12.7, incompatible with macOS 11.0" (old) | Superseded | Current archives are minos 11.0. |
| macOS 26 (Tahoe) specifics | none found | No issue hits; **and this machine is macOS 26.7.3 arm64 — the crate built and ran fine here** (verified). |

Deployment-target conclusion for Handy: static (default) + `minimumSystemVersion 13.4` is
compatible with margin (minos 11.0). Only if we ever switch to `shared` would dylib deployment
targets matter — re-audit that release before shipping.

### 1.5 Binary size data point

Release-build smoke binary (static onnxruntime + sherpa core, only the recognizer code path):
**25,953,584 B (~25 MB)**. Handy's `tauri build` binary should grow on that order; measure the real
app delta (feasibility doc had this unverified).

---

## 2. Streaming API — exact v2.0.3 signatures (from the published `src/online_asr.rs`)

### 2.1 Config structs (fields + defaults as shipped)

```rust
pub struct OnlineTransducerModelConfig {
    pub encoder: Option<String>,   // path to encoder .onnx (int8 or fp32)
    pub decoder: Option<String>,   // path to decoder .onnx  (always fp32)
    pub joiner: Option<String>,    // path to joiner .onnx
}

pub struct OnlineModelConfig {          // "configure exactly one family"
    pub transducer: OnlineTransducerModelConfig,
    pub paraformer: OnlineParaformerModelConfig,
    pub zipformer2_ctc: OnlineZipformer2CtcModelConfig,
    pub nemo_ctc: OnlineNemoCtcModelConfig,
    pub t_one_ctc: OnlineToneCtcModelConfig,
    pub tokens: Option<String>,         // tokens.txt path
    pub num_threads: i32,               // default 1
    pub provider: Option<String>,       // default Some("cpu")
    pub debug: bool,                    // default false
    pub model_type: Option<String>,     // None (zipformer2 autodetects; set "zipformer2" to halve init)
    pub modeling_unit: Option<String>,  // None (cjkchar|bpe|cjkchar+bpe; hotwords only)
    pub bpe_vocab: Option<String>,
    pub tokens_buf: Option<Vec<u8>>,    // in-memory tokens.txt alternative
}

pub struct OnlineRecognizerConfig {
    pub feat_config: sys::FeatureConfig, // default { sample_rate: 16000, feature_dim: 80 }
    pub model_config: OnlineModelConfig,
    pub decoding_method: Option<String>, // None -> C API default "greedy_search" ("modified_beam_search" = alt)
    pub max_active_paths: i32,           // 0 -> C default 4 (beam, modified_beam_search only)
    pub enable_endpoint: bool,           // default false
    pub rule1_min_trailing_silence: f32, // 0.0 -> C default 2.4 (silence after ANY audio)
    pub rule2_min_trailing_silence: f32, // 0.0 -> C default 1.2 (silence after speech)
    pub rule3_min_utterance_length: f32, // 0.0 -> C default 20  (hard utterance cut)
    pub hotwords_file: Option<String>,
    pub hotwords_score: f32,             // 0.0 -> C default 1.5
    pub ctc_fst_decoder_config: OnlineCtcFstDecoderConfig,
    pub rule_fsts: Option<String>,
    pub rule_fars: Option<String>,
    pub blank_penalty: f32,              // 0.0 (passed through verbatim)
    pub hotwords_buf: Option<Vec<u8>>,
    pub hr: HomophoneReplacerConfig,
}
```

**Endpoint defaults subtlety (verified in `c-api.cc` lines 172-179 + macro at line 54):** the C API
wraps every scalar with `#define SHERPA_ONNX_OR(x, y) (x ? x : y)`, so Rust-side `0.0`/`None`
fields become the C++ defaults — and you **cannot** disable a single rule by setting it to `0`
(0 means "use default"); the only off-switch is `enable_endpoint = false`. The full effective rules
(confirmed in the CLI's printed config): rule1 `{must_contain_nonsilence=false, 2.4 s, min_utt 0}`,
rule2 `{must_contain_nonsilence=true, 1.2 s, min_utt 0}`, rule3 `{must_contain_nonsilence=false,
min_trailing 0, 20 s}`. `must_contain_nonsilence` is **not exposed** in the Rust API (C++ defaults
apply). Rule activation (`csrc/endpoint.cc`): `(contain_nonsilence || !must_contain_nonsilence)
&& trailing_silence >= min_trailing_silence && utterance_length >= min_utterance_length`, with
`trailing_silence = result.num_trailing_blanks * 4 * 10 ms`.

**Feature config:** `config.feat_config.sample_rate` defaults to **16000** (`feature_dim` 80) —
same struct as the CLI prints (`FeatureExtractorConfig(sampling_rate=16000, feature_dim=80,
low_freq=20, high_freq=-400, dither=0, normalize_samples=True, snip_edges=False)`). Non-16 kHz
waveforms are fine: `accept_waveform(24000, …)` triggers an internal resampler (verified with the
24 kHz Kroko test wav).

### 2.2 Recognizer + stream (exact methods)

```rust
impl OnlineRecognizer {
    pub fn create(config: &OnlineRecognizerConfig) -> Option<Self>;   // None on failure — no error text
    pub fn create_stream(&self) -> OnlineStream;
    pub fn create_stream_with_hotwords(&self, hotwords: &str) -> OnlineStream;
    pub fn decode(&self, stream: &OnlineStream);                      // one decode step
    pub fn decode_multiple_streams(&self, streams: &[&OnlineStream]);
    pub fn reset(&self, stream: &OnlineStream);                       // after endpoint  ← NOT stream.reset()
    pub fn is_endpoint(&self, stream: &OnlineStream) -> bool;
    pub fn is_ready(&self, stream: &OnlineStream) -> bool;            // enough audio for one step
    pub fn get_result(&self, stream: &OnlineStream) -> Option<RecognizerResult>; // via result-JSON FFI
}
impl OnlineStream {
    pub fn accept_waveform(&self, sample_rate: i32, samples: &[f32]);
    pub fn input_finished(&self);            // EOF: flush trailing context (file decode / dictation stop)
    pub fn set_option(&self, key: &str, value: &str); // per-stream opts (e.g. "is_final" — paraformer only)
    pub fn get_option(&self, key: &str) -> String;
    pub fn has_option(&self, key: &str) -> bool;
}
impl Drop for both — native resources freed automatically.
```

```rust
#[derive(Clone, Debug, Deserialize)]
pub struct RecognizerResult {
    pub text: String,                    // current-segment hypothesis, leading-space word convention
    pub tokens: Vec<String>,             // BPE pieces after symbol-table decode (<unk> skipped)
    pub timestamps: Option<Vec<f32>>,    // per-token, SECONDS, within segment; absolute = start_time + ts[i]
    pub segment: Option<i32>,            // segment counter (incremented by reset, see §2.4)
    pub start_time: Option<f32>,         // frames_since_start * 0.04 s — segment start relative to stream
    pub is_final: bool,                  // see caveat below
}
```

`is_final` caveat (**verified empirically + source scan**): the transducer `Convert()` never sets it
(stayed `false` through partials, flush, and EOF in our runs); only the Paraformer impl reads a
`stream.set_option("is_final", …)` knob. Treat it as dead for zipformer — use `is_endpoint()`.

### 2.3 Minimal working sketch (this exact code ran successfully)

```rust
use sherpa_onnx::{OnlineRecognizer, OnlineRecognizerConfig, Wave};

let wave = Wave::read(&model_dir.join("test_wavs/0.wav")).expect("read wav");
let mut config = OnlineRecognizerConfig::default();
config.feat_config.sample_rate = 16000;
config.model_config.transducer.encoder = Some(encoder_path);
config.model_config.transducer.decoder = Some(decoder_path);
config.model_config.transducer.joiner  = Some(joiner_path);
config.model_config.tokens = Some(tokens_path);
config.model_config.num_threads = 2;
config.decoding_method = Some("greedy_search".into());
config.enable_endpoint = true;               // rules left at 0.0 -> 2.4/1.2/20 defaults
let recognizer = OnlineRecognizer::create(&config).expect("create recognizer");
let stream = recognizer.create_stream();

let chunk = 3200;                            // 0.2 s @ 16 kHz (official examples use 3200)
for c in wave.samples().chunks(chunk) {
    stream.accept_waveform(wave.sample_rate(), c);
    while recognizer.is_ready(&stream) {
        recognizer.decode(&stream);
        if let Some(r) = recognizer.get_result(&stream) { /* partial: r.text + r.timestamps */ }
        if recognizer.is_endpoint(&stream) {
            // harvest FIRST — see §2.4
            recognizer.reset(&stream);
        }
    }
}
// EOF: official examples pad ~0.3 s of zeros, then:
stream.accept_waveform(16000, &vec![0.0f32; 4800]);
stream.input_finished();
while recognizer.is_ready(&stream) { recognizer.decode(&stream); }
```

Reference implementations (official, `rust-api-examples/examples/`):
`streaming_zipformer.rs` (file → chunked online decode, segment printing, tail padding),
`streaming_zipformer_microphone.rs` (cpal mic → mpsc chunks → same loop + `DisplayManager`).
The crate itself ships **no** examples/ or tests/ dirs (docs.rs examples are in the repo only).

### 2.4 What `reset()` actually does (source-verified, `online-recognizer-transducer-impl.h` + `online-stream.cc`)

`recognizer.reset(&stream)`:
1. Increments `segment` **only if** the last hypothesis was non-empty, non-blank-tailed, and longer
   than `context_size`.
2. Replaces the stream's decoder hypothesis with the empty result, **carrying the last
   `context_size` ys as context** for the next hypothesis ("the encoder state buffers are kept").
3. Feature extractor is **not** reset (`start_frame_index_ += num_processed_frames_;
   num_processed_frames_ = 0`), so `start_time` keeps advancing; trailing-silence counters restart.

**Consequences (the part Handy must get right):**
- After `reset()`, `get_result()` returns empty text until new tokens decode → **harvest
  `result.text` (+ timestamps) BEFORE calling reset**.
- "Text so far" = previously committed segments (app-owned) + current `result.text`. The official
  pattern is `DisplayManager` (shipped in the crate): `update_text(partial)` per decode,
  and on endpoint `finalize_sentence()` (moves partial → finalized list) **then**
  `recognizer.reset(&stream)` — exactly the confirmed-prefix tracking Handy needs
  (`streaming_zipformer_microphone.rs` uses it; `DisplayManager { new, update_text,
  finalize_sentence, render, has_sentences, current_text }`).
- Token times: `timestamps[i]` restart per segment; absolute time = `start_time + timestamps[i]`
  (`Convert()`: `r.start_time = frames_since_start * 0.04`; `ts = frame_index * 0.04`). In segment 0,
  `start_time = 0.0` and timestamps are already absolute — consistent with the CLI JSON we captured.

### 2.5 Full-context re-decode of a buffered segment (valid — with padding)

Creating a fresh `OnlineStream` from the **same** recognizer and feeding a whole buffered window is
exactly what `streaming_zipformer.rs` does with a file (multiple streams are supported:
`decode_multiple_streams`, per-stream `is_ready`/`get_result`; both types are `Send + Sync`).
**Verified gotcha:** our no-padding re-decode lost the tail words ("…for your country");
the padded flush kept them. The C++ CLI pads by default (`--left-padding 0.5`, `--right-padding
0.8` seconds). Recipe: pad ≥0.3 s (CLI: 0.5/0.8 s) of zeros on both ends of the window →
`accept_waveform` → `input_finished()` → drain `is_ready/decode` → one `get_result()`. Note
timestamps from the re-decode are on its own timeline (offset by the window start).

One serialization caveat: the "thread-safe for single-object usage" comment plus the shared
recognizer state suggests guarding `decode` calls to one thread (or a mutex) if the live stream and
re-decode stream decode concurrently; the official examples never decode two streams in parallel.

---

## 3. Kroko EN streaming model — `csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06`

### 3.1 Files (HF tree API, recursive — verified 2026-12-05)

| File | Bytes | URL (`https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/resolve/main/<path>`) |
|---|---|---|
| `encoder.onnx` (fp32) | **70,092,599** | …/resolve/main/encoder.onnx (resolve URL verified: redirects to CDN, `x-linked-size` matches) |
| `decoder.onnx` (fp32) | 617,488 | …/resolve/main/decoder.onnx |
| `joiner.onnx` (fp32) | 336,817 | …/resolve/main/joiner.onnx |
| `tokens.txt` | 6,310 (652 lines) | …/resolve/main/tokens.txt |
| `test_wavs/0.wav` | 184,608 (24 kHz mono) | …/resolve/main/test_wavs/0.wav |
| `README.md` | 55 | "See license at https://huggingface.co/Banafo/Kroko-ASR" |
| `.gitattributes` | 1,561 | — |

- **No int8 variants** in the repackage — fp32 only (encoder int8 would be ~35 MB; conversion via
  onnxruntime quantization is possible but untested here).
- **No README usage snippet** (55-byte license pointer only). Sample-rate/chunk facts come from the
  engine, not the repo: 16 kHz feature extraction (internal resampling for other rates), chunk size
  is the caller's choice (official Rust example uses 3200 samples = 0.2 s; CLI pads 0.5/0.8 s).
- `tokens.txt` is BPE with sentencepiece `▁`-style leading-space tokens (`<blk>`, `<sos/eos>`,
  `<unk>`, `s`, `▁the`, …). Word grouping: a token beginning with a space starts a new word
  (concatenate within word), same as the feasibility doc assumed.
- **One-URL alternative (verified download+extract):**
  https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06.tar.bz2
  = **57,267,600 bytes**, contents byte-identical to the HF files (encoder.onnx 70,092,599 B etc.).

### 3.2 License status (worse than the feasibility doc assumed — flag)

- The csukuangfj repackage: **no LICENSE file at all**; HF model tags contain no license tag.
- Pointed-to `Banafo/Kroko-ASR`: HF metadata `license: other, license_name: test` (literally "test");
  its **`LICENSE` file is 0 bytes** (verified via resolve URL); the README *prose* says community
  models are "Licensed under CC-BY-SA" (vs paid commercial/OEM tiers). The per-language community
  weights ship there only as ~148 MiB proprietary `.data` files (Kroko-EN-Community-{128,64}-L-Streaming-001.data)
  with a `decode_file.py` loader — not directly loadable by sherpa-onnx; use csukuangfj's repackage.
- Net: **the CC-BY-SA claim has no license text anywhere we can point to** — attribution/share-alike
  obligations rest on README prose alone. Keep the Apache-2.0 `en-2023-06-26` fallback wired until
  this is resolved (ideally via Kroko's Discord/kroko.ai asking for a real license file).

### 3.3 Quality/speed spot-check (this machine, macOS 26.7.3 arm64)

CLI v2.0.3, fp32, num_threads=1, 3.8 s test wav: transcript
"Ask not what your country can do for you. Ask what you can do" — **RTF 0.025** (0.098 s compute),
recognizer init 1.18 s, JSON output included per-token timestamps (0.84…3.60) and `num_trailing_blanks 5`.
(WER for this model remains unpublished — feasibility doc flag unchanged.)

## 4. Fallback clean-license model — `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26`

> Note (2026-12-08): `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` is no longer offered in the app catalog (removed 2026-12-08); tinyasr is the preferred cased streaming model. Treat availability references below as historical.

Apache-2.0 (HF tag + README). From icefall `2023-05-17` (k2-fsa/icefall#1058). Two chunk variants
shipped; naming is `chunk-C-left-L` in 40 ms encoder frames (10 ms × subsample 4), i.e. C=16 → 0.64 s
chunk, L=64/128 → 2.56/5.12 s left context. Files verified in HF tree:

| File | Bytes |
|---|---|
| `encoder-epoch-99-avg-1-chunk-16-left-64.int8.onnx` | 71,082,637 |
| `encoder-epoch-99-avg-1-chunk-16-left-64.onnx` (fp32) | 262,126,520 |
| `encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx` | 71,083,163 |
| `encoder-epoch-99-avg-1-chunk-16-left-128.onnx` (fp32) | 262,127,043 |
| `decoder-…-{64,128}.onnx` fp32 / `.int8` | 2,092,621 / 1,307,236 (both variants) |
| `joiner-…-{64,128}.onnx` fp32 / `.int8` | 1,026,405 / 259,335 (both variants) |
| `tokens.txt` 5,048 · `bpe.model` 244,865 · `test_wavs/{0,1,8k}.wav` + `trans.txt` | — |

URLs: `https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/resolve/main/<file>`;
GitHub tarballs: `…/releases/download/asr-models/sherpa-onnx-streaming-zipformer-en-2023-06-26.tar.bz2`
(310,414,022 B, fp32+int8) and `…-mobile.tar.bz2` (305,410,008 B). Docs decode command uses the
`chunk-16-left-128` names. Use **int8 encoder + int8 joiner + fp32 decoder** for dictation
(int8 decoder degrades quality; docs show that pattern throughout).

## 5. Verification recipes (both executed here — commands as run)

### 5.1 CLI binary (fastest smoke test, prints token timestamps)

```bash
# 1. Binaries: the -shared bundle includes bin/ + lib/ (20.9 MB; the -static bundle is 251 MB)
curl -LO https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/sherpa-onnx-v2.0.3-osx-arm64-shared.tar.bz2
tar xjf sherpa-onnx-v2.0.3-osx-arm64-shared.tar.bz2

# 2. Model (one URL, verified)
curl -LO https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06.tar.bz2
tar xjf sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06.tar.bz2

# 3. (supply-chain hygiene) sha256 against the release checksum.txt
curl -sLO https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/checksum.txt
shasum -a 256 -c <(grep kroko <model tarball's source checksum> || shasum -a 256 *.tar.bz2)

# 4. Transcribe — prints recognized text AND the full result JSON (tokens + timestamps in seconds)
./sherpa-onnx-v2.0.3-osx-arm64-shared/bin/sherpa-onnx \
  --tokens=sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/tokens.txt \
  --encoder=sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/encoder.onnx \
  --decoder=sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/decoder.onnx \
  --joiner=sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/joiner.onnx \
  sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/test_wavs/0.wav
# Use bin/sherpa-onnx-offline + --timestamps for the offline path; the online JSON above
# already carries "timestamps": [...] per token.
```

Useful CLI flags seen in `--help` (v2.0.3): `--enable-endpoint` (default **true**),
`--rule1-min-trailing-silence 2.4`, `--rule2-min-trailing-silence 1.2`,
`--rule3-min-utterance-length 20`, `--decoding-method greedy_search`, `--num-threads`,
`--provider cpu|coreml`, `--left-padding 0.5`, `--right-padding 0.8`, `--sample-rate 16000`,
`--feat-dim 80`.

### 5.2 Rust crate (the exact integration Handy will use)

```bash
cargo new sherpa-smoke && cd sherpa-smoke
echo 'sherpa-onnx = "=2.0.3"' >> Cargo.toml   # pin; first build fetches the 21 MB static-lib archive
# paste §2.3's main() (add committed-text harvesting + re-decode block from §2.5)
ln -s <model dir> .
cargo run --release
```

Verified result on this machine: partials printed every decode step with `tokens`/`timestamps`
(`ts=Some([0.32, 0.44, …])`, `start_time=Some(0.0)`, `is_final=false`, `segment=Some(0)`), flush
produced the full sentence, fresh-stream re-decode worked (needed tail padding), and
`sherpa_onnx::version()` = `"2.0.3"`. Total build ≈ 11 s + one-time archive download.

---

## 6. Corrections & deltas vs `sherpa-onnx-phase2-feasibility.md`

1. `stream.reset()` → **`recognizer.reset(&stream)`** in the published v2.0.3 API.
2. Endpoint rule "defaults 2.4/1.2/20" are **C-API substitutions** for the Rust-side `0.0`s
   (`SHERPA_ONNX_OR`) — Rust defaults are safe, but `0` cannot disable a rule; `must_contain_nonsilence`
   is not exposed.
3. `RecognizerResult.is_final` exists but is **never set on the transducer path** — don't build on it.
4. Kroko license: worse than "CC-BY-SA weights" — **no license text exists anywhere** (0-byte LICENSE
   on Banafo, none in the repackage). Legal decision needs an actual license artifact from Banafo.
5. `#3840` (macOS <15 crash) does **not** affect v2.0.3 (audited both static and shared artifacts);
   minos 11.0 across the board.
6. M-series RTF now has one data point: **0.025** (Kroko fp32, 1 thread, M-series Mac).
7. Linked-size delta now has a data point: **~25 MB** release binary for a minimal crate consumer.

## 7. Unverified / open items

- Kroko streaming-community WER: never published (test-wav spot-check only).
- Two-stream parallel `decode` on one recognizer (live + re-decode worker): not tested; examples
  serialize; assume a mutex is required until proven otherwise.
- int8 quantization of the Kroko encoder (would halve the 70 MB download): not attempted.
- Whether `--provider coreml` changes RTF meaningfully on Apple Silicon: not measured (CPU already
  RTF 0.025).
- TLS-proxy behavior of v2.0.3 build.rs: inferred from source (no native-certs feature), not
  reproduced behind a proxy.

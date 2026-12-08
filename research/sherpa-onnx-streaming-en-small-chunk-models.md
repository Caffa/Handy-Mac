# Streaming EN ASR model replacement for sherpa-onnx 2.0.3 (smooth live captions)

> Note (2026-12-08): `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` is no longer offered in the app catalog; tinyasr is the preferred cased streaming model. Treat the entry below as historical research.

**Date:** 2026-12-07
**Goal:** Replace/supplement "Kroko English (Streaming)" (`csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06`) with a streaming EN transducer whose LIVE decode emits tokens every ~320–640 ms instead of Kroko's 1280 ms, compatible with the sherpa-onnx Rust crate 2.0.3 `OnlineRecognizer` (transducer trio + tokens.txt, feature 16 kHz / 80-dim fbank).

## TL;DR

- **Kroko's 1.28 s cadence is baked into its ONNX metadata** (`decode_chunk_len=128`, `T=141`, decoded from the shipped encoder.onnx). sherpa-onnx has **no runtime knob** to change transducer chunk length, so the only fix is a model exported with a smaller chunk.
- **All three k2-fsa streaming EN zipformers ship ONNX with `decode_chunk_len=32` → 320 ms live cadence** (verified by decoding the ONNX protobuf metadata via HTTP range requests, and cross-checked against icefall PR tables which state "chunk size = 320ms" for these exact exports).
- **Bundling pick: `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26`, `encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx` (+ fp32 decoder/joiner, tokens.txt).** Apache-2.0, 320 ms cadence (4× smoother than Kroko), 68 MB encoder (≤100 MB), RTF ≈ 0.06–0.08 on mac with 2 threads (docs) — well under 0.1 with 4 threads. Same `model_type=zipformer2` as the current Kroko model → identical code path in the app.
- **Re-exporting Kroko with a smaller chunk is NOT feasible:** Banafo publishes no icefall checkpoints, no training recipe, and no public GitHub org/repos; their HF repo ships weight `.data` files only. Pragmatic pick = the already-shipped k2 small-chunk ONNX.

## Verified ONNX metadata (decoded from encoder tails, HTTP range requests)

| Encoder ONNX | model_type | decode_chunk_len | T | live cadence |
|---|---|---|---|---|
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/encoder.onnx` (current) | zipformer2 | **128** | 141 | **1280 ms** (matches app measurements) |
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/encoder-...-chunk-16-left-128.onnx` | zipformer2 | **32** | 45 | **320 ms** |
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/encoder-...-chunk-16-left-64.onnx` | zipformer2 | **32** | 45 | **320 ms** |
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21/encoder-epoch-99-avg-1.onnx` | zipformer (v1) | **32** | 39 | **320 ms** |
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17/encoder-epoch-99-avg-1.onnx` | zipformer (v1) | **32** | 39 | **320 ms** |

Cross-check: icefall PR #1058 publishes WER tables with "The chunk size is at 50Hz frame rate: chunk size = 320ms ↔ chunk-16-left-context-{64,128}" — 16 frames @50 Hz = 32 frames @100 Hz (10 ms) = 320 ms, consistent with the metadata. The "chunk-16 ≈ 640 ms" assumption in prior research is wrong: **chunk-16 (50 Hz) = 320 ms**; chunk-32 = 640 ms. The `left-64`/`left-128` suffix is the left context (history), not the chunk.

## Candidates

### 1. sherpa-onnx-streaming-zipformer-en-2023-06-26 — RECOMMENDED for bundling

- **HF repo:** https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26 ✅ resolves
- **GitHub release tarball:** https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-streaming-zipformer-en-2023-06-26.tar.bz2 ✅ HTTP 200, 310,414,022 B (docs listing shows only the left-128 files in the tarball; the left-64 variant is on HF only — download per-file from HF)
- **Files on HF (verified via API + range-fetch):**
  - `encoder-epoch-99-avg-1-chunk-16-left-128.onnx` — 262,127,043 B (250 MB, fp32)
  - `encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx` — ~68 MB
  - same pair for `-left-64` (fp32 262,126,520 B)
  - `decoder-epoch-99-avg-1-chunk-16-left-128.onnx` (2.0 MB; int8 1.3 MB), `joiner-...onnx` (1.0 MB; int8 254 KB), `tokens.txt` (5 KB), `bpe.model`, `export-onnx-zipformer-online.sh`
- **Chunk/cadence:** decode_chunk_len=32 → **320 ms** live token updates ✅
- **WER (icefall RESULTS.md + PR #1058, greedy_search, chunk-wise, 320 ms):** left-128 **3.06 / 7.79** (test-clean/test-other); left-64 3.18 / 8.12. (Results table lists epoch-30-avg-8; the ONNX is exported from epoch-99-avg-1 — same recipe, numbers are representative. 640 ms chunks would give ~2.84/7.16 but that defeats the purpose.)
- **Model size:** 66.11 M params; encoder int8 68 MB (fp32 250 MB)
- **License:** Apache-2.0 (HF tag + cardData verified; underlying checkpoint `Zengwei/icefall-asr-librispeech-streaming-zipformer-2023-05-17` is Apache-2.0, icefall code Apache-2.0) ✅ redistributable
- **Docs listing:** yes — "csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26 (English)" on the sherpa-onnx online-transducer zipformer docs page ✅
- **RTF (docs decode log, mac, 2 threads):** 0.077 fp32 / 0.062 int8 → with 4 threads comfortably < 0.1 ✅
- **Features:** 16 kHz, feature_dim 80 (docs OnlineRecognizerConfig logs show `FeatureExtractorConfig(sampling_rate=16000, feature_dim=80)` default) ✅
- **Caveat:** trained on LibriSpeech (read audiobooks) only. A community report on PR #1058 (healthcare domain) found this model ~20% WER on real in-the-wild audio vs ~12% for the 2023-06-21 model. For live captions of real user speech this matters — see candidate 2 trade-off.

### 2. sherpa-onnx-streaming-zipformer-en-2023-06-21 — best accuracy / real-world robustness

- **HF repo:** https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21 ✅ resolves (Apache-2.0 tag + cardData verified)
- **GitHub release tarball:** https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-streaming-zipformer-en-2023-06-21.tar.bz2 ✅ HTTP 200, 506,956,414 B
- **Files:** single variant — encoder fp32 337 MB / int8 179 MB, decoder fp32 2.0 MB, joiner fp32 1.0 MB, tokens.txt ✅
- **Chunk/cadence:** decode_chunk_len=32 → **320 ms** ✅
- **WER (icefall PR #984 table, greedy search, 320 ms, chunk-wise):** **2.47 / 6.13** — best of all candidates; 640 ms: 2.33/5.76
- **Training data:** LibriSpeech + GigaSpeech (~2 000 h, includes in-the-wild YouTube-style audio) → markedly better on real-world/non-read audio than candidate 1 (community-confirmed)
- **License:** Apache-2.0 ✅ (checkpoint `marcoyang/icefall-libri-giga-pruned-transducer-stateless7-streaming-2023-04-04`, training code PR #984, public)
- **Docs listing:** yes ✅; RTF docs 0.076 fp32 / 0.062 int8 (2 threads) ✅
- **Downside vs #1:** older zipformer v1 (not zipformer2), int8 encoder 179 MB (over the 100 MB preference), fp32 337 MB.

### 3. sherpa-onnx-streaming-zipformer-en-20M-2023-02-17 — smallest, weakest

- **HF repo:** https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17 ✅ resolves (Apache-2.0)
- **Tarball:** …/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17.tar.bz2 ✅ 127,887,156 B; encoder fp32 85 MB / int8 41 MB
- **Chunk/cadence:** decode_chunk_len=32 → **320 ms** ✅
- **WER (desh2608 checkpoint card):** greedy **3.94 / 9.79** — clearly weakest; LibriSpeech-only
- **License:** Apache-2.0 ✅; docs listed ✅
- Verdict: only interesting if 68 MB int8 still feels heavy — it isn't; skip for quality reasons.

### Checked and excluded

- **Zoom `k2fsa-zipformer-*`:** CTC models (not transducer), mostly zh-en → fails the transducer-trio requirement; no EN streaming transducer variant found.
- **`csukuangfj/sherpa-onnx-zipformer-small-en-2023-06-26`:** NOT streaming (HF redirects the "streaming small" name here; it's the offline small zipformer).
- **Bilingual zh-en 2023-02-20 / small 2023-02-16:** streaming + Apache-2.0 but bilingual and older; candidates above dominate for EN.
- **NeMo/Parakeet:** streaming NeMo conformer transducers exist but are larger, lower accuracy than zipformer here, and not needed.
- **Kroko XL-EN-Offline:** offline + commercial license ("other") → excluded.

## Kroko (Banafo) specifics

- **Current model repo:** `csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06` — fp32-only, encoder 70,092,599 B, single export, `decode_chunk_len=128` (1.28 s). ✅ resolves
- **License:** the repo README says "See license at https://huggingface.co/Banafo/Kroko-ASR". That repo's HF license metadata is broken (`license_name: "test"`, LICENSE file is **0 bytes**), but the README text is explicit: **community models are CC-BY-SA** (engine Apache-2.0; commercial/OEM models separate). So the current bundled model is effectively **CC-BY-SA-4.0** — redistributable in a free OSS app with attribution, but it's a copyleft license (ShareAlike for adaptations) and the metadata hygiene is poor. Flag; not Apache/MIT-ideal.
- **Small-chunk Kroko exports:** searched all kroko repos on HF — only `2025-08-06` csukuangfj re-uploads (en/es/fr/de, one export each) and Banafo originals. Banafo/Kroko-ASR ships `Kroko-EN-Community-64-L-Streaming-001` and `Kroko-EN-Community-128-L-Streaming-001` (`.data` weight files only, ~155 MB each; the repo has no `.onnx` structure files/tokens.txt visible, and its `decode_file.py` expects encoder/decoder/joiner triples). If "64-L" means a 64-frame chunk that would be 640 ms — an official half-latency option — but it is still not 320 ms, remains CC-BY-SA, and is not packaged as a sherpa-onnx bundle.
- **Public recipe / re-export:** **No.** No public GitHub org or repos (kroko-asr/banafo org queries return nothing), no icefall checkpoints, no training code; data is proprietary. `decode_chunk_len` is baked into the ONNX metadata and sherpa-onnx exposes no runtime override for transducer chunk length → **re-exporting Kroko is not feasible**; retraining from their (undisclosed) data isn't either.
- For contrast, the k2 models' checkpoints + recipes ARE public (Apache-2.0), so a custom-chunk re-export of those is possible if ever needed (icefall `egs/librispeech/ASR/zipformer` causal recipe, PR #1058).

## Compatibility with sherpa-onnx Rust crate 2.0.3

- All three candidates are streaming transducers (`encoder/decoder/joiner.onnx` + `tokens.txt`) → `OnlineRecognizer` with `OnlineTransducerModelConfig`, exactly like the current Kroko integration. Both `model_type=zipformer2` (candidate 1) and `model_type=zipformer` (candidates 2, 3) are auto-detected and supported (the bn-vosk docs example even runs zipformer2 through the same API).
- Feature extractor defaults 16 kHz / 80-dim fbank confirmed in docs logs for every candidate ✅.
- Local app facts (learning-log + captions-thread): crate pinned `=2.0.3`, Kroko zipformer2 fp32 measured RTF 0.025 on this machine; the decode loop (`accept_waveform` → `is_ready`/`decode` → `get_result`) is model-agnostic, so a 320 ms-chunk model simply advances the cursor 4× more often per audio second. Per-chunk compute: candidate 1 does one 32-frame decode per 320 ms (vs Kroko's one 128-frame decode per 1280 ms) — net per-second workload is same order, docs RTFs confirm real-time headroom.

## Ranked table

| # | Model | Cadence | WER (test-clean/other, greedy, streaming) | Encoder size fp32/int8 | License | URL |
|---|---|---|---|---|---|---|
| 1 | **sherpa-onnx-streaming-zipformer-en-2023-06-26** (chunk-16-left-128) | **320 ms** | 3.06 / 7.79 | 250 MB / **68 MB** | Apache-2.0 | https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26 |
| 2 | sherpa-onnx-streaming-zipformer-en-2023-06-21 | **320 ms** | **2.47 / 6.13** | 337 MB / 179 MB | Apache-2.0 | https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21 |
| 3 | sherpa-onnx-streaming-zipformer-en-20M-2023-02-17 | **320 ms** | 3.94 / 9.79 | 85 MB / 41 MB | Apache-2.0 | https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17 |
| — | (current) Kroko EN streaming | 1280 ms | n/a (proprietary data) | 67 MB (fp32 only) | CC-BY-SA (metadata broken) | https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06 |

## Recommendation

**Bundle candidate 1 int8:** `encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx` + `decoder-epoch-99-avg-1-chunk-16-left-128.onnx` (fp32) + `joiner-epoch-99-avg-1-chunk-16-left-128.int8.onnx` + `tokens.txt` from `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` (per-file HF resolve URLs, all verified resolvable).

- 320 ms live cadence = 4× smoother than Kroko, matching the app's 0.32 s pass cadence exactly.
- 68 MB encoder fits the ≤100 MB budget; RTF ≈ 0.06 (2 threads, docs) leaves headroom on Apple Silicon with 4 threads.
- Same `zipformer2` model type as the current Kroko entry → smallest possible code change.
- Apache-2.0 cleanly replaces the CC-BY-SA Kroko license.

**Fallbacks:** if int8 quality visibly regresses vs Kroko on user audio, swap only the encoder to the fp32 variant (250 MB, same files otherwise). If real-world/noisy audio accuracy matters more than bundle size, use candidate 2 (`2023-06-21`, int8 179 MB, WER 2.47/6.13, LibriSpeech+GigaSpeech — community-reported ~2× better than candidate 1 on in-the-wild audio).

## Uncertainties / not verified

- WER numbers for candidates are from icefall RESULTS.md/PR tables at `--epoch 30 --avg 8`; the shipped ONNX files are `epoch-99-avg-1` checkpoints (no published per-checkpoint WER found). Numbers should be treated as representative of the recipe at 320 ms, not exact for the shipped files.
- The GitHub `2023-06-26` tarball is verified to exist (310 MB) but its exact contents were not unboxed; docs listing suggests it contains only the left-128 variants. Per-file HF downloads (used by the app's `ModelSource::HuggingFace` path) definitely include both left-64 and left-128, fp32 and int8.
- Banafo "64-L"/"128-L" naming: inferred to be chunk/left-context in frame units; unverified beyond the 128↔1.28 s match of the current model, since the HF repo lacks loadable `.onnx` files to decode.
- RTF figures are from sherpa-onnx docs decode logs (2 threads, Fangjun's mac); on M-series with 4 threads expect better, but a local spike test (the repo already has `sherpa_spike` infrastructure) should re-measure before committing to a bundle.

## Addendum 2026-12-07 — CASING: this model outputs ALL CAPS

Measured after the original research. Both bundled candidates emit uppercase-only text:

- `2023-06-26` `tokens.txt` is 502 lines with **495 containing uppercase** and **zero lowercase letters** (vocab starts `S ▁THE ▁A T ▁AND ED ▁OF ▁TO`). Its `test_wavs/trans.txt` references are LibriSpeech-standard uppercase.
- Live decode with `sherpa-onnx==2.0.3` on 3 wavs returns e.g. `AFTER EARLY NIGHTFALL THE YELLOW LAMPS WOULD LIGHT UP HERE AND THERE ...` — every time, RTF 0.035 (4 threads).
- **Candidate 2 (`2023-06-21`) has the byte-identical 502-line uppercase vocabulary and the same behaviour.** So the "accuracy fallback" does not fix casing, and no icefall English streaming model will — they are all LibriSpeech-trained.
- Upstream confirmation: https://github.com/k2-fsa/sherpa-onnx/issues/3621 and https://github.com/k2-fsa/sherpa-onnx/pull/3771
- Kroko (the model this doc replaces) *is* naturally mixed-case with punctuation and is actually **faster** per audio-second (RTF 0.017) because it decodes once per 1.28 s — the trade-off is purely caption cadence vs. casing, not speed.

Fix options and cased alternatives: **`research/sherpa-onnx-uppercase-output-root-cause.md`**.

## Sources

- sherpa-onnx docs, online transducer zipformer models: https://k2-fsa.github.io/sherpa/onnx/pretrained_models/online-transducer/zipformer-transducer-models.html (sections for 2023-06-26, 2023-06-21, 20M, bn-vosk zipformer2)
- icefall PR #1058 (zipformer2 streaming recipe + WER tables, chunk 320 ms @50 Hz): https://github.com/k2-fsa/icefall/pull/1058
- icefall PR #984 (LibriSpeech+GigaSpeech streaming zipformer, WER @320/640 ms): https://github.com/k2-fsa/icefall/pull/984
- icefall RESULTS.md (LibriSpeech streaming zipformer2 table): https://github.com/k2-fsa/icefall/blob/master/egs/librispeech/ASR/RESULTS.md
- Checkpoints: https://huggingface.co/Zengwei/icefall-asr-librispeech-streaming-zipformer-2023-05-17 (Apache-2.0), https://huggingface.co/marcoyang/icefall-libri-giga-pruned-transducer-stateless7-streaming-2023-04-04, https://huggingface.co/desh2608/icefall-asr-librispeech-pruned-transducer-stateless7-streaming-small (WER card for 20M)
- Banafo/Kroko-ASR (license text, file list): https://huggingface.co/Banafo/Kroko-ASR
- HF API metadata for all candidate repos (files, sizes, licenses); ONNX `decode_chunk_len`/`T` metadata decoded from protobuf tails of the actual encoder files.

---

## Update 2026-12-07 — newer small-latency English options (supersedes the ranking above)

See `tinyasr-integration-and-late-2026-streaming-options.md` for the full memo. Two findings change the
recommendation in this doc:

1. **NVIDIA Nemotron cache-aware streaming** is now exported to sherpa-onnx as an int8 transducer trio with
   **80 / 160 / 560 / 1120 ms** chunk variants (EN 0.6B, `2026-04-25`) and **80 / 160 / 320 / 560 / 1120 ms**
   for the 40-locale 3.5 model (`2026-06-11`). English WER at 1.12 s chunks: LS clean 2.32 / other 4.84 —
   better than Kroko (3.94/9.17) *and* 8× finer cadence than Kroko at the 160 ms export, with native
   punctuation+casing. Cost: encoder.int8 **623 MB** (not ≤100 MB), RTF 0.16 on 1 x86 thread per the docs log.
   Licences: NVIDIA Open Model License (EN 0.6B) / OpenMDW-1.1 (3.5) — not Apache-2.0, read the terms.
   https://k2-fsa.github.io/sherpa/onnx/nemo/nemotron-streaming.html
2. **X-ASR zh-en** (Apache-2.0) adds 160/480/960/1920 ms streaming zipformers with `punct` variants, 134 MB
   int8, WER 480 ms = 2.99/7.36, docs RTF 0.036. https://k2-fsa.github.io/sherpa/onnx/x-asr/index.html

The k2 2023-06-26 int8 pick (320 ms, 68 MB, Apache-2.0) remains the cheapest 4× cadence fix and is still the
right first step if bundle size dominates; Nemotron is the one to test next for accuracy + cadence together.
Correction carried forward: chunk-16-left-128 emits at **320 ms** (16 frames × 20 ms); the 640 ms figure
counts the 64 feature frames consumed per step (chunk + one-chunk lookahead).

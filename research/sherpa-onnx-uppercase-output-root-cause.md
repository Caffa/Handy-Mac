# Root cause of ALL-CAPS output from `sherpa-onnx-streaming-zipformer-en-2023-06-26` + streaming alternatives

> Note (2026-12-08): `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` is no longer offered in the app catalog (removed 2026-12-08); tinyasr is the preferred cased streaming model. Treat availability references below as historical.

**Date:** 2026-12-07
**Question:** Why does the bundled sherpa-onnx streaming Zipformer2 English model emit ALL-CAPS text, is there a built-in recasing fix, and which streaming EN models output normal mixed case?
**Method:** empirical — built a Python venv with `sherpa-onnx==2.0.3` (the exact version the app pins), downloaded the real int8 ONNX files from HuggingFace, and decoded real audio. Plus inspection of `tokens.txt`, model cards, the sherpa-onnx C++ source at HEAD, and k2-fsa issue/PR threads.

> **Companion / correction:** `research/sherpa-onnx-streaming-en-small-chunk-models.md` recommends this model for its 320 ms cadence and recommends `2023-06-21` as the accuracy fallback. **Both are affected by the casing problem** (identical fully-uppercase 502-line vocabulary). That doc's list of trade-offs needs a casing line added — it was written before casing was checked. `research/tinyasr-vs-moonshine-models.md` line ~66 asserts these models emit "LibriSpeech-style **lowercase**" — **that is wrong**, they emit uppercase.

---

## TL;DR

| Claim | Verdict |
|---|---|
| 1. Model emits ALL-CAPS because it is LibriSpeech-trained on uppercase transcripts | ✅ **CONFIRMED** — by direct inference, vocabulary inspection, reference transcripts, and an upstream issue |
| 2. sherpa-onnx has a recasing option *inside* the recognizer | ❌ **NO** — no such config field exists anywhere in the codebase |
| 2b. …but there is a separate **online punctuation + truecasing** model that can post-process | ✅ **YES** — `sherpa-onnx-online-punct-en-2024-08-06`, 7.1 MB int8, exposed in the Rust crate 2.0.3. **Caveat: it does not fix ALL-CAPS input — you must `.lower()` first** (verified) |
| 3. Alternatives with natural mixed case | **Kroko EN** (mixed case + punctuation, 70 MB, RTF 0.017, but 1.28 s chunk). **Nemotron-speech-streaming-en 0.6b** (sentence case, RTF 0.23, but ~653 MB). **Parakeet-unified-en 0.6b streaming** (full case + punctuation but **RTF 1.4–2.0 = not real-time**) |
| 4. `tokens.txt` contains uppercase BPE pieces | ✅ **YES** — 495 of 502 entries contain uppercase letters; there is no lowercase vocabulary at all |

---

## 1. Root cause — CONFIRMED

### 1.1 Direct inference (strongest evidence)

`sherpa-onnx` 2.0.3, the exact files the app bundles (`encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx`, fp32 decoder, int8 joiner, `tokens.txt`), greedy search, 4 threads:

```
m26/0.wav: AFTER EARLY NIGHTFALL THE YELLOW LAMPS WOULD LIGHT UP HERE AND THERE THE SQUALID QUARTER OF THE BROTHEL
nm/0.wav:  AFTER EARLY NIGHTFALL THE YELLOW LAMPS WOULD LIGHT UP HERE AND THERE THE SQUALID QUARTER OF THE BROTHEL
nm/1.wav:  GOD AS A DIRECT CONSEQUENCE OF THE SIN WHICH MAN THUS PUNISHED HAD GIVEN HER A LOVELY CHILD WHOSE PLACE WAS ON THAT SAME DISHONORED BOSOM ...
```

100% uppercase on three different inputs. RTF 0.035 (4 threads, Apple Silicon).

### 1.2 The vocabulary is entirely uppercase

`https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/resolve/main/tokens.txt` — 502 lines, **495 contain an uppercase letter**. First content tokens:

```
<blk> 0
<sos/eos> 1
<unk> 2
S 3
▁THE 4
▁A 5
T 6
▁AND 7
ED 8
▁OF 9
▁TO 10
E 11
D 12
N 13
ING 14
...
Q 499
#0 500
#1 501
```

There is **no lowercase token in the file at all**. The decoder is a softmax over these 502 ids — it is arithmetically incapable of emitting `the`, only `▁THE`. This is textbook "it's the corpus, not a bug".

### 1.3 The reference transcripts are LibriSpeech-standard uppercase

`https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/resolve/main/test_wavs/trans.txt`

```
0.wav AFTER EARLY NIGHTFALL THE YELLOW LAMPS WOULD LIGHT UP HERE AND THERE THE SQUALID QUARTER OF THE BROTHELS
1.wav GOD AS A DIRECT CONSEQUENCE OF THE SIN WHICH MAN THUS PUNISHED HAD GIVEN HER A LOVELY CHILD ...
8k.wav YET THESE THOUGHTS AFFECTED HESTER PRYNNE LESS WITH HOPE THAN APPREHENSION
```

These are LibriSpeech test-clean clips; the OpenSLR-12 corpus ships uppercase `.trans.txt`. icefall's own LibriSpeech scoring normalises with `.upper()` (`egs/librispeech/ASR/zipformer/decode.py`: `def normalize(text): return re.sub(r'[^\w\s]','',text).upper()`), which only makes sense if references are uppercase. Nothing in the pipeline ever lowercases the training targets, so BPE is built over an uppercase corpus and the model learns uppercase as its only form.

### 1.4 Upstream issue says exactly this

- **[k2-fsa/sherpa-onnx#3621](https://github.com/k2-fsa/sherpa-onnx/issues/3621)** — *"[BUG] sherpa-onnx should be consistent for the character case of the output"* (opened 2026-05-17, closed 2026-08-10). Reporter uses **this exact model** and shows:
  - file decode → `AFTER EARLY NIGHTFALL THE YELLOW LAMPS ...` (with the token dump `[" AFTER"," E","AR","LY", ...]`)
  - mic decode → all lowercase (because the mic binary called `tolowerUnicode()` before printing)
  - Bot/maintainer-side answer quoted in the thread: *"The model's `tokens.txt` contains uppercase tokens, so the raw output is naturally all-caps. The microphone binary intentionally lowercases it for display, but the file-decoding binary does not apply the same transformation."*
- **[k2-fsa/sherpa-onnx#3771](https://github.com/k2-fsa/sherpa-onnx/pull/3771)** — *"fix(asr): stop forcing lowercase in mic and ALSA display (#3621)"*. Body states: *"For English zipformer models whose `tokens.txt` is uppercase, mic output looked all-lower and file output all-upper. This removes the forced lowercase so live capture matches file decode."* Also notes: *"A later optional flag for upper/lower/truecase (suggested in the issue thread) can be a separate change."* — **that flag was never added.**
- **[k2-fsa/sherpa-onnx#2570](https://github.com/k2-fsa/sherpa-onnx/issues/2570)** — *"Models for Text Post-Processing"*, reporter's own example is the ALL-CAPS bilingual zipformer output. Answer: *"Truecasing and contextual correction are not currently supported by sherpa-onnx, and there are no announced plans for these features."*

### 1.5 Sibling models with the identical problem

Same 502-line, 495-uppercase-letter `tokens.txt` (byte-identical size 5048 B):

- `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21` (the "accuracy fallback" in prior research) — **uppercase**
- `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-02-21` — **uppercase**
- `csukuangfj/sherpa-onnx-streaming-conformer-en-2023-05-09` — **uppercase**
- `csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17` — same family (LibriSpeech-only), assume uppercase

**Practical consequence: there is no swap among the icefall English streaming models that fixes casing.** They are all LibriSpeech-trained.

---

## 2. Built-in recasing? No in the recognizer — yes as a separate model

### 2.1 The recognizer has no case option (confirmed from source)

`sherpa-onnx/csrc/online-recognizer.h` — `OnlineRecognizerConfig` fields:

`enable_endpoint`, `decoding_method`, `max_active_paths`, `hotwords_file`, `hotwords_score`, `blank_penalty`, `temperature_scale`, `rule_fsts`, `rule_fars`, `reset_encoder`, `hotwords_buf`, `homophone_replacer`.

No case/casing/recase field. `grep -ri "recase\|recasing"` across the whole sherpa-onnx repo at HEAD (commit `f6167731`, 2026-12-07) returns **zero hits**. `rule_fsts` is ITN (number/format normalisation), not a lowercasing path.

### 2.2 But there IS an online punctuation + truecasing model

**`sherpa-onnx-online-punct-en-2024-08-06`** — docs: https://k2-fsa.github.io/sherpa/onnx/punctuation/pretrained_models.html#sherpa-onnx-online-punct-en-2024-08-06

- Origin: https://github.com/frankyoujian/Edge-Punct-Casing, paper https://arxiv.org/abs/2407.13142
- Files: `model.int8.onnx` **7.1 MB** + `bpe.vocab` 146 KB (or `model.onnx` 28 MB)
- Task: punctuation **and** truecasing. Docs example: `"how are you i am fine thank you"` → `"How are you? I am fine. Thank you."`
- Download: `https://github.com/k2-fsa/sherpa-onnx/releases/download/punctuation-models/sherpa-onnx-online-punct-en-2024-08-06.tar.bz2` (HTTP 200, 30.7 MB)
- **Available in the Rust crate 2.0.3** — `sherpa-onnx/rust/sherpa-onnx/src/online_punctuation.rs`, re-exported from `lib.rs`: `OnlinePunctuation`, `OnlinePunctuationConfig`, `OnlinePunctuationModelConfig`. Example: `rust-api-examples/examples/online_punctuation.rs`.

### 2.3 CRITICAL caveat — it does not fix ALL-CAPS input by itself

Verified with `sherpa_onnx.OnlinePunctuation.add_punctuation_with_case()`:

| Input | Output |
|---|---|
| `AFTER EARLY NIGHTFALL THE YELLOW LAMPS WOULD LIGHT UP HERE AND THERE THE SQUALID QUARTER OF THE BROTHELS` | **unchanged, still ALL CAPS**, no punctuation added |
| `ASK NOT WHAT YOUR COUNTRY CAN DO FOR YOU ASK WHAT YOU CAN DO FOR YOUR COUNTRY` | unchanged, still ALL CAPS |
| `how are you i am fine thank you` | `How are you? I am fine. Thank you.` ✅ |
| `After early nightfall the yellow lamps ...` | `After early nightfall, the yellow lamps ...` ✅ |

It is a **truecaser, not a normaliser** — it preserves whatever case it sees and only upgrades lowercase→correct case. So the usable pipeline is **`.lower()` the recognizer output first**, then run the punct model:

| ALL-CAPS input, lowercased, then truecased | Result |
|---|---|
| `after early nightfall the yellow lamps would light up here and there the squalid quarter of the brothels` | `After early nightfall, the yellow lamps would light up here and there the squalid quarter of the brothels` |
| `ask not what your country can do for you ask what you can do for your country` | `Ask, not what your country can do for you. Ask what you can do for your country.` |
| `i went to the store and bought some milk it was expensive` | `I went to the store and bought some milk. It was expensive` |
| `so i was thinking we could meet on monday in new york with doctor smith` | `So I was thinking we could meet on Monday in New York with Doctor Smith` |

That last row is the important one: it does recover **proper-noun capitalisation** (Monday / New York / Doctor Smith) plus punctuation. Quality is not perfect (`Ask, not what...` gets a spurious comma) but it is a legitimate app-side fix costing +7.1 MB and no new runtime dependency, and it also adds punctuation the model doesn't produce.

**Cost note:** an extra 7.1 MB model download, one extra ONNX session, and a text-level call per caption update (docs: 13 ms int8 for a short sentence, 1 thread). No Rust API change beyond a second module.

---

## 3. Streaming English alternatives with normal case

All sizes/RTFs are as measured or as published on HF; RTF measured locally with `sherpa-onnx==2.0.3`, 4 CPU threads, Apple Silicon.

### 3.1 Kroko English streaming — **best casing, 70 MB**

- **HF:** `csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06` — https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06
  (The name `sherpa-onnx-streaming-zipformer-kroko-en` does **not** exist; this is the real repackage id, and it is the one the app already ships as the previous model.)
- **Streaming:** yes, transducer trio + tokens.txt. `model_type=zipformer2` (auto-detected from ONNX metadata).
- **Size:** encoder 70,092,599 B (70 MB) fp32; decoder 617 KB; joiner 337 KB; tokens 6.3 KB. **No int8 in the repackage** (fp32 only).
- **Cadence:** `decode_chunk_len=128` → **1280 ms** per emitted token batch (this is the latency complaint that drove the switch to 2023-06-26).
- **Casing — VERIFIED MIXED CASE + PUNCTUATION**, 3/3 samples:
  ```
  kroko/0.wav: Ask not what your country can do for you. Ask what you can do for
  nm/0.wav:    After early nightfall the yellow lamps would light up here and there, the squalid quarter of the brothels
  nm/1.wav:    God, as a direct consequence of the sin which man thus punished, had given her a lovely child, whose place was on that same dishonored bosom ... and to be finally a bless
  ```
  It even emits sentence-final periods and commas on its own. Vocab: 652 tokens, only 72 uppercase-containing — genuine mixed-case BPE (`▁The`, `▁So`, `▁And` sit next to `▁the`).
- **RTF:** **0.017** (≈59× real time) — 2× faster per audio-second than the int8 icefall model despite being fp32, because it decodes 1 chunk per 1.28 s instead of 4.
- **License:** CC-BY-SA community weights (engine Apache-2.0) per https://huggingface.co/Banafo/Kroko-ASR. Repo metadata is broken (`license_name: test`, 0-byte LICENSE). Already accepted in the app previously.

### 3.2 NeMo / Nemotron streaming English 0.6b (2026, `csukuangfj2` account) — sentence case, big

These are new (April–July 2026) and are **not** in the sherpa-onnx docs model tables; they live on the `csukuangfj2` HF account and the models are used in `c-api-examples/asr-microphone-example/c-api-alsa.cc`.

- **`csukuangfj2/sherpa-onnx-nemotron-speech-streaming-en-0.6b-160ms-int8-2026-04-25`** (variants at 80/160/560/1120 ms, ±int8)
  https://huggingface.co/csukuangfj2/sherpa-onnx-nemotron-speech-streaming-en-0.6b-160ms-int8-2026-04-25
  - Streaming: yes; `model_type` auto-detected NeMo transducer; files = `encoder.onnx` / `decoder.onnx` / `joiner.onnx` / `tokens.txt`
  - Size: **encoder 652.9 MB**, decoder 7.3 MB, joiner 1.7 MB (the `-int8-` suffix is in the repo name but the single shipped encoder is already the quantised 0.6 B blob)
  - Casing: **sentence case, 2/2 samples** — `After early nightfall the yellow lamps would light up ...`, `God as a direct consequence of the sin ...`. First word capitalised, everything else lowercase, **no punctuation**
  - RTF: **0.23** — real-time but only ~4× headroom
  - Verdict: correct-ish case but 650 MB makes it unbundleable; also strictly worse than Kroko at 10× the size.
- **`csukuangfj2/sherpa-onnx-nemo-parakeet-unified-en-0.6b-int8-streaming-240ms`** (240/560/1120 ms)
  https://huggingface.co/csukuangfj2/sherpa-onnx-nemo-parakeet-unified-en-0.6b-int8-streaming-240ms
  - Casing: **fully mixed case + punctuation** on one sample —
    `Well, I don't wish to see it any more, observed Phoebe, turning away her eyes. It is certainly very like the old portrait`
    but **all-lowercase on another** (`after early nightfall the yellow lamps ...`). Inconsistent.
  - Size: encoder 654 MB. **RTF 1.44–1.98 → slower than real time on 4 CPU threads.** Disqualified for live captions.
  - Vocab does have proper cased BPE (`▁Th`, 106 uppercase pieces), so the inconsistency is model behaviour, not vocabulary.
- **`csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-{80,160,320,560,1120}ms-2026-06-11`** — multilingual successor (ar/de/en/es/fr/ja/ko/uk/vi/zh test wavs), cased vocab (245 uppercase pieces). Not benchmarked here. Streaming support landed via [PR #4141](https://github.com/k2-fsa/sherpa-onnx/pull/4141) ("Add multilingual Nemotron Labs Unified ASR streaming support", still open). Flagged as unexplored.

### 3.3 NeMo cache-aware FastConformer streaming English — **all lowercase, not a fix**

- `csukuangfj/sherpa-onnx-nemo-streaming-fast-conformer-transducer-en-{80,480,1040}ms` and `-ctc-en-*`, plus `-int8` variants (2025-07-08)
  https://huggingface.co/csukuangfj/sherpa-onnx-nemo-streaming-fast-conformer-transducer-en-1040ms-int8
- Size: encoder.int8 131.5 MB, decoder 4.0 MB, joiner 1.4 MB (all three chunk settings share the same 131.5 MB encoder size)
- **Casing: all-lowercase.** `tokens.txt` = 1025 lines, **0 uppercase** — pure lowercase BPE. Verified by decode:
  `after early nightfall the yellow lamps would light up here and there the squalid quarter of the`
- Historical note: the official C API example for this model used to force `std::tolower` on the output before printing — that was the forced-lowercase hack removed by PR #3771. It is defensive, not required: the model is already lowercase.
- Verdict: fixes "shouting" but leaves you with unpunctuated all-lowercase dictation. Not "normal mixed case".

### 3.4 Multilingual zipformer incl. English — uppercase English

- `csukuangfj/sherpa-onnx-streaming-zipformer-ar_en_id_ja_ru_th_vi_zh-2025-02-10` — 16 016-token vocab with language tags `<EN>` `<ZH>` etc.; English pieces are uppercase (`▁THE`, `▁TO`, `▁OF`, `▁AND`). So English output would be uppercase again. Not a fix, and worse English quality than a dedicated EN model.

### 3.5 Non-existent / ruled out

- **`csukuangfj/sherpa-onnx-streaming-zipformer-20M-2025-07-17` — DOES NOT EXIST.** HTTP 401 on all name variants (`csukuangfj/`, `csukuangfj2/`, `…-en-20M-2025-07-17`), absent from the `asr-models` GitHub release asset list, absent from the sherpa-onnx docs model tables, and a global HF search for `streaming-zipformer-20M` returns only the 2023-02-17 model (plus an Urdu fork and a mirror). The only 20M English streaming model is `…-en-20M-2023-02-17`, which is LibriSpeech-only and therefore uppercase.
- `sherpa-onnx-streaming-paraformer-trilingual-zh-cantonese-en` — paraformer (needs `OnlineParaformerModelConfig`, different code path), bilingual, EN quality poor.
- `sherpa-onnx-nemo-canary-180m-flash-en-es-de-fr-int8` — offline, not streaming.
- `csukuangfj/sherpa-onnx-streaming-zipformer-korean-2024-06-16`, `-small-ru-vosk-2025-08-16`, `-bn-vosk-2026-02-09`, `-t-one-russian-2025-09-08` — non-English.

### 3.6 Summary table

| Model (HF id) | Streaming | model_type | Encoder size | int8 | Output case (measured) | Chunk | RTF | License |
|---|---|---|---|---|---|---|---|---|
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26` *(current)* | ✅ | `zipformer2` | 250 MB / **68 MB int8** | ✅ | **ALL CAPS** | 320 ms | 0.035 | Apache-2.0 |
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06` | ✅ | `zipformer2` | **70 MB fp32** | ❌ | **mixed case + punctuation** ✅ | 1280 ms | **0.017** | CC-BY-SA |
| `csukuangfj2/sherpa-onnx-nemotron-speech-streaming-en-0.6b-160ms-int8-2026-04-25` | ✅ | NeMo transducer | **653 MB** | ✅ (baked) | sentence case, no punctuation | 160 ms | 0.23 | per NVIDIA Nemotron terms (unverified here) |
| `csukuangfj2/sherpa-onnx-nemo-parakeet-unified-en-0.6b-int8-streaming-240ms` | ✅ | `nemo_parakeet_unified_streaming` | 654 MB | ✅ (baked) | mixed case+ punct but **inconsistent** | 240 ms | **1.4–2.0 (too slow)** | NVIDIA |
| `csukuangfj/sherpa-onnx-nemo-streaming-fast-conformer-{transducer,ctc}-en-{80,480,1040}ms[-int8]` | ✅ | NeMo transducer / `nemo_ctc` | 131.5 MB int8 | ✅ | **all lowercase** | 80/480/1040 ms | not measured | Apache-2.0 |
| `csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-21` | ✅ | `zipformer` | 337 MB / 179 MB int8 | ✅ | **ALL CAPS** | 320 ms | — | Apache-2.0 |
| `…-streaming-zipformer-en-20M-2023-02-17` | ✅ | `zipformer` | 85 MB / 41 MB int8 | ✅ | ALL CAPS (same family) | 320 ms | — | Apache-2.0 |

---

## 4. `tokens.txt` evidence — yes, uppercase BPE pieces

Already given in §1.2. To restate the falsifiable form: of 502 entries, **495 contain `[A-Z]`**, and the remaining 7 are the 3 control tokens (`<blk>`, `<sos/eos>`, `<unk>`), `Q` (uppercase), and `#0`/`#1` (numbered byte-fallback ids). **Zero lowercase letters exist in the file.** A greedy/beam decoder can only emit ids from this table, so the uppercase output is a property of the vocabulary, not of any post-processing, encoding, or binding bug.

---

## 5. Practical options for the app (ordered by effort)

1. **Do nothing in the model layer; fix it in the text layer.** Keep the 320 ms int8 icefall model (68 MB, RTF 0.035, Apache-2.0), `.to_lowercase()` the recognizer output, then run `sherpa-onnx-online-punct-en-2024-08-06` (7.1 MB int8) for punctuation + truecasing. Rust API already present in crate 2.0.3 (`OnlinePunctuation`). Verified to restore sentence case and proper nouns. Cost: +7.1 MB, +13 ms/text, and an extra model to download/version.
2. **Revert to Kroko** (`…-en-kroko-2025-08-06`). Zero code change beyond the model entry — genuinely mixed case, punctuation included, 70 MB, RTF 0.017. Cost: back to 1280 ms caption cadence (the original complaint), and CC-BY-SA licensing.
3. **Cheap heuristic only:** sentence-initial capitalisation + `I`/proper-noun dictionary, no new model. Gets you "After early nightfall …" from "AFTER EARLY NIGHTFALL …" with ~20 lines and zero download. Worse than option 1 but immediate.
4. **Nemotron-speech-streaming-en 0.6b** if 650 MB is acceptable: sentence case, RTF 0.23, no punctuation. Not recommended over Kroko.

Do **not** expect to find a streaming EN model that is simultaneously (a) ≤100 MB, (b) 320 ms chunk, and (c) naturally mixed-case. As of 2026-12-07 no such artifact exists in the sherpa-onnx ecosystem — the 2026 cased models are all 0.6 B NeMo/Nemotron (650 MB), and every small icefall EN streaming model is LibriSpeech-uppercase.

---

## 6. Uncertainties / not verified

- The 80 ms and 480 ms NeMo fast-conformer variants were only inspected at the vocabulary level (identical 1025-line all-lowercase `tokens.txt`, 11896 B — same file for all three chunk settings); only the 1040 ms variant was actually decoded.
- Nemotron-3.5 multilingual streaming (`…-2026-06-11`) not benchmarked — its upstream support PR #4141 is still open, so it may not be usable from the pinned 2.0.3 Rust crate.
- RTF numbers are from `sherpa-onnx` **Python** wheel 2.0.3 on this Mac, 4 CPU threads, greedy search, whole-file feed (not the app's chunked loop). The native Rust path should be comparable but was not measured.
- Licensing of the `csukuangfj2` NeMo/Nemotron repacks was not checked — NVIDIA's Nemotron/Parakeet terms would need review before bundling.
- Kroko "CC-BY-SA" is read from the Banafo README text; the HF metadata is broken (`license_name: test`, empty LICENSE). No lawyer-level confirmation.
- The truecasing model's behaviour on **partial/streaming** captions (short, growing prefixes) was not tested — only full sentences. Short prefixes are likely to be noisier.
- `parakeet-unified-en` casing inconsistency was observed on 2 samples only; 1 mixed-case, 1 lowercase. Real-world rate unknown.

---

## Sources

- Empirical runs: local venv, `sherpa-onnx==2.0.3`, model files pulled from HF `resolve/main`, decodes of `test_wavs/0.wav`, `1.wav` from the models' own repos (2026-12-07).
- `tokens.txt` + `test_wavs/trans.txt` inspection: https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26 (and `-2023-06-21`, `-en-kroko-2025-08-06`, `-streaming-conformer-en-2023-05-09`, `-en-2023-02-21`)
- Issue: **https://github.com/k2-fsa/sherpa-onnx/issues/3621** — "[BUG] sherpa-onnx should be consistent for the character case of the output"
- PR: **https://github.com/k2-fsa/sherpa-onnx/pull/3771** — "fix(asr): stop forcing lowercase in mic and ALSA display (#3621)"
- Issue: **https://github.com/k2-fsa/sherpa-onnx/issues/2568** — "Need EN online punctuation + truecasing on-device"
- Issue: **https://github.com/k2-fsa/sherpa-onnx/issues/2570** — "Models for Text Post-Processing" (answer: truecasing not supported)
- PR (open): **https://github.com/k2-fsa/sherpa-onnx/pull/4141** — "Add multilingual Nemotron Labs Unified ASR streaming support"
- Punctuation/truecasing model docs: https://k2-fsa.github.io/sherpa/onnx/punctuation/pretrained_models.html#sherpa-onnx-online-punct-en-2024-08-06
- Edge-Punct-Casing: https://github.com/frankyoujian/Edge-Punct-Casing · paper https://arxiv.org/abs/2407.13142
- Rust crate punctuation API: `sherpa-onnx/rust/sherpa-onnx/src/online_punctuation.rs` (crate v2.0.3) · example `rust-api-examples/examples/online_punctuation.rs`
- sherpa-onnx source at HEAD `f6167731` (2026-12-07): `csrc/online-recognizer.h` (no case option), `csrc/online-transducer-model.cc` (model_type dispatch), `csrc/online-transducer-nemo-parakeet-unified-model.cc` (kStreamingModelType = `nemo_parakeet_unified_streaming`), `c-api-examples/asr-microphone-example/c-api-alsa.cc` (pre-PR-3771 `std::tolower`)
- Docs model tables: https://k2-fsa.github.io/sherpa/onnx/pretrained_models/online-transducer/zipformer-transducer-models.html · https://k2-fsa.github.io/sherpa/onnx/pretrained_models/small-online-models.html · https://k2-fsa.github.io/sherpa/onnx/nemo/index.html
- icefall LibriSpeech scoring uses `.upper()`: https://github.com/k2-fsa/icefall/blob/master/egs/librispeech/ASR/zipformer/decode.py
- 2026 NeMo/Nemotron streaming repacks: https://huggingface.co/csukuangfj2 (models `sherpa-onnx-nemotron-speech-streaming-en-0.6b-*`, `sherpa-onnx-nemo-parakeet-unified-en-0.6b-*streaming*`, `sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-*`)

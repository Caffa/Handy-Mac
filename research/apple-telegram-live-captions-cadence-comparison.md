# Live Voice Caption Cadence: Telegram (tinyasr + server ASR) vs Apple Dictation vs Handy's Kroko re-decode

Researched 2026-12-07. Extends (does not duplicate) `research/telegram-live-dictation-mechanism.md` and `research/kroko-live-caption-cadence-investigation.md`. Question: how do Telegram and Apple produce live captions, at what update cadence, and is anything architecturally better available to a local ONNX setup than Handy's 300 ms full re-decode of a 15 s window (Kroko Zipformer, 1.28 s encoder chunks)?

## TL;DR

- **Telegram's new live dictation (13.3+, Premium, on-device "tinyasr") re-decodes its open sentence every 0.32 s of new speech** — the same design pattern Handy uses (periodic full re-decode), at essentially the same cadence as Handy's 300 ms wall-clock passes. Its finalization rule (1.5 s more audio + two agreeing re-decodes) is a display-stability policy, not extra speed. Verified from the vendored tinyasr guide in Telegram-iOS master.
- **Apple's Dictation (and SpeechAnalyzer/SpeechTranscriber/DictationTranscriber) is on-device streaming ASR with a two-tier result model: "volatile" guesses delivered "almost as soon as they're spoken", finalized per segment** (WWDC25 session 277 wording). **Apple publishes no cadence number** — no official interval exists in the public record. The mechanism is segment-commit + volatile rewrite, not a faster wall-clock loop than ~300 ms.
- **No mechanism in the public record beats ~300 ms for local on-device partials.** tinyasr ≈ 0.32 s; Handy ≈ 0.30 s. The real architectural differences are (1) tinyasr's streaming encoder emits tokens at sub-second cadence underneath the re-decode loop, while Kroko's ONNX export quantizes new tokens to 1.28 s, and (2) tinyasr re-decodes only the *open sentence* (cost shrinks as text finalizes), while Handy re-decodes a fixed 15 s window (constant cost). Both are addressable without abandoning sherpa-onnx.

---

## (a) Telegram — two mechanisms, two cadences

### (a.1) Received-voice-message transcription (old, server-side)

- Official API doc: https://core.telegram.org/api/transcribe — client calls `messages.transcribeAudio`; response carries a `pending` flag and partial `text`; further text arrives via `updateTranscribedAudio` updates with the same `transcription_id` until `pending` clears. Trial quotas for non-Premium come from server config (`transcribe_audio_trial_weekly_number`, `transcribe_audio_trial_duration_max`; Oct 2026 snapshots: 300 s max length, 0–2 per week — gramnews.org).
- **Partial-update cadence: not published.** The API defines push updates but no interval; the server ASR model itself has never been publicly documented. Treat any specific number as unverified.
- Sources: https://core.telegram.org/api/transcribe · https://core.telegram.org/method/messages.transcribeAudio · https://gramnews.org/articles/telegram-android-voice-to-text-before-sending

### (a.2) Live dictation during recording (13.3+, on-device tinyasr) — verified numbers

Primary source: `third-party/tinyasr/CLAUDE.md` on Telegram-iOS master (fetched 2026-12-07), cross-checked against https://github.com/dkaraush/tinyasr README. This *confirms and sharpens* the numbers in `research/telegram-live-dictation-mechanism.md` (§3), which were from the same file at an earlier read:

- **Re-decode cadence: the open sentence is re-decoded every 0.32 s of new speech** (was 2.5 s before the version-3/5a2c076 bump, 2026-11-21), "capped by the gap rule at about a third of the audio's time".
- **Adaptive wall-clock pacing:** "a session re-decodes the open sentence again after twice the audio its last re-decode took" (`session.rs`) — i.e. on a slow device the effective cadence stretches; partials "depend on the wall clock". Handy's fixed 300 ms is *more* aggressive in wall-clock terms on this machine.
- **Finalization: a word is final only after 1.5 s more audio AND two re-decodes that agree** ("so they stay dimmed longer"); stream finish / file end run one more end-of-turn pass; a cut-off last sentence gets "…" appended.
- **Streaming base:** Zipformer2 models with **RNN-T and TDT transducer** heads, stateless or LSTM-hybrid decoders, greedy or beam-4; live mode = streaming decode + open-sentence re-decodes. int4 weights stay int4 in memory (~46 MB loaded / ~38 MB file); runtime-selected `i8mm`/`dotprod`/NEON kernels; GCD parallel-for pinned to performance cores (n = `hw.perflevel0.physicalcpu`, 2 on iPhone, 6 on M5 Max).
- **Model provenance (previously unverified, now confirmed):** models trained primarily on **YODAS v3** (ESPnet, CC BY 3.0, CC-licensed YouTube audio); VAD is Silero; library + model files are **GPL-3.0-or-later** since 2026-11-21. Streaming WER (FLEURS EN): 10.46 greedy streaming / 7.62 beam-4 second pass.
- Pack system: `.tzf` per-language packs listed by the server via `messages.getTranscriptionModels` (en-ru-uk, en-es-it-pt, uz, ar + 11 dialects, id-ms, fr-de, zh, tr-az, hi-mr-ur, pl-cs-sk, bg-sr-hr-bs-sl-mk, ko, en-fa, en-km); Apple recognizers are only a stand-in while a pack downloads ("the audio never leaves the phone").

Sources: raw.githubusercontent.com/TelegramMessenger/Telegram-iOS/master/third-party/tinyasr/CLAUDE.md · https://github.com/dkaraush/tinyasr · https://core.telegram.org/api/transcribe

## (b) Apple Dictation — on-device streaming ASR, two-tier results, cadence unpublished

- **Where it runs:** Apple's official Siri/Dictation & Privacy doc: "your device will indicate in Siri Settings or Keyboard Settings whether the things you say are processed on your device and not sent to Apple"; processing happens on device "whenever possible". On Apple Silicon Macs / recent iPhones dictation is on-device (Neural Engine per third-party writeups; Apple does not publish the accelerator split). Server fallback exists for unsupported languages/devices.
- **Public API shape (iOS 26 / macOS 26):** `SpeechAnalyzer` + `SpeechTranscriber` ("appropriate for normal conversation") and **`DictationTranscriber`** — officially "a speech-to-text transcription module that's **similar to system dictation features** and compatible with older devices" (developer.apple.com/documentation/speech/dictationtranscriber). Modules share one engine; audio enters as `AsyncStream<AnalyzerInput>`; results come out as an AsyncSequence of `Result { text: AttributedString, isFinal, audioTimeRange }`.
- **The cadence-relevant mechanism (WWDC25 session 277):** with `reportingOptions: [.volatileResults]` you get immediate rough results — *"delivered almost as soon as they're spoken but they are less accurate guesses. However, the model improves its transcription as it gets more audio"*, with "better iterations of that result over the next few seconds". `DictationTranscriber` additionally supports **`.frequentFinalization`**. Each result is either final (append) or volatile (**replace** the volatile tail) — the same finalized/volatile two-string contract Telegram's `DictationTranscript` uses and Handy's committed/tentative uses.
- **Numbers: none official.** Apple does not publish a partial-result interval for Dictation or SpeechTranscriber. Public anecdotes: an Apple dev forum user measured ~2.1 s from end-of-audio to finalized transcript for a short clip (forums thread 794720 — single measurement, includes startup cost). Telegram's engineers, in their own stand-in code, treat Apple's `DictationTranscriber` as adequate to *replace* their stand-in for dictation — i.e. its live behavior is in the same class as tinyasr's, not an order of magnitude faster.
- **Architecture: unpublished.** No Apple paper describes the dictation model. What can be said from API semantics: it is a *segmented streaming* transcriber — volatile text streams continuously and rewrites, then segments finalize (isFinal), with per-word audio-time-range attributes. Inference (flagged as such): the "almost as soon as spoken" volatile tail implies the underlying model emits hypotheses at token/frame cadence with state carried forward — a streaming encoder — with a separate slower refinement/finalization layer. There is no public evidence Apple re-decodes a multi-second window per partial.

Sources: https://support.apple.com/en-us/HT210657 · https://developer.apple.com/documentation/speech/speechtranscriber · https://developer.apple.com/documentation/speech/dictationtranscriber · https://developer.apple.com/videos/play/wwdc2025/277 · https://developer.apple.com/forums/thread/794720 · https://dev.to/simple_memo/ios-26-speechanalyzer-what-i-learned-wiring-it-to-a-mic-f7p · background: https://swiftcrafted.dev/article/speechanalyzer-speechtranscriber-ios-26-swift · https://emrldlabs.com/blog/speechanalyzer-on-device-transcription-ios-26/

## (c) Comparison with Handy (Kroko + 300 ms re-decode passes)

Handy's measured setup (from `research/kroko-live-caption-cadence-investigation.md` + learning-log 2026-12-07): Kroko EN streaming Zipformer ONNX ships `T = 141`, `decode_chunk_len = 128` at 10 ms frames → live tokens arrive in ~1.28 s bursts; compensation = re-decode of the last 15 s window every ~300 ms on a separate thread (`PASS_TAIL_PAD_SECONDS = 1.5` fix, dfb03d89) → measured: first word at 400 ms of speech, max display gap 600 ms, ~2-pass (600 ms) correction latency for committed words. Kroko fp32 RTF 0.025 on this machine (compute is not the bottleneck).

### Cadence table (display of new text, best public evidence)

| System | Partial mechanism | Cadence | Finalization |
|---|---|---|---|
| Telegram server ASR (received msgs) | server push updates | unpublished | server-side, single final |
| Telegram tinyasr live dictation | streaming decode + open-sentence re-decode | **every 0.32 s of new speech** (adaptive: next after 2× decode time) | +1.5 s audio & 2 agreeing passes |
| Apple Dictation / DictationTranscriber | volatile results, rewritten per segment | **unpublished** ("almost as soon as spoken") | segment-final + `.frequentFinalization` |
| Handy Kroko | full 15 s re-decode passes | **every ~300 ms wall-clock** (display gap ≤600 ms) | pass install + reach-bounded merge |

**Handy's wall-clock cadence is at or above parity with everything published.** tinyasr's 0.32 s is audio-time-gated and stretches on slow devices; Handy's 300 ms is fixed and this machine decodes 40× faster than realtime.

### The actual architectural gaps (and whether they're fixable locally)

1. **Token-emission granularity of the base streaming model.** tinyasr's Zipformer2 streaming encoder emits transducer tokens as audio streams in; the 0.32 s re-decode is a *stability* layer on top of an already-streaming tail. Kroko's ONNX export (`decode_chunk_len = 128`) only produces new tokens every 1.28 s, so all Handy's visible cadence comes from the re-decode loop. Fixable locally: ship/choose a smaller-chunk export. The k2-fsa reference English streaming Zipformer (`sherpa-onnx-streaming-zipformer-en-2023-06-26`) ships `chunk-16-left-128` exports — 16 encoder output frames ≈ 640 ms at the standard icefall 40 ms output frame shift (ms conversion derived, not stated verbatim in docs; recipes for the earlier 2023-02-21 variant used `--decode-chunk-len 32` = 1280 ms). Xiaomi/pkufool's streaming Zipformer explicitly exports 320/640/1280 ms latency variants. So a ~320–640 ms streaming chunk is available off-the-shelf in sherpa-onnx today — the trade is WER (Kroko's accuracy advantage comes partly from the bigger decode context). Sources: https://github.com/k2-fsa/sherpa/blob/master/docs/source/onnx/pretrained_models/online-transducer/zipformer-transducer-models.rst · https://pkufool.github.io/zipformer/en/models/
2. **Re-decode scope.** tinyasr re-decodes the *open sentence only* — per-pass cost shrinks as sentences finalize. Handy re-decodes a fixed 15 s window every pass — constant cost, but it buys cross-sentence error correction. Shrinking the window to the open sentence (once commits are solid) would cut per-pass cost ~linearly and let the cadence tighten further on weaker machines.
3. **Nothing beats ~300 ms in the public record for local.** The re-decode-and-agree pattern is the published state of the art outside big-vendor closed models: whisper-streaming's LocalAgreement policy (commit text only when consecutive re-decodes agree) is the same family as tinyasr's "final after two agreeing re-decodes" (Macháček et al. 2023, https://arxiv.org/abs/2307.14743). Apple's speed impression comes from token-level volatile streaming + fast segment commits, not from a faster loop than 300 ms — and its real cadence is unpublished.
4. **Display, not decode, is Handy's remaining lever:** measured ~600 ms correction latency = one 300 ms pass in flight + one install. Overlapping passes (tinyasr runs re-decodes on the calling thread between steps; Handy already runs passes on a separate thread) or installing partial pass results as they're ready would halve visible correction latency without any model change.

### Unverified / flagged

- Apple's internal dictation model architecture and any partial-result interval: unpublished; statements above are API-semantics-level only.
- Telegram server-side partial update interval: unpublished.
- chunk-16 → 640 ms conversion: derived from the standard icefall output frame shift; Kroko's own numbers come from local model metadata (solid).
- WWDC25 quotes are from the session video transcript (search snippets) + the official session page; wording preserved.

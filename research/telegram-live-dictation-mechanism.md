# Telegram Live Voice-Message Dictation — Mechanism Research

Researched 2026-12-05 from the official Telegram-iOS / DrKLO-Android / tdesktop repos (master/dev branches) + news coverage. Question: how does Telegram's new during-recording live transcription (text in the input field, confirmed words black, interim words blue, timer + waveform + Cancel) work, and can the UX be replicated in a macOS desktop app?

## TL;DR

The feature ("Dictation", shipped in Telegram 13.3, ~Nov 23 2026, Premium-gated) is **fully on-device**. The primary engine is Telegram's **own in-house ASR: "tinyasr"** (Rust, Zipformer2 streaming models, ~38 MB int4 packs) + **"tinylid"** (tiny language identifier), with model packs downloaded once from Telegram servers via a new MTProto method `messages.getTranscriptionModels`. Apple's Speech frameworks serve only as an on-device stand-in while a pack downloads. Audio never leaves the device. This is architecturally different from Telegram's old received-voice-message transcription, which is server-side.

## 1. On-device vs server-side — CONFIRMED ON-DEVICE

Evidence (from official source, `TelegramMessenger/Telegram-iOS` master):

- `submodules/TelegramUI/Components/Chat/ChatInputDictation/Sources/ChatInputDictationAppleRecognizers.swift`, header comment: "Apple's recognizers as the on-device stand-in … **Apple is never a route** … **The audio never leaves the phone**". iOS 26+: SpeechAnalyzer `DictationTranscriber` used only if Apple's locale model is already installed (`AssetInventory.status == .installed`; never requests download); needs no Speech Recognition permission. Else `SFSpeechRecognizer` only with `requiresOnDeviceRecognition = true` and only if permission already granted ("dictation never asks for it").
- `third-party/tinyasr/CLAUDE.md`: "Our on-device speech recognizer (Rust, Zipformer2 …), vendored as the submodule … The composer's dictation and on-device message transcription use it, instead of Apple's recognizers, for every language a server pack lists." Upstream: https://github.com/dkaraush/tinyasr (verified exists: "Rust library for running small Zipformer models, trained for speech recognition on device", pushed 2026-12-05).
- Engine: `submodules/TelegramUI/Components/Chat/ChatInputDictationEngine/` — `TinyASR.swift` ("model pack, as the server lists it (`messages.getTranscriptionModels`)"), `TinyASRRecognizer.swift`, `TinyLIDModel.swift` (language ID), `SpeechRouting.swift`, `SpeechModelCatalog.swift`, `SpeechModelLibrary.swift`, `DictationCoordinator.swift`.
- Packs: `.tzf` files named by languages — `en-ru-uk`, `en-es-it-pt`, `en-fa`, `en-km`, `uz`, `ar` (11 dialects), `id-ms`, `fr-de`. int4 weights, ~38 MB model / 46 MB loaded, NEON `i8mm`/`dotprod` integer kernels, GCD parallel-for pinned to performance cores.
- News corroboration: Durov (Dec 2, 2026, per sayvelio.com) "voice messages turned into text right on the device"; aigency.michaelkokin.com: "Speech recognition can happen directly on the device, without sending audio to a server."
- Old received-message transcription remains server-side; tinyasr now also powers an optional **on-device** path for received messages (`MessageTranscriber.swift`, `LocalMessageTranscriptionGate.swift`, `MessageTranscriptionScheduler.swift`).

## 2. Source files / classes (official repos)

iOS (`TelegramMessenger/Telegram-iOS`, master):
- Engine: `submodules/TelegramUI/Components/Chat/ChatInputDictationEngine/Sources/` — `DictationCoordinator.swift`, `DictationRecognizing.swift` (protocol: append/finish/cancel + callbacks), `DictationTranscript.swift`, `DictationWordTimes.swift`, `TinyASR*.swift`, `DictationStandInLocale.swift`, `SpeechModelCatalog/Library/Store`.
- UI + stand-in: `submodules/TelegramUI/Components/Chat/ChatInputDictation/Sources/` — `ChatInputDictationAppleRecognizers.swift` (`AnalyzerRecognizer`, `SpeechFrameworkRecognizer`), `ChatInputDictationSession.swift` (`transcriptUpdated: (transcript, replacesText) -> Void`), `ChatInputDictationTextEffect.swift` (color runs), `ChatInputDictationLiveCard.swift` (glow, word-glide, caret), `ChatInputDictationRecordMoreButton/StopButton/…`.
- Native lib: `third-party/tinyasr/`, `third-party/tinylid/`.
- Feature flag: `TelegramUIPreferences/Sources/ExperimentalUISettings.swift` → `localTranscription` (default false; "Force SpeechAnalyzer" debug flag removed 2026-11-25).

Android (`DrKLO/Telegram`, master, at 13.4.4): package `TMessagesProj/src/main/java/org/telegram/ui/Dictation/` — `Dictation.java`, `DictationAsr.java` (JNI to the same tinyasr), `DictationLid.java`, `DictationModels.java`, `DictationTranscript.java`, `DictationTextAnimator.java`, `DictationController.java`, `LiveCaptions.java`, plus `TlGen_TranscriptionModel.kt` (MTProto `TranscriptionModel` type). (GitHub code *search* returned 0 hits — index lag; verified via git trees API.)

Desktop (`telegramdesktop/tdesktop`, dev): `Telegram/SourceFiles/speech/` — `speech_native.h` (extern `tinyasr_models`, `tinyasr_session`, `TinylidModel`; `LoadRecognizer`, `RecognitionSession`), `speech_catalog.cpp` (parses `MTPVector<MTPTranscriptionModel>` lists from appConfig, downloads packs via media), `speech_recognizer.h` (`Recognizer` with `text()`, `units()` word timings, `language()`, `detect()`), `speech_routing.h/store.h`, settings `settings_dictation.cpp`; live text during recording in `history/view/controls/history_view_voice_live_text.cpp` + `history_view_voice_record_bar.cpp`. Changelog: "Speak a voice message and send it as text with Dictation."

## 3. Streaming mechanics (confirmed from code)

- Core type `DictationTranscript { finalized: String; volatile: String; segments: [NSRange + start/end seconds] }` — **finalized = black text, volatile = blue interim tail**; `text = finalized + volatile`.
- tinyasr live session (`third-party/tinyasr/CLAUDE.md`, version 6, 2026-11-24): the open sentence is **re-decoded every 0.32 s of new speech** (latency ≈ 0.32 s + decode); a word is **final only after 1.5 s more audio and two re-decodes that agree** ("so they stay dimmed longer"); end-of-turn head may append "…". 16 kHz mono f32 PCM appended incrementally; per-word timings (`TinyASRTranscriptBuilder`, `TranscriptionWordTimings`) drive word-level highlight/glow.
- Apple stand-in path: `DictationTranscriber(locale:, transcriptionOptions: [.punctuation], reportingOptions: [.volatileResults, .frequentFinalization], attributeOptions: [.audioTimeRange])`, results consumed from `transcriber.results` AsyncSequence; `isFinal` appends to `finalized`, else becomes `volatile`. `SFSpeechRecognizer` fallback: `shouldReportPartialResults = true`; partial results re-read the whole utterance so only the last word is treated as volatile (`splitLastWord`).
- Recognizer switch (e.g. stand-in → tinyasr after pack download, or language change): coordinator **replays the whole capture** into the new recognizer and replaces composer text (`DictationTranscript(finalized: text, volatile: "")` with `replacesText`).
- UI (`ChatInputDictationTextEffect.swift`): paints `ChatInputDictationTextColorRun` over composer text — volatile tail in accent color (default blue), each UTF-16 unit **"cooling" from accent to base text color** once finalized, plus a light-sheen sweep and word-glide animations. Colors are theme-derived (`inputPanel.primaryTextColor` / `panelControlAccentColor`), not hardcoded.

## 4. Platform spread

- iOS 13.3: swipe mic → "→A" icon; Android 13.3: swipe up to lock icon; auto-offered if contact disabled voice messages. Premium-only on all platforms (news: tafs.uz, aigency.michaelkokin.com). Desktop: shipped in tdesktop changelog ("Speak a voice message and send it as text with Dictation"). Same mechanism everywhere: tinyasr/tinylid packs from `messages.getTranscriptionModels`; Android via JNI, Desktop via the C API directly.
- tdesktop also gained live captions in calls/videos (same 13.3 wave).

## 5. Speculation / unverified — flagged

- **Premium gating/rollout**: news says Premium-only; the iOS `localTranscription` experimental flag defaults false. Exact server-config key that enables it per user was not traced (high confidence server-gated, unverified detail).
- **Native macOS (Swift) Telegram client**: closed source — unverified whether/how it ships this; tdesktop (C++/Qt) confirmed.
- tinyasr model provenance (trained in-house vs fine-tuned from k2/icefall Zipformer checkpoints) not verified beyond "Zipformer2".
- Latency numbers (0.32 s cadence / 1.5 s finalize) are from the tinyasr changelog comment, not measured.

## Replication guidance for the macOS app (Handy)

Two viable paths, both matching the Telegram UX:
1. **macOS 26+ SpeechAnalyzer/SpeechTranscriber** — on-device, `reportingOptions: [.volatileResults, .frequentFinalization]` gives exactly the volatile/final split; render volatile tail in accent color, cool to base on finalize. No permission prompt needed for DictationTranscriber per Apple docs (as cited in Telegram's own comment). Back-deploys to macOS 15 via back-deployment binaries (Apple; verify).
2. **Self-hosted tinyasr** (Rust, zipformer2) for custom languages/control — see dkaraush/tinyasr.

Key UI contract to copy: `finalized`/`volatile` two-string transcript + per-word time ranges; append-only audio in; replay-on-recognizer-switch; word-level "cooling" color animation rather than hard swaps.

## Links

- https://github.com/TelegramMessenger/Telegram-iOS (master) — paths in §2
- https://github.com/dkaraush/tinyasr (tinyasr upstream, Rust/Zipformer)
- https://github.com/DrKLO/Telegram (master) — `ui/Dictation/`
- https://github.com/telegramdesktop/tdesktop (dev) — `Telegram/SourceFiles/speech/`, `history_view_voice_live_text.cpp`
- News: https://tafs.uz/en/2026/11/23/telegram-13-3-voice-input-for-text-messages-and-live-captions-in-calls ; https://aigency.michaelkokin.com/en/news/telegram-voice-dictation-13-3 ; https://sayvelio.com/guides/telegram-voice-to-text
- SpeechAnalyzer background: https://swiftcrafted.dev/article/speechanalyzer-speechtranscriber-ios-26-swift ; https://emrldlabs.com/blog/speechanalyzer-on-device-transcription-ios-26

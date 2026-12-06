# D4 — Joined words in live captions: investigation state

**Status:** SOLVED (2026-12-06)
**Date:** 2026-12-05
**Related:** `learning-log.md` (D4 entry, 2026-12-05), `research/sherpa-onnx-api-and-models.md`, `research/telegram-live-dictation-mechanism.md`

## Symptom

User reports words joining together in live captions at clause boundaries.
Not reproducible on demand yet.

## What was ruled out (with evidence)

1. **sherpa frozen-prefix construction (`src-tauri/src/sherpa/protocol.rs`
   `snapshot()` join)** — words are joined with `" "` over per-word texts;
   the two-clause repro (`src-tauri/tests/d4_joined_words_repro.rs`) shows
   the final committed word list is exactly 2× the clause's words with
   clean single-space joins. Not the defect on this input.
2. **Final chunk join (`audio_toolkit/chunking.rs`
   `join_transcripts_with_spans`)** — known-good on spaced scripts (its own
   unit tests) and clean in the repro's batch output.
3. **transcribe-cpp `StreamText::full` concat** — repro's finalize path
   produced clean full text (whisper small; the sherpa engine does not use
   `StreamText::full` at all).

## Instrumentation in place

`[D4-TRACE]` debug-level logs (active under `--debug`), all escaped
reprs, lazy-formatted:

- `emit_stream_text` (`managers/transcription.rs`): raw committed/tentative
  + word count, before voice-insert splicing.
- transcribe-cpp finalize arm: the engine's `full` vs `committed` vs
  `tentative` — a phantom space between committed and tentative shows
  directly in `full`.
- `join_chunks_with_spans`: per-chunk input texts vs the joined final text
  (multi-chunk join AND single-chunk passthrough).

Next real-world capture: run the app with `--debug`, reproduce the joined
words, grep the log for `[D4-TRACE]` and compare the escaped pieces at the
defect timestamp.

## Open hypothesis (untested here)

**VAD silence stripping in the FINAL batch Parakeet text.** Only
speech-classified frames reach the Parakeet model on the final batch path,
so a clause boundary whose inter-clause silence was VAD-trimmed presents
the model two clauses as one contiguous utterance — a boundary word could
be merged by the model's decoder. This machine has no Parakeet GGUF
installed (only `ggml-small.bin`), so the hypothesis could not be
exercised. To test: install the Parakeet model, replay a two-clause WAV
with VAD on/off, compare the batch text reprs.

## Root cause (confirmed 2026-12-06)

**Kroko vocab lacks word-initial pieces for many words** (no `▁j`, no
`jewel*`, no `chunk*`), so "a jewelry" tiles as `▁a` + a standalone `▁`
marker (token id 13) + bare pieces. Both token→word folding sites —
`StreamProtocol::ingest` (`sherpa/protocol.rs`) and `parse_candidates`
(`sherpa/revise.rs`) — dropped the standalone `▁` and glued the bare
pieces onto the previous word → "ajewelry". Deterministic: joins occur
exactly at words whose first piece lacks a `▁` variant. Finals stayed
clean (separate Parakeet batch path).

Evidence: recording 59944 `[D4-TRACE]` logs (2026-12-06 15:28 UTC) —
tentative `"We passed by ajewelry shop and"` while the final passthrough
was clean; "giveschunks" and "girlfriendjewelry" in the same window.

Fix: the standalone `▁` now records a pending word start (earliest wins)
in both folding sites; the next bare piece materializes a new WordTiming
at the marker ts; a word-initial piece supersedes it; cleared at harvest
+ both revise retirement sites, NOT on NoChange paths. 5 regression tests
added (incl. the exact jewelry token sequence).

The old "VAD silence stripping" hypothesis above was wrong — retired.

Note for future: prior repro/tests were clean because every fixture used
`▁`-prefixed tokens only; the standalone-`▁` spelling never appeared.

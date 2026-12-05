//! In-process streaming ASR powered by the official `sherpa-onnx` Rust crate
//! (Kroko EN streaming Zipformer today). Lives behind the existing
//! live-captions streaming seam (`TranscriptionManager`'s `StreamRouter` /
//! `StreamCmd` channel) — Moonshine batch output, voice-insert tokens, and
//! existing live captions are untouched: Moonshine ids never enter this
//! module (see `ModelManager::is_sherpa_model`).
//!
//! Layout:
//! - [`engine`] — thin wrapper over `sherpa_onnx::OnlineRecognizer` that
//!   turns fed PCM into committed/tentative snapshots with word timings.
//! - [`protocol`] — pure committed/tentative state machine (no ONNX), so the
//!   endpoint-harvest-reset bookkeeping is unit-testable without a model.
//!
//! Live captions finalize text stays display-only (the batch path is unchanged
//! by design; see `actions/transcribe.rs`). M3 will add the periodic
//! full-context re-decode pass that upgrades the tentative tail.

#[cfg(target_os = "macos")]
pub mod engine;
#[cfg(target_os = "macos")]
pub mod protocol;

/// Whether the sherpa streaming engine is compiled in. Placeholder gate for
/// future settings toggles — always true while the macOS-only module is built.
pub fn sherpa_enabled() -> bool {
    true
}

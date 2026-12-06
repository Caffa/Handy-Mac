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
//! - [`redecode`] — the off-thread re-decode pass runner (job/result
//!   channels + pass thread) and the pure apply/drop gates every completed
//!   pass must clear before its reading touches the protocol.
//!
//! Live captions finalize text stays display-only (the batch path is unchanged
//! by design; see `actions/transcribe.rs`). The periodic full-context
//! re-decode pass (also in `engine`, see `sherpa::revise`) acts as a
//! REVISER over the last ~15 s revision horizon: the live stream owns the
//! open segment's display (cadence = model chunk cadence), while a pass may
//! still correct committed words inside the horizon — committed text is
//! final once it leaves that window, and while it is inside, a re-decode
//! pass may still fix it.

#[cfg(target_os = "macos")]
pub mod engine;
#[cfg(target_os = "macos")]
pub mod protocol;
#[cfg(target_os = "macos")]
pub mod redecode;

/// Whether the sherpa streaming engine is compiled in. Placeholder gate for
/// future settings toggles — always true while the macOS-only module is built.
pub fn sherpa_enabled() -> bool {
    true
}

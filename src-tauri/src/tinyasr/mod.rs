//! EXPERIMENTAL tinyasr live engine (Telegram's `tinyasr` crate) behind the
//! same committed/tentative display seam the sherpa engine feeds.
//!
//! macOS only (mirrors the `sherpa` module): the model registry entry is
//! gated identically, so off-macOS builds never compile this or link the GPL
//! code at all. Display output flows through [`crate::sherpa::protocol`]'s
//! [`StreamSnapshot`], so the transcription manager's preview pipeline is
//! shared unchanged with the sherpa worker.

pub mod engine;

#[cfg(test)]
mod mapping_tests;

/// Whether this model id belongs to the tinyasr registry family. Pure so the
/// model registry can consult it without touching the gated engine module.
pub(crate) fn is_tinyasr_model_id(model_id: &str) -> bool {
    model_id.starts_with("dkaraush/tinyasr-")
}

//! Voice insert: inject externally submitted text tokens into a running
//! transcription.
//!
//! Module layout:
//! - [`splice`] — pure anchor/splice math (no Tauri deps), unit-tested.
//! - [`live_placement`] — live-caption placement from stream word timings.
//! - [`registry`] — per-recording token buffer owned outside the coordinator.
//! - [`server`] — localhost HTTP server (Phase 1).

mod live_placement;
pub mod registry;
pub mod server;
pub mod splice;

pub use live_placement::splice_display_with_words;
pub use registry::VoiceInsertRegistry;
pub use splice::{splice_display, splice_tokens, splice_tokens_with_timeline};

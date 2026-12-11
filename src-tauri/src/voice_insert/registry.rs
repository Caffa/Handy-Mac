//! Per-recording buffer of externally inserted voice tokens.
//!
//! The registry is owned outside the transcription coordinator: the actions
//! hook `begin`/`finalize`/`take_final` into the recording lifecycle, while
//! the live-captions emitters and the HTTP server only ever touch the
//! current active session. It is self-cleaning — `begin` replaces any
//! previous (stale) session, so cancel/timeout/USB-cycle leftovers never
//! leak into the next recording.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use log::debug;
use parking_lot::Mutex;

use crate::audio_toolkit::audio::CaptureControl;
use crate::audio_toolkit::constants;
use crate::logging::SessionId;
use crate::managers::transcription::StreamWordTiming;

use super::live_placement::splice_display_with_words;
use super::splice::{AnchorTotals, InjectedToken};

/// Error returned when a token insert cannot be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryError {
    /// No unfinalized recording is active (idle, already finalized, or
    /// stale).
    NotRecording,
    /// The per-session token buffer is full.
    BufferFull,
}

/// Hard cap on tokens buffered per recording. Bounds the splice cost and
/// the per-emission `tokens_for_display` clone; inserts past it answer
/// HTTP 413.
pub const MAX_TOKENS_PER_SESSION: usize = 256;

/// The latest raw (pre-splice) display text pair the emit paths saw: the
/// committed prefix and the tentative tail exactly as the engines produced
/// them, plus the word timings that go with them (when the engine produced
/// timings — same clock as `InjectedToken::stream_anchor_ms`). The insert
/// path re-splices this base with all tokens so a refresh after an insert
/// stays idempotent — storing spliced text would double-insert on the next
/// record.
struct DisplayBase {
    committed: String,
    tentative: String,
    words: Option<Vec<StreamWordTiming>>,
}

/// One active (or just-finalized) recording's token buffer.
struct Active {
    session_id: SessionId,
    started_at: Instant,
    tokens: Vec<InjectedToken>,
    /// `Some` once `finalize` froze the anchors; acts as the finalized flag.
    totals: Option<AnchorTotals>,
    /// The recording's capture control, when the action layer resolved one:
    /// press-time audio anchors read `processed` through it, `finalize`
    /// reads the stamped clip ms totals.
    capture: Option<Arc<CaptureControl>>,
    /// The latest raw display pair the emit paths saw (see [`DisplayBase`]).
    display_base: Option<DisplayBase>,
}

/// Shared registry managed as Tauri state (`Arc<VoiceInsertRegistry>`).
pub struct VoiceInsertRegistry {
    inner: Mutex<Option<Active>>,
    /// Monotonic max of live-display chars seen this recording. The batch
    /// fallback path re-transcribes from scratch every 2.5s, so its text
    /// lengths are non-monotonic (VAD drops silence); taking the max keeps
    /// char anchors stable.
    display_chars: AtomicUsize,
}

impl VoiceInsertRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            display_chars: AtomicUsize::new(0),
        }
    }

    /// Start tracking a new recording. Resets the display meter and replaces
    /// any previous Active (self-cleaning on cancel/timeout/USB-cycle).
    ///
    /// `capture` is the recording's capture control when the action layer
    /// could resolve one; `None` keeps the legacy display-media anchors.
    ///
    /// Ordering invariant: the meter reset happens while `inner` is held, so
    /// a concurrent `record_token` (server thread) either ran before `begin`
    /// — anchoring against the OLD session and its meter — or after it,
    /// observing meter 0. It can never install a new-session Active and then
    /// capture the previous recording's meter value.
    pub fn begin(&self, session_id: SessionId, capture: Option<Arc<CaptureControl>>) {
        let mut guard = self.inner.lock();
        self.display_chars.store(0, Ordering::Relaxed);
        *guard = Some(Active {
            session_id,
            started_at: Instant::now(),
            tokens: Vec::new(),
            totals: None,
            capture,
            display_base: None,
        });
    }

    /// Record an inserted token against the active, unfinalized recording
    /// and return the refreshed live display: the cached raw committed
    /// prefix + tentative tail re-spliced with ALL tokens (word-timed
    /// placement when the cached base carries timings). `Ok(None)` when no
    /// display base was cached yet (no emission has run since `begin`) —
    /// the caller then emits nothing rather than guessing a base. Captures
    /// the anchors: the current display char meter, the elapsed
    /// milliseconds since the recording started, and — when the recording
    /// carries an armed capture control — the press's position in the
    /// processed clip (16 kHz sample count → ms) and in the raw
    /// stream-audio the router was fed (the clock `StreamWordTiming`
    /// uses). Rejects with [`RegistryError::BufferFull`] past
    /// [`MAX_TOKENS_PER_SESSION`].
    pub fn record_token_with_refresh(
        &self,
        text: &str,
    ) -> Result<Option<(String, String)>, RegistryError> {
        let mut guard = self.inner.lock();
        let active = match guard.as_mut() {
            Some(active) if active.totals.is_none() => active,
            _ => return Err(RegistryError::NotRecording),
        };
        if active.tokens.len() >= MAX_TOKENS_PER_SESSION {
            return Err(RegistryError::BufferFull);
        }
        // Lock note: the registry mutex is held while `processed` is
        // briefly taken for a len read; no path holds `processed`
        // and then locks the registry (the capture sink and the
        // audio manager never touch the registry), so this nesting
        // stays safe. The stream counter is a plain atomic — no lock.
        let armed_capture = active
            .capture
            .as_ref()
            .filter(|capture| capture.armed.load(Ordering::Acquire));
        let clip_anchor_ms = armed_capture.as_ref().map(|capture| {
            (capture.processed.lock().len() * 1000 / constants::WHISPER_SAMPLE_RATE as usize) as u64
        });
        let stream_anchor_ms = armed_capture.as_ref().map(|capture| {
            capture.stream_fed_samples.load(Ordering::Relaxed) * 1000
                / constants::WHISPER_SAMPLE_RATE as u64
        });
        let token = InjectedToken {
            text: text.to_string(),
            chars_anchor: self.display_chars.load(Ordering::Relaxed),
            ms_anchor: active.started_at.elapsed().as_millis() as u64,
            clip_anchor_ms,
            stream_anchor_ms,
        };
        // Anchor numbers only — never the token text (privacy: the HTTP
        // body may carry personal expansions).
        debug!(
            "voice-insert: press anchors chars={} ms={} clip_ms={:?} stream_ms={:?}",
            token.chars_anchor, token.ms_anchor, token.clip_anchor_ms, token.stream_anchor_ms
        );
        active.tokens.push(token);
        // One lock covers the push and the snapshot, so a concurrent
        // emission can never splice a half-updated token list.
        Ok(active.display_base.as_ref().map(|base| {
            splice_display_with_words(
                &base.committed,
                &base.tentative,
                base.words.as_deref(),
                &active.tokens,
            )
        }))
    }

    /// Record an inserted token, discarding the refreshed display. Thin
    /// [`InsertDeps`](super::server::InsertDeps) contract wrapper — the
    /// production adapter and its test fakes now go through
    /// [`record_token_with_refresh`](Self::record_token_with_refresh), so
    /// outside `cfg(test)` only the tests still call this directly.
    #[allow(dead_code)] // trait-contract wrapper; production path uses with_refresh
    pub fn record_token(&self, text: &str) -> Result<(), RegistryError> {
        self.record_token_with_refresh(text).map(|_| ())
    }

    /// Freeze the anchor totals for this recording. After finalize, further
    /// tokens are rejected and `tokens_for_display` returns empty, but the
    /// token list stays available for `take_final`.
    pub fn finalize(&self, session_id: &SessionId) {
        let mut guard = self.inner.lock();
        if let Some(active) = guard.as_mut() {
            if &active.session_id == session_id {
                // The stop path stamps the clip ms on the capture control
                // before finalize runs; an unstamped (zero) clip degrades to
                // None so the splice falls back to the legacy anchors.
                let total_clip_ms = active.capture.as_ref().and_then(|capture| {
                    let ms = capture.final_clip_ms.load(Ordering::Acquire);
                    (ms > 0).then_some(ms)
                });
                let leading_pad_ms = active
                    .capture
                    .as_ref()
                    .map(|capture| capture.leading_pad_ms.load(Ordering::Acquire))
                    .unwrap_or(0);
                active.totals = Some(AnchorTotals {
                    total_chars: self.display_chars.load(Ordering::Relaxed),
                    total_ms: active.started_at.elapsed().as_millis() as u64,
                    total_clip_ms,
                    leading_pad_ms,
                });
            }
        }
    }

    /// Drain the finalized token buffer for this session. Returns `None`
    /// when there is nothing (no session, session mismatch, or not yet
    /// finalized). Draining removes the session, so this is single-shot.
    pub fn take_final(&self, session_id: &SessionId) -> Option<(Vec<InjectedToken>, AnchorTotals)> {
        let mut guard = self.inner.lock();
        let active = guard.as_ref()?;
        if &active.session_id != session_id {
            return None;
        }
        let totals = active.totals?;
        let active = guard.take()?;
        Some((active.tokens, totals))
    }

    /// Tokens for the live display overlay — only while a recording is
    /// active and not yet finalized.
    pub fn tokens_for_display(&self) -> Vec<InjectedToken> {
        let guard = self.inner.lock();
        match guard.as_ref() {
            Some(active) if active.totals.is_none() => active.tokens.clone(),
            _ => Vec::new(),
        }
    }

    /// Advance the display char meter. Monotonic max: batch-fallback lengths
    /// are non-monotonic, so a shorter emission never shrinks the meter.
    ///
    /// Each emit path meters exactly the text it splices into — the meter is
    /// the legacy anchor's coordinate system, so a path that ships a spliced
    /// whole-text blob meters the blob it built, while the streaming path
    /// meters the raw committed prefix it splices around.
    pub fn note_display_chars(&self, count: usize) {
        self.display_chars.fetch_max(count, Ordering::Relaxed);
    }

    /// Cache the raw (pre-splice) display text pair for the insert-path
    /// refresh, with the word timings that go with it when the engine
    /// produced them. Call sites pass exactly what they were about to
    /// emit, before any splicing: splicing is re-derivable from the raw
    /// base, but the reverse is not, so caching spliced text would
    /// double-insert tokens. The latest emission wins. No-op when no
    /// recording is active.
    pub fn note_display_base(
        &self,
        committed: &str,
        tentative: &str,
        words: Option<&[StreamWordTiming]>,
    ) {
        let mut guard = self.inner.lock();
        if let Some(active) = guard.as_mut() {
            active.display_base = Some(DisplayBase {
                committed: committed.to_string(),
                tentative: tentative.to_string(),
                words: words.map(<[StreamWordTiming]>::to_vec),
            });
        }
    }
}

impl Default for VoiceInsertRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// Tests are in a separate file to keep this module under 500 lines (repo
// precedent: `include!`-style test modules).
#[cfg(test)]
mod tests {
    include!("registry_tests.rs");
}

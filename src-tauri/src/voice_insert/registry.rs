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

use parking_lot::Mutex;

use crate::audio_toolkit::audio::CaptureControl;
use crate::audio_toolkit::constants;
use crate::logging::SessionId;

use super::splice::{splice_display, AnchorTotals, InjectedToken};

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
    /// The latest raw (pre-splice) display text pair the emit paths saw:
    /// the committed prefix and the tentative tail exactly as the engines
    /// produced them. The insert path re-splices this base with all tokens
    /// so a refresh after an insert stays idempotent — storing spliced text
    /// would double-insert on the next record.
    display_base: Option<(String, String)>,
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
    /// prefix re-spliced with ALL tokens, plus the raw tentative tail.
    /// `Ok(None)` when no display base was cached yet (no emission has run
    /// since `begin`) — the caller then emits nothing rather than guessing
    /// a base. Captures the anchors: the current display char meter, the
    /// elapsed milliseconds since the recording started, and — when the
    /// recording carries an armed capture control — the press's position in
    /// the processed clip (16 kHz sample count → ms). Rejects with
    /// [`RegistryError::BufferFull`] past [`MAX_TOKENS_PER_SESSION`].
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
        // stays safe.
        let clip_anchor_ms = active
            .capture
            .as_ref()
            .filter(|capture| capture.armed.load(Ordering::Acquire))
            .map(|capture| {
                (capture.processed.lock().len() * 1000 / constants::WHISPER_SAMPLE_RATE as usize)
                    as u64
            });
        active.tokens.push(InjectedToken {
            text: text.to_string(),
            chars_anchor: self.display_chars.load(Ordering::Relaxed),
            ms_anchor: active.started_at.elapsed().as_millis() as u64,
            clip_anchor_ms,
        });
        // One lock covers the push and the snapshot, so a concurrent
        // emission can never splice a half-updated token list.
        Ok(active.display_base.as_ref().map(|(committed, tentative)| {
            (splice_display(committed, &active.tokens), tentative.clone())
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
    /// refresh. Call sites pass exactly what they were about to emit, before
    /// any splicing: splicing is re-derivable from the raw base, but the
    /// reverse is not, so caching spliced text would double-insert tokens.
    /// The latest emission wins. No-op when no recording is active.
    pub fn note_display_base(&self, committed: &str, tentative: &str) {
        let mut guard = self.inner.lock();
        if let Some(active) = guard.as_mut() {
            active.display_base = Some((committed.to_string(), tentative.to_string()));
        }
    }
}

impl Default for VoiceInsertRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_replaces_stale_session() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        let _ = reg.record_token("old");
        reg.begin("s2".to_string(), None);
        // The stale token is gone; the new session starts empty.
        assert!(reg.tokens_for_display().is_empty());
        reg.finalize(&"s2".to_string());
        let (tokens, _) = reg.take_final(&"s2".to_string()).unwrap();
        assert!(tokens.is_empty());
    }

    #[test]
    fn begin_resets_display_meter() {
        let reg = VoiceInsertRegistry::new();
        reg.note_display_chars(500);
        reg.begin("s1".to_string(), None);
        reg.finalize(&"s1".to_string());
        let (_, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(totals.total_chars, 0);
    }

    #[test]
    fn finalize_freezes_totals_and_rejects_later_tokens() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_chars(42);
        assert!(reg.record_token("mid").is_ok());
        reg.finalize(&"s1".to_string());
        assert!(reg.record_token("late").is_err());
        assert!(reg.tokens_for_display().is_empty());
        let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].text, "mid");
        assert_eq!(tokens[0].chars_anchor, 42);
        assert_eq!(totals.total_chars, 42);
    }

    #[test]
    fn take_drains_and_clears() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        let _ = reg.record_token("a");
        reg.finalize(&"s1".to_string());
        assert!(reg.take_final(&"s1".to_string()).is_some());
        // Second take: nothing left.
        assert!(reg.take_final(&"s1".to_string()).is_none());
    }

    #[test]
    fn record_rejected_without_active_session() {
        let reg = VoiceInsertRegistry::new();
        assert_eq!(reg.record_token("nope"), Err(RegistryError::NotRecording));
    }

    #[test]
    fn token_cap_rejects_past_max() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        for i in 0..MAX_TOKENS_PER_SESSION {
            assert!(
                reg.record_token(&format!("t{i}")).is_ok(),
                "token {i} rejected early"
            );
        }
        assert_eq!(reg.record_token("overflow"), Err(RegistryError::BufferFull));
        // The buffer holds exactly the cap.
        reg.finalize(&"s1".to_string());
        let (tokens, _) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(tokens.len(), MAX_TOKENS_PER_SESSION);
    }

    #[test]
    fn record_token_immediately_after_begin_sees_meter_zero() {
        // Companion to begin()'s ordering-invariant doc: the meter reset is
        // covered by the `inner` lock, so the first token of a new session
        // always anchors at 0 chars even if the previous recording's meter
        // was already advanced.
        let reg = VoiceInsertRegistry::new();
        reg.note_display_chars(500);
        reg.begin("s1".to_string(), None);
        reg.record_token("first").unwrap();
        let tokens = reg.tokens_for_display();
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].chars_anchor, 0);
        assert!(tokens[0].ms_anchor < 5_000);
    }

    #[test]
    fn take_final_rejects_session_mismatch() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        let _ = reg.record_token("a");
        reg.finalize(&"s1".to_string());
        assert!(reg.take_final(&"other".to_string()).is_none());
        // The s1 buffer is untouched by the mismatched take.
        assert!(reg.take_final(&"s1".to_string()).is_some());
    }

    #[test]
    fn display_meter_is_monotonic_max() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_chars(100);
        reg.note_display_chars(40); // batch fallback shrink — ignored
        reg.note_display_chars(80); // still below max — ignored
        reg.finalize(&"s1".to_string());
        let (_, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(totals.total_chars, 100);
    }

    // --- Display-base cache and insert refresh ---

    #[test]
    fn record_token_refresh_splices_from_cached_base() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_base("hello world", " and counting");
        reg.note_display_chars(6);
        let refresh = reg.record_token_with_refresh("[[T]]").unwrap();
        assert_eq!(
            refresh,
            Some(("hello [[T]] world".to_string(), " and counting".to_string()))
        );
    }

    #[test]
    fn record_token_refresh_is_none_without_cached_base() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_chars(6);
        // No emission ran since begin: no base to re-splice from.
        assert_eq!(reg.record_token_with_refresh("[[T]]").unwrap(), None);
    }

    #[test]
    fn repeated_records_do_not_duplicate_tokens_in_refresh() {
        // The base stays raw: every refresh re-splices the same base with
        // all tokens, so tokens neither accumulate inside the base nor
        // double-insert.
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_base("hello world", "");
        reg.note_display_chars(6);
        assert_eq!(
            reg.record_token_with_refresh("[[T1]]").unwrap(),
            Some(("hello [[T1]] world".to_string(), String::new()))
        );
        reg.note_display_chars(6);
        assert_eq!(
            reg.record_token_with_refresh("[[T2]]").unwrap(),
            Some(("hello [[T1]] [[T2]] world".to_string(), String::new()))
        );
    }

    #[test]
    fn begin_clears_the_display_base() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_base("old text", "");
        reg.begin("s2".to_string(), None);
        reg.note_display_chars(4);
        // The new session has no base: no refresh.
        assert_eq!(reg.record_token_with_refresh("[[T]]").unwrap(), None);
    }

    #[test]
    fn refresh_rejected_after_finalize() {
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), None);
        reg.note_display_base("hello world", "");
        reg.finalize(&"s1".to_string());
        assert_eq!(
            reg.record_token_with_refresh("[[T]]"),
            Err(RegistryError::NotRecording)
        );
    }

    // --- Audio clip anchors (capture control) ---

    /// An unarmed capture control with `samples` already pushed into the
    /// processed clip (tests the armed gate, not the buffer contents).
    fn capture_with(samples: usize) -> Arc<CaptureControl> {
        let capture = Arc::new(CaptureControl::new(0, false));
        if samples > 0 {
            capture.processed.lock().extend(vec![0.0f32; samples]);
        }
        capture
    }

    /// An armed capture control whose processed clip holds `samples` of
    /// audio: `arm()` runs first (it clears `processed` for the fresh
    /// recording), then `samples` accumulate while armed — the shape a real
    /// recording produces (arm → VAD appends → press).
    fn armed_capture_with(samples: usize) -> Arc<CaptureControl> {
        let capture = capture_with(0);
        capture.arm("test");
        if samples > 0 {
            capture.processed.lock().extend(vec![0.0f32; samples]);
        }
        capture
    }

    #[test]
    fn armed_capture_anchors_press_in_clip_ms() {
        // ⑩ Armed capture with one second of processed audio: the press
        // anchors at 1000 clip ms alongside the legacy anchors.
        let reg = VoiceInsertRegistry::new();
        let capture = armed_capture_with(16_000);
        reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
        assert!(reg.record_token("voice").is_ok());
        reg.finalize(&"s1".to_string());
        let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(tokens[0].clip_anchor_ms, Some(1_000));
        assert!(tokens[0].ms_anchor < 5_000);
        // Nothing stamped yet: totals keep the clip fields empty.
        assert_eq!(totals.total_clip_ms, None);
        assert_eq!(totals.leading_pad_ms, 0);
    }

    #[test]
    fn unarmed_capture_degrades_to_none_clip_anchor() {
        // ⑪ A capture control that is not armed (or no capture at all)
        // leaves the clip anchor None; legacy anchors still land.
        let reg = VoiceInsertRegistry::new();
        reg.begin("s1".to_string(), Some(capture_with(16_000)));
        assert!(reg.record_token("voice").is_ok());
        reg.finalize(&"s1".to_string());
        let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(tokens[0].clip_anchor_ms, None);

        reg.begin("s2".to_string(), None);
        assert!(reg.record_token("plain").is_ok());
        reg.finalize(&"s2".to_string());
        let (tokens, totals) = reg.take_final(&"s2".to_string()).unwrap();
        assert_eq!(tokens[0].clip_anchor_ms, None);
        assert_eq!(totals.total_clip_ms, None);
        assert_eq!(totals.leading_pad_ms, 0);
    }

    #[test]
    fn finalize_reads_stamped_clip_totals_and_pad() {
        // ⑫ The stop path's stamps freeze into the finalized totals.
        let reg = VoiceInsertRegistry::new();
        let capture = armed_capture_with(16_000);
        reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
        assert!(reg.record_token("mid").is_ok());
        capture
            .final_clip_ms
            .store(2_500, std::sync::atomic::Ordering::Release);
        capture
            .leading_pad_ms
            .store(1_500, std::sync::atomic::Ordering::Release);
        reg.finalize(&"s1".to_string());
        let (tokens, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(tokens[0].clip_anchor_ms, Some(1_000));
        assert_eq!(totals.total_clip_ms, Some(2_500));
        assert_eq!(totals.leading_pad_ms, 1_500);
    }

    #[test]
    fn zero_clip_stamp_degrades_to_none() {
        // ⑬ Without a stamp (0) the finalized totals degrade to None — the
        // splice falls back to the legacy anchors — while the pad (0) still
        // reads through.
        let reg = VoiceInsertRegistry::new();
        let capture = armed_capture_with(16_000);
        reg.begin("s1".to_string(), Some(Arc::clone(&capture)));
        assert!(reg.record_token("mid").is_ok());
        capture
            .leading_pad_ms
            .store(750, std::sync::atomic::Ordering::Release);
        reg.finalize(&"s1".to_string());
        let (_, totals) = reg.take_final(&"s1".to_string()).unwrap();
        assert_eq!(totals.total_clip_ms, None);
        assert_eq!(totals.leading_pad_ms, 750);
    }
}

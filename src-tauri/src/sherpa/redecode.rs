//! Off-thread re-decode passes for the sherpa streaming engine. The pass
//! thread owns an `Arc<OnlineRecognizer>` clone and decodes window
//! snapshots on fresh streams, so the feed path never blocks on a
//! full-context pass (~20-500 ms). Completed readings come back through a
//! channel; the engine applies them at the next feed under
//! [`pass_decision`]'s gates (monotonic, freshness, harvest).
//!
//! Each pass decodes the window plus `engine::PASS_TAIL_PAD_SECONDS`
//! (1.5 s) of tail silence so the reading reaches the live edge at every
//! encoder block alignment — the ~300 ms pass cadence, not the model's
//! internal encoder chunking, drives display cadence.
//!
//! Thread-safety invariant: `StreamProtocol` is ONLY touched on the feed
//! caller's thread. The pass thread produces a raw [`SegmentResult`] and
//! never sees protocol state; a snapshot is a plain `Vec<f32>` clone at
//! launch and the result channel is the only shared state.
//!
//! Session lifetime: the thread exits when the engine drops its `job_tx`
//! (channel close ends `recv`). The thread holds an `Arc` clone of the
//! recognizer, so on engine drop the model frees once the thread exits —
//! immediately on channel close, or after the in-flight pass's bounded
//! decode.

use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;

use log::debug;
use sherpa_onnx::OnlineRecognizer;

use super::engine::{PASS_TAIL_PAD_SECONDS, REDECODE_INTERVAL_MS, SAMPLE_RATE};
use super::protocol::SegmentResult;

/// Freshness tolerance for a completed pass: how far the window's end may
/// trail the live fed-sample edge before the reading must be dropped.
/// `revise_window` installs a pass reading reach-bounded: only open words
/// within the reading's coverage (+ `REVISION_REACH_TOLERANCE_MS`) are
/// replaced; open words beyond the pass's decode reach are retained, not
/// replaced. The staleness gate still matters because a stale window's
/// readings DO replace covered-zone words — applying a stale window
/// overwrites words the pass saw with an older decode (live ingest stays
/// retired until the next pass), a visible flicker. 450 ms covers one
/// in-flight pass's decode plus feed latency; slower passes are better
/// dropped and re-launched than applied.
pub(crate) const PASS_STALENESS_TOLERANCE_MS: u64 = 450;

/// Freshness tolerance in samples on the 16 kHz router timeline.
const PASS_STALENESS_TOLERANCE_SAMPLES: u64 =
    PASS_STALENESS_TOLERANCE_MS * SAMPLE_RATE as u64 / 1000;

/// One re-decode job: a snapshot of the rolling scratch window taken on
/// the feed path (~60 KB memcpy at the 15 s cap) — the pass thread decodes
/// it on a fresh stream from the same recognizer.
pub(crate) struct PassJob {
    pub(crate) seq: u64,
    pub(crate) window: Vec<f32>,
    /// Absolute sample index (16 kHz timeline) of `window[0]`, for mapping
    /// the reading's times back onto the recording timeline.
    pub(crate) window_start_sample: u64,
}

/// One completed pass. `segment` is the fresh stream's cumulative reading
/// of the window (window-relative seconds, the same shape the synchronous
/// path consumed before `revise_window`).
pub(crate) struct PassResult {
    pub(crate) seq: u64,
    pub(crate) window_start_sample: u64,
    pub(crate) window_len: usize,
    pub(crate) segment: Option<SegmentResult>,
    pub(crate) decode_ms: u128,
}

/// The verdict for one completed pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PassDecision {
    /// Apply the reading via `StreamProtocol::revise_window`.
    Apply,
    /// Discard the reading; the reason is logged.
    Drop(&'static str),
}

/// The gates every completed pass must clear before its reading touches
/// the protocol (pure so they stay unit-testable without ONNX):
///
/// - MONOTONIC: only the single launched pass's result applies
///   (`seq == pass_in_flight`; one pass in flight at a time), and never a
///   seq at or behind the last applied one (defensive floor — keeps the
///   invariant total if launch gating ever changes).
/// - FRESHNESS: the window must still end at (within tolerance of) the
///   live edge — a stale application deletes words spoken after the
///   snapshot was taken.
/// - HARVEST: an endpoint harvest since launch rebased the segment clock
///   the pass's reading is aligned against; the reading cannot map onto
///   the new clock.
pub(crate) fn pass_decision(
    seq: u64,
    pass_in_flight: Option<u64>,
    last_applied_seq: u64,
    window_end_sample: u64,
    current_fed_samples: u64,
    harvested_since_launch: bool,
) -> PassDecision {
    if Some(seq) != pass_in_flight {
        return PassDecision::Drop("seq mismatch (stale or unsolicited result)");
    }
    if seq <= last_applied_seq {
        return PassDecision::Drop("seq at or behind last applied");
    }
    let staleness_samples = current_fed_samples.saturating_sub(window_end_sample);
    if staleness_samples > PASS_STALENESS_TOLERANCE_SAMPLES {
        return PassDecision::Drop("stale window (live edge moved past tolerance)");
    }
    if harvested_since_launch {
        return PassDecision::Drop("harvest since launch");
    }
    PassDecision::Apply
}

/// Owns the pass channel pair and the session-lifetime pass thread. One
/// runner per engine; the thread serializes passes (it processes jobs
/// strictly sequentially off its `recv` loop).
pub(crate) struct RedecodeRunner {
    job_tx: mpsc::Sender<PassJob>,
    result_rx: mpsc::Receiver<PassResult>,
}

impl RedecodeRunner {
    /// Spawn the pass thread. If the OS refuses the thread, the runner is
    /// still returned: `launch` then fails on send and the engine degrades
    /// to its synchronous in-feed pass (see `SherpaEngine::feed`).
    pub(crate) fn spawn(recognizer: Arc<OnlineRecognizer>) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<PassJob>();
        let (result_tx, result_rx) = mpsc::channel::<PassResult>();
        let _ = thread::Builder::new()
            .name("sherpa-redecode".into())
            .spawn(move || {
                // Session-lifetime: exits when the engine drops `job_tx`.
                while let Ok(job) = job_rx.recv() {
                    let started = Instant::now();
                    let stream = recognizer.create_stream();
                    stream.accept_waveform(SAMPLE_RATE as i32, &job.window);
                    // Tail padding before `input_finished()`: 1.5 s so the
                    // decode reaches the live edge at every block
                    // alignment (see `engine::PASS_TAIL_PAD_SECONDS`) — a
                    // pad shorter than the encoder chunk (T) leaves the
                    // trailing words to the encoder's 1.28 s chunk
                    // boundaries and re-quantizes display cadence.
                    let pad = vec![0.0f32; (SAMPLE_RATE as f32 * PASS_TAIL_PAD_SECONDS) as usize];
                    stream.accept_waveform(SAMPLE_RATE as i32, &pad);
                    stream.input_finished();
                    while recognizer.is_ready(&stream) {
                        recognizer.decode(&stream);
                    }
                    let segment = recognizer.get_result(&stream).map(|result| SegmentResult {
                        tokens: result.tokens,
                        timestamps: result.timestamps,
                    });
                    drop(stream);
                    let decode_ms = started.elapsed().as_millis();
                    if decode_ms > u128::from(REDECODE_INTERVAL_MS) {
                        debug!(
                            "sherpa re-decode pass {} overran its budget: {} ms > {} ms",
                            job.seq, decode_ms, REDECODE_INTERVAL_MS
                        );
                    }
                    let _ = result_tx.send(PassResult {
                        seq: job.seq,
                        window_start_sample: job.window_start_sample,
                        window_len: job.window.len(),
                        segment,
                        decode_ms,
                    });
                }
            });
        Self { job_tx, result_rx }
    }

    /// Hand one job to the pass thread; false when the thread is gone
    /// (spawn refused or exited) — the caller falls back to the
    /// synchronous pass.
    pub(crate) fn launch(&self, job: PassJob) -> bool {
        self.job_tx.send(job).is_ok()
    }

    /// Poll for a completed pass, if any.
    pub(crate) fn try_recv_result(&self) -> Option<PassResult> {
        self.result_rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::{pass_decision, PassDecision, PASS_STALENESS_TOLERANCE_SAMPLES};

    #[test]
    fn seq_mismatch_is_dropped() {
        // A result whose seq is not the launched one: stale duplicate,
        // pre-recycle leftover, or unsolicited — never applied.
        let decision = pass_decision(1, Some(2), 0, 100, 100, false);
        assert_eq!(
            decision,
            PassDecision::Drop("seq mismatch (stale or unsolicited result)")
        );
        // Unsolicited with no pass in flight (e.g. arrived after recycle
        // cleared the slot) is also dropped.
        let decision = pass_decision(7, None, 6, 100, 100, false);
        assert_ne!(decision, PassDecision::Apply);
    }

    #[test]
    fn monotonic_floor_is_dropped() {
        // Defensive: a result at or behind the last applied seq never
        // applies, even if it somehow matches the in-flight slot.
        let decision = pass_decision(3, Some(3), 3, 100, 100, false);
        assert_eq!(
            decision,
            PassDecision::Drop("seq at or behind last applied")
        );
    }

    #[test]
    fn stale_window_is_dropped() {
        // Window ended 1000 samples ago (within tolerance): applies.
        let decision = pass_decision(4, Some(4), 3, 10_000, 11_000, false);
        assert_eq!(decision, PassDecision::Apply);
        // Window ended one sample past tolerance: dropped.
        let decision = pass_decision(
            4,
            Some(4),
            3,
            10_000,
            10_000 + PASS_STALENESS_TOLERANCE_SAMPLES + 1,
            false,
        );
        assert_eq!(
            decision,
            PassDecision::Drop("stale window (live edge moved past tolerance)")
        );
        // Boundary: exactly at tolerance still applies.
        let decision = pass_decision(
            4,
            Some(4),
            3,
            10_000,
            10_000 + PASS_STALENESS_TOLERANCE_SAMPLES,
            false,
        );
        assert_eq!(decision, PassDecision::Apply);
    }

    #[test]
    fn harvest_since_launch_is_dropped() {
        // An endpoint harvest rebased the segment clock since the window
        // was snapshotted: the reading can no longer map onto it. (Window
        // end is well within freshness tolerance — the harvest gate is
        // what fires here.)
        let decision = pass_decision(5, Some(5), 4, 10_000, 11_000, true);
        assert_eq!(decision, PassDecision::Drop("harvest since launch"));
    }

    #[test]
    fn fresh_in_flight_result_applies() {
        let decision = pass_decision(6, Some(6), 5, 10_000, 11_000, false);
        assert_eq!(decision, PassDecision::Apply);
    }
}

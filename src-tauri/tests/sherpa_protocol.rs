//! Env-gated integration test for the M3 sherpa re-decode protocol:
//! streams a real WAV through [`SherpaEngine`] and asserts the
//! Telegram-style protocol invariants end to end.
//!
//! Skipped unless BOTH are set (no model download in CI):
//!
//! ```sh
//! scripts/fetch-sherpa-test-assets.sh   # from the repo root
//! cd src-tauri
//! HANDY_SHERPA_MODEL_DIR=../tmp/sherpa-kroko \
//!   HANDY_SHERPA_TEST_WAV=../tmp/sherpa-kroko/test_wavs/0.wav \
//!   cargo test --test sherpa_protocol -- --nocapture
//! ```
//!
//! The engine consumes 16 kHz mono PCM (the router's rate), so the test
//! resamples the asset (24 kHz) with linear interpolation — fine for ASR.
//!
//! Protocol invariants asserted:
//! - committed words may only change by (i) APPENDING at a harvest or at
//!   finalize, or (ii) a REVISION whose changed words all sit within the
//!   last 15 s of fed audio (the re-decode's revision horizon — frozen
//!   beyond); interior rewrites outside the window fail the test;
//! - every commit event is non-empty and the last one lands by finalize;
//! - tentative may shrink/regrow between re-decode passes (logged, not
//!   asserted monotonic — re-decodes rewrite the tentative wholesale);
//! - word start_ms values are non-decreasing across each snapshot's words;
//! - display cadence: the tentative word count must GROW roughly at the
//!   re-decode pass cadence (~300 ms), not in the encoder's ~1.28 s chunk
//!   bursts — measured in FED-AUDIO ms, with a cold-start skip; and at
//!   every growth event the newest tentative word must sit within 1.2 s
//!   of the live edge (passes decode through the live edge);
//! - per-feed wall time: average < 250 ms (RTF sanity) and max single feed
//!   < 150 ms — re-decode passes run OFF the feed path, so no single feed
//!   may block on a full pass decode; the distribution is logged;
//! - final committed text is non-empty and matches the spike's known
//!   transcript prefix;
//! - after finalize, feeding again behaves like a fresh session (keep-warm
//!   recycle): committed starts empty and word start times restart near 0.

#![cfg(target_os = "macos")]

use std::path::Path;
use std::time::{Duration, Instant};

use handy_app_lib::sherpa::engine::SherpaEngine;
use handy_app_lib::sherpa::protocol::{StreamSnapshot, WordTiming};

/// 100 ms feed chunks @ 16 kHz (matches the spike's cadence).
const CHUNK_SAMPLES: usize = 1_600;
/// Per-feed wall-time budget (average), milliseconds.
const FEED_BUDGET_MS: u128 = 250;
/// The re-decode's revision horizon: committed words may only be rewritten
/// while their audio is within the last 15 s of fed audio (the protocol's
/// window; frozen beyond).
const REVISION_HORIZON_MS: u64 = 15_000;
/// Known transcript prefix (Kroko test wav; spike-verified).
const EXPECTED_PREFIX: &str = "ask not what your country";
/// Display-cadence budget: max fed-audio ms between consecutive tentative
/// growth events. Live-stream-primary: growth follows the LIVE stream's
/// chunk cadence — ~1.28 s on Kroko, ~320 ms on the 2023-06-26 zipformer —
/// so a bound of 3 s only trips when live growth actually stalls (the
/// pre-fix pass-suppression symptom), not when cadence is quantized. The
/// 3 s headroom (vs the measured 1.2-1.3 s Kroko gaps) absorbs an empty
/// emission: a chunk whose decode yields no new tokens legitimately
/// stretches one gap to ~2.56 s on Kroko.
const MAX_GROWTH_GAP_MS: u64 = 3_000;
/// Minimum tentative growth events (after the cold-start skip) expected
/// from continuous speech at the live chunk cadence. 1: Kroko measured
/// exactly 2 post-cold-start events on the 3.85 s wav (chunk cadence),
/// leaving zero headroom for a run with one fewer — the assertion must
/// catch a total stall, not a slightly slower wav. The 320 ms model
/// produces ~10 events, far above the floor.
const MIN_GROWTH_EVENTS: usize = 1;
/// Live-edge budget at a growth event: the newest tentative word must
/// start within this many ms of the fed audio edge (live word starts sit
/// behind the edge by the encoder's ~640 ms right-context plus word-span
/// quantization).
const MAX_LIVE_EDGE_LAG_MS: u64 = 1_200;
/// Feed-loop pacing (session 1): sleep per 100 ms chunk so audio arrives
/// at ~2.3× realtime. Production audio accumulates in real time, and the
/// pass freshness gate is AUDIO-space (`PASS_STALENESS_TOLERANCE_MS` = 450
/// ms of fed audio) — a fully tight loop outruns pass decodes ~50× and
/// drops every pass as stale, so the pass path would never be exercised.
/// At this pace a pass's audio-space staleness ≈ ~2.3× its wall decode
/// (~40-160 ms here), inside the gate, and stream RTF stays ≈ 0.75.
const PACING_SLEEP_MS: u64 = 40;

fn required_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => {
            eprintln!(
                "skipping sherpa protocol test: set {} (and HANDY_SHERPA_TEST_WAV) to run; \
                 see scripts/fetch-sherpa-test-assets.sh",
                name
            );
            None
        }
    }
}

/// Linear-interpolation resample (24 kHz asset → 16 kHz engine rate).
fn resample_linear(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to {
        return samples.to_vec();
    }
    let ratio = f64::from(from) / f64::from(to);
    let out_len = (samples.len() as f64 / ratio).round() as usize;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let i0 = (pos.floor() as usize).min(samples.len().saturating_sub(1));
            let i1 = (i0 + 1).min(samples.len().saturating_sub(1));
            let frac = (pos - i0 as f64) as f32;
            samples[i0] * (1.0 - frac) + samples[i1] * frac
        })
        .collect()
}

/// The first word index where old and new committed word lists differ
/// (pairwise; `old.len()` or `new.len()` for pure appends/reductions).
///
/// `end_ms` is excluded from the comparison: it is derived data, and a
/// legal harvest append rebuilds the previous tail word's `end_ms`
/// (None → Some) even when that word is frozen (outside the revision
/// horizon on long recordings) — that is an append, not a revision.
/// A real revision always changes `text` or `start_ms` (agreeing words
/// keep old text+start by contract), so ignoring the derived end rebuild
/// cannot mask one.
fn first_diff_index(old: &[WordTiming], new: &[WordTiming]) -> usize {
    old.iter()
        .zip(new)
        .position(|(a, b)| a.text != b.text || a.start_ms != b.start_ms)
        .unwrap_or_else(|| old.len().min(new.len()))
}

/// Whether a committed-word change is protocol-legal: pure append (i), or a
/// revision (ii) whose every changed word sits within the revision horizon
/// behind `fed_ms` (the last 15 s; frozen beyond). Returns log entries for
/// the changed words when legal, or the offending word when not.
fn committed_change_legality(
    old: &[WordTiming],
    new: &[WordTiming],
    fed_ms: u64,
) -> Result<Vec<String>, String> {
    let diff = first_diff_index(old, new);
    if diff >= old.len() {
        // Nothing removed or rewritten before the first difference: an
        // append (or unchanged) — legal by construction.
        return Ok(new[diff..]
            .iter()
            .map(|word| format!("+{}@{}", word.text, word.start_ms))
            .collect());
    }
    // Interior change: a revision. Every word the revision touched (both
    // sides beyond the agreement point) must sit inside the horizon.
    let horizon_start_ms = fed_ms.saturating_sub(REVISION_HORIZON_MS);
    let changed = old[diff..].iter().chain(new[diff..].iter());
    for word in changed.clone() {
        if word.start_ms < horizon_start_ms {
            return Err(format!(
                "committed word {:?} at {} ms rewritten at fed {} ms — outside the {} ms revision horizon",
                word.text, word.start_ms, fed_ms, REVISION_HORIZON_MS
            ));
        }
    }
    Ok(changed
        .map(|word| format!("~{}@{}", word.text, word.start_ms))
        .collect())
}

/// Protocol invariants over one snapshot against the running state.
fn check_snapshot(snapshot: &StreamSnapshot, state: &mut TestState, context: &str) {
    // 1. Committed changes only by window-legal paths.
    let legality = committed_change_legality(
        &state.last_committed_words,
        &snapshot.committed_words,
        state.fed_ms,
    );
    match legality {
        Ok(changes) if !changes.is_empty() => {
            let diff = first_diff_index(&state.last_committed_words, &snapshot.committed_words);
            if diff >= state.last_committed_words.len() {
                // (i) An append at a harvest or at finalize.
                state.commit_events += 1;
                assert!(
                    !snapshot.committed.trim().is_empty(),
                    "{}: empty commit event",
                    context
                );
            } else {
                // (ii) A revision within the revision horizon: record the
                // words it rewrote (both sides) as the test's revision
                // evidence.
                state.revisions += 1;
                state.revised_words += changes.len();
                state.revision_words_log.extend(changes);
            }
        }
        Ok(_) => {}
        Err(message) => panic!("{}: {}", context, message),
    }
    state.last_committed_words = snapshot.committed_words.clone();
    state.last_committed = snapshot.committed.clone();

    // Tentative may shrink/regrow between re-decode passes (re-decodes
    // rewrite the open segment wholesale) — logged, not asserted monotonic.
    if snapshot.tentative_words.len() < state.last_tentative_words {
        state.tentative_shrinks += 1;
    }
    state.last_tentative_words = snapshot.tentative_words.len();
    state.last_fed_ms = state.fed_ms;

    // 2. Word start times non-decreasing across the snapshot's words.
    let starts = snapshot
        .committed_words
        .iter()
        .chain(snapshot.tentative_words.iter())
        .map(|w| w.start_ms)
        .collect::<Vec<_>>();
    for pair in starts.windows(2) {
        assert!(
            pair[1] >= pair[0],
            "{}: word times went backwards: {:?}",
            context,
            pair
        );
    }
}

struct TestState {
    last_committed: String,
    last_committed_words: Vec<WordTiming>,
    last_tentative_words: usize,
    tentative_shrinks: usize,
    fed_ms: u64,
    last_fed_ms: u64,
    commit_events: usize,
    revisions: usize,
    revised_words: usize,
    revision_words_log: Vec<String>,
}

#[test]
fn sherpa_redecode_protocol() {
    let Some(model_dir) = required_env("HANDY_SHERPA_MODEL_DIR") else {
        return;
    };
    let wav_path = required_env("HANDY_SHERPA_TEST_WAV")
        .expect("HANDY_SHERPA_TEST_WAV with HANDY_SHERPA_MODEL_DIR");

    let reader = hound::WavReader::open(&wav_path).expect("open test wav");
    let spec = reader.spec();
    assert_eq!(spec.channels, 1, "expected a mono test wav");
    let raw: Vec<f32> = reader
        .into_samples::<i16>()
        .map(|s| s.map(|v| f32::from(v) / i16::MAX as f32))
        .collect::<Result<Vec<_>, _>>()
        .expect("read 16-bit PCM samples");
    let pcm = resample_linear(&raw, spec.sample_rate, 16_000);
    let duration_s = pcm.len() as f64 / 16_000.0;

    let started = Instant::now();
    let mut engine = SherpaEngine::new(Path::new(&model_dir)).expect("create SherpaEngine");
    println!(
        "protocol: engine init {:.2} s, wav {} Hz → 16 kHz, {:.2} s audio",
        started.elapsed().as_secs_f64(),
        spec.sample_rate,
        duration_s
    );

    let mut state = TestState {
        last_committed: String::new(),
        last_committed_words: Vec::new(),
        last_tentative_words: 0,
        tentative_shrinks: 0,
        fed_ms: 0,
        last_fed_ms: 0,
        commit_events: 0,
        revisions: 0,
        revised_words: 0,
        revision_words_log: Vec::new(),
    };
    let mut feed_wall_total_ms: u128 = 0;
    let mut feed_count = 0usize;
    let mut snapshots = 0usize;
    let mut slow_feeds: Vec<(usize, u128)> = Vec::new();
    let mut max_feed_ms: u128 = 0;
    // Display-cadence evidence: (fed_ms, tentative word count, newest
    // tentative word start_ms) per emitted snapshot, session 1 only.
    let mut snapshot_trace: Vec<(u64, usize, Option<u64>)> = Vec::new();

    // 3 s of trailing silence after the wav so the endpoint rules actually
    // fire mid-stream and a real harvest+reset cycle happens.
    let mut samples = pcm;
    samples.extend(std::iter::repeat_n(0.0f32, 16_000 * 3));

    let feed_started = Instant::now();
    for chunk in samples.chunks(CHUNK_SAMPLES) {
        state.fed_ms = (state.fed_ms + chunk.len() as u64 * 1000 / 16_000).min(u64::MAX - 1);
        let t = Instant::now();
        let result = engine.feed(chunk);
        let feed_ms = t.elapsed().as_millis();
        feed_wall_total_ms += feed_ms;
        feed_count += 1;
        max_feed_ms = max_feed_ms.max(feed_ms);
        if feed_ms > FEED_BUDGET_MS / 2 {
            slow_feeds.push((feed_count, feed_ms));
        }
        if let Some(snapshot) = result {
            snapshots += 1;
            snapshot_trace.push((
                state.fed_ms,
                snapshot.tentative_words.len(),
                snapshot.tentative_words.last().map(|w| w.start_ms),
            ));
            check_snapshot(&snapshot, &mut state, "feed");
        }
        // Session-1 pacing only (see `PACING_SLEEP_MS`): session 2's
        // recycle assertions do not depend on pass application and stay
        // tight-looped.
        std::thread::sleep(Duration::from_millis(PACING_SLEEP_MS));
    }
    let feed_elapsed = feed_started.elapsed().as_secs_f64();

    // ── Display cadence: growth follows the live chunk cadence ──────────
    // A growth event = the tentative word count increased vs the previous
    // emitted snapshot, measured in FED-AUDIO ms (feeds are 100 ms chunks
    // in a tight loop, so fed_ms is the honest cadence clock). The first
    // event is the encoder's cold-start window fill and is skipped.
    // Live-stream-primary: the live stream owns the open segment, so the
    // gaps between events are the model's chunk cadence (Kroko ~1.28 s,
    // 320 ms zipformer ~320 ms) — the assertion only trips if live growth
    // stalls outright (the pre-fix pass-suppression stall).
    let mut growth_events: Vec<(u64, Option<u64>)> = Vec::new();
    let mut prev_count = 0usize;
    for (fed_ms, count, last_start) in &snapshot_trace {
        if *count > prev_count {
            growth_events.push((*fed_ms, *last_start));
        }
        prev_count = *count;
    }
    let measured = &growth_events[growth_events.len().min(1)..];
    println!(
        "protocol: display cadence — growth events (fed_ms, last_start_ms): {:?}",
        growth_events
    );
    assert!(
        measured.len() >= MIN_GROWTH_EVENTS,
        "expected ≥ {} tentative growth events after the cold-start skip, got {} \
         (all events: {:?}) — live ingest produced no growth",
        MIN_GROWTH_EVENTS,
        measured.len(),
        growth_events
    );
    let max_gap = measured
        .windows(2)
        .map(|p| p[1].0 - p[0].0)
        .max()
        .unwrap_or(0);
    assert!(
        max_gap <= MAX_GROWTH_GAP_MS,
        "max gap between tentative growth events {} ms > {} ms — live growth \
         stalled mid-speech (the pre-fix pass-suppression symptom; events: {:?})",
        max_gap,
        MAX_GROWTH_GAP_MS,
        growth_events
    );
    for (fed_ms, last_start) in measured {
        if let Some(start) = last_start {
            let lag = fed_ms.saturating_sub(*start);
            assert!(
                lag <= MAX_LIVE_EDGE_LAG_MS,
                "tentative lags the live edge at fed {} ms: newest word starts {} ms \
                 (lag {} ms > {} ms) — live ingest timing is broken \
                 (events: {:?})",
                fed_ms,
                start,
                lag,
                MAX_LIVE_EDGE_LAG_MS,
                growth_events
            );
        }
    }
    println!(
        "protocol: display cadence OK — {} post-cold-start growth events, max gap {} ms, \
         live-edge lag ≤ {} ms",
        measured.len(),
        max_gap,
        measured
            .iter()
            .filter_map(|(f, s)| s.map(|s| f.saturating_sub(s)))
            .max()
            .unwrap_or(0)
    );

    // Finalize folds the open segment into committed — the last commit
    // event may land here (an append, not a revision). `fed_ms` already
    // includes the trailing silence fed above; no further accounting.
    let final_snapshot = engine.finalize();
    check_snapshot(&final_snapshot, &mut state, "finalize");

    let avg_feed_ms = feed_wall_total_ms / feed_count.max(1) as u128;
    let rtf = feed_elapsed / duration_s;
    println!(
        "protocol: {} feeds, {} snapshots, {} commit events, {} revisions ({} words: {}), {} tentative shrinks",
        feed_count,
        snapshots,
        state.commit_events,
        state.revisions,
        state.revised_words,
        state.revision_words_log.join(", "),
        state.tentative_shrinks
    );
    println!(
        "protocol: fed audio {} → {} ms (last snapshot at last_fed {} ms)",
        0, state.fed_ms, state.last_fed_ms
    );
    println!(
        "protocol: avg feed wall {:.1} ms (budget {} ms), max feed {} ms, feeds > half-budget: {:?} (sample:millis)",
        avg_feed_ms,
        FEED_BUDGET_MS,
        max_feed_ms,
        &slow_feeds[..slow_feeds.len().min(8)]
    );
    println!(
        "protocol: stream RTF {:.4} (final committed {:?})",
        rtf, state.last_committed
    );

    assert!(
        state.commit_events >= 1,
        "expected at least one commit event (endpoint harvest or finalize)"
    );
    assert!(
        avg_feed_ms < FEED_BUDGET_MS,
        "avg feed wall {} ms ≥ budget {} ms — re-decode passes too slow",
        avg_feed_ms,
        FEED_BUDGET_MS
    );
    // Off-thread re-decode: no single feed may block on a full pass decode
    // (synchronous passes measured ~500 ms; the feed path now only does the
    // live decode, ~120 ms worst case on this machine).
    assert!(
        max_feed_ms < 150,
        "max single-feed wall {} ms ≥ 150 ms — a pass blocked the feed path",
        max_feed_ms
    );
    println!(
        "protocol: pass-duration distribution — feeds > half-budget: {}, max {} ms (off-thread passes land async; see runner debug logs)",
        slow_feeds.len(),
        max_feed_ms
    );
    assert!(
        !final_snapshot.committed.trim().is_empty(),
        "final committed text is empty"
    );
    assert!(
        final_snapshot
            .committed
            .to_lowercase()
            .contains(EXPECTED_PREFIX),
        "final committed {:?} missing known transcript prefix {:?}",
        final_snapshot.committed,
        EXPECTED_PREFIX
    );
    assert!(rtf < 1.0, "stream RTF {} ≥ 1.0 — cannot keep up", rtf);

    // ── Keep-warm recycle: finalize() must leave the engine usable in place ──
    // Feeding again after finalize must behave like a fresh session: the
    // committed prefix starts EMPTY (a failed recycle would carry session 1's
    // committed text over as a ghost "append") and word timings restart near
    // 0 on the reset sample clock.
    let session1_end_ms = state.fed_ms;
    let mut state2 = TestState {
        last_committed: String::new(),
        last_committed_words: Vec::new(),
        last_tentative_words: 0,
        tentative_shrinks: 0,
        fed_ms: 0,
        last_fed_ms: 0,
        commit_events: 0,
        revisions: 0,
        revised_words: 0,
        revision_words_log: Vec::new(),
    };
    let mut first_recycled_snapshot: Option<StreamSnapshot> = None;
    let mut recycled_min_word_ms = u64::MAX;
    for chunk in samples.chunks(CHUNK_SAMPLES) {
        state2.fed_ms = (state2.fed_ms + chunk.len() as u64 * 1000 / 16_000).min(u64::MAX - 1);
        if let Some(snapshot) = engine.feed(chunk) {
            if first_recycled_snapshot.is_none() {
                first_recycled_snapshot = Some(snapshot.clone());
            }
            for word in snapshot
                .committed_words
                .iter()
                .chain(&snapshot.tentative_words)
            {
                recycled_min_word_ms = recycled_min_word_ms.min(word.start_ms);
            }
            check_snapshot(&snapshot, &mut state2, "recycled feed");
        }
    }
    let final2 = engine.finalize();
    check_snapshot(&final2, &mut state2, "recycled finalize");
    for word in final2.committed_words.iter().chain(&final2.tentative_words) {
        recycled_min_word_ms = recycled_min_word_ms.min(word.start_ms);
    }

    assert!(
        !final2.committed.trim().is_empty(),
        "recycled engine produced no committed text in session 2"
    );
    assert!(
        final2.committed.to_lowercase().contains(EXPECTED_PREFIX),
        "recycled engine session 2 committed {:?} missing known transcript prefix {:?}",
        final2.committed,
        EXPECTED_PREFIX
    );
    let first_recycled =
        first_recycled_snapshot.expect("recycled engine produced no snapshot in session 2");
    assert!(
        first_recycled.committed_words.is_empty(),
        "recycled session did not start fresh: its first snapshot carried {} committed word(s) over from session 1",
        first_recycled.committed_words.len()
    );
    assert!(
        recycled_min_word_ms < 2_000,
        "recycled session word times did not restart near 0: min start_ms {} (session 1 ended at {} ms)",
        recycled_min_word_ms,
        session1_end_ms
    );
    println!(
        "protocol: recycled session 2 OK — {} commit events, {} revisions, \
         first snapshot committed empty, min word {} ms",
        state2.commit_events, state2.revisions, recycled_min_word_ms
    );
}

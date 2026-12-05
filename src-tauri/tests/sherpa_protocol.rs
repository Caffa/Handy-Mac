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
//! - committed prefix only grows (append-only across feeds and finalize);
//! - every commit event coincides with an endpoint harvest or the final
//!   finalize fold — by construction committed growth only happens in
//!   [`StreamProtocol::harvest`]/`drain_open_into_committed`, both of which
//!   run inside `poll`'s endpoint arm and finalize respectively (the engine
//!   exposes no other commit path); the test verifies the observable side:
//!   every commit is append-only and the last one lands by finalize;
//! - tentative may shrink/regrow between re-decode passes (logged, not
//!   asserted monotonic — re-decodes rewrite the tentative wholesale);
//! - word start_ms values are non-decreasing across each snapshot's words;
//! - per-feed wall time averages < 250 ms (RTF sanity incl. re-decodes);
//! - final committed text is non-empty and matches the spike's known
//!   transcript prefix.

#![cfg(target_os = "macos")]

use std::path::Path;
use std::time::Instant;

use handy_app_lib::sherpa::engine::SherpaEngine;
use handy_app_lib::sherpa::protocol::StreamSnapshot;

/// 100 ms feed chunks @ 16 kHz (matches the spike's cadence).
const CHUNK_SAMPLES: usize = 1_600;
/// Per-feed wall-time budget (average), milliseconds.
const FEED_BUDGET_MS: u128 = 250;
/// Known transcript prefix (Kroko test wav; spike-verified).
const EXPECTED_PREFIX: &str = "ask not what your country";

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

/// Protocol invariants over one snapshot against the running state.
fn check_snapshot(snapshot: &StreamSnapshot, state: &mut TestState, context: &str) {
    // 1. Committed is append-only: prefix property against the last seen
    //    committed text.
    assert!(
        snapshot
            .committed
            .starts_with(state.last_committed.as_str()),
        "{}: committed prefix rewrote: {:?} !starts_with {:?}",
        context,
        snapshot.committed,
        state.last_committed
    );
    if snapshot.committed.len() > state.last_committed.len() {
        // A commit event (endpoint harvest or finalize fold).
        state.commit_events += 1;
        assert!(
            !snapshot.committed.is_empty(),
            "{}: empty commit event",
            context
        );
    }
    state.last_committed = snapshot.committed.clone();

    // 2. Tentative shrink/regrow tracking (re-decode rewrites — allowed).
    if !state.last_tentative.is_empty()
        && snapshot.tentative.len() < state.last_tentative.len()
        && !snapshot
            .tentative
            .starts_with(state.last_tentative.as_str())
    {
        state.tentative_rewrites += 1;
    }
    state.last_tentative = snapshot.tentative.clone();

    // 3. Word start times non-decreasing across the snapshot's words.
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
    last_tentative: String,
    commit_events: usize,
    tentative_rewrites: usize,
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
        last_tentative: String::new(),
        commit_events: 0,
        tentative_rewrites: 0,
    };
    let mut feed_wall_total_ms: u128 = 0;
    let mut feed_count = 0usize;
    let mut snapshots = 0usize;

    // 3 s of trailing silence after the wav so the endpoint rules actually
    // fire mid-stream and a real harvest+reset cycle happens.
    let mut samples = pcm;
    samples.extend(std::iter::repeat_n(0.0f32, 16_000 * 3));

    let feed_started = Instant::now();
    for chunk in samples.chunks(CHUNK_SAMPLES) {
        let t = Instant::now();
        let result = engine.feed(chunk);
        feed_wall_total_ms += t.elapsed().as_millis();
        feed_count += 1;
        if let Some(snapshot) = result {
            snapshots += 1;
            check_snapshot(&snapshot, &mut state, "feed");
        }
    }
    let feed_elapsed = feed_started.elapsed().as_secs_f64();

    // Finalize folds the open segment into committed — the last commit
    // event may land here.
    let final_snapshot = engine.finalize();
    check_snapshot(&final_snapshot, &mut state, "finalize");

    let avg_feed_ms = feed_wall_total_ms / feed_count.max(1) as u128;
    let rtf = feed_elapsed / duration_s;
    println!(
        "protocol: {} feeds, {} snapshots, {} commit events, {} tentative rewrites",
        feed_count, snapshots, state.commit_events, state.tentative_rewrites
    );
    println!(
        "protocol: avg feed wall {:.1} ms (budget {} ms), stream RTF {:.4}",
        avg_feed_ms, FEED_BUDGET_MS, rtf
    );
    println!("protocol: final committed: {:?}", final_snapshot.committed);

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
}

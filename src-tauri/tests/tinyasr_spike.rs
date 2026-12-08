//! Env-gated integration spike for the experimental tinyasr live engine
//! (Telegram tinyasr EN pack behind the live-captions seam).
//!
//! Skipped unless BOTH are set (no model download in CI):
//!
//! ```sh
//! mkdir -p tmp/tinyasr && cd tmp/tinyasr
//! curl -LO https://raw.githubusercontent.com/dkaraush/tinyasr/e4faba513ab85def7327b09df39feb0edb06e3d6/models/en-ru-uk.tzf.gz
//! curl -LO https://raw.githubusercontent.com/dkaraush/tinyasr/e4faba513ab85def7327b09df39feb0edb06e3d6/models/silero_vad.onnx.gz
//! cd ../../src-tauri
//! HANDY_TINYASR_MODELS_DIR=../tmp/tinyasr \
//!   HANDY_TINYASR_TEST_WAV=<~10 s 16 kHz mono wav> \
//!   cargo test --test tinyasr_spike -- --ignored --nocapture
//! ```
//!
//! Exercises the exact decode shape of `run_tinyasr_stream_worker`:
//! `TinyasrModels::load` (gunzip → Files-bytes API), 100 ms chunks through
//! `Session::push`, events folded by `TinyasrTracker` (the
//! Event→StreamSnapshot display mapping the preview pipeline consumes),
//! then `Session::finish` for the final flush. tinyasr never resets its
//! word timeline and Commit only appends (Replace needs tinypar, absent
//! here), so committed text can only prefix-extend.
//!
//! Asserts: non-empty final text, per-word times non-decreasing within
//! each tier, committed text prefix-extending across Commit events. Prints
//! committed/tentative word counts, RTF, and the median inter-emission gap
//! (the model's live emission cadence). Run with `--release`: the RTF
//! assert is only meaningful in an optimized build (debug ORT runs ~7×
//! slower than real time).

#![cfg(target_os = "macos")]
// (gated: tinyasr and the handy tinyasr module are macOS-only — the file
// must not compile on other targets, independently of the env runtime gate)

use std::path::Path;
use std::time::Instant;

use handy_app_lib::sherpa::protocol::WordTiming;
use handy_app_lib::tinyasr::engine::{TinyasrModels, TinyasrTracker};
use hound::WavReader;

/// 100 ms feed chunks (1600 samples @ 16 kHz) — the same chunking the
/// production worker receives from the audio recorder.
const CHUNK_MS: u32 = 100;
/// tinyasr's fixed input rate (16 kHz mono).
const SAMPLE_RATE: u32 = 16_000;

fn required_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => {
            eprintln!(
                "skipping tinyasr spike: set {} (and HANDY_TINYASR_TEST_WAV) to run; \
                 see this file's header for the fetch recipe",
                name
            );
            None
        }
    }
}

/// Per-word times must never go backwards within a tier (committed and
/// tentative are each a forward timeline; only tiers restart, never words).
fn assert_times_non_decreasing(words: &[WordTiming], tier: &str) {
    for pair in words.windows(2) {
        assert!(
            pair[1].start_ms >= pair[0].start_ms,
            "{} word times went backwards: {} -> {}",
            tier,
            pair[0].start_ms,
            pair[1].start_ms
        );
    }
}

#[test]
#[ignore = "env-gated tinyasr model spike; see the file header"]
fn tinyasr_streaming_spike() {
    let Some(models_dir) = required_env("HANDY_TINYASR_MODELS_DIR") else {
        return;
    };
    let wav_path = required_env("HANDY_TINYASR_TEST_WAV")
        .expect("HANDY_TINYASR_TEST_WAV must be set when HANDY_TINYASR_MODELS_DIR is");
    let models_dir = Path::new(&models_dir);
    let asr_path = models_dir.join("en-ru-uk.tzf.gz");
    let vad_path = models_dir.join("silero_vad.onnx.gz");
    assert!(
        asr_path.is_file(),
        "missing ASR pack {}",
        asr_path.display()
    );
    assert!(
        vad_path.is_file(),
        "missing VAD bundle {}",
        vad_path.display()
    );

    let mut reader = WavReader::open(&wav_path).expect("open test wav");
    let spec = reader.spec();
    assert_eq!(
        spec.channels, 1,
        "expected a mono test wav (mix down not needed for the spike)"
    );
    assert_eq!(
        spec.sample_rate, SAMPLE_RATE,
        "expected a 16 kHz test wav (tinyasr's fixed input rate)"
    );
    let samples: Vec<f32> = reader
        .samples::<i16>()
        .map(|sample| sample.expect("read sample") as f32 / i16::MAX as f32)
        .collect();
    assert!(
        samples.len() >= SAMPLE_RATE as usize * 8,
        "expected ~10 s of audio, got {:.1} s",
        samples.len() as f64 / SAMPLE_RATE as f64
    );

    let load_started = Instant::now();
    let models = TinyasrModels::load(&asr_path, &vad_path).expect("load tinyasr models");
    println!(
        "spike: models loaded in {} ms (chunk_ms={})",
        load_started.elapsed().as_millis(),
        models.chunk_ms()
    );

    // Same worker-local session shape as `run_tinyasr_stream_worker`:
    // monotonic seconds clock pacing the re-decodes.
    let t0 = Instant::now();
    let mut session = tinyasr::Session::new(
        models.models(),
        &["en"],
        tinyasr::Options {
            clock: Some(Box::new(move || t0.elapsed().as_secs_f64())),
            ..Default::default()
        },
    );
    let mut tracker = TinyasrTracker::new();

    let chunk_len = (SAMPLE_RATE / 1000 * CHUNK_MS) as usize;
    let mut push_ms_total = 0.0f64;
    let mut chunk_count = 0usize;
    let mut committed_word_peak = 0usize;
    let mut tentative_word_peak = 0usize;
    let mut last_committed = String::new();
    let mut last_seen_display = String::new();
    let mut emission_times_ms: Vec<u64> = Vec::new();

    for chunk in samples.chunks(chunk_len) {
        let started = Instant::now();
        let events = session.push(chunk);
        push_ms_total += started.elapsed().as_secs_f64() * 1000.0;
        chunk_count += 1;

        let snapshot = tracker.on_events(events.into_iter());

        // Per-word times non-decreasing within each tier.
        assert_times_non_decreasing(&snapshot.committed_words, "committed");
        assert_times_non_decreasing(&snapshot.tentative_words, "tentative");

        // Committed text prefix-extends across Commit events: committed
        // only appends (Replace needs tinypar, absent here).
        if !last_committed.is_empty() {
            assert!(
                snapshot.committed.starts_with(&last_committed),
                "committed text did not prefix-extend: {:?} → {:?}",
                last_committed,
                snapshot.committed
            );
        }
        if !snapshot.committed.is_empty() {
            last_committed = snapshot.committed.clone();
        }

        committed_word_peak = committed_word_peak.max(snapshot.committed_words.len());
        tentative_word_peak = tentative_word_peak.max(snapshot.tentative_words.len());

        // Emission cadence: the fed-audio time (ms) at which the display
        // text first changed, i.e. when the model produced new words.
        let display = format!("{}|{}", snapshot.committed, snapshot.tentative);
        if display != last_seen_display {
            emission_times_ms.push((chunk_count as u64 - 1) * CHUNK_MS as u64);
            last_seen_display = display;
        }
    }

    // Final flush — `finish` re-decodes the open region with full context
    // and freezes everything, exactly like the worker's Finalize arm.
    let final_events = session.finish();
    let final_snapshot = tracker.on_events(final_events.into_iter());
    let final_text = tracker.committed_text().to_string();

    println!("spike: final text: {:?}", final_text);
    println!(
        "spike: final text ({} chars): {}",
        final_text.chars().count(),
        final_text
    );
    println!(
        "spike: committed words peak {}, tentative words peak {}",
        committed_word_peak, tentative_word_peak
    );

    // RTF = total push time / audio duration (real-time viability).
    let audio_s = samples.len() as f64 / SAMPLE_RATE as f64;
    let rtf = push_ms_total / (audio_s * 1000.0);
    println!(
        "spike: {} chunks, push total {:.1} ms, audio {:.2} s, RTF {:.3}",
        chunk_count, push_ms_total, audio_s, rtf
    );

    // Emission cadence: gaps between successive new-text appearances ARE
    // the model's live emission cadence. Median is robust to silences
    // (which stretch one gap by design).
    let mut gaps: Vec<u64> = emission_times_ms
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .collect();
    gaps.sort_unstable();
    let median_gap = gaps.get(gaps.len() / 2).copied().unwrap_or(0);
    println!(
        "spike: {} emissions, median inter-emission {} ms",
        emission_times_ms.len(),
        median_gap
    );

    // 1. The model must produce real text for this speech sample.
    assert!(
        !final_text.trim().is_empty(),
        "tinyasr streaming produced no final text"
    );
    // 2. Final word times non-decreasing within each tier (post-finish).
    assert_times_non_decreasing(&final_snapshot.committed_words, "committed(final)");
    assert_times_non_decreasing(&final_snapshot.tentative_words, "tentative(final)");
    // 3. Prefix-extension was asserted per chunk (committed only appends).
    // 4. RTF sanity: keep up with real time on this machine (upstream demos
    //    run far under 1.0; generous headroom for slower boxes).
    assert!(
        rtf < 1.0,
        "streaming RTF {} ≥ 1.0 — cannot keep up with real time",
        rtf
    );
}

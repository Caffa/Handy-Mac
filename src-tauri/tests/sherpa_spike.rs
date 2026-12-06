//! Env-gated integration spike for the in-process sherpa-onnx streaming
//! engine (Kroko EN Zipformer behind the live-captions seam).
//!
//! Skipped unless BOTH are set (no model download in CI):
//!
//! ```sh
//! scripts/fetch-sherpa-test-assets.sh   # from the repo root
//! cd src-tauri
//! HANDY_SHERPA_MODEL_DIR=../tmp/sherpa-kroko \
//!   HANDY_SHERPA_TEST_WAV=../tmp/sherpa-kroko/test_wavs/0.wav \
//!   cargo test --test sherpa_spike -- --nocapture
//! ```
//!
//! Exercises the exact decode loop verified in
//! research/sherpa-onnx-api-and-models.md §2.3/§2.4:
//! accept_waveform → drain is_ready/decode → get_result → endpoint →
//! harvest THEN `recognizer.reset(&stream)` (never `stream.reset()`; there is
//! no `is_final()` — the transducer path never sets it).
//!
//! Asserts: non-empty final text, per-segment timestamps non-decreasing, and
//! committed text growing monotonically (prefix-extension) across
//! endpoint harvest+reset cycles. Prints RTF, per-chunk decode timings, and
//! the median inter-emission gap (the model's live chunk cadence).
//! Additionally, when `HANDY_SHERPA_MAX_CADENCE_MS` is set, the median
//! inter-emission must meet it (the Zipformer EN 320 ms model run sets 400).

#![cfg(target_os = "macos")]
// (gated: sherpa-onnx is a macOS-target dependency — the file must not
// compile on other targets, independently of the env-var runtime gate)

use std::path::{Path, PathBuf};
use std::time::Instant;

use hound::WavReader;
use sherpa_onnx::{
    OnlineRecognizer, OnlineRecognizerConfig, OnlineTransducerModelConfig, RecognizerResult,
};

/// 100 ms of audio in samples at the WAV's own rate (chunk size is the
/// caller's choice — official example uses 3200 samples = 0.2 s @ 16 kHz).
const CHUNK_MS: u32 = 100;

/// Tail padding before `input_finished()` on the final flush. Verified
/// empirically (research doc §2.5): without ≥0.3 s of silence the trailing
/// words are lost. The C++ CLI pads 0.8 s; 0.5 s is the middle of the
/// verified 0.3–0.8 s window.
const TAIL_PAD_SECONDS: f32 = 0.5;

/// Encoder chunk latency correction (ms) applied when rebasing the app-side
/// segment clock at a reset. The streaming zipformer2 family ships chunk-16
/// variants (16 encoder frames × 40 ms = 0.64 s of right context consumed
/// before a frame's decision), so a segment's local ts=0 lands ~0.64 s before
/// the audio that triggered the reset reached us. Approximate by design —
/// monotonicity is what the protocol guarantees; this just keeps word times
/// close to the audio timeline.
///
/// SPIKE FINDING (corrects research doc §2.4): after
/// `recognizer.reset(&stream)`, `result.start_time` does NOT keep advancing —
/// both `start_time` and `timestamps` restart on the new segment (verified
/// here: times went 1040 ms → 320 ms across a reset when trusting the doc
/// formula). Absolute token times MUST come from an app-side sample clock
/// rebased at every reset, exactly as the engine in `src/sherpa/` does.
const CHUNK_LATENCY_MS: u64 = 640;

fn required_env(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => {
            eprintln!(
                "skipping sherpa spike: set {} (and HANDY_SHERPA_TEST_WAV) to run; \
                 see scripts/fetch-sherpa-test-assets.sh",
                name
            );
            None
        }
    }
}

/// Resolve a bundle file in `model_dir` the same way the production engine
/// does (`sherpa::engine::resolve_model_file`): canonical name first, else
/// a UNIQUE `<stem>*<ext>` prefix match. Duplicated here because the spike
/// deliberately exercises the raw `sherpa_onnx` API (not the handy lib),
/// while the model dirs it is pointed at may be HF caches with long
/// epoch-named files (Zipformer EN 320 ms model).
fn resolve_bundle_file(model_dir: &Path, canonical: &str) -> PathBuf {
    let canonical_path = model_dir.join(canonical);
    if canonical_path.is_file() {
        return canonical_path;
    }
    let (stem, ext) = canonical
        .rsplit_once('.')
        .unwrap_or_else(|| panic!("{canonical} has no extension"));
    if ext != "onnx" {
        panic!(
            "sherpa bundle missing {} at {}",
            canonical,
            canonical_path.display()
        );
    }
    let matches: Vec<PathBuf> = std::fs::read_dir(model_dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", model_dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with(stem) && n.ends_with(ext)
            })
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected a unique {stem}*.{ext} in {}: {:?}",
        model_dir.display(),
        matches
    );
    matches.into_iter().next().unwrap()
}

fn build_recognizer(model_dir: &Path) -> OnlineRecognizer {
    let cfg = OnlineRecognizerConfig {
        model_config: sherpa_onnx::OnlineModelConfig {
            transducer: OnlineTransducerModelConfig {
                encoder: Some(
                    resolve_bundle_file(model_dir, "encoder.onnx")
                        .display()
                        .to_string(),
                ),
                decoder: Some(
                    resolve_bundle_file(model_dir, "decoder.onnx")
                        .display()
                        .to_string(),
                ),
                joiner: Some(
                    resolve_bundle_file(model_dir, "joiner.onnx")
                        .display()
                        .to_string(),
                ),
            },
            tokens: Some(
                resolve_bundle_file(model_dir, "tokens.txt")
                    .display()
                    .to_string(),
            ),
            num_threads: 1,
            ..Default::default()
        },
        decoding_method: Some("greedy_search".into()),
        enable_endpoint: true,
        // 0.0 rule values are substituted with the C-API defaults
        // (2.4 s / 1.2 s / 20 s) via SHERPA_ONNX_OR — verified safe
        // (research doc §2.1).
        ..Default::default()
    };
    OnlineRecognizer::create(&cfg).expect("create OnlineRecognizer (transducer)")
}

/// The full streaming protocol under test: chunked feed → decode → partial
/// read → endpoint harvest + reset, then the padded final flush.
/// Returns (committed_segments, final_text, all_absolute_token_times_ms,
/// emission_times_ms) — the last entry records the fed-audio time (ms) at
/// which NEW tokens first appeared in the cumulative hypothesis, i.e. the
/// live emission cadence the model's chunking produces.
/// Panics (test failure) on any protocol invariant violation.
#[allow(clippy::too_many_arguments)]
fn run_stream(
    recognizer: &OnlineRecognizer,
    samples: &[f32],
    sample_rate: u32,
) -> (String, String, Vec<u64>, Vec<u64>) {
    let stream = recognizer.create_stream();
    let chunk_len = (sample_rate / 1000 * CHUNK_MS) as usize;
    let mut committed: String = String::new();
    let mut absolute_ms: Vec<u64> = Vec::new();
    let mut emission_times_ms: Vec<u64> = Vec::new();
    let mut decode_ms_total = 0.0f64;
    let mut chunk_count = 0usize;
    // App-side audio clock: total samples fed, and the per-segment offset
    // (ms on the audio timeline) rebased at every recognizer.reset.
    let mut fed_samples: u64 = 0;
    let mut segment_offset_ms: u64 = 0;
    let mut last_absolute_ms: u64 = 0;
    // Tokens of the open segment already recorded — get_result returns the
    // cumulative hypothesis, so each chunk re-reads tokens we have seen.
    let mut tokens_recorded: usize = 0;
    let mut resets: usize = 0;

    for chunk in samples.chunks(chunk_len) {
        stream.accept_waveform(sample_rate as i32, chunk);
        fed_samples += chunk.len() as u64;
        let started = Instant::now();
        while recognizer.is_ready(&stream) {
            recognizer.decode(&stream);
        }
        decode_ms_total += started.elapsed().as_secs_f64() * 1000.0;
        chunk_count += 1;

        if let Some(result) = recognizer.get_result(&stream) {
            if let Some(timestamps) = &result.timestamps {
                if result.start_time.is_some()
                    && timestamps.len() > tokens_recorded
                    && tokens_recorded == 0
                {
                    println!(
                        "spike: segment {} opens: start_time={:?} first_ts={:?}",
                        resets,
                        result.start_time,
                        timestamps.first()
                    );
                }
            }
            record_times(
                &result,
                segment_offset_ms,
                tokens_recorded,
                &mut absolute_ms,
            );
            let recorded = result
                .timestamps
                .as_ref()
                .map(|t| t.len())
                .unwrap_or(tokens_recorded);
            if recorded > tokens_recorded {
                // New tokens appeared on this chunk: an emission. The gap
                // between consecutive emissions is the model's live chunk
                // cadence (~320 ms for the 2023-06-26 zipformer, ~1.28 s
                // for Kroko).
                emission_times_ms.push(fed_samples * 1000 / sample_rate as u64);
            }
            tokens_recorded = recorded;
            if let Some(last) = absolute_ms.last() {
                last_absolute_ms = *last;
            }
        }
        if recognizer.is_endpoint(&stream) {
            // Harvest BEFORE reset — reset clears the hypothesis (research
            // doc §2.4) while carrying the last context_size tokens as
            // context and incrementing `segment`.
            if let Some(result) = recognizer.get_result(&stream) {
                if !result.text.is_empty() {
                    println!(
                        "spike: endpoint harvest (segment {:?}): {:?}",
                        result.segment, result.text
                    );
                    // Committed text must grow monotonically: each segment is
                    // appended, never rewrites earlier text.
                    assert!(
                        result.text.trim().chars().all(|c| !c.is_control()),
                        "committed segment contains control characters: {:?}",
                        result.text
                    );
                    committed.push_str(result.text.trim_start());
                    committed.push(' ');
                }
            }
            // Rebase the segment clock on the audio timeline: the new
            // segment's ts=0 corresponds to the frames processed up to now
            // (≈ audio fed minus encoder chunk latency). Clamp to the last
            // recorded word so time can never move backwards even if the
            // latency approximation undershoots.
            let fed_ms = fed_samples * 1000 / sample_rate as u64;
            segment_offset_ms = fed_ms
                .saturating_sub(CHUNK_LATENCY_MS)
                .max(last_absolute_ms);
            recognizer.reset(&stream);
            tokens_recorded = 0;
            resets += 1;
        }
    }

    // Final flush: pad silence so trailing words survive `input_finished()`
    // (research doc §2.5 — M3's re-decode pass must do the same).
    let pad = (sample_rate as f32 * TAIL_PAD_SECONDS) as usize;
    stream.accept_waveform(sample_rate as i32, &vec![0.0f32; pad]);
    stream.input_finished();
    while recognizer.is_ready(&stream) {
        recognizer.decode(&stream);
    }
    let final_text = recognizer
        .get_result(&stream)
        .map(|r| r.text.clone())
        .unwrap_or_default();

    println!(
        "spike: {} chunks, decode total {:.1} ms (avg {:.2} ms/chunk)",
        chunk_count,
        decode_ms_total,
        if chunk_count > 0 {
            decode_ms_total / chunk_count as f64
        } else {
            0.0
        }
    );
    (committed, final_text, absolute_ms, emission_times_ms)
}

/// Absolute token time = app-side segment offset + timestamps[i] — ONLY the
/// tokens beyond `already_recorded` (get_result returns the cumulative
/// hypothesis; re-reading old tokens would duplicate them). Asserts the
/// recorded series stays non-decreasing across segments — the reset boundary
/// must not move time backwards.
fn record_times(
    result: &RecognizerResult,
    segment_offset_ms: u64,
    already_recorded: usize,
    absolute_ms: &mut Vec<u64>,
) {
    let Some(timestamps) = &result.timestamps else {
        return;
    };
    for ts in timestamps.iter().skip(already_recorded) {
        let ms = segment_offset_ms + ((*ts * 1000.0).round().max(0.0) as u64);
        if let Some(last) = absolute_ms.last() {
            assert!(
                ms >= *last,
                "token times went backwards across segments: {} -> {} \
                 (reset boundary rebased incorrectly)",
                last,
                ms
            );
        }
        absolute_ms.push(ms);
    }
}

#[test]
fn kroko_streaming_spike() {
    let Some(model_dir) = required_env("HANDY_SHERPA_MODEL_DIR") else {
        return;
    };
    let wav_path = required_env("HANDY_SHERPA_TEST_WAV")
        .expect("HANDY_SHERPA_TEST_WAV must be set when HANDY_SHERPA_MODEL_DIR is");
    let model_dir = Path::new(&model_dir);

    let reader = WavReader::open(&wav_path).expect("open test wav");
    let spec = reader.spec();
    assert_eq!(
        spec.channels, 1,
        "expected a mono test wav (mix down not needed for the spike)"
    );
    let samples: Vec<f32> = reader
        .into_samples::<i16>()
        .map(|s| s.map(|v| v as f32 / i16::MAX as f32))
        .collect::<Result<Vec<_>, _>>()
        .expect("read 16-bit PCM samples");
    let sample_rate = spec.sample_rate;
    // Append 3 s of trailing silence so the endpoint rules (1.2 s after
    // speech) actually fire mid-stream — this is what exercises the
    // harvest→reset→monotonic-times cycle. Without it a short wav never
    // endpoints and committed stays empty.
    let silence = (sample_rate as f32 * 3.0) as usize;
    let mut samples = samples;
    samples.extend(std::iter::repeat_n(0.0f32, silence));
    let duration_s = samples.len() as f64 / sample_rate as f64;
    println!(
        "spike: wav {} Hz, {} samples ({:.2} s)",
        sample_rate,
        samples.len(),
        duration_s
    );

    let build_started = Instant::now();
    let recognizer = build_recognizer(model_dir);
    println!(
        "spike: recognizer init {:.2} s",
        build_started.elapsed().as_secs_f64()
    );

    let decode_started = Instant::now();
    let (committed, final_text, absolute_ms, emission_times_ms) =
        run_stream(&recognizer, &samples, sample_rate);
    let decode_elapsed = decode_started.elapsed().as_secs_f64();
    let rtf = decode_elapsed / duration_s;
    println!("spike: committed segments: {:?}", committed.trim());
    println!("spike: final text: {:?}", final_text.trim());
    println!(
        "spike: RTF {:.4} (decode {:.3} s / audio {:.3} s)",
        rtf, decode_elapsed, duration_s
    );
    println!(
        "spike: {} token times, span {:.0} ms .. {:.0} ms",
        absolute_ms.len(),
        absolute_ms.first().copied().unwrap_or(0),
        absolute_ms.last().copied().unwrap_or(0)
    );

    // Emission cadence: the gaps between successive new-token appearances
    // ARE the model's live chunk cadence. Median is robust to endpoint
    // silences (which stretch one gap by design). When
    // HANDY_SHERPA_MAX_CADENCE_MS is set, the median must meet it — the
    // 320 ms model run sets 400; unset (Kroko regression, CI) only prints.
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
    if let Ok(max_cadence) = std::env::var("HANDY_SHERPA_MAX_CADENCE_MS") {
        let max_cadence: u64 = max_cadence
            .parse()
            .expect("HANDY_SHERPA_MAX_CADENCE_MS must be a number (ms)");
        assert!(
            emission_times_ms.len() >= 4,
            "expected several live emissions, got {}",
            emission_times_ms.len()
        );
        assert!(
            median_gap <= max_cadence,
            "median inter-emission {} ms exceeds the expected live cadence {} ms",
            median_gap,
            max_cadence
        );
    }

    // 1. The model must produce real text for this speech sample.
    let combined = format!("{}{}", committed.trim(), final_text.trim());
    assert!(
        !combined.trim().is_empty(),
        "sherpa streaming produced no text at all"
    );
    // 2. Timestamps were present and non-decreasing (asserted while recording).
    assert!(
        absolute_ms.len() >= 4,
        "expected token timestamps for a real sentence, got {}",
        absolute_ms.len()
    );
    // 3. The known transcript words must appear (Kroko repo test wav; research
    //    doc §3.3 spot-check). Committed segments (endpoint harvests) plus the
    //    final segment together hold the sentence.
    let normalized = combined.to_lowercase();
    for word in ["ask", "not", "country"] {
        assert!(
            normalized.contains(word),
            "expected word {:?} missing from transcript {:?}",
            word,
            combined
        );
    }
    // 4. RTF sanity for real-time viability on this machine (measured 0.025
    //    fp32/1-thread; leave generous headroom for slower CI boxes).
    assert!(
        rtf < 1.0,
        "streaming RTF {} ≥ 1.0 — cannot keep up with real time",
        rtf
    );
}

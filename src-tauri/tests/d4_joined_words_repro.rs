//! D4 repro experiment: joined-words defect at two-clause boundaries.
//!
//! Builds a two-clause signal (the Kroko test clip + 1.2 s of silence +
//! the same clip again) and runs it through BOTH caption text paths,
//! dumping escaped word-piece reprs at every stage so a join-boundary
//! defect (extra/missing space, frozen-prefix construction) is visible:
//!
//! (a) sherpa streaming engine path ([`SherpaEngine`], the live-captions
//!     model): every committed/tentative word list at each snapshot,
//!     especially around the silence boundary, plus the final committed
//!     word list and the protocol's joined text.
//!
//! (b) final batch path via transcribe-cpp (the batch engine that owns
//!     the final paste text): the transcript's escaped repr and its
//!     whitespace-split word pieces.
//!
//! Run (from the repo root):
//!
//! ```sh
//! # assets: scripts/fetch-sherpa-test-assets.sh (already at tmp/sherpa-kroko)
//! cd src-tauri
//! HANDY_SHERPA_MODEL_DIR=../tmp/sherpa-kroko \
//!   HANDY_SHERPA_TEST_WAV=../tmp/sherpa-kroko/test_wavs/0.wav \
//!   cargo test --test d4_joined_words_repro -- --nocapture
//! ```
//!
//! Optional env: HANDY_D4_BATCH_MODEL (default: the installed batch model
//! at ~/Library/Application Support/com.pais.handy/models/ggml-small.bin);
//! when absent, part (b) is skipped with a note. The clip repeats the SAME
//! sentence twice, so any join defect shows as a doubled/glued word pair
//! exactly at the gap — compare clause A's pieces against clause B's.

#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};

use handy_app_lib::sherpa::engine::SherpaEngine;

/// 100 ms feed chunks @ 16 kHz (matches sherpa_protocol.rs cadence).
const CHUNK_SAMPLES: usize = 1_600;
/// Silence between the two clauses (clear boundary for the join defect).
const CLAUSE_GAP_SECONDS: f32 = 1.2;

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

/// Read a WAV (any rate) as 16 kHz mono f32 samples.
fn read_wav_16k(path: &Path) -> Result<Vec<f32>, String> {
    let mut reader = hound::WavReader::open(path).map_err(|e| e.to_string())?;
    let spec = reader.spec();
    let samples: Vec<f32> = reader
        .samples::<i16>()
        .map(|s| s.map(|v| v as f32 / i16::MAX as f32))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(resample_linear(&samples, spec.sample_rate, 16_000))
}

/// Env var value, or a fallback path when that exists on disk; `None` when
/// neither (the caller skips that part with a note).
fn env_or_existing_path(name: &str, fallback: &Path) -> Option<PathBuf> {
    if let Ok(v) = std::env::var(name) {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    fallback.exists().then(|| fallback.to_path_buf())
}

/// Build the two-clause sample buffer: clause + gap + clause.
fn two_clause_samples(clause: &[f32]) -> Vec<f32> {
    let gap = (CLAUSE_GAP_SECONDS * 16_000.0) as usize;
    let mut out = Vec::with_capacity(clause.len() * 2 + gap);
    out.extend_from_slice(clause);
    out.resize(out.len() + gap, 0.0);
    out.extend_from_slice(clause);
    out
}

#[test]
fn d4_two_clause_streaming_and_batch_reprs() {
    let Some(model_dir) = env_or_existing_path(
        "HANDY_SHERPA_MODEL_DIR",
        Path::new("../tmp/sherpa-kroko"),
    ) else {
        eprintln!(
            "skipping D4 repro: set HANDY_SHERPA_MODEL_DIR \
             (see scripts/fetch-sherpa-test-assets.sh)"
        );
        return;
    };
    let Some(wav_path) = env_or_existing_path(
        "HANDY_SHERPA_TEST_WAV",
        Path::new("../tmp/sherpa-kroko/test_wavs/0.wav"),
    ) else {
        eprintln!("skipping D4 repro: set HANDY_SHERPA_TEST_WAV");
        return;
    };

    let clause = read_wav_16k(&wav_path).expect("read test wav");
    let samples = two_clause_samples(&clause);
    println!(
        "[D4-REPRO] clip {:.2}s x2 + {:.1}s gap = {:.2}s total",
        clause.len() as f32 / 16_000.0,
        CLAUSE_GAP_SECONDS,
        samples.len() as f32 / 16_000.0,
    );

    // ── (a) sherpa streaming engine path ──────────────────────────────
    let mut engine = SherpaEngine::new(Path::new(&model_dir))
        .expect("create SherpaEngine");
    let mut last_committed_words: Vec<String> = Vec::new();
    let mut fed_samples = 0usize;
    for chunk in samples.chunks(CHUNK_SAMPLES) {
        fed_samples += chunk.len();
        if let Some(snapshot) = engine.feed(chunk) {
            let texts: Vec<String> = snapshot
                .committed_words
                .iter()
                .map(|w| w.text.clone())
                .collect();
            if texts != last_committed_words {
                let boundary = fed_samples * 1000 / 16_000;
                println!(
                    "[D4-REPRO] t={}ms committed={:?} tentative={:?}",
                    boundary, texts, snapshot.tentative
                );
                last_committed_words = texts;
            }
        }
    }
    let final_snapshot = engine.finalize();
    let final_texts: Vec<String> = final_snapshot
        .committed_words
        .iter()
        .map(|w| w.text.clone())
        .collect();
    println!("[D4-REPRO] (a) final committed words = {:?}", final_texts);
    println!("[D4-REPRO] (a) final joined text   = {:?}", final_snapshot.committed);
    assert!(
        !final_texts.is_empty(),
        "sherpa stream produced no words — check the model dir"
    );
    // The same sentence decoded twice must produce the same word sequence
    // in both halves; a glued/extra piece at the gap shows up here.
    let half = final_texts.len() / 2;
    println!(
        "[D4-REPRO] (a) clause A words = {:?}\n[D4-REPRO] (a) clause B words = {:?}",
        &final_texts[..half.min(final_texts.len())],
        &final_texts[half.min(final_texts.len())..]
    );

    // ── (b) final batch path via transcribe-cpp ───────────────────────
    let batch_model = env_or_existing_path(
        "HANDY_D4_BATCH_MODEL",
        &PathBuf::from(
            std::env::var("HOME")
                .unwrap_or_default(),
        )
        .join(
            "Library/Application Support/com.pais.handy/models/ggml-small.bin",
        ),
    );
    let Some(batch_model) = batch_model else {
        eprintln!(
            "[D4-REPRO] (b) SKIPPED: no batch model found — set \
             HANDY_D4_BATCH_MODEL to a GGUF model path"
        );
        return;
    };
    transcribe_cpp::init_logging();
    if let Err(e) = transcribe_cpp::init_backends_default() {
        eprintln!("[D4-REPRO] (b) backend init warning: {}", e);
    }
    let model = transcribe_cpp::Model::load_with(
        &batch_model,
        &transcribe_cpp::ModelOptions {
            backend: transcribe_cpp::Backend::Auto,
            device: None,
        },
    )
    .expect("load batch model");
    let mut session = model.session().expect("create batch session");
    let result = session
        .run(&samples, &transcribe_cpp::RunOptions::default())
        .expect("batch run");
    let pieces: Vec<&str> = result.text.split_whitespace().collect();
    println!("[D4-REPRO] (b) batch text repr = {:?}", result.text);
    println!("[D4-REPRO] (b) batch word pieces = {:?}", pieces);
}

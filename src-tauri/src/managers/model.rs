use super::model_capabilities::{
    CapabilityProbe, CapabilityProber, Compatibility, GgufHeaderProber,
};
use crate::errors::AppError;
use crate::settings::{self, get_settings};
use anyhow::Result;
use futures_util::StreamExt;
use hf_hub::api::tokio::{ApiBuilder, CancellationToken, Progress};
use hf_hub::{Cache, Repo, RepoType};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use specta::Type;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// Where a model comes from and how Handy obtains it — the routing discriminant
/// for downloading and on-disk resolution.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub enum ModelSource {
    /// Direct HTTP download from a URL (current blob.handy.computer hosting).
    Url {
        url: String,
        /// Expected SHA-256 for integrity verification; `None` skips it.
        sha256: Option<String>,
    },
    /// A file inside a Hugging Face Hub repo, fetched via hf-hub into the shared
    /// HF cache (so other tools reuse it). The file within the repo is
    /// [`ModelInfo::filename`].
    HuggingFace { repo_id: String, revision: String },
    /// Already present on disk — a user-provided custom model, or one discovered
    /// in a shared cache. Nothing to download.
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub filename: String,
    pub source: ModelSource,
    pub size_mb: u64,
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub partial_size: u64,
    pub accuracy_score: f32,        // 0.0 to 1.0, higher is more accurate
    pub speed_score: f32,           // 0.0 to 1.0, higher is faster
    pub supports_translation: bool, // Whether the model supports translating to English
    pub is_recommended: bool,       // Whether this is the recommended model for new users
    pub supported_languages: Vec<String>, // Languages this model can transcribe
    pub supports_language_selection: bool, // Whether the user can explicitly pick a language
    pub is_custom: bool,            // Whether this is a user-provided custom model
    pub supports_streaming: bool, // Whether this model supports live streaming preview (transcribe-cpp)
    pub supports_language_detection: bool, // Whether the model can auto-detect language (gates the "Auto" option)
    pub dynamic_score: Option<BenchmarkScore>, // Measured speed score from benchmarking, None if not benchmarked
    /// Extra files downloaded alongside `filename` for multi-file model
    /// bundles. Empty for every single-file (transcribe-cpp) model —
    /// download/status/path logic short-circuits to the old behavior when
    /// empty. Non-empty marks a sherpa-onnx bundle (`filename` = primary
    /// encoder; the bundle carries decoder/joiner/tokens), loaded by the
    /// in-process engine in `src/sherpa/` (macOS only). See
    /// [`ModelManager::is_sherpa_model`].
    #[serde(default)]
    pub bundle_files: Vec<String>,
}
/// Measured speed and accuracy from benchmarking a model against history audio clips.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct BenchmarkScore {
    /// Model ID this score belongs to.
    pub model_id: String,
    /// Average transcription time in milliseconds across all benchmark clips.
    pub avg_ms: f64,
    /// Relative speed score (0.0–1.0), computed from avg_ms across all benchmarked models.
    /// Higher is faster. 0.0 means not benchmarked.
    pub speed_score: f32,
    /// Number of audio clips used in the benchmark.
    pub clip_count: u32,
    /// Timestamp (epoch seconds) when the benchmark was run.
    pub benchmarked_at: i64,
    /// Whether this model failed to produce any transcription during benchmarking.
    /// If true, avg_ms and speed_score should be ignored — the model could not transcribe.
    #[serde(default)]
    pub failed: bool,
}

/// A model that failed during benchmarking (could not load or could not transcribe).
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct BenchmarkModelFailure {
    /// Model ID that failed.
    pub model_id: String,
    /// Human-readable model name.
    pub model_name: String,
    /// Reason for failure: "load" if the model couldn't be loaded, "transcribe" if it loaded but produced no valid transcription.
    pub reason: String,
    /// Error message from the failure, if available.
    pub error: String,
}

/// Complete result from a benchmark run, including successful scores and failures.
#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct BenchmarkResult {
    /// Scores for models that were successfully benchmarked (new + re-scored existing).
    pub scores: Vec<BenchmarkScore>,
    /// Models that failed during benchmarking.
    pub failed_models: Vec<BenchmarkModelFailure>,
    /// Model IDs that were skipped because they already had benchmark data.
    pub skipped_model_ids: Vec<String>,
}

const CHINESE_LANGUAGE_CODE: &str = "zh";

fn recognition_language(language: &str) -> &str {
    match language {
        "zh-Hans" | "zh-Hant" => CHINESE_LANGUAGE_CODE,
        other => other,
    }
}

/// The base code Handy matches a language *intent* on: a tag's primary subtag,
/// with any BCP-47 region or script suffix dropped (`en-US` → `en`, `zh-CN` →
/// `zh`, `zh-Hant` → `zh`). Bare and three-letter codes (`haw`) pass through
/// unchanged. Lets a bare intent (`en`) match a model that advertises full
/// locales (`en-US`) without discarding the real code the engine needs.
fn base_language(language: &str) -> &str {
    language.split(&['-', '_'][..]).next().unwrap_or(language)
}

/// The stable user intent used to compare language codes across model
/// families. Norwegian Bokmål (`nb`) maps to Norwegian (`no`), while Nynorsk
/// (`nn`) remains distinct; Filipino (`fil`) maps to Tagalog (`tl`). This is
/// only for matching: callers must return/pass the model's original code.
pub(crate) fn canonical_language_code(language: &str) -> &str {
    match base_language(language) {
        "nb" => "no",
        "fil" => "tl",
        base => base,
    }
}

fn canonicalize_supported_languages(languages: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut canonical = Vec::with_capacity(languages.len());

    for language in languages {
        let language = recognition_language(&language).to_string();
        if seen.insert(language.clone()) {
            canonical.push(language);
        }
    }

    canonical
}

/// One downloadable quantization of a model. Mirrors a `files[]` entry in
/// `catalog.json`, so it deserializes straight from the catalog.
#[derive(Debug, Clone, Deserialize)]
pub struct QuantFile {
    pub filename: String,
    pub quant: String,
    pub size_bytes: u64,
    /// Content sha256 — the trust anchor for downloads from any source (HF or
    /// mirror). `None` only for catalogs predating the field.
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Pick the default quant among `files`: the one whose `quant` matches
/// `default_quant`, else the first file. The single source of the "which file do
/// we surface" rule — shared by [`ModelDescriptor::default_file`] and the
/// catalog's id construction so the two can never drift.
pub(crate) fn default_quant_file<'a>(
    files: &'a [QuantFile],
    default_quant: Option<&str>,
) -> Option<&'a QuantFile> {
    files
        .iter()
        .find(|f| Some(f.quant.as_str()) == default_quant)
        .or_else(|| files.first())
}

/// Live, on-disk status — the half of [`ModelInfo`] that isn't part of the
/// static spec. Kept separate so a descriptor stays purely descriptive and
/// status can be recomputed without rebuilding it.
#[derive(Debug, Clone, Default)]
pub struct DiskStatus {
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub partial_size: u64,
}

/// The spec of a bundled catalog model: everything in `catalog.json` normalised
/// into one shape, rendered into the frontend-facing [`ModelInfo`] via
/// [`ModelDescriptor::to_model_info`] by combining it with a [`DiskStatus`].
/// (The catalog is the only producer that routes through this; the legacy table
/// and on-disk scans build `ModelInfo` directly.)
#[derive(Debug, Clone)]
pub struct ModelDescriptor {
    pub id: String,
    pub source: ModelSource,
    pub name: String,
    pub description: String,
    pub caps: CapabilityProbe,
    pub files: Vec<QuantFile>,
    pub default_quant: Option<String>,
    pub speed_score: f32,
    pub accuracy_score: f32,
    /// Editorial sort priority across the whole catalog (lower = higher). Drives
    /// list ordering; independent of `recommended`.
    pub recommended_rank: Option<u32>,
    /// Whether this is part of the small curated set shown to new users in
    /// onboarding (and badged "Recommended"). A model can be ranked for ordering
    /// without being in this set.
    pub recommended: bool,
}

impl ModelDescriptor {
    /// The quant we surface for download/size: the declared default, else the
    /// first file.
    fn default_file(&self) -> Option<&QuantFile> {
        default_quant_file(&self.files, self.default_quant.as_deref())
    }

    /// Render the frontend-facing [`ModelInfo`] by combining this spec with live
    /// disk `status`.
    pub fn to_model_info(&self, status: &DiskStatus) -> ModelInfo {
        let file = self.default_file();
        let languages =
            canonicalize_supported_languages(self.caps.languages.clone().unwrap_or_default());
        ModelInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            description: self.description.clone(),
            filename: file.map(|f| f.filename.clone()).unwrap_or_default(),
            source: self.source.clone(),
            size_mb: file.map(|f| f.size_bytes / (1024 * 1024)).unwrap_or(0),
            is_downloaded: status.is_downloaded,
            is_downloading: status.is_downloading,
            partial_size: status.partial_size,
            accuracy_score: self.accuracy_score,
            speed_score: self.speed_score,
            supports_translation: self.caps.supports_translation.unwrap_or(false),
            is_recommended: self.recommended,
            supports_language_selection: languages.len() > 1,
            supported_languages: languages,
            // Catalog models are always HF-sourced downloads, never user-dropped
            // custom files (those bypass the descriptor and set this directly).
            is_custom: false,
            supports_streaming: self.caps.supports_streaming.unwrap_or(false),
            supports_language_detection: self.caps.supports_language_detect.unwrap_or(false),
            dynamic_score: None,
            bundle_files: Vec::new(),
        }
    }
}

/// Resolve the user's persisted language *intent* (`"auto"` or a language code)
/// into the language a given model will actually use.
///
/// The canonical coercion used on every transcription path: computed at the
/// point of use and **never written back** to settings, so the user's last
/// explicit intent survives switching to an incompatible model and back.
///
/// Matching is base-aware ([`base_language`]) and returns the model's own
/// *concrete* code, so a bare intent (`en`) resolves to the exact string the
/// engine's prompt table expects (`en-US`) for models that advertise full
/// BCP-47 locales. Chinese *script* intents (`zh-Hans`/`zh-Hant`) are the sole
/// exception: they pass through unchanged so the downstream Simplified /
/// Traditional output conversion still fires (the engine path collapses them to
/// a plain Chinese code separately).
pub fn effective_language(
    intent: &str,
    supported_languages: &[String],
    supports_language_detection: bool,
) -> String {
    if supported_languages.is_empty() {
        return intent.to_string();
    }

    if intent != "auto" {
        // Prefer the same base code before considering an equivalence alias. If
        // a future model advertises both `no` and `nb`, an explicit `nb` intent
        // must select `nb`, regardless of capability-list order.
        let exact_base_match = supported_languages
            .iter()
            .find(|language| base_language(language) == base_language(intent));
        let equivalent_match = || {
            supported_languages.iter().find(|language| {
                canonical_language_code(language) == canonical_language_code(intent)
            })
        };

        if let Some(code) = exact_base_match.or_else(equivalent_match) {
            if intent == "zh-Hans" || intent == "zh-Hant" {
                return intent.to_string();
            }
            return code.clone();
        }
    }

    if supports_language_detection {
        return "auto".to_string();
    }

    // Model can't auto-detect and the intent isn't usable: fall back to a
    // concrete language (prefer English) so we never hand the engine "auto".
    if let Some(en) = supported_languages
        .iter()
        .find(|language| base_language(language) == "en")
    {
        return en.clone();
    }
    recognition_language(&supported_languages[0]).to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Type)]
pub struct DownloadProgress {
    pub model_id: String,
    pub downloaded: u64,
    pub total: u64,
    pub percentage: f64,
}

/// Resolve a Hugging Face model file in the shared HF cache, if already present.
/// Uses hf-hub's stock location (HF_HOME or ~/.cache/huggingface/hub) so
/// downloads are shared with other tools.
fn hf_cached_path(repo_id: &str, revision: &str, filename: &str) -> Option<PathBuf> {
    Cache::from_env()
        .repo(Repo::with_revision(
            repo_id.to_string(),
            RepoType::Model,
            revision.to_string(),
        ))
        .get(filename)
}

/// Derive a bundle file's URL from the primary download URL by swapping the
/// trailing primary filename for the bundle filename (tinyasr hosts its VAD
/// pack beside the ASR pack in the same repo directory). Returns `None` when
/// the URL does not end with the primary filename, so the caller can fail the
/// download loudly instead of silently fetching a wrong URL.
fn derive_bundle_url(
    primary_url: &str,
    primary_filename: &str,
    bundle_filename: &str,
) -> Option<String> {
    primary_url
        .strip_suffix(primary_filename)
        .map(|prefix| format!("{}{}", prefix, bundle_filename))
}

/// Friendly name advertised by GGUF metadata, if present. Empty strings are not
/// useful display names, so callers can keep their filename/repo fallback.
fn probed_display_name(probe: &CapabilityProbe) -> Option<String> {
    probe
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// Capability fields for a locally-discovered on-disk model, derived from its
/// GGUF header probe. Anything without readable GGUF metadata — a legacy `.bin`
/// file, or a header that simply omits a key — collapses to "no advertised
/// capability"; transcribe-cpp still reconciles the real values at load time.
/// Shared by both local discovery paths (custom models dir + HF cache) so they
/// surface capabilities identically.
struct LocalCaps {
    supports_streaming: bool,
    supports_translation: bool,
    supports_language_selection: bool,
    supports_language_detection: bool,
    supported_languages: Vec<String>,
}

fn local_caps(probe: &CapabilityProbe) -> LocalCaps {
    let languages = canonicalize_supported_languages(probe.languages.clone().unwrap_or_default());
    LocalCaps {
        supports_streaming: probe.supports_streaming.unwrap_or(false),
        supports_translation: probe.supports_translation.unwrap_or(false),
        // Only offer a language picker when there's more than one to choose.
        supports_language_selection: languages.len() > 1,
        supports_language_detection: probe.supports_language_detect.unwrap_or(false),
        supported_languages: languages,
    }
}

/// Bridges hf-hub's async download progress to Handy's `model-download-progress`
/// event. hf-hub clones the reporter, so shared state lives behind an `Arc`.
#[derive(Clone)]
struct HfDownloadProgress {
    app_handle: AppHandle,
    model_id: String,
    state: Arc<Mutex<HfProgressState>>,
    /// When true (multi-file bundle download), `init` ADDS each file's size
    /// to the running total instead of resetting it, so `downloaded/total`
    /// aggregates across all files. Single-file downloads keep the exact
    /// old reset-per-download behavior.
    aggregate: bool,
}

struct HfProgressState {
    total: u64,
    downloaded: u64,
    last_emit: Instant,
}

impl HfDownloadProgress {
    fn new(app_handle: AppHandle, model_id: String) -> Self {
        Self {
            app_handle,
            model_id,
            state: Arc::new(Mutex::new(HfProgressState {
                total: 0,
                downloaded: 0,
                last_emit: Instant::now(),
            })),
            aggregate: false,
        }
    }

    fn emit(&self, downloaded: u64, total: u64) {
        let percentage = if total > 0 {
            (downloaded as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        let _ = self.app_handle.emit(
            "model-download-progress",
            &DownloadProgress {
                model_id: self.model_id.clone(),
                downloaded,
                total,
                percentage,
            },
        );
    }
}

impl Progress for HfDownloadProgress {
    async fn init(&mut self, size: usize, _filename: &str) {
        let emitted_total = {
            let mut st = self.state.lock().unwrap();
            if self.aggregate {
                // Bundle download: accumulate each file's size into the
                // running total; `downloaded` keeps counting across files.
                st.total = st.total.saturating_add(size as u64);
            } else {
                st.total = size as u64;
                st.downloaded = 0;
            }
            st.last_emit = Instant::now();
            st.total
        };
        self.emit(0, emitted_total);
    }

    async fn update(&mut self, size: usize) {
        let (downloaded, total, emit) = {
            let mut st = self.state.lock().unwrap();
            st.downloaded = st.downloaded.saturating_add(size as u64);
            let now = Instant::now();
            // Throttle to ~10 updates/sec, but always emit the final byte.
            let emit = now.duration_since(st.last_emit) >= Duration::from_millis(100)
                || (st.total > 0 && st.downloaded >= st.total);
            if emit {
                st.last_emit = now;
            }
            (st.downloaded, st.total, emit)
        };
        if emit {
            self.emit(downloaded, total);
        }
    }

    async fn finish(&mut self) {
        let total = {
            let st = self.state.lock().unwrap();
            st.total.max(st.downloaded)
        };
        self.emit(total, total);
    }
}

/// RAII guard that clears the `is_rescanning` single-flight flag on drop, so the
/// slot is released on every exit path (including early returns and `?`).
struct RescanGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for RescanGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// RAII guard that cleans up download state (`is_downloading` flag and cancel flag)
/// when dropped, unless explicitly disarmed. This ensures consistent cleanup on
/// every error path without requiring manual cleanup at each `?` or `return Err`.
struct DownloadCleanup<'a> {
    available_models: &'a Mutex<HashMap<String, ModelInfo>>,
    cancel_flags: &'a Arc<Mutex<HashMap<String, CancellationToken>>>,
    model_id: String,
    disarmed: bool,
}

impl<'a> Drop for DownloadCleanup<'a> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(self.model_id.as_str()) {
                model.is_downloading = false;
            }
        }
        self.cancel_flags.lock().unwrap().remove(&self.model_id);
    }
}

/// A retired ONNX model: nothing can load it anymore, but it may still be on
/// disk. The update screen offers its GGUF replacement and then deletes it.
/// This table is the single source of truth for retired models; the frontend
/// only renders what `get_retired_models` reports.
struct RetiredOnnxModel {
    id: &'static str,
    name: &'static str,
    /// Every name the model was stored under in the models dir: a directory,
    /// or for GigaAM before #1088, a single `.onnx` file.
    disk_names: &'static [&'static str],
    size_mb: u64,
    /// Hugging Face repo of the catalog model that replaces it.
    replacement_repo: &'static str,
}

const RETIRED_ONNX_MODELS: &[RetiredOnnxModel] = &[
    RetiredOnnxModel {
        id: "parakeet-tdt-0.6b-v2",
        name: "Parakeet V2",
        disk_names: &["parakeet-tdt-0.6b-v2-int8"],
        size_mb: 451,
        replacement_repo: "handy-computer/parakeet-tdt-0.6b-v2-gguf",
    },
    RetiredOnnxModel {
        id: "parakeet-tdt-0.6b-v3",
        name: "Parakeet V3",
        disk_names: &["parakeet-tdt-0.6b-v3-int8"],
        size_mb: 456,
        replacement_repo: "handy-computer/parakeet-tdt-0.6b-v3-gguf",
    },
    RetiredOnnxModel {
        id: "moonshine-base",
        name: "Moonshine Base",
        disk_names: &["moonshine-base"],
        size_mb: 55,
        replacement_repo: "handy-computer/moonshine-base-gguf",
    },
    RetiredOnnxModel {
        id: "moonshine-tiny-streaming-en",
        name: "Moonshine V2 Tiny",
        disk_names: &["moonshine-tiny-streaming-en"],
        size_mb: 31,
        replacement_repo: "handy-computer/moonshine-streaming-tiny-gguf",
    },
    RetiredOnnxModel {
        id: "moonshine-small-streaming-en",
        name: "Moonshine V2 Small",
        disk_names: &["moonshine-small-streaming-en"],
        size_mb: 99,
        replacement_repo: "handy-computer/moonshine-streaming-small-gguf",
    },
    RetiredOnnxModel {
        id: "moonshine-medium-streaming-en",
        name: "Moonshine V2 Medium",
        disk_names: &["moonshine-medium-streaming-en"],
        size_mb: 192,
        replacement_repo: "handy-computer/moonshine-streaming-medium-gguf",
    },
    RetiredOnnxModel {
        id: "sense-voice-int8",
        name: "SenseVoice",
        disk_names: &["sense-voice-int8"],
        size_mb: 152,
        replacement_repo: "handy-computer/SenseVoiceSmall-gguf",
    },
    RetiredOnnxModel {
        id: "gigaam-v3-e2e-ctc",
        name: "GigaAM v3",
        disk_names: &["giga-am-v3-int8", "giga-am-v3.int8.onnx"],
        size_mb: 151,
        replacement_repo: "handy-computer/gigaam-v3-e2e-ctc-gguf",
    },
    RetiredOnnxModel {
        id: "canary-180m-flash",
        name: "Canary 180M Flash",
        disk_names: &["canary-180m-flash"],
        size_mb: 146,
        replacement_repo: "handy-computer/canary-180m-flash-gguf",
    },
    RetiredOnnxModel {
        id: "canary-1b-v2",
        name: "Canary 1B v2",
        disk_names: &["canary-1b-v2"],
        size_mb: 691,
        replacement_repo: "handy-computer/canary-1b-v2-gguf",
    },
    RetiredOnnxModel {
        id: "cohere-int8",
        name: "Cohere",
        disk_names: &["cohere-int8"],
        size_mb: 1708,
        replacement_repo: "handy-computer/cohere-transcribe-03-2026-gguf",
    },
];

/// A retired ONNX model found on disk.
#[derive(Serialize, Clone, Debug, Type)]
pub struct RetiredModel {
    pub id: String,
    pub name: String,
    pub size_mb: u64,
    pub replacement_repo: String,
}

pub struct ModelManager {
    app_handle: AppHandle,
    models_dir: PathBuf,
    available_models: Mutex<HashMap<String, ModelInfo>>,
    cancel_flags: Arc<Mutex<HashMap<String, CancellationToken>>>,
    /// Single-flight guard for [`Self::rescan_local_models`] so concurrent
    /// refresh requests coalesce instead of scanning the disk in parallel.
    is_rescanning: Arc<AtomicBool>,
}

impl ModelManager {
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        // Create models directory in app data
        let models_dir = crate::portable::app_data_dir(app_handle)
            .map_err(|e| AppError::path_resolution(format!("Failed to get app data dir: {}", e)))?
            .join("models");

        if !models_dir.exists() {
            fs::create_dir_all(&models_dir)?;
        }

        let mut available_models = HashMap::new();

        // Whisper supported languages (99 languages from tokenizer)
        let whisper_languages: Vec<String> = vec![
            "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar",
            "sv", "it", "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu",
            "ta", "no", "th", "ur", "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa",
            "lv", "bn", "sr", "az", "sl", "kn", "et", "mk", "br", "eu", "is", "hy", "ne", "mn",
            "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si", "km", "sn", "yo", "so", "af", "oc",
            "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo", "ht", "ps", "tk", "nn",
            "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln", "ha", "ba", "jw",
            "su", "yue",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        available_models.insert(
            "small".to_string(),
            ModelInfo {
                id: "small".to_string(),
                name: "Whisper Small".to_string(),
                description: "Fast and fairly accurate.".to_string(),
                filename: "ggml-small.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-small.bin".to_string(),
                    sha256: Some(
                        "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b"
                            .to_string(),
                    ),
                },
                size_mb: 465,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                accuracy_score: 0.60,
                speed_score: 0.85,
                supports_translation: true,
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
                dynamic_score: None,
                bundle_files: Vec::new(),
            },
        );

        // Add downloadable models
        available_models.insert(
            "medium".to_string(),
            ModelInfo {
                id: "medium".to_string(),
                name: "Whisper Medium".to_string(),
                description: "Good accuracy, medium speed".to_string(),
                filename: "whisper-medium-q4_1.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/whisper-medium-q4_1.bin".to_string(),
                    sha256: Some(
                        "79283fc1f9fe12ca3248543fbd54b73292164d8df5a16e095e2bceeaaabddf57"
                            .to_string(),
                    ),
                },
                size_mb: 469,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                accuracy_score: 0.75,
                speed_score: 0.60,
                supports_translation: true,
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
                dynamic_score: None,
                bundle_files: Vec::new(),
            },
        );

        available_models.insert(
            "turbo".to_string(),
            ModelInfo {
                id: "turbo".to_string(),
                name: "Whisper Turbo".to_string(),
                description: "Balanced accuracy and speed.".to_string(),
                filename: "ggml-large-v3-turbo.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-large-v3-turbo.bin".to_string(),
                    sha256: Some(
                        "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69"
                            .to_string(),
                    ),
                },
                size_mb: 1549,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                accuracy_score: 0.80,
                speed_score: 0.40,
                supports_translation: false, // Turbo doesn't support translation
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
                dynamic_score: None,
                bundle_files: Vec::new(),
            },
        );

        available_models.insert(
            "large".to_string(),
            ModelInfo {
                id: "large".to_string(),
                name: "Whisper Large".to_string(),
                description: "Good accuracy, but slow.".to_string(),
                filename: "ggml-large-v3-q5_0.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/ggml-large-v3-q5_0.bin".to_string(),
                    sha256: Some(
                        "d75795ecff3f83b5faa89d1900604ad8c780abd5739fae406de19f23ecd98ad1"
                            .to_string(),
                    ),
                },
                size_mb: 1031,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                accuracy_score: 0.85,
                speed_score: 0.30,
                supports_translation: true,
                is_recommended: false,
                supported_languages: whisper_languages.clone(),
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
                dynamic_score: None,
                bundle_files: Vec::new(),
            },
        );

        available_models.insert(
            "breeze-asr".to_string(),
            ModelInfo {
                id: "breeze-asr".to_string(),
                name: "Breeze ASR".to_string(),
                description: "Optimized for Taiwanese Mandarin. Code-switching support."
                    .to_string(),
                filename: "breeze-asr-q5_k.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://blob.handy.computer/breeze-asr-q5_k.bin".to_string(),
                    sha256: Some(
                        "8efbf0ce8a3f50fe332b7617da787fb81354b358c288b008d3bdef8359df64c6"
                            .to_string(),
                    ),
                },
                size_mb: 1030,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                accuracy_score: 0.85,
                speed_score: 0.35,
                supports_translation: false,
                is_recommended: false,
                supported_languages: whisper_languages,
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                supports_language_detection: true,
                dynamic_score: None,
                bundle_files: Vec::new(),
            },
        );

        // Experimental in-process streaming engine (macOS only — the sherpa
        // module and its engine live behind `#[cfg(target_os = "macos")]`,
        // so the entry is meaningless elsewhere). Bundle model: `filename`
        // is the primary encoder, `bundle_files` carries the rest; see
        // `is_sherpa_model` / the bundle-aware download+path logic below.
        #[cfg(target_os = "macos")]
        available_models.insert(
            "csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06".to_string(),
            ModelInfo {
                id: "csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06".to_string(),
                name: "Kroko English (Streaming)".to_string(),
                description: "Experimental streaming engine (English)".to_string(),
                filename: "encoder.onnx".to_string(),
                source: ModelSource::HuggingFace {
                    repo_id: "csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06"
                        .to_string(),
                    // Pinned to the repo commit the verified files
                    // (research doc §3.1 sizes + spike transcript) came
                    // from, so 'main' can't move the weights under us.
                    revision: "572aaf4e2e0c603c3fc2a574d096e755a178faa1".to_string(),
                },
                // fp32 encoder 70,092,599 B + decoder/joiner/tokens ~0.9 MB.
                size_mb: 71,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                // Streaming WER is unpublished (research doc §3.3);
                // provisional placement below Whisper Medium until measured
                // on Handy's tagged data (EXPERIMENTS.md flow).
                accuracy_score: 0.65,
                // Measured RTF 0.025–0.03 on Apple Silicon (research doc
                // §3.3 + spike) — comfortably real-time.
                speed_score: 0.9,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: true,
                supports_language_detection: false,
                dynamic_score: None,
                bundle_files: vec![
                    "decoder.onnx".to_string(),
                    "joiner.onnx".to_string(),
                    "tokens.txt".to_string(),
                ],
            },
        );

        // Second streaming entry: the classic LibriSpeech-trained streaming
        // zipformer (320 ms chunk cadence — decode_chunk_len=32 — vs
        // Kroko's ~1.28 s). Same `model_type=zipformer2` as Kroko, so the
        // identical `SherpaEngine` code path loads it; the engine resolves
        // the long epoch-named files via the prefix fallback
        // (`resolve_model_file`). macOS-only, same gate as Kroko.
        #[cfg(target_os = "macos")]
        available_models.insert(
            "csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26".to_string(),
            ModelInfo {
                id: "csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26".to_string(),
                name: "Zipformer English (Fast Streaming)".to_string(),
                description: "Experimental streaming engine (English) — 320 ms chunks".to_string(),
                filename: "encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx".to_string(),
                source: ModelSource::HuggingFace {
                    repo_id: "csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26".to_string(),
                    // Pinned to the repo commit the verified files
                    // (research doc §2 sizes) came from, so 'main' can't
                    // move the weights under us (Kroko precedent above).
                    revision: "672fbf1b30579d6585301139bb363f42a0ad4a24".to_string(),
                },
                // int8 encoder ~68 MB + decoder/joiner/tokens ~1.5 MB.
                size_mb: 68,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                // LibriSpeech-only training: WER 3.06/7.79 (test-clean/
                // other, 320 ms, greedy) but weaker on in-the-wild speech
                // than Kroko; provisional placement at Kroko's level until
                // measured on Handy's tagged data (EXPERIMENTS.md flow).
                accuracy_score: 0.65,
                // Research doc: RTF ~0.06–0.08 @2 threads on mac (int8,
                // 320 ms chunks) — comfortably real-time with 4 threads.
                speed_score: 0.9,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: true,
                supports_language_detection: false,
                dynamic_score: None,
                bundle_files: vec![
                    "decoder-epoch-99-avg-1-chunk-16-left-128.onnx".to_string(),
                    "joiner-epoch-99-avg-1-chunk-16-left-128.onnx".to_string(),
                    "tokens.txt".to_string(),
                ],
            },
        );

        // EXPERIMENT (private fork, user-approved): Telegram tinyasr live
        // engine, loaded by the in-process engine in `src/tinyasr/` (same
        // macOS gate). Pack URL + sha256 verified against upstream HEAD
        // e4faba5 (2026-12-07). GPL weights are downloaded at runtime and
        // never committed to the repo.
        #[cfg(target_os = "macos")]
        available_models.insert(
            "dkaraush/tinyasr-en-ru-uk".to_string(),
            ModelInfo {
                id: "dkaraush/tinyasr-en-ru-uk".to_string(),
                name: "Telegram tinyasr EN (experimental)".to_string(),
                description: "Experimental live engine (English) — committed/tentative words".to_string(),
                filename: "en-ru-uk.tzf.gz".to_string(),
                source: ModelSource::Url {
                    url: "https://raw.githubusercontent.com/dkaraush/tinyasr/e4faba513ab85def7327b09df39feb0edb06e3d6/models/en-ru-uk.tzf.gz".to_string(),
                    sha256: Some(
                        "5215d4e6c90b9c119f1267862d83833ba5b6ea9c28c5df4ebefe4265e26f2f53".to_string(),
                    ),
                },
                // Measured 33,400,935 bytes gz.
                size_mb: 33,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                // Unmeasured so far (EXPERIMENTS.md flow); provisional low
                // placement until scored on Handy's tagged data.
                accuracy_score: 0.5,
                // Tiny 33 MB int4 pack: very fast in upstream demos —
                // provisional high score until measured.
                speed_score: 0.95,
                supports_translation: false,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: false,
                is_custom: false,
                supports_streaming: true,
                supports_language_detection: false,
                dynamic_score: None,
                bundle_files: vec!["silero_vad.onnx.gz".to_string()],
            },
        );

        // Seed the bundled offline catalog before the on-disk scans, so a model
        // already in the HF cache dedups onto its richer catalog entry (the scans
        // only insert ids not already present) instead of showing as a bare cache
        // find. Additive — see `seed_catalog_models`.
        Self::seed_catalog_models(&mut available_models);

        // Auto-discover custom transcribe-cpp models (.bin / .gguf) in the models directory
        if let Err(e) = Self::discover_custom_transcribe_models(&models_dir, &mut available_models)
        {
            warn!("Failed to discover custom models: {}", e);
        }

        // Auto-discover transcribe-cpp GGUF models already in the shared HF cache.
        Self::discover_hf_cache_models(&mut available_models);

        let manager = Self {
            app_handle: app_handle.clone(),
            models_dir,
            available_models: Mutex::new(available_models),
            cancel_flags: Arc::new(Mutex::new(HashMap::new())),
            is_rescanning: Arc::new(AtomicBool::new(false)),
        };

        // Migrate any bundled models to user directory
        manager.migrate_bundled_models()?;

        // Check which models are already downloaded
        manager.update_download_status()?;

        // Auto-select a model if none is currently selected
        manager.auto_select_model_if_needed()?;

        // Load persisted benchmark scores
        manager.load_benchmark_scores();

        // Verify VAD model integrity at startup
        manager.verify_vad_integrity(&app_handle);

        Ok(manager)
    }

    pub fn get_available_models(&self) -> Vec<ModelInfo> {
        let mut list: Vec<ModelInfo> = {
            let models = self.available_models.lock().unwrap();
            models.values().cloned().collect()
        };
        // Stable, reasonable order: catalog editorial rank first (lower = higher
        // priority), then any other recommended model, then by accuracy, speed,
        // and name. `ModelInfo` doesn't carry rank, so resolve it by id from the
        // catalog here.
        list.sort_by(|a, b| {
            crate::catalog::rank_of(&a.id)
                .cmp(&crate::catalog::rank_of(&b.id))
                .then((!a.is_recommended).cmp(&(!b.is_recommended)))
                .then(b.accuracy_score.total_cmp(&a.accuracy_score))
                .then(b.speed_score.total_cmp(&a.speed_score))
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    /// Best-effort variant of [`get_available_models`] that returns `None`
    /// instead of blocking when the `available_models` mutex is held by
    /// another thread. Used by the tray menu rebuild to avoid freezing the
    /// main thread when model scanning/download threads are active.
    pub fn try_get_available_models(&self) -> Option<Vec<ModelInfo>> {
        self.available_models
            .try_lock()
            .ok()
            .map(|models| models.values().cloned().collect())
    }

    /// Seed the bundled catalog ([`crate::catalog::CATALOG`]) into the registry,
    /// inserting each model whose id isn't already present (additive).
    ///
    /// Catalog (`.gguf`, `HuggingFace`) and legacy (`.bin`/ONNX, `Url`) entries
    /// stay SEPARATE — different files, ids, and runtimes. Nothing is merged or
    /// removed; the UI just hides not-on-disk `Url` entries to deprecate legacy
    /// downloads, while already-downloaded ones stay runnable. Runs before the
    /// on-disk scans so a cached model dedups onto its catalog entry.
    fn seed_catalog_models(available_models: &mut HashMap<String, ModelInfo>) {
        use std::collections::hash_map::Entry;
        let mut added = 0usize;
        for desc in crate::catalog::CATALOG.iter() {
            if let Entry::Vacant(slot) = available_models.entry(desc.id.clone()) {
                slot.insert(desc.to_model_info(&DiskStatus::default()));
                added += 1;
            }
        }
        info!("Seeded {} catalog model(s) into the registry", added);
    }

    /// Claim the single rescan slot. Returns a guard that releases it on drop,
    /// or `None` if a rescan is already running (callers should just skip).
    fn try_start_rescan(&self) -> Option<RescanGuard> {
        if self.is_rescanning.swap(true, Ordering::SeqCst) {
            None
        } else {
            Some(RescanGuard {
                flag: self.is_rescanning.clone(),
            })
        }
    }

    /// Re-run the local discovery scans (custom models dir + shared HF cache) so
    /// models dropped in or downloaded outside Handy show up without a restart.
    /// The merge is additive: only new ids are inserted, so existing entries keep
    /// their values — including runtime-probed capabilities from
    /// [`Self::set_runtime_capabilities`]. It then runs [`Self::update_download_status`],
    /// which recomputes disk-derived flags for *every* entry; a rescan racing an
    /// in-flight download can briefly clear its `is_downloading`, but the download
    /// continues and the event-driven UI self-corrects.
    ///
    /// The disk walk and 64 KiB header probes run against a cloned snapshot
    /// *off-lock* so readers never block on I/O; only the brief merge takes the
    /// registry lock. Concurrent calls coalesce via [`Self::try_start_rescan`].
    pub fn rescan_local_models(&self) -> Result<()> {
        let _guard = match self.try_start_rescan() {
            Some(g) => g,
            None => {
                debug!("Model rescan already in progress; skipping");
                return Ok(());
            }
        };

        // Snapshot the current registry and discover against the copy off-lock.
        // The discover_* helpers are purely additive (they skip ids already in
        // the map), so the snapshot ends up as {current} ∪ {newly-found}.
        let mut snapshot = self.available_models.lock().unwrap().clone();
        if let Err(e) = Self::discover_custom_transcribe_models(&self.models_dir, &mut snapshot) {
            warn!("Rescan: failed to discover custom models: {}", e);
        }
        Self::discover_hf_cache_models(&mut snapshot);

        // Merge only the genuinely-new ids back into the live registry. `or_insert`
        // leaves every existing entry exactly as it was.
        let mut added = 0usize;
        {
            let mut live = self.available_models.lock().unwrap();
            for (id, info) in snapshot {
                if let std::collections::hash_map::Entry::Vacant(entry) = live.entry(id) {
                    entry.insert(info);
                    added += 1;
                }
            }
        }

        self.update_download_status()?;
        self.auto_select_model_if_needed()?;
        if added > 0 {
            info!("Model rescan discovered {} new model(s)", added);
        }
        let _ = self.app_handle.emit("models-updated", ());
        Ok(())
    }

    pub fn get_model_info(&self, model_id: &str) -> Option<ModelInfo> {
        let models = self.available_models.lock().unwrap();
        models.get(model_id).cloned()
    }

    /// Whether `model_id` is streaming-capable per the authoritative
    /// registry (includes runtime capability probes), falling back to the
    /// bundled catalog when the registry or the id is unavailable. Unknown
    /// ids report `false` — callers treat them as not streaming-capable.
    pub fn model_supports_streaming(&self, model_id: &str) -> bool {
        if let Some(info) = self.get_model_info(model_id) {
            return info.supports_streaming;
        }
        crate::catalog::catalog_supports_streaming(model_id)
    }

    /// Reconcile a model's advertised capabilities with the ground truth from the
    /// loaded model (transcribe-cpp's GGUF-derived capabilities), overwriting the
    /// pre-download view (catalog metadata or a header probe — see
    /// [`super::model_capabilities`]).
    ///
    /// This corrects the header probe's gaps. It matters most for **streaming**
    /// (transcribe-cpp infers it at load for parakeet/streaming families, where
    /// the flat GGUF key can be absent, and it gates whether streaming is even
    /// attempted — see `actions.rs`) and for **language detection** / the
    /// **supported-language set**, which feed [`effective_language`]; a mislabeled
    /// header would otherwise coerce an "auto" intent to a forced language for good.
    /// Translate is reconciled too for badge accuracy, though run paths re-read it
    /// live regardless.
    pub fn set_runtime_capabilities(
        &self,
        model_id: &str,
        supports_streaming: bool,
        supports_translation: bool,
        supports_language_detection: bool,
        supported_languages: Vec<String>,
    ) {
        let supported_languages = canonicalize_supported_languages(supported_languages);
        let mut models = self.available_models.lock().unwrap();
        if let Some(model) = models.get_mut(model_id) {
            model.supports_streaming = supports_streaming;
            model.supports_translation = supports_translation;
            model.supports_language_detection = supports_language_detection;
            // An empty set means the model is language-agnostic — but it is also
            // what a failed capability read leaves behind, so keep the probed /
            // catalog list rather than blanking a known one to nothing.
            if !supported_languages.is_empty() {
                model.supports_language_selection = supported_languages.len() > 1;
                model.supported_languages = supported_languages;
            }
        }
    }

    fn migrate_bundled_models(&self) -> Result<()> {
        // Check for bundled models and copy them to user directory
        let bundled_models = ["ggml-small.bin"]; // Add other bundled models here if any

        for filename in &bundled_models {
            let bundled_path = self.app_handle.path().resolve(
                format!("resources/models/{}", filename),
                tauri::path::BaseDirectory::Resource,
            );

            if let Ok(bundled_path) = bundled_path {
                if bundled_path.exists() {
                    let user_path = self.models_dir.join(filename);

                    // Only copy if user doesn't already have the model
                    if !user_path.exists() {
                        info!("Migrating bundled model {} to user directory", filename);
                        fs::copy(&bundled_path, &user_path)?;
                        info!("Successfully migrated {}", filename);
                    }
                }
            }
        }

        Ok(())
    }

    fn is_retired_on_disk(&self, model: &RetiredOnnxModel) -> bool {
        model
            .disk_names
            .iter()
            .any(|name| self.models_dir.join(name).exists())
    }

    /// Retired ONNX models still on disk, in any layout they were stored in.
    pub fn get_retired_models(&self) -> Vec<RetiredModel> {
        RETIRED_ONNX_MODELS
            .iter()
            .filter(|model| self.is_retired_on_disk(model))
            .map(|model| RetiredModel {
                id: model.id.to_string(),
                name: model.name.to_string(),
                size_mb: model.size_mb,
                replacement_repo: model.replacement_repo.to_string(),
            })
            .collect()
    }

    /// Delete everything a retired ONNX model left on disk, in any layout,
    /// including interrupted downloads (`.partial`) and extractions
    /// (`.extracting`).
    pub fn delete_retired_model(&self, model_id: &str) -> Result<()> {
        let model = RETIRED_ONNX_MODELS
            .iter()
            .find(|model| model.id == model_id)
            .ok_or_else(|| anyhow::anyhow!("Not a retired model: {}", model_id))?;
        for name in model.disk_names {
            for suffix in ["", ".partial", ".extracting"] {
                let path = self.models_dir.join(format!("{name}{suffix}"));
                if path.is_dir() {
                    fs::remove_dir_all(&path)?;
                } else if path.exists() {
                    fs::remove_file(&path)?;
                } else {
                    continue;
                }
                info!("Deleted retired model files at {:?}", path);
            }
        }
        Ok(())
    }

    /// Whether the model is a multi-file sherpa-onnx bundle (decoder/joiner/
    /// tokens downloaded alongside the primary encoder). Such models load
    /// into the in-process streaming engine (`src/sherpa/`, macOS) instead
    /// of a transcribe-cpp worker. Every transcribe-cpp/whisper id returns
    /// false, so existing call sites keep their exact old behavior.
    pub fn is_sherpa_model(&self, model_id: &str) -> bool {
        let models = self.available_models.lock().unwrap();
        models
            .get(model_id)
            .is_some_and(|model| !model.bundle_files.is_empty())
    }

    /// All files that make up the model: the primary `filename` plus any
    /// bundle files. Single-file models return a one-element vec, so callers
    /// can treat everything uniformly.
    fn model_files(model: &ModelInfo) -> Vec<String> {
        let mut files = Vec::with_capacity(1 + model.bundle_files.len());
        files.push(model.filename.clone());
        files.extend(model.bundle_files.iter().cloned());
        files
    }

    /// Whether the model is a tinyasr registry entry (`dkaraush/tinyasr-*`).
    /// Such models load into the in-process engine in `src/tinyasr/`
    /// (macOS only) instead of a transcribe-cpp worker or the sherpa engine.
    /// The check is a pure id-prefix, so it never locks the registry.
    #[cfg(target_os = "macos")]
    pub fn is_tinyasr_model(&self, model_id: &str) -> bool {
        crate::tinyasr::is_tinyasr_model_id(model_id)
    }

    /// Non-macOS: no tinyasr engine exists (the module is macOS-gated), so
    /// the id family never matches.
    #[cfg(not(target_os = "macos"))]
    pub fn is_tinyasr_model(&self, model_id: &str) -> bool {
        let _ = model_id;
        false
    }

    /// All on-disk files of a tinyasr model, joined onto the models dir.
    /// Flat Url-source files: the primary `.tzf.gz` pack plus its VAD
    /// bundle, unlike the sherpa bundles' engine-resolved directory.
    pub fn tinyasr_model_files(&self, model_id: &str) -> Result<Vec<PathBuf>> {
        let models = self.available_models.lock().unwrap();
        let model = models
            .get(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;
        Ok(Self::model_files(model)
            .into_iter()
            .map(|file| self.models_dir.join(file))
            .collect())
    }

    fn update_download_status(&self) -> Result<()> {
        let mut models = self.available_models.lock().unwrap();
        let mut vanished_models: Vec<String> = Vec::new();

        for model in models.values_mut() {
            if let ModelSource::HuggingFace { repo_id, revision } = &model.source {
                // Bundle models are downloaded ⇔ every file is cached.
                // Single-file models have exactly one entry here, matching
                // the old single-file check byte for byte.
                model.is_downloaded = Self::model_files(model)
                    .iter()
                    .all(|file| hf_cached_path(repo_id, revision, file).is_some());
                model.is_downloading = false;
                model.partial_size = 0;
                continue;
            }
            // Bundle models are downloaded ⇔ every file is on disk.
            // Single-file models have exactly one entry here, matching the
            // old single-file check byte for byte. (sherpa bundles live in
            // the HF branch above; tinyasr packs are flat Url-source files.)
            model.is_downloaded = Self::model_files(model)
                .iter()
                .all(|file| self.models_dir.join(file).exists());
            let partial_path = self.models_dir.join(format!("{}.partial", &model.filename));

            model.is_downloading = false;

            // Get partial file size if it exists
            if partial_path.exists() {
                model.partial_size = partial_path.metadata().map(|m| m.len()).unwrap_or(0);
            } else {
                model.partial_size = 0;
            }

            // Custom entries are discovered from files and have no download
            // source. Once their file is gone, keeping the entry would offer a
            // Download action that can never succeed.
            if !model.is_downloaded
                && !model.is_downloading
                && model.is_custom
                && Self::disappears_when_missing(model)
            {
                vanished_models.push(model.id.clone());
            }
        }

        for id in vanished_models {
            models.remove(&id);
        }

        Ok(())
    }

    /// Entries discovered exclusively from disk should disappear with their
    /// files. Catalog defaults remain so the UI can offer them for download.
    fn disappears_when_missing(model: &ModelInfo) -> bool {
        model.is_custom || matches!(model.source, ModelSource::Local)
    }

    fn selected_model_is_available(models: &HashMap<String, ModelInfo>, model_id: &str) -> bool {
        models
            .get(model_id)
            .is_some_and(|model| model.is_downloaded)
    }

    fn auto_select_model_if_needed(&self) -> Result<()> {
        let settings = get_settings(&self.app_handle);

        // A model cannot remain selected after its files disappear. Catalog
        // entries stay in the registry so they can be downloaded again, so
        // checking only whether the id exists is not sufficient.
        if !settings.selected_model.is_empty() {
            let is_available = {
                let models = self.available_models.lock().unwrap();
                Self::selected_model_is_available(&models, &settings.selected_model)
            };

            // A retired model on disk stays selected so the frontend can
            // offer its replacement. It can't load: it isn't in the registry.
            let is_retired = RETIRED_ONNX_MODELS
                .iter()
                .any(|model| model.id == settings.selected_model && self.is_retired_on_disk(model));

            if !is_available && !is_retired {
                info!(
                    "Selected model '{}' is not available on disk; clearing selection",
                    settings.selected_model
                );
                settings::patch_settings(&self.app_handle, |s| {
                    s.selected_model = String::new();
                });
            }
        }

        // If no model is selected, pick the first downloaded one using the same
        // ranked order the UI receives.
        if settings.selected_model.is_empty() {
            if let Some(available_model) = self
                .get_available_models()
                .into_iter()
                .find(|model| model.is_downloaded)
            {
                info!(
                    "Auto-selecting model: {} ({})",
                    available_model.id, available_model.name
                );

                // Update settings with the selected model
                settings::patch_settings(&self.app_handle, |s| {
                    s.selected_model = available_model.id.clone();
                });

                info!("Successfully auto-selected model: {}", available_model.id);
            }
        }

        Ok(())
    }

    /// Discover custom Whisper-family models in the models directory: legacy
    /// GGML `.bin` files and `.gguf` files (both load through transcribe-cpp).
    /// Skips files that match predefined model filenames.
    fn discover_custom_transcribe_models(
        models_dir: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
    ) -> Result<()> {
        if !models_dir.exists() {
            return Ok(());
        }

        // Collect filenames of predefined models to skip
        let predefined_filenames: HashSet<String> = available_models
            .values()
            .map(|m| m.filename.clone())
            .collect();

        // Scan models directory for .bin / .gguf files
        for entry in fs::read_dir(models_dir)? {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warn!("Failed to read directory entry: {}", e);
                    continue;
                }
            };

            let path = entry.path();

            // Skip directories; the .bin / .gguf extension filter is below.
            if !path.is_file() {
                continue;
            }

            let filename = match path.file_name().and_then(|s| s.to_str()) {
                Some(name) => name.to_string(),
                None => continue,
            };

            // Skip hidden files
            if filename.starts_with('.') {
                continue;
            }

            // Only process Whisper-family model files: legacy GGML `.bin` or
            // GGUF `.gguf` (both load through transcribe-cpp). Anything else —
            // including `.partial` downloads like "model.bin.partial" — is
            // skipped, since it ends in neither extension. The model ID is the
            // filename with its extension removed.
            let (model_id, is_gguf) = if let Some(stem) = filename.strip_suffix(".bin") {
                (stem.to_string(), false)
            } else if let Some(stem) = filename.strip_suffix(".gguf") {
                (stem.to_string(), true)
            } else {
                continue;
            };

            // Skip predefined model files
            if predefined_filenames.contains(&filename) {
                continue;
            }

            // Skip if model ID already exists (shouldn't happen, but be safe)
            if available_models.contains_key(&model_id) {
                continue;
            }

            // Generate display name: replace - and _ with space, capitalize words
            let fallback_display_name = model_id
                .replace(['-', '_'], " ")
                .split_whitespace()
                .map(|word| {
                    let mut chars = word.chars();
                    match chars.next() {
                        None => String::new(),
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");

            // Get file size in MB
            let size_mb = match path.metadata() {
                Ok(meta) => meta.len() / (1024 * 1024),
                Err(e) => {
                    warn!("Failed to get metadata for {}: {}", filename, e);
                    0
                }
            };

            // Probe GGUF headers for advertised capabilities so a dropped-in
            // model surfaces streaming / translation / languages just like a
            // Handy-downloaded one. Legacy `.bin` files have no GGUF header, so
            // they stay "unknown" until transcribe-cpp reconciles them at load.
            let probe = if is_gguf {
                GgufHeaderProber.probe_file(&path)
            } else {
                CapabilityProbe::default()
            };
            let caps = local_caps(&probe);
            let display_name = probed_display_name(&probe).unwrap_or(fallback_display_name);

            info!(
                "Discovered custom transcribe-cpp model: {} ({}, {} MB, streaming={})",
                model_id, filename, size_mb, caps.supports_streaming
            );

            available_models.insert(
                model_id.clone(),
                ModelInfo {
                    id: model_id,
                    name: display_name,
                    description: "Not officially supported".to_string(),
                    filename,
                    source: ModelSource::Local, // already on disk; nothing to download
                    size_mb,
                    is_downloaded: true, // Already present on disk
                    is_downloading: false,
                    partial_size: 0,
                    accuracy_score: 0.0, // Sentinel: UI hides score bars when both are 0
                    speed_score: 0.0,
                    supports_translation: caps.supports_translation,
                    is_recommended: false,
                    supported_languages: caps.supported_languages,
                    supports_language_selection: caps.supports_language_selection,
                    is_custom: true,
                    supports_streaming: caps.supports_streaming,
                    supports_language_detection: caps.supports_language_detection,
                    dynamic_score: None,
                    bundle_files: Vec::new(),
                },
            );
        }

        Ok(())
    }

    /// Discover transcribe-cpp-compatible GGUF models already present in the
    /// shared Hugging Face cache, so models downloaded by Handy (or any other
    /// tool) appear in "Your Models" without re-downloading. Only architectures
    /// transcribe-cpp recognises are surfaced; arbitrary (e.g. LLM) GGUFs that
    /// share the cache are ignored.
    fn discover_hf_cache_models(available_models: &mut HashMap<String, ModelInfo>) {
        Self::discover_hf_cache_models_in(Cache::from_env().path(), available_models);
    }

    /// Scan a Hugging Face cache root (`<cache>/models--*`) for GGUF snapshots.
    /// Split from [`Self::discover_hf_cache_models`] so it can be tested against
    /// a synthetic cache directory.
    fn discover_hf_cache_models_in(
        cache_root: &Path,
        available_models: &mut HashMap<String, ModelInfo>,
    ) {
        if !cache_root.is_dir() {
            return;
        }

        // Repo+file pairs already represented (e.g. recommended/added models) so
        // the same file is not listed twice.
        let known_hf: HashSet<(String, String)> = available_models
            .values()
            .filter_map(|m| match &m.source {
                ModelSource::HuggingFace { repo_id, .. } => {
                    Some((repo_id.clone(), m.filename.clone()))
                }
                _ => None,
            })
            .collect();

        let prober = GgufHeaderProber;

        let entries = match fs::read_dir(cache_root) {
            Ok(entries) => entries,
            Err(_) => return,
        };

        for entry in entries.flatten() {
            let folder = entry.file_name();
            let folder = folder.to_string_lossy();
            let Some(rest) = folder.strip_prefix("models--") else {
                continue;
            };
            // Reverse hf-hub's `org/name` -> `models--org--name` folder naming.
            let repo_id = rest.replace("--", "/");

            let refs_dir = entry.path().join("refs");
            let Some(revision) = Self::pick_hf_revision(&refs_dir) else {
                continue;
            };
            let Ok(commit) = fs::read_to_string(refs_dir.join(&revision)) else {
                continue;
            };
            let snapshot = entry.path().join("snapshots").join(commit.trim());
            let Ok(files) = fs::read_dir(&snapshot) else {
                continue;
            };

            for file in files.flatten() {
                let fname = file.file_name().to_string_lossy().to_string();
                if !fname.ends_with(".gguf") {
                    continue;
                }
                if known_hf.contains(&(repo_id.clone(), fname.clone())) {
                    continue;
                }
                let model_id = format!("{}/{}", repo_id, fname);
                if available_models.contains_key(&model_id) {
                    continue;
                }

                let path = snapshot.join(&fname);
                let probe = prober.probe_file(&path);
                // Only surface models transcribe-cpp recognises.
                if probe.verdict != Compatibility::Compatible {
                    continue;
                }
                let caps = local_caps(&probe);

                let size_mb = path
                    .metadata()
                    .map(|m| m.len() / (1024 * 1024))
                    .unwrap_or(0);
                let display = probed_display_name(&probe)
                    .unwrap_or_else(|| fname.trim_end_matches(".gguf").to_string());

                info!("Discovered HF cache model: {} ({})", model_id, repo_id);
                available_models.insert(
                    model_id.clone(),
                    ModelInfo {
                        id: model_id,
                        name: display,
                        description: format!("From Hugging Face cache: {}", repo_id),
                        filename: fname,
                        source: ModelSource::HuggingFace {
                            repo_id: repo_id.clone(),
                            revision: revision.clone(),
                        },
                        size_mb,
                        is_downloaded: true,
                        is_downloading: false,
                        partial_size: 0,
                        accuracy_score: 0.0,
                        speed_score: 0.0,
                        supports_translation: caps.supports_translation,
                        is_recommended: false,
                        supported_languages: caps.supported_languages,
                        supports_language_selection: caps.supports_language_selection,
                        is_custom: false,
                        supports_streaming: caps.supports_streaming,
                        supports_language_detection: caps.supports_language_detection,
                        dynamic_score: None,
                        bundle_files: Vec::new(),
                    },
                );
            }
        }
    }

    /// Pick a cache ref to resolve a snapshot from, preferring `main`.
    fn pick_hf_revision(refs_dir: &Path) -> Option<String> {
        if refs_dir.join("main").is_file() {
            return Some("main".to_string());
        }
        fs::read_dir(refs_dir).ok()?.flatten().find_map(|e| {
            if e.path().is_file() {
                e.file_name().to_str().map(str::to_string)
            } else {
                None
            }
        })
    }

    /// Verifies the SHA256 of `path` against `expected_sha256` (if provided).
    /// On mismatch or read error the partial file is deleted and an error is returned,
    /// so the next download attempt always starts from a clean state.
    /// When `expected_sha256` is `None` (custom user models) verification is skipped.
    fn verify_sha256(path: &Path, expected_sha256: Option<&str>, model_id: &str) -> Result<()> {
        let Some(expected) = expected_sha256 else {
            return Ok(());
        };
        match Self::compute_sha256(path) {
            Ok(actual) if actual == expected => {
                info!("SHA256 verified for model {}", model_id);
                Ok(())
            }
            Ok(actual) => {
                warn!(
                    "SHA256 mismatch for model {}: expected {}, got {}",
                    model_id, expected, actual
                );
                let _ = fs::remove_file(path);
                Err(anyhow::anyhow!(
                    "Download verification failed for model {}: file is corrupt. Please retry.",
                    model_id
                ))
            }
            Err(e) => {
                let _ = fs::remove_file(path);
                Err(anyhow::anyhow!(
                    "Failed to verify download for model {}: {}. Please retry.",
                    model_id,
                    e
                ))
            }
        }
    }

    /// Computes the SHA256 hex digest of a file, reading in 64KB chunks to handle large models.
    fn compute_sha256(path: &Path) -> Result<String> {
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 65536];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    /// Download a Hugging Face-sourced model into the shared HF cache via
    /// hf-hub, reporting progress through the same `model-download-progress`
    /// event the URL path uses. Uses hf-hub's stock cache, but deliberately
    /// disables authentication because every catalog repository is public.
    async fn download_hf_model(
        &self,
        model_info: &ModelInfo,
        repo_id: String,
        revision: String,
    ) -> Result<()> {
        let model_id = model_info.id.clone();
        let filename = model_info.filename.clone();
        // Bundle models fetch every file; single-file models have exactly
        // one entry, so the loop below degenerates to the old behavior.
        let files = Self::model_files(model_info);

        // Already in the shared cache (possibly from another tool)? Done.
        // Every file must be present, not just the primary.
        if files
            .iter()
            .all(|file| hf_cached_path(&repo_id, &revision, file).is_some())
        {
            self.update_download_status()?;
            let _ = self.app_handle.emit("model-download-complete", &model_id);
            return Ok(());
        }

        // Mark downloading; the guard resets the flag on any error path.
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(&model_id) {
                model.is_downloading = true;
            }
        }

        // Register a cancellation token so `cancel_download` can abort this
        // transfer promptly. The guard removes it on every exit path.
        let cancel_token = CancellationToken::new();
        {
            let mut flags = self.cancel_flags.lock().unwrap();
            flags.insert(model_id.clone(), cancel_token.clone());
        }

        let mut cleanup = DownloadCleanup {
            available_models: &self.available_models,
            cancel_flags: &self.cancel_flags,
            model_id: model_id.clone(),
            disarmed: false,
        };

        info!(
            "Downloading HF model {} from {}@{} ({})",
            model_id, repo_id, revision, filename
        );

        // Download chunks in parallel (default is 1 = sequential). Throughput
        // scales near-linearly with this count because each connection is capped
        // (~8 MB/s observed per stream), so we stack several to approach the
        // link's real bandwidth. 8 stays light on CPU/RAM (~80 MB peak buffers)
        // even on older machines and is browser-like in connection count.
        let api = ApiBuilder::from_env()
            // Ignore cached and environment-provided credentials. A stale token
            // can make otherwise-public downloads fail authentication.
            .with_token(None)
            .with_progress(false)
            .with_max_files(8)
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to init Hugging Face API: {}", e))?;
        let repo = api.repo(Repo::with_revision(
            repo_id.clone(),
            RepoType::Model,
            revision.clone(),
        ));
        // One progress object shared across the bundle's files: totals
        // aggregate across files so the UI shows one continuous download.
        // Single-file models download exactly one file → identical events.
        let mut progress = HfDownloadProgress::new(self.app_handle.clone(), model_id.clone());
        progress.aggregate = files.len() > 1;
        for file in &files {
            // Per-file skip: a resumed bundle only fetches what's missing.
            if hf_cached_path(&repo_id, &revision, file).is_some() {
                continue;
            }
            match repo
                .download_with_progress_cancellable(file, progress.clone(), cancel_token.clone())
                .await
            {
                Ok(_) => {}
                Err(hf_hub::api::tokio::ApiError::Cancelled) => {
                    // User cancelled. hf-hub leaves the partially downloaded
                    // `.sync.part` in the shared cache, so a later attempt resumes
                    // instead of restarting. The guard resets is_downloading and
                    // drops the token; `cancel_download` already emitted
                    // `model-download-cancelled`.
                    info!("HF download cancelled for: {}", model_id);
                    return Ok(());
                }
                Err(e) => {
                    return Err(anyhow::anyhow!("Hugging Face download failed: {}", e));
                }
            }
        }

        cleanup.disarmed = true;
        self.update_download_status()?;
        self.cancel_flags.lock().unwrap().remove(&model_id);
        let _ = self.app_handle.emit("model-download-complete", &model_id);
        info!("HF model {} downloaded", model_id);
        Ok(())
    }

    /// How long `ensure_auto_download_before_load` waits for an
    /// already-running download of the same model before giving up. Only the
    /// rare race with an externally-started `download_model` transfer enters
    /// this branch, and users can cancel such a transfer far sooner than the
    /// cap via the Models tab.
    const AUTO_DOWNLOAD_INFLIGHT_WAIT: Duration = Duration::from_secs(15 * 60);

    /// Auto-download gate for a pre-load check: only bundle-file (sherpa)
    /// models that aren't on disk yet must be fetched before they can load
    /// (see [`Self::ensure_auto_download_before_load`]). Everything else —
    /// single-file HF/URL models, Moonshine GGUFs, custom entries — keeps the
    /// pre-existing load behavior (`load_model` bails with "Model not
    /// downloaded"). Bundle-based mirror of [`Self::is_sherpa_model`], kept
    /// `ModelInfo`-based so it stays unit-testable without a manager.
    pub fn needs_auto_download_before_load(model: &ModelInfo) -> bool {
        !model.bundle_files.is_empty() && !model.is_downloaded
    }

    /// Ensures a sherpa (bundle-file) model is on disk before a load.
    ///
    /// Bundle models ship no bundled files, and every surface that offers a
    /// download button (Models settings, footer, tray) filters sherpa ids out,
    /// so selecting one for live captions used to end in the "Model not
    /// downloaded" bail inside `load_model`. This runs exactly the download
    /// the `download_model` command runs — same `model-download-progress`
    /// events, same cancel token — and turns a cancelled/failed transfer into
    /// a real error so the caller reports one coherent `loading_failed`
    /// event. A no-op for non-bundle models and already-downloaded ones.
    pub async fn ensure_auto_download_before_load(&self, model_id: &str) -> Result<()> {
        let Some(info) = self.get_model_info(model_id) else {
            anyhow::bail!("Model not found: {}", model_id);
        };
        if !Self::needs_auto_download_before_load(&info) {
            return Ok(());
        }

        // Another transfer may already own this model (e.g. the
        // `download_model` command from another window). Never stack a second
        // download over the same files: the second cancel token would
        // silently replace the first's in `cancel_flags`. Wait for the
        // in-flight transfer and report its outcome instead.
        if info.is_downloading {
            info!(
                "Model {} already has a download in flight; waiting for it",
                model_id
            );
            let started = Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(info) = self.get_model_info(model_id) else {
                    anyhow::bail!("Model not found: {}", model_id);
                };
                if !info.is_downloading {
                    if info.is_downloaded {
                        return Ok(());
                    }
                    anyhow::bail!(
                        "Download of {} finished without completing (cancelled or failed)",
                        model_id
                    );
                }
                if started.elapsed() >= Self::AUTO_DOWNLOAD_INFLIGHT_WAIT {
                    anyhow::bail!(
                        "Timed out waiting for the in-flight download of {}",
                        model_id
                    );
                }
            }
        }

        self.download_model(model_id).await?;
        // The HF path returns Ok without completing when the user cancels
        // (see `download_hf_model`'s cancelled branch), so re-check disk
        // state and surface "still missing" as the failure the load path
        // reports.
        if !self
            .get_model_info(model_id)
            .is_some_and(|info| info.is_downloaded)
        {
            anyhow::bail!("Model download did not complete: {}", model_id);
        }
        Ok(())
    }

    pub async fn download_model(&self, model_id: &str) -> Result<()> {
        let model_info = {
            let models = self.available_models.lock().unwrap();
            models.get(model_id).cloned()
        };

        let model_info =
            model_info.ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        let (url, expected_sha256) = match &model_info.source {
            ModelSource::Url { url, sha256 } => (url.clone(), sha256.clone()),
            ModelSource::HuggingFace { repo_id, revision } => {
                return self
                    .download_hf_model(&model_info, repo_id.clone(), revision.clone())
                    .await;
            }
            ModelSource::Local => {
                return Err(anyhow::anyhow!("No download source for model"));
            }
        };
        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));

        // Don't download if complete version already exists
        if model_path.exists() {
            // Clean up any partial file that might exist
            if partial_path.exists() {
                let _ = fs::remove_file(&partial_path);
            }
            // Bundle models need MORE than the primary: only short-circuit
            // when every bundle file is already on disk too. A missing
            // bundle (partial pack) falls through to a fresh primary
            // download so the single bundle loop below fills the gap —
            // rare, and bounded by the pack's size.
            if model_info
                .bundle_files
                .iter()
                .all(|name| self.models_dir.join(name).exists())
            {
                self.update_download_status()?;
                return Ok(());
            }
        }

        // Check if we have a partial download to resume
        let mut resume_from = if partial_path.exists() {
            let size = partial_path.metadata()?.len();
            info!("Resuming download of model {} from byte {}", model_id, size);
            size
        } else {
            info!("Starting fresh download of model {} from {}", model_id, url);
            0
        };

        // Mark as downloading
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = true;
            }
        }

        // Create cancellation token for this download
        let cancel_token = CancellationToken::new();
        {
            let mut flags = self.cancel_flags.lock().unwrap();
            flags.insert(model_id.to_string(), cancel_token.clone());
        }

        // Guard ensures is_downloading and cancel_flags are cleaned up on every
        // error path. Disarmed only on success (which sets is_downloaded = true).
        let mut cleanup = DownloadCleanup {
            available_models: &self.available_models,
            cancel_flags: &self.cancel_flags,
            model_id: model_id.to_string(),
            disarmed: false,
        };

        // Create HTTP client with range request for resuming
        let client = reqwest::Client::new();
        let mut request = client.get(&url);

        if resume_from > 0 {
            request = request.header("Range", format!("bytes={}-", resume_from));
        }

        let mut response = request.send().await?;

        // If we tried to resume but server returned 200 (not 206 Partial Content),
        // the server doesn't support range requests. Delete partial file and restart
        // fresh to avoid file corruption (appending full file to partial).
        if resume_from > 0 && response.status() == reqwest::StatusCode::OK {
            warn!(
                "Server doesn't support range requests for model {}, restarting download",
                model_id
            );
            drop(response);
            let _ = fs::remove_file(&partial_path);

            // Reset resume_from since we're starting fresh
            resume_from = 0;

            // Restart download without range header
            response = client.get(&url).send().await?;
        }

        // Check for success or partial content status
        if !response.status().is_success()
            && response.status() != reqwest::StatusCode::PARTIAL_CONTENT
        {
            return Err(anyhow::anyhow!(
                "Failed to download model: HTTP {}",
                response.status()
            ));
        }

        let total_size = if resume_from > 0 {
            // For resumed downloads, add the resume point to content length
            resume_from + response.content_length().unwrap_or(0)
        } else {
            response.content_length().unwrap_or(0)
        };

        let mut downloaded = resume_from;
        let mut stream = response.bytes_stream();

        // Open file for appending if resuming, or create new if starting fresh
        let mut file = if resume_from > 0 {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&partial_path)?
        } else {
            std::fs::File::create(&partial_path)?
        };

        // Emit initial progress
        let initial_progress = DownloadProgress {
            model_id: model_id.to_string(),
            downloaded,
            total: total_size,
            percentage: if total_size > 0 {
                (downloaded as f64 / total_size as f64) * 100.0
            } else {
                0.0
            },
        };
        let _ = self
            .app_handle
            .emit("model-download-progress", &initial_progress);

        // Throttle progress events to max 10/sec (100ms intervals)
        let mut last_emit = Instant::now();
        let throttle_duration = Duration::from_millis(100);

        // Download with progress
        while let Some(chunk) = stream.next().await {
            // Check if download was cancelled
            if cancel_token.is_cancelled() {
                drop(file);
                info!("Download cancelled for: {}", model_id);
                // Keep partial file for resume functionality.
                // Guard handles is_downloading + cancel_flags cleanup on drop.
                return Ok(());
            }

            let chunk = chunk?;

            file.write_all(&chunk)?;
            downloaded += chunk.len() as u64;

            let percentage = if total_size > 0 {
                (downloaded as f64 / total_size as f64) * 100.0
            } else {
                0.0
            };

            // Emit progress event (throttled to avoid UI freeze)
            if last_emit.elapsed() >= throttle_duration {
                let progress = DownloadProgress {
                    model_id: model_id.to_string(),
                    downloaded,
                    total: total_size,
                    percentage,
                };
                let _ = self.app_handle.emit("model-download-progress", &progress);
                last_emit = Instant::now();
            }
        }

        // Emit final progress to ensure 100% is shown
        let final_progress = DownloadProgress {
            model_id: model_id.to_string(),
            downloaded,
            total: total_size,
            percentage: if total_size > 0 {
                (downloaded as f64 / total_size as f64) * 100.0
            } else {
                100.0
            },
        };
        let _ = self
            .app_handle
            .emit("model-download-progress", &final_progress);

        file.flush()?;
        drop(file); // Ensure file is closed before moving

        // Verify downloaded file size matches expected size
        if total_size > 0 {
            let actual_size = partial_path.metadata()?.len();
            if actual_size != total_size {
                // Download is incomplete/corrupted - delete partial and return error
                let _ = fs::remove_file(&partial_path);
                return Err(anyhow::anyhow!(
                    "Download incomplete: expected {} bytes, got {} bytes",
                    total_size,
                    actual_size
                ));
            }
        }

        // Verify SHA256 checksum. Runs in a blocking thread so the async executor is not
        // stalled while hashing large model files (up to 1.6 GB). On failure the partial
        // is deleted inside verify_sha256 so the next attempt always starts fresh.
        let _ = self.app_handle.emit("model-verification-started", model_id);
        info!("Verifying SHA256 for model {}...", model_id);
        let verify_path = partial_path.clone();
        let verify_expected = expected_sha256.clone();
        let verify_model_id = model_id.to_string();
        let verify_result = tokio::task::spawn_blocking(move || {
            Self::verify_sha256(&verify_path, verify_expected.as_deref(), &verify_model_id)
        })
        .await
        .map_err(|e| anyhow::anyhow!("SHA256 task panicked: {}", e))?;
        verify_result?;
        let _ = self
            .app_handle
            .emit("model-verification-completed", model_id);

        // Move partial file to final location
        fs::rename(&partial_path, &model_path)?;

        // Bundle files (tinyasr packs: the VAD `.onnx.gz` next to the ASR
        // `.tzf.gz`) share the primary's cancel token so a user
        // cancellation covers the whole pack. The loop skips files already
        // on disk, so a half-finished pack resumes cheaply.
        for bundle_name in &model_info.bundle_files {
            if cancel_token.is_cancelled() {
                info!("Download cancelled for: {}", model_id);
                return Ok(());
            }
            let bundle_path = self.models_dir.join(bundle_name);
            if bundle_path.exists() {
                info!("Bundle file {} already present, skipping", bundle_name);
                continue;
            }
            let bundle_url = derive_bundle_url(&url, &model_info.filename, bundle_name)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Cannot derive the bundle URL for '{}' from primary {} ({})",
                        bundle_name,
                        model_info.filename,
                        url
                    )
                })?;
            Self::download_bundle_file(
                &self.app_handle,
                &client,
                model_id,
                &bundle_url,
                &bundle_path,
                &cancel_token,
            )
            .await?;
        }

        // Disarm the guard — success path does its own cleanup because it
        // additionally sets is_downloaded = true.
        cleanup.disarmed = true;
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = false;
                model.is_downloaded = true;
                model.partial_size = 0;
            }
        }
        self.cancel_flags.lock().unwrap().remove(model_id);

        // Emit completion event
        let _ = self.app_handle.emit("model-download-complete", model_id);

        info!(
            "Successfully downloaded model {} to {:?}",
            model_id, model_path
        );

        Ok(())
    }

    /// Download one bundle file of a Url-source pack (tinyasr's VAD
    /// `.onnx.gz` alongside the primary `.tzf.gz`). Streams into
    /// `<file>.partial`, verifies the byte count, then renames into place.
    ///
    /// No sha256 check: `ModelInfo.sha256` is primary-only by design — bundle
    /// files are pinned by the commit revision embedded in the derived URL.
    ///
    /// Progress resets per bundle file (hf-hub aggregates across repo files,
    /// plain URLs cannot), so the UI bar restarts at 0% for each file —
    /// acceptable for an experimental pack.
    async fn download_bundle_file(
        app_handle: &AppHandle,
        client: &reqwest::Client,
        model_id: &str,
        url: &str,
        dest_path: &Path,
        cancel_token: &CancellationToken,
    ) -> Result<()> {
        let file_name = dest_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid bundle file path: {:?}", dest_path))?;
        let partial_path = dest_path.with_file_name(format!("{}.partial", file_name));

        // Every error path removes the partial so a retry starts clean.
        let result = async {
            let response = client.get(url).send().await?;
            if !response.status().is_success() {
                return Err(anyhow::anyhow!(
                    "Failed to download bundle file: HTTP {}",
                    response.status()
                ));
            }

            let total_size = response.content_length().unwrap_or(0);
            let mut file = File::create(&partial_path)?;
            let mut downloaded: u64 = 0;

            // Progress resets per bundle file — see fn doc comment.
            let emit_progress = |downloaded: u64| {
                let _ = app_handle.emit(
                    "model-download-progress",
                    &DownloadProgress {
                        model_id: model_id.to_string(),
                        downloaded,
                        total: total_size,
                        percentage: if total_size > 0 {
                            (downloaded as f64 / total_size as f64) * 100.0
                        } else {
                            0.0
                        },
                    },
                );
            };
            emit_progress(0);

            // Throttle progress events to max 10/sec (100ms intervals).
            let mut last_emit = Instant::now();

            let mut stream = response.bytes_stream();
            while let Some(chunk) = stream.next().await {
                if cancel_token.is_cancelled() {
                    drop(file);
                    info!("Bundle download cancelled for: {}", model_id);
                    // No resume for bundle files, so the partial is garbage —
                    // remove it (unlike the primary, which resumes).
                    let _ = fs::remove_file(&partial_path);
                    return Ok(());
                }

                let chunk = chunk?;
                file.write_all(&chunk)?;
                downloaded += chunk.len() as u64;

                if last_emit.elapsed() >= Duration::from_millis(100) {
                    emit_progress(downloaded);
                    last_emit = Instant::now();
                }
            }

            emit_progress(downloaded);
            file.flush()?;
            drop(file); // Close before verification/rename/cleanup.

            // Verify the byte count matches Content-Length. Unlike the
            // primary, there is no resume path here, so any mismatch means a
            // corrupt transfer — start over on the next attempt.
            if total_size > 0 && downloaded != total_size {
                let _ = fs::remove_file(&partial_path);
                return Err(anyhow::anyhow!(
                    "Bundle download incomplete: expected {} bytes, got {} bytes",
                    total_size,
                    downloaded
                ));
            }
            if downloaded == 0 {
                let _ = fs::remove_file(&partial_path);
                return Err(anyhow::anyhow!("Bundle download was empty: {}", url));
            }

            fs::rename(&partial_path, dest_path)?;
            Ok(())
        }
        .await;

        if result.is_err() {
            let _ = fs::remove_file(&partial_path);
        }
        result
    }

    pub fn delete_model(&self, model_id: &str) -> Result<()> {
        debug!("ModelManager: delete_model called for: {}", model_id);

        let model_info = {
            let models = self.available_models.lock().unwrap();
            models.get(model_id).cloned()
        };

        let model_info =
            model_info.ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        debug!("ModelManager: Found model info: {:?}", model_info);

        if let ModelSource::HuggingFace { repo_id, revision } = &model_info.source {
            // Cached at <cache>/models--org--name/snapshots/<rev>/<file>; remove
            // the whole repo dir (blobs + refs + snapshots). Per product decision,
            // delete hard-removes from the shared HF cache.
            let mut deleted = false;
            if let Some(file) = hf_cached_path(repo_id, revision, &model_info.filename) {
                if let Some(repo_dir) = file.ancestors().nth(3) {
                    if repo_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("models--"))
                    {
                        info!("Deleting HF cache repo at: {:?}", repo_dir);
                        fs::remove_dir_all(repo_dir)?;
                        deleted = true;
                    }
                }
            }
            if !deleted {
                return Err(anyhow::anyhow!("No model files found to delete"));
            }
            self.update_download_status()?;
            let _ = self.app_handle.emit("model-deleted", model_id);
            return Ok(());
        }

        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));
        debug!("ModelManager: Model path: {:?}", model_path);
        debug!("ModelManager: Partial path: {:?}", partial_path);

        let mut deleted_something = false;

        // Url-source models (incl. tinyasr packs): delete the primary plus
        // every bundle file, each with its `.partial`, in registry order.
        // Single-file models have exactly one entry, so the old behavior
        // (and log lines) is unchanged for them.
        for file_name in Self::model_files(&model_info) {
            let file_path = self.models_dir.join(&file_name);
            // Delete complete model file if it exists
            if file_path.exists() {
                info!("Deleting model file at: {:?}", file_path);
                fs::remove_file(&file_path)?;
                info!("Model file deleted successfully");
                deleted_something = true;
            }

            // Delete partial file if it exists
            let file_partial = self.models_dir.join(format!("{}.partial", file_name));
            if file_partial.exists() {
                info!("Deleting partial file at: {:?}", file_partial);
                fs::remove_file(&file_partial)?;
                info!("Partial file deleted successfully");
                deleted_something = true;
            }
        }

        if !deleted_something {
            return Err(anyhow::anyhow!("No model files found to delete"));
        }

        // Custom models should be removed from the list entirely since they
        // have no download URL and can't be re-downloaded
        if model_info.is_custom {
            let mut models = self.available_models.lock().unwrap();
            models.remove(model_id);
            debug!("ModelManager: removed custom model from available models");
        } else {
            // Update download status (marks predefined models as not downloaded)
            self.update_download_status()?;
            debug!("ModelManager: download status updated");
        }

        // Emit event to notify UI
        let _ = self.app_handle.emit("model-deleted", model_id);

        Ok(())
    }

    pub fn get_model_path(&self, model_id: &str) -> Result<PathBuf> {
        let model_info = self
            .get_model_info(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        if !model_info.is_downloaded {
            return Err(anyhow::anyhow!("Model not available: {}", model_id));
        }

        // Ensure we don't return partial files/directories
        if model_info.is_downloading {
            return Err(anyhow::anyhow!(
                "Model is currently downloading: {}",
                model_id
            ));
        }

        if let ModelSource::HuggingFace { repo_id, revision } = &model_info.source {
            let path =
                hf_cached_path(repo_id, revision, &model_info.filename).ok_or_else(|| {
                    anyhow::anyhow!("Complete model file not found in HF cache: {}", model_id)
                })?;
            if model_info.bundle_files.is_empty() {
                return Ok(path);
            }
            // Bundle models resolve to the DIRECTORY containing the primary
            // file — the sherpa engine resolves encoder/decoder/joiner/
            // tokens inside it. (HF cache layout keeps a repo's files
            // together, so the primary's parent is the bundle root.)
            return path.parent().map(Path::to_path_buf).ok_or_else(|| {
                anyhow::anyhow!("Bundle model file has no parent directory: {}", model_id)
            });
        }

        let model_path = self.models_dir.join(&model_info.filename);
        let partial_path = self
            .models_dir
            .join(format!("{}.partial", &model_info.filename));

        if model_path.exists() && !partial_path.exists() {
            Ok(model_path)
        } else {
            Err(anyhow::anyhow!(
                "Complete model file not found: {}",
                model_id
            ))
        }
    }

    pub fn cancel_download(&self, model_id: &str) -> Result<()> {
        debug!("ModelManager: cancel_download called for: {}", model_id);

        // Trigger the cancellation token to stop the download. The HF path
        // aborts its in-flight chunk tasks and unwinds promptly; the URL path
        // observes it on the next chunk of its stream loop.
        {
            let flags = self.cancel_flags.lock().unwrap();
            if let Some(token) = flags.get(model_id) {
                token.cancel();
                info!("Cancellation token triggered for: {}", model_id);
            } else {
                warn!("No active download found for: {}", model_id);
            }
        }

        // Update state immediately for UI responsiveness
        {
            let mut models = self.available_models.lock().unwrap();
            if let Some(model) = models.get_mut(model_id) {
                model.is_downloading = false;
            }
        }

        // Update download status to reflect current state
        self.update_download_status()?;

        // Emit cancellation event so all UI components can clear their state
        let _ = self.app_handle.emit("model-download-cancelled", model_id);

        info!("Download cancellation initiated for: {}", model_id);
        Ok(())
    }

    /// Verify the Silero VAD model (silero-vad-v6.2-F32.gguf) integrity at startup.
    fn verify_vad_integrity(&self, app_handle: &AppHandle) {
        const VAD_EXPECTED_SHA256: &str =
            "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6";
        const VAD_FILENAME: &str = "silero-vad-v6.2-F32.gguf";

        let vad_path = match app_handle.path().resolve(
            format!("resources/models/{}", VAD_FILENAME),
            tauri::path::BaseDirectory::Resource,
        ) {
            Ok(path) => path,
            Err(e) => {
                warn!(
                    "Could not resolve VAD model path for integrity check: {}",
                    e
                );
                return;
            }
        };

        if !vad_path.exists() {
            warn!(
                "VAD model file missing at {:?} — VAD will not work until re-extracted",
                vad_path
            );
            return;
        }

        match Self::compute_sha256(&vad_path) {
            Ok(actual_hash) if actual_hash == VAD_EXPECTED_SHA256 => {
                info!("VAD model integrity check passed");
            }
            Ok(actual_hash) => {
                warn!(
                    "VAD model integrity check FAILED: expected {}, got {}. \
                     The bundled resource may need to be re-extracted.",
                    VAD_EXPECTED_SHA256, actual_hash
                );
            }
            Err(e) => {
                warn!(
                    "VAD model integrity check FAILED: could not compute hash: {}. \
                     The file may be corrupted or inaccessible.",
                    e
                );
            }
        }
    }

    /// Verifies the SHA256 of `path` against `expected_sha256` (if provided).
    pub fn verify_model_before_load(&self, model_id: &str) -> Result<()> {
        let model_info = self
            .get_model_info(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        let expected_sha256 = match &model_info.source {
            ModelSource::Url { sha256, .. } => sha256.clone(),
            _ => None,
        };
        let expected_sha256 = match expected_sha256 {
            Some(h) => h,
            None => {
                debug!(
                    "Skipping integrity check for custom/local/HF model: {}",
                    model_id
                );
                return Ok(());
            }
        };

        let model_path = self.models_dir.join(&model_info.filename);
        if !model_path.exists() {
            warn!(
                "Model file {} not found on disk, marking for re-download",
                model_id
            );
            self.update_download_status()?;
            return Err(anyhow::anyhow!(
                "Model file not found on disk. Please re-download."
            ));
        }

        info!(
            "Verifying integrity of model {} before loading...",
            model_id
        );
        match Self::compute_sha256(&model_path) {
            Ok(actual) if actual == expected_sha256 => {
                info!("Integrity check passed for model {}", model_id);
                Ok(())
            }
            Ok(actual) => {
                warn!(
                    "Integrity check FAILED for model {}: expected hash {}, got {}. Deleting corrupted file.",
                    model_id, expected_sha256, actual
                );
                let _ = fs::remove_file(&model_path);
                self.update_download_status()?;
                Err(anyhow::anyhow!(
                    "SHA256 mismatch: expected {}, got {}. Corrupted file deleted, please re-download.",
                    expected_sha256, actual
                ))
            }
            Err(e) => {
                warn!(
                    "Failed to compute SHA256 for model {}: {}. Deleting file.",
                    model_id, e
                );
                let _ = fs::remove_file(&model_path);
                self.update_download_status()?;
                Err(anyhow::anyhow!(
                    "Failed to verify model integrity for {}: {}. File deleted, please re-download.",
                    model_id, e
                ))
            }
        }
    }

    #[allow(dead_code)]
    pub fn set_benchmark_score(&self, score: BenchmarkScore) {
        let mut models = self.available_models.lock().unwrap();
        if let Some(model) = models.get_mut(&score.model_id) {
            model.dynamic_score = Some(score.clone());
        }
        drop(models);
        self.persist_benchmark_scores();
    }

    pub fn set_benchmark_scores(&self, scores: Vec<BenchmarkScore>) {
        let mut models = self.available_models.lock().unwrap();
        for score in &scores {
            if let Some(model) = models.get_mut(&score.model_id) {
                model.dynamic_score = Some(score.clone());
            }
        }

        let all_scores: Vec<BenchmarkScore> = models
            .values()
            .filter_map(|m| m.dynamic_score.as_ref())
            .filter(|s| !s.failed)
            .cloned()
            .collect();

        if !all_scores.is_empty() {
            let min_ms = all_scores
                .iter()
                .map(|r| r.avg_ms)
                .fold(f64::INFINITY, f64::min);
            let max_ms = all_scores
                .iter()
                .map(|r| r.avg_ms)
                .fold(f64::NEG_INFINITY, f64::max);
            let range = max_ms - min_ms;

            for score_ref in &all_scores {
                let new_speed_score = if range > 0.0 {
                    (1.0 - (score_ref.avg_ms - min_ms) / range) as f32
                } else {
                    1.0
                };
                let clamped = new_speed_score.max(0.05).min(1.0);

                if let Some(model) = models.get_mut(&score_ref.model_id) {
                    if let Some(ref mut ds) = model.dynamic_score {
                        ds.speed_score = clamped;
                    }
                }
            }
        }

        drop(models);
        self.persist_benchmark_scores();
    }

    pub fn get_benchmarked_model_ids(&self) -> HashSet<String> {
        let models = self.available_models.lock().unwrap();
        models
            .values()
            .filter_map(|m| {
                m.dynamic_score.as_ref().and_then(
                    |ds| {
                        if ds.failed {
                            None
                        } else {
                            Some(m.id.clone())
                        }
                    },
                )
            })
            .collect()
    }

    #[allow(dead_code)]
    pub fn clear_benchmark_score(&self, model_id: &str) {
        let mut models = self.available_models.lock().unwrap();
        if let Some(model) = models.get_mut(model_id) {
            model.dynamic_score = None;
        }
        drop(models);
        self.persist_benchmark_scores();
    }

    #[allow(dead_code)]
    pub fn clear_all_benchmark_scores(&self) {
        let mut models = self.available_models.lock().unwrap();
        for model in models.values_mut() {
            model.dynamic_score = None;
        }
        drop(models);
        self.persist_benchmark_scores();
    }

    pub fn load_benchmark_scores(&self) {
        use tauri::Manager;
        let store = tauri_plugin_store::StoreExt::get_store(
            self.app_handle.app_handle(),
            "benchmark_scores.json",
        );
        if let Some(store) = store {
            if let Some(value) = store.get("scores") {
                if let Ok(scores) = serde_json::from_value::<Vec<BenchmarkScore>>(value.clone()) {
                    let mut models = self.available_models.lock().unwrap();
                    for score in scores {
                        if score.failed {
                            continue;
                        }
                        if let Some(model) = models.get_mut(&score.model_id) {
                            model.dynamic_score = Some(score);
                        }
                    }
                }
            }
        }
    }

    fn persist_benchmark_scores(&self) {
        use tauri::Manager;
        let models = self.available_models.lock().unwrap();
        let scores: Vec<BenchmarkScore> = models
            .values()
            .filter_map(|m| m.dynamic_score.clone())
            .collect();
        drop(models);

        if let Some(store) = tauri_plugin_store::StoreExt::get_store(
            self.app_handle.app_handle(),
            "benchmark_scores.json",
        ) {
            if let Ok(value) = serde_json::to_value(&scores) {
                let _ = store.set("scores", value);
                let _ = store.save();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn test_derive_bundle_url_swaps_primary_filename_segment() {
        let url = "https://raw.githubusercontent.com/dkaraush/tinyasr/e4faba513ab85def7327b09df39feb0edb06e3d6/models/en-ru-uk.tzf.gz";
        assert_eq!(
            derive_bundle_url(url, "en-ru-uk.tzf.gz", "silero_vad.onnx.gz"),
            Some(
                "https://raw.githubusercontent.com/dkaraush/tinyasr/e4faba513ab85def7327b09df39feb0edb06e3d6/models/silero_vad.onnx.gz"
                    .to_string()
            )
        );
    }

    #[test]
    fn test_derive_bundle_url_misses_when_filename_is_not_the_url_suffix() {
        // Directory URL without the filename.
        assert_eq!(
            derive_bundle_url(
                "https://example.com/models",
                "en-ru-uk.tzf.gz",
                "silero_vad.onnx.gz"
            ),
            None
        );
        // Query params after the filename mean it's not the trailing segment.
        assert_eq!(
            derive_bundle_url(
                "https://example.com/models/en-ru-uk.tzf.gz?token=x",
                "en-ru-uk.tzf.gz",
                "silero_vad.onnx.gz"
            ),
            None
        );
    }

    #[test]
    fn test_effective_language_preserves_intent_across_model_code_variants() {
        assert_eq!(effective_language("no", &["nb".to_string()], true), "nb");
        assert_eq!(effective_language("nb", &["no".to_string()], true), "no");
        assert_eq!(effective_language("tl", &["fil".to_string()], true), "fil");
        assert_eq!(effective_language("fil", &["tl".to_string()], true), "tl");
    }

    #[test]
    fn test_effective_language_prefers_exact_norwegian_code() {
        let languages = vec!["no".to_string(), "nb".to_string()];

        assert_eq!(effective_language("nb", &languages, true), "nb");
        assert_eq!(effective_language("no", &languages, true), "no");
    }

    #[test]
    fn test_effective_language_accepts_chinese_script_intent_for_zh_capability() {
        let languages = vec!["zh".to_string()];

        assert_eq!(effective_language("zh-Hans", &languages, false), "zh-Hans");
        assert_eq!(effective_language("zh-Hant", &languages, false), "zh-Hant");
    }

    #[test]
    fn test_effective_language_falls_back_to_canonical_chinese() {
        let languages = vec!["zh-Hant".to_string()];

        assert_eq!(effective_language("auto", &languages, false), "zh");
    }

    #[test]
    fn test_effective_language_resolves_bare_intent_to_concrete_locale() {
        // A model advertising full BCP-47 locales (e.g. Nemotron Streaming):
        // a bare intent must resolve to the exact code the engine expects, not
        // be handed back as the bare form the prompt table may not contain.
        let languages = vec![
            "en-US".to_string(),
            "en-GB".to_string(),
            "es-ES".to_string(),
            "zh-CN".to_string(),
            "ja-JP".to_string(),
        ];

        assert_eq!(effective_language("en", &languages, true), "en-US");
        assert_eq!(effective_language("es", &languages, true), "es-ES");
        // `zh`/`ja` have no bare entry in this model's table; resolve to locale.
        assert_eq!(effective_language("zh", &languages, true), "zh-CN");
        assert_eq!(effective_language("ja", &languages, true), "ja-JP");
        // An unsupported intent still auto-detects when the model can.
        assert_eq!(effective_language("fr", &languages, true), "auto");
    }

    #[test]
    fn test_effective_language_preserves_chinese_script_intent_for_locale_model() {
        // Script intents survive so Simplified/Traditional output conversion
        // still fires, even when the model advertises a regioned Chinese code.
        let languages = vec!["en-US".to_string(), "zh-CN".to_string()];

        assert_eq!(effective_language("zh-Hans", &languages, true), "zh-Hans");
        assert_eq!(effective_language("zh-Hant", &languages, true), "zh-Hant");
    }

    #[test]
    fn test_canonicalize_supported_languages_collapses_chinese_scripts() {
        let languages = canonicalize_supported_languages(
            vec!["en", "zh", "zh-Hans", "zh-Hant", "yue"]
                .into_iter()
                .map(String::from)
                .collect(),
        );

        assert_eq!(languages, vec!["en", "zh", "yue"]);
    }

    fn build_test_gguf_string_metadata(kvs: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GGUF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&(kvs.len() as u64).to_le_bytes());
        for (key, value) in kvs {
            push_gguf_str(&mut out, key);
            out.extend_from_slice(&8u32.to_le_bytes()); // GGUF string value type.
            push_gguf_str(&mut out, value);
        }
        out
    }

    #[test]
    fn test_discover_custom_transcribe_models() {
        let temp_dir = TempDir::new().unwrap();
        let models_dir = temp_dir.path().to_path_buf();

        // Create test .bin files
        let mut custom_file = File::create(models_dir.join("my-custom-model.bin")).unwrap();
        custom_file.write_all(b"fake model data").unwrap();

        let mut another_file = File::create(models_dir.join("whisper_medical_v2.bin")).unwrap();
        another_file.write_all(b"another fake model").unwrap();

        // Custom GGUF model (also supported by transcribe-cpp)
        let mut gguf_file = File::create(models_dir.join("my-gguf-model.gguf")).unwrap();
        gguf_file
            .write_all(&build_test_gguf_string_metadata(&[(
                "general.name",
                "Friendly GGUF Name",
            )]))
            .unwrap();

        // Create files that should be ignored
        File::create(models_dir.join(".hidden-model.bin")).unwrap(); // Hidden file
        File::create(models_dir.join("readme.txt")).unwrap(); // Non-model file
        File::create(models_dir.join("ggml-small.bin")).unwrap(); // Predefined filename
        File::create(models_dir.join("download.bin.partial")).unwrap(); // Partial download
        fs::create_dir(models_dir.join("some-directory.bin")).unwrap(); // Directory

        // Set up available_models with a predefined Whisper model
        let mut models = HashMap::new();
        models.insert(
            "small".to_string(),
            ModelInfo {
                id: "small".to_string(),
                name: "Whisper Small".to_string(),
                description: "Test".to_string(),
                filename: "ggml-small.bin".to_string(),
                source: ModelSource::Url {
                    url: "https://example.com".to_string(),
                    sha256: None,
                },
                size_mb: 100,
                is_downloaded: false,
                is_downloading: false,
                partial_size: 0,
                accuracy_score: 0.5,
                speed_score: 0.5,
                supports_translation: true,
                is_recommended: false,
                supported_languages: vec!["en".to_string()],
                supports_language_selection: true,
                is_custom: false,
                supports_streaming: false,
                // Legacy entry: preserve the historical "Auto offered" behavior.
                // (Catalog GGUFs and on-disk probes derive this from metadata.)
                supports_language_detection: true,
                dynamic_score: None,
                bundle_files: Vec::new(),
            },
        );

        // Discover custom models
        ModelManager::discover_custom_transcribe_models(&models_dir, &mut models).unwrap();

        // Should have discovered 2 custom models (my-custom-model and whisper_medical_v2)
        assert!(models.contains_key("my-custom-model"));
        assert!(models.contains_key("whisper_medical_v2"));

        // Verify custom model properties
        let custom = models.get("my-custom-model").unwrap();
        assert_eq!(custom.name, "My Custom Model");
        assert_eq!(custom.filename, "my-custom-model.bin");
        assert!(matches!(custom.source, ModelSource::Local)); // Custom models have no remote source
        assert!(custom.is_downloaded);
        assert!(custom.is_custom);
        assert_eq!(custom.accuracy_score, 0.0);
        assert_eq!(custom.speed_score, 0.0);
        assert!(custom.supported_languages.is_empty());

        // Verify underscore handling
        let medical = models.get("whisper_medical_v2").unwrap();
        assert_eq!(medical.name, "Whisper Medical V2");

        // Verify .gguf models are discovered too (extension stripped for the id)
        assert!(models.contains_key("my-gguf-model"));
        let gguf = models.get("my-gguf-model").unwrap();
        assert_eq!(gguf.filename, "my-gguf-model.gguf");
        assert_eq!(gguf.name, "Friendly GGUF Name");
        assert!(gguf.is_custom);

        // Should NOT have discovered hidden, non-model, predefined, partial, or directories
        assert!(!models.contains_key(".hidden-model"));
        assert!(!models.contains_key("readme"));
        assert!(!models.contains_key("download.bin"));
        assert!(!models.contains_key("some-directory"));
    }

    #[test]
    fn test_discover_custom_models_empty_dir() {
        let temp_dir = TempDir::new().unwrap();
        let models_dir = temp_dir.path().to_path_buf();

        let mut models = HashMap::new();
        let count_before = models.len();

        ModelManager::discover_custom_transcribe_models(&models_dir, &mut models).unwrap();

        // No new models should be added
        assert_eq!(models.len(), count_before);
    }

    #[test]
    fn test_discover_custom_models_nonexistent_dir() {
        let models_dir = PathBuf::from("/nonexistent/path/that/does/not/exist");

        let mut models = HashMap::new();
        let count_before = models.len();

        // Should not error, just return Ok
        let result = ModelManager::discover_custom_transcribe_models(&models_dir, &mut models);
        assert!(result.is_ok());
        assert_eq!(models.len(), count_before);
    }

    // ── Auto-download-before-load gate (sherpa live-captions models) ──────────

    fn model_info_for_auto_download(is_downloaded: bool, bundle_files: Vec<String>) -> ModelInfo {
        ModelInfo {
            id: "test-model".to_string(),
            name: "Test Model".to_string(),
            description: "Test".to_string(),
            filename: "encoder.onnx".to_string(),
            source: ModelSource::HuggingFace {
                repo_id: "test/repo".to_string(),
                revision: "abc".to_string(),
            },
            size_mb: 71,
            is_downloaded,
            is_downloading: false,
            partial_size: 0,
            accuracy_score: 0.5,
            speed_score: 0.5,
            supports_translation: false,
            is_recommended: false,
            supported_languages: vec!["en".to_string()],
            supports_language_selection: false,
            is_custom: false,
            supports_streaming: true,
            supports_language_detection: false,
            dynamic_score: None,
            bundle_files,
        }
    }

    #[test]
    fn test_needs_auto_download_before_load_matches_undownloaded_bundles_only() {
        // Kroko-shaped bundle model missing from disk: must auto-download.
        assert!(ModelManager::needs_auto_download_before_load(
            &model_info_for_auto_download(
                false,
                vec![
                    "decoder.onnx".to_string(),
                    "joiner.onnx".to_string(),
                    "tokens.txt".to_string(),
                ]
            )
        ));

        // Same bundle already on disk (e.g. fetched by another tool): no
        // download, load straight away.
        assert!(!ModelManager::needs_auto_download_before_load(
            &model_info_for_auto_download(true, vec!["decoder.onnx".to_string()])
        ));

        // Moonshine-style single-file streaming GGUF: classic load behavior,
        // never auto-download.
        assert!(!ModelManager::needs_auto_download_before_load(
            &model_info_for_auto_download(false, Vec::new())
        ));
    }

    // ── SHA256 verification tests ─────────────────────────────────────────────

    /// Helper: write `data` to a temp file and return (TempDir, path).
    /// TempDir must be kept alive for the duration of the test.
    fn write_temp_file(data: &[u8]) -> (TempDir, std::path::PathBuf) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("model.partial");
        let mut f = File::create(&path).unwrap();
        f.write_all(data).unwrap();
        (dir, path)
    }

    #[test]
    fn test_verify_sha256_skipped_when_none() {
        // Custom models have no expected hash — verification must be a no-op.
        let (_dir, path) = write_temp_file(b"anything");
        assert!(ModelManager::verify_sha256(&path, None, "custom").is_ok());
        assert!(
            path.exists(),
            "file must be untouched when verification is skipped"
        );
    }

    #[test]
    fn test_verify_sha256_passes_on_correct_hash() {
        // Compute the real hash so the test is self-consistent.
        let (_dir, path) = write_temp_file(b"hello world");
        let actual = ModelManager::compute_sha256(&path).unwrap();
        assert!(
            ModelManager::verify_sha256(&path, Some(&actual), "test_model").is_ok(),
            "should pass when hash matches"
        );
        assert!(
            path.exists(),
            "file must be kept on successful verification"
        );
    }

    #[test]
    fn test_verify_sha256_fails_and_deletes_partial_on_mismatch() {
        let (_dir, path) = write_temp_file(b"this is not the real model");
        let wrong_hash = "0000000000000000000000000000000000000000000000000000000000000000";

        let result = ModelManager::verify_sha256(&path, Some(wrong_hash), "bad_model");

        assert!(result.is_err(), "mismatch must return an error");
        assert!(
            result.unwrap_err().to_string().contains("corrupt"),
            "error message should mention corruption"
        );
        assert!(
            !path.exists(),
            "partial file must be deleted after hash mismatch"
        );
    }

    #[test]
    fn test_verify_sha256_fails_and_deletes_partial_when_file_missing() {
        // Simulate a partial file that was already removed (e.g. disk full mid-download).
        let dir = TempDir::new().unwrap();
        let missing_path = dir.path().join("gone.partial");
        // Don't create the file — it should not exist.

        let result =
            ModelManager::verify_sha256(&missing_path, Some("anyexpectedhash"), "missing_model");

        assert!(result.is_err(), "missing file must return an error");
    }

    fn push_gguf_str(out: &mut Vec<u8>, val: &str) {
        out.extend_from_slice(&(val.len() as u64).to_le_bytes());
        out.extend_from_slice(val.as_bytes());
    }

    fn write_synthetic_gguf(path: &Path, arch: &str, languages: &[&str]) {
        let mut out: Vec<u8> = Vec::new();
        out.extend_from_slice(&0x4655_4747u32.to_le_bytes()); // magic "GGUF"
        out.extend_from_slice(&3u32.to_le_bytes()); // version
        out.extend_from_slice(&0u64.to_le_bytes()); // tensor_count
        out.extend_from_slice(&2u64.to_le_bytes()); // kv_count
                                                    // general.architecture : string
        push_gguf_str(&mut out, "general.architecture");
        out.extend_from_slice(&8u32.to_le_bytes()); // STRING
        push_gguf_str(&mut out, arch);
        // general.languages : array<string>
        push_gguf_str(&mut out, "general.languages");
        out.extend_from_slice(&9u32.to_le_bytes()); // ARRAY
        out.extend_from_slice(&8u32.to_le_bytes()); // elem STRING
        out.extend_from_slice(&(languages.len() as u64).to_le_bytes());
        for l in languages {
            push_gguf_str(&mut out, l);
        }
        fs::write(path, out).unwrap();
    }

    #[test]
    fn test_discover_hf_cache_models_filters_by_arch() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        // ASR repo: a whisper gguf -> should be discovered.
        let repo = root.join("models--handy-computer--whisper-test");
        fs::create_dir_all(repo.join("snapshots").join("abc123")).unwrap();
        fs::create_dir_all(repo.join("refs")).unwrap();
        fs::write(repo.join("refs").join("main"), "abc123").unwrap();
        write_synthetic_gguf(
            &repo
                .join("snapshots")
                .join("abc123")
                .join("whisper-q8.gguf"),
            "whisper",
            &["en", "de"],
        );

        // Non-ASR (llama) gguf -> must be ignored.
        let repo2 = root.join("models--someone--llama-7b");
        fs::create_dir_all(repo2.join("snapshots").join("def456")).unwrap();
        fs::create_dir_all(repo2.join("refs")).unwrap();
        fs::write(repo2.join("refs").join("main"), "def456").unwrap();
        write_synthetic_gguf(
            &repo2.join("snapshots").join("def456").join("llama-q8.gguf"),
            "llama",
            &[],
        );

        let mut models = HashMap::new();
        ModelManager::discover_hf_cache_models_in(root, &mut models);

        let id = "handy-computer/whisper-test/whisper-q8.gguf";
        let m = models.get(id).expect("whisper gguf should be discovered");
        assert!(m.is_downloaded);
        assert!(
            matches!(&m.source, ModelSource::HuggingFace { repo_id, revision }
            if repo_id == "handy-computer/whisper-test" && revision == "main")
        );
        assert_eq!(
            m.supported_languages,
            vec!["en".to_string(), "de".to_string()]
        );
        assert!(
            !models.contains_key("someone/llama-7b/llama-q8.gguf"),
            "non-ASR gguf must be ignored"
        );
    }
}

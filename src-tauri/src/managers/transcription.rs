use crate::audio_toolkit::{
    chunking::{is_unspaced, join_transcripts_with_spans, Chunker},
    constants, detect_output_language, process_transcription_text, OutputLanguageEvidence,
};
use crate::chinese_script::{chinese_variety_for_text, convert_chinese_script};
use crate::engine_supervisor::{
    CancelMark, DeviceInfo, DeviceSelector, EngineError, EngineSupervisor, LoadSpec, LoadedInfo,
    StreamProgress, Unloading,
};
use crate::errors::{AppError, AppResult};
use crate::managers::audio::{create_detector, AudioRecordingManager};
use crate::managers::model::ModelManager;
use crate::managers::transcription_policy::{batch_decode, BatchDecode, ModelTraits};
use crate::notices::{self, Notice, NoticeCode, NoticeSource};
use crate::settings::{
    get_settings, AppSettings, ChineseScript, ModelUnloadTimeout, TranscribeAcceleratorSetting,
    VadBackend,
};
use crate::voice_insert::splice::{AudioChunkSpan, ChunkTimeline};
use anyhow::Result;
use log::{debug, error, info, warn};
use parking_lot::{Condvar as ParkingLotCondvar, Mutex as ParkingLotMutex};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager};
use tauri_specta::Event;
use transcribe_cpp::{Backend, RunOptions, StreamOptions, Task, TimestampKind, Transcript};

const STREAM_PERF_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// What a background transcription asks of whoever runs it. Fork adaptation
/// of upstream's `managers/transcription/job.rs` trait (same shape; the fork
/// keeps the transcription manager in one file).
pub trait ChunkControl {
    /// Called before each feed to the chunker and before each chunk is
    /// decoded. Blocks while dictation is using the engine; `false` stops the
    /// transcription.
    fn proceed(&self) -> bool;
    /// `done` of `total` samples are transcribed.
    fn progress(&self, done: usize, total: usize);
}

/// Cap on live-caption audio buffered while the streaming model is still
/// loading: 30 seconds at 16 kHz mono. Older chunks are dropped first so
/// captions stay near the live edge; anything beyond this is better served
/// by the final batch transcription anyway.
const MAX_PENDING_STREAM_SAMPLES: usize = 30 * 16000;

/// Bound on how long a stream worker may wait for an on-demand reload of
/// the configured live-captions model (idle-unload cold start). Small by
/// design: a Finalize arriving during this wait can only be answered after
/// it ends, and the pre-retry wait loop keeps Finalize/Cancel answerable
/// within ~100ms.
const LIVE_STREAM_RELOAD_WAIT: Duration = Duration::from_secs(10);

/// How long `start_stream` waits for a previous session's closing worker to
/// clear the `active_stream_worker` flag. With detached finalize the worker
/// no longer exits promptly at stop — it finishes the flush on its own
/// thread while the next recording may already be arming. The sherpa flush
/// is bounded by the engine's buffered audio, so 2 s covers the realistic
/// exit window without holding up a genuine start.
const CLOSING_STREAM_WORKER_WAIT: Duration = Duration::from_secs(2);

/// Maximum time a caller will wait for an in-progress transcription to finish
/// before declaring the slot busy. The watchdog below is independent and much
/// larger to avoid killing legitimate long transcriptions.
pub(crate) const TRANSCRIBING_SLOT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// If the wait timeout above expires and the current owner has held the slot
/// for at least this long, the waiter force-releases the slot once and retries
/// acquisition. This recovers when a streaming/batch worker wedges inside the
/// engine call and the user tries to start a new recording shortly after.
/// Set equal to the wait timeout so we only recover from holds that were
/// already stale when the waiter arrived.
const TRANSCRIBING_SLOT_FORCE_RELEASE_ON_OWN_TIMEOUT: Duration = TRANSCRIBING_SLOT_WAIT_TIMEOUT;

/// If a transcription claims the `is_transcribing` slot for longer than this
/// and the owner did not release it, the next waiter force-releases it. This
/// recovers from worker threads that wedge without clearing the flag (e.g. a
/// panic that is swallowed or a GPU callback that never returns). Keep this
/// large — it only has to be shorter than the forever-hang it replaces.
const TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER: Duration = Duration::from_secs(60);

/// Background idle-watchdog threshold for force-releasing a stuck
/// `is_transcribing` slot. This must be significantly longer than any realistic
/// final transcription, because the watcher runs while *not* recording and a long
/// final transcription also runs after `is_recording` becomes false. The waiter
/// watchdog above handles active recovery; this one only catches the case
/// where the slot is left stuck during an idle gap.
const TRANSCRIBING_SLOT_BG_FORCE_RELEASE_AFTER: Duration = Duration::from_secs(300);

/// Maximum time `transcribe_internal` will wait for a model load to finish.
/// Prevents a wedged loader thread from blocking the final-transcription path
/// indefinitely; if this fires we defensively clear the flag and fail fast.
const MODEL_LOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Optional text cleanup must never discard a successful model result. The
/// transform is pure and owns its input, so recovering the untouched text is
/// safe even if a bug in custom-word or filler filtering unwinds.
fn fail_open_text_transform<F>(raw: String, transform: F) -> String
where
    F: FnOnce(String) -> String,
{
    let fallback = raw.clone();
    match catch_unwind(AssertUnwindSafe(|| transform(raw))) {
        Ok(processed) => processed,
        Err(payload) => {
            error!(
                "Optional transcription text post-processing panicked: {}; using the raw transcription",
                panic_payload_message(payload.as_ref())
            );
            fallback
        }
    }
}

/// Result of a transcription call, including metadata about which model was used.
#[derive(Clone, Debug, Serialize)]
pub struct TranscriptionOutput {
    /// The transcribed text.
    pub text: String,
    /// The model ID that produced this transcription (e.g. "turbo", "parakeet-tdt-0.6b-v2").
    pub model_id: String,
    /// Chunk audio↔char spans of the run that produced `text`: the splice
    /// anchor map voice-insert presses map through. `#[serde(skip)]`, so it
    /// never enters event payloads.
    #[serde(skip)]
    pub chunk_timeline: Option<ChunkTimeline>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelStateEvent {
    pub event_type: String,
    pub model_id: Option<String>,
    pub model_name: Option<String>,
    pub error: Option<String>,
}

/// One timed word in a streaming snapshot. Only the sherpa streaming engine
/// produces these (transcribe-cpp streams omit `words` entirely).
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct StreamWordTiming {
    pub text: String,
    /// Absolute milliseconds on the recording timeline.
    pub start_ms: u64,
    /// Next word's start; `None` for the still-open last word.
    pub end_ms: Option<u64>,
    /// Whether this word belongs to the volatile tentative suffix (re-decode
    /// rewrites it wholesale) as opposed to the append-only committed prefix.
    pub tentative: bool,
}

/// Flatten a snapshot's committed + tentative protocol words into the
/// frontend-facing timing list (committed words first, flag per word).
/// The single producer of `StreamTextEvent::words` — keeps the Rust type
/// and `events.ts` in lockstep.
fn stream_word_timings(
    committed: &[crate::sherpa::protocol::WordTiming],
    tentative: &[crate::sherpa::protocol::WordTiming],
) -> Vec<StreamWordTiming> {
    committed
        .iter()
        .map(|word| StreamWordTiming {
            text: word.text.clone(),
            start_ms: word.start_ms,
            end_ms: word.end_ms,
            tentative: false,
        })
        .chain(tentative.iter().map(|word| StreamWordTiming {
            text: word.text.clone(),
            start_ms: word.start_ms,
            end_ms: word.end_ms,
            tentative: true,
        }))
        .collect()
}

/// Live transcription snapshot emitted to the overlay during a streaming run.
/// `committed` is the append-only, flicker-free prefix; `tentative` is the
/// volatile suffix the model may still rewrite.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamTextEvent {
    pub committed: String,
    pub tentative: String,
    /// Word timings from the sherpa engine (committed words first, then the
    /// open segment). Absent for transcribe-cpp streams, and omitted whenever
    /// voice-insert tokens are active — splicing shifts display coordinates,
    /// so the frontend falls back to diff segmentation. Timing display is
    /// M3 scope; the field is additive and currently unconsumed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub words: Option<Vec<StreamWordTiming>>,
}

/// Phase of the streaming overlay card, emitted to drive its UI state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum StreamPhase {
    /// Receiving audio / live text (or waiting for the stream to begin). Rust
    /// does not emit this today; the frontend starts in this phase and Rust only
    /// emits transitions away from it.
    Listening,
    /// Finalizing or post-processing — show a spinner.
    Working,
}

/// Semantic kind of "working" phase, used to localize the spinner label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum StreamWorkKind {
    Transcribing,
    Polishing,
}

/// Emitted to switch the streaming overlay to a working spinner.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamPhaseEvent {
    pub phase: StreamPhase,
    /// Present only when `phase` is `Working`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<StreamWorkKind>,
}

/// What a finalized stream hands back over the worker handshake: the raw text
/// plus what post-processing needs to know about how it was produced.
struct FinalizedStreamText {
    text: String,
    output_language: OutputLanguageEvidence,
    /// The streaming model's supported languages, for text-based detection.
    supported_languages: Vec<String>,
    /// Custom words went to the model as vocabulary; skip fuzzy correction.
    custom_words_prompted: bool,
}

type StreamFinalizeReply = Result<Option<FinalizedStreamText>, EngineError>;

/// Commands sent to the streaming worker thread. Audio frames and the finalize
/// request travel the same channel so FIFO ordering guarantees every fed frame
/// is processed before finalize runs.
enum StreamCmd {
    Feed(Vec<f32>),
    /// Flush the stream and reply with the final text, or `None` if no
    /// usable stream exists (caller should fall back to batch transcription).
    /// `Err(Cancelled)` if the finalize itself was cancelled.
    Finalize(mpsc::Sender<StreamFinalizeReply>),
    Cancel,
}

/// Routes real-time audio frames to the active streaming worker. Shared between
/// the [`TranscriptionManager`] (opens/closes the route) and the audio recorder's
/// per-frame callback (feeds frames). The recorder holds an `Arc<StreamRouter>`
/// directly, so a frame with no stream pending costs a single relaxed atomic
/// load — no Tauri state lookup, no mutex lock.
///
/// Lock protocol: `parked` is the outer lock; wherever both are held, the
/// order is parked → tx (no path locks tx → parked, so no AB-BA cycle). The
/// `open` flag transitions false↔true ONLY while holding `parked`, and
/// `feed` re-checks `open` under `parked`.
pub struct StreamRouter {
    /// Command channel to the active streaming worker, present from
    /// `start_stream` until `finalize_stream`/`cancel_stream`.
    tx: Mutex<Option<mpsc::Sender<StreamCmd>>>,
    /// True while a stream is pending or active (channel is open). The audio
    /// callback checks this first to avoid the mutex lock when no stream runs.
    open: Arc<AtomicBool>,
    /// Frames fed while the channel was closed (the arm→`start_stream` window:
    /// the capture arms immediately while the channel only opens on the
    /// START-KICK thread after a contended manager lock). Parked here and
    /// replayed in FIFO order by `open()`, capped drop-oldest like the stream
    /// worker's `pending` buffer.
    parked: Mutex<VecDeque<Vec<f32>>>,
}

impl StreamRouter {
    fn new() -> Self {
        Self {
            tx: Mutex::new(None),
            open: Arc::new(AtomicBool::new(false)),
            parked: Mutex::new(VecDeque::new()),
        }
    }

    /// Open a fresh command channel for a new streaming session, returning the
    /// receiver the worker should drain. Frames parked while the channel was
    /// closed are replayed into it first, in feed order. Caller must ensure no
    /// prior channel is still open.
    fn open(&self) -> mpsc::Receiver<StreamCmd> {
        let (tx, rx) = mpsc::channel::<StreamCmd>();
        let mut parked = self.parked.lock().unwrap();
        let replay: Vec<Vec<f32>> = parked.drain(..).collect();
        if !replay.is_empty() {
            debug!(
                "Live preview: replaying {} parked sample(s) fed before the stream opened",
                replay.iter().map(|c| c.len()).sum::<usize>()
            );
        }
        // Hold the slot while replaying so a fast-path feed that already read
        // `open == true` blocks on this lock and lands after the replay.
        let mut slot = self.tx.lock().unwrap();
        *slot = Some(tx);
        for frame in replay {
            if let Some(tx) = slot.as_ref() {
                let _ = tx.send(StreamCmd::Feed(frame));
            }
        }
        self.open.store(true, Ordering::Release);
        rx
    }

    /// Take the sender out (closing the channel to new feeds). Returns the
    /// sender so the caller can send the final `Finalize`/`Cancel` command.
    /// Any parked audio dies with the session (stop-before-`start_stream`,
    /// cancels, worker early-exits).
    fn take(&self) -> Option<mpsc::Sender<StreamCmd>> {
        let mut parked = self.parked.lock().unwrap();
        self.open.store(false, Ordering::Release);
        parked.clear();
        self.tx.lock().unwrap().take()
    }

    /// Drop the channel and mark closed without sending a final command (used
    /// when the worker exits without a finalize/cancel handshake). Any parked
    /// audio dies with the session.
    fn clear(&self) {
        let mut parked = self.parked.lock().unwrap();
        self.open.store(false, Ordering::Release);
        parked.clear();
        *self.tx.lock().unwrap() = None;
    }

    /// A recording session is starting (the capture just armed). Discard
    /// anything parked from a prior session so stale audio can never lead the
    /// next stream.
    pub fn begin_session(&self) {
        self.parked.lock().unwrap().clear();
    }

    /// Forward a 16 kHz frame to the active streaming worker. While no stream
    /// is pending (the arm→`start_stream` window) the frame parks in `parked`
    /// and is replayed by `open()` instead of being dropped.
    pub fn feed(&self, frame: &[f32]) {
        if self.open.load(Ordering::Relaxed) {
            if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                let _ = tx.send(StreamCmd::Feed(frame.to_vec()));
            }
            return;
        }
        let mut parked = self.parked.lock().unwrap();
        if self.open.load(Ordering::Acquire) {
            // open() ran between the unlocked check and this lock; our frame is
            // chronologically after everything replayed (single feeder thread)
            // — send directly.
            if let Some(tx) = self.tx.lock().unwrap().as_ref() {
                let _ = tx.send(StreamCmd::Feed(frame.to_vec()));
            }
            return;
        }
        ring_push(&mut parked, frame.to_vec(), MAX_PENDING_STREAM_SAMPLES);
    }

    /// Whether a stream is pending or active.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
}

/// RAII guard that clears the `is_loading` flag and notifies waiters on drop.
/// Ensures the loading flag is always reset, even on early returns or panics.
/// If a pending model request was queued while the load was in progress, the
/// guard auto-loads that model before releasing the slot.
pub struct LoadingGuard {
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
    pending_model_id: Arc<Mutex<Option<String>>>,
    app_handle: AppHandle,
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        // Recover from a poisoned mutex instead of panicking —
        // a panic inside Drop calls abort().
        let mut is_loading = match self.is_loading.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned is_loading mutex during LoadingGuard drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };

        // Check for a pending model request before releasing the loading slot.
        // Keep `is_loading` true while the pending model auto-loads so another
        // switch cannot steal the slot and starve the queued request.
        let pending = self.pending_model_id.lock().unwrap().take();
        if let Some(model_id) = pending {
            info!("Auto-loading pending model: {}", model_id);
            drop(is_loading);

            let app_handle = self.app_handle.clone();
            let is_loading = self.is_loading.clone();
            let loading_condvar = self.loading_condvar.clone();
            let pending_model_id = self.pending_model_id.clone();

            std::thread::spawn(move || {
                let _guard = LoadingGuard {
                    is_loading,
                    loading_condvar,
                    pending_model_id,
                    app_handle: app_handle.clone(),
                };
                if let Some(tm) =
                    app_handle.try_state::<Arc<parking_lot::Mutex<TranscriptionManager>>>()
                {
                    let tm_clone = tm.lock().clone();
                    if let Err(e) = tm_clone.load_model(&model_id) {
                        warn!("Failed to auto-load pending model {}: {}", model_id, e);
                    }
                }
            });
        } else {
            *is_loading = false;
            self.loading_condvar.notify_all();
        }
    }
}

/// RAII guard that clears the streaming worker flags on any worker exit -
/// normal return, early return, or a panic that unwinds the detached worker
/// thread. Tokens prevent an older worker from clearing a newer worker's
/// state if a start/finalize race ever slips through.
struct StreamWorkerGuard {
    worker_id: u64,
    active_stream_worker: Arc<AtomicU64>,
    stream_active: Arc<AtomicBool>,
}

impl Drop for StreamWorkerGuard {
    fn drop(&mut self) {
        if self.active_stream_worker.load(Ordering::Acquire) == self.worker_id {
            self.stream_active.store(false, Ordering::Release);
        }
        let _ = self.active_stream_worker.compare_exchange(
            self.worker_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

/// The in-process sherpa streaming engine, for sherpa bundle models only.
/// macOS only (the `sherpa` module is cfg-gated); other platforms get a
/// never-constructed stub so the manager struct stays uniform — no sherpa
/// model exists there, so every branch on the slot is dead code off-macOS.
#[cfg(target_os = "macos")]
type SherpaStreamEngine = crate::sherpa::engine::SherpaEngine;
#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct SherpaStreamEngine;

/// The in-process tinyasr streaming models (ASR pack + Silero VAD), for
/// tinyasr registry models only. macOS only (mirrors the `sherpa` module);
/// other platforms get a never-constructed stub so the manager struct stays
/// uniform — no tinyasr model exists there, so every branch on the slot is
/// dead code off-macOS.
#[cfg(target_os = "macos")]
type TinyasrStreamModels = crate::tinyasr::engine::TinyasrModels;
#[cfg(not(target_os = "macos"))]
#[derive(Default)]
struct TinyasrStreamModels;

#[derive(Clone)]
pub struct TranscriptionManager {
    /// The transcribe-cpp engine: owns the worker process, its model, and
    /// recovery from crashes and hangs. Cheap to clone.
    engine: EngineSupervisor,
    model_manager: Arc<ModelManager>,
    app_handle: AppHandle,
    current_model_id: Arc<Mutex<Option<String>>>,
    last_activity: Arc<AtomicU64>,
    shutdown_signal: Arc<AtomicBool>,
    watcher_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
    /// A model switch requested while another load is in progress.
    /// When the current load completes, auto-switch to this model.
    pending_model_id: Arc<Mutex<Option<String>>>,
    reload_model_on_next_use: Arc<AtomicBool>,
    /// Routes real-time audio frames to the active streaming worker; see
    /// [`StreamRouter`]. Shared with the audio recorder so per-frame feeds skip
    /// Tauri state and the manager lock.
    router: Arc<StreamRouter>,
    /// True only while a transcribe-cpp stream is actually in flight (set by
    /// the worker once the stream begins). Used for overlay/UI decisions.
    stream_active: Arc<AtomicBool>,
    /// Streaming uses three independent flags: router open = frames should
    /// route, worker active = no second worker may start, stream active = UI
    /// should show a live session.
    ///
    /// Monotonic id source for stream workers; zero means "no worker".
    next_stream_worker_id: Arc<AtomicU64>,
    /// Nonzero while a stream worker exists, even if the engine has not begun
    /// the stream yet. This prevents a second worker from starting after
    /// finalize/cancel closes the router but before the first worker has fully
    /// exited.
    active_stream_worker: Arc<AtomicU64>,
    /// Flag to prevent concurrent transcription calls (streaming vs final).
    is_transcribing: Arc<ParkingLotMutex<bool>>,
    /// True while a background job (a file transcription or a re-transcription)
    /// is queued or running. It holds the model, so one transcript is never
    /// written by two models.
    job_active: Arc<AtomicBool>,
    /// Loaded in-process sherpa streaming engine, present while a sherpa
    /// bundle model is loaded (`ModelManager::is_sherpa_model`). Never holds
    /// a transcribe-cpp engine — `self.engine` is untouched by the sherpa
    /// paths, keeping every Moonshine behavior byte-identical. Empty slot at
    /// stream start = the old failed-stream fallback (drain to `Ok(None)`).
    sherpa_engine: Arc<Mutex<Option<SherpaStreamEngine>>>,
    /// Loaded in-process tinyasr models (ASR pack + Silero VAD), present
    /// while a tinyasr model is loaded (`ModelManager::is_tinyasr_model`).
    /// Parallel slot to `sherpa_engine`; the id families (`dkaraush/tinyasr-*`
    /// vs bundle ids) are disjoint, so exactly one of the two can be filled.
    /// Holds the MODELS, never a session: `tinyasr::Session<'m>` borrows
    /// `&'m Models`, so the worker builds a per-stream session over the
    /// slot-taken models. Empty slot at stream start = the same batch
    /// fallback the sherpa worker uses.
    tinyasr_engine: Arc<Mutex<Option<TinyasrStreamModels>>>,
    /// Timestamp when the current owner acquired `is_transcribing`. Used by
    /// the slot watchdog to detect a flag stuck by a wedged/panicked worker.
    is_transcribing_since: Arc<ParkingLotMutex<Option<Instant>>>,
    transcribing_condvar: Arc<ParkingLotCondvar>,
    cancel_streaming: Arc<AtomicBool>,
    /// Shared by every clone of this manager, so `Drop` can tell the last
    /// clone apart from the transient clones held by spawned threads (the
    /// watcher thread keeps one alive). Replaces the old engine-Arc
    /// strong-count check.
    clone_token: Arc<()>,
}

impl TranscriptionManager {
    pub fn new(app_handle: &AppHandle, model_manager: Arc<ModelManager>) -> Result<Self> {
        let manager = Self {
            // No GPU access at all on an emulated x64 host: every worker is
            // started CPU-only, so no GPU driver is ever loaded in it.
            engine: EngineSupervisor::new(!transcribe_gpu_disabled_for_host()),
            model_manager,
            app_handle: app_handle.clone(),
            current_model_id: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(Self::now_ms())),
            shutdown_signal: Arc::new(AtomicBool::new(false)),
            watcher_handle: Arc::new(Mutex::new(None)),
            is_loading: Arc::new(Mutex::new(false)),
            loading_condvar: Arc::new(Condvar::new()),
            pending_model_id: Arc::new(Mutex::new(None)),
            reload_model_on_next_use: Arc::new(AtomicBool::new(false)),
            router: Arc::new(StreamRouter::new()),
            stream_active: Arc::new(AtomicBool::new(false)),
            next_stream_worker_id: Arc::new(AtomicU64::new(1)),
            active_stream_worker: Arc::new(AtomicU64::new(0)),
            is_transcribing: Arc::new(ParkingLotMutex::new(false)),
            job_active: Arc::new(AtomicBool::new(false)),
            sherpa_engine: Arc::new(Mutex::new(None)),
            tinyasr_engine: Arc::new(Mutex::new(None)),
            is_transcribing_since: Arc::new(ParkingLotMutex::new(None)),
            transcribing_condvar: Arc::new(ParkingLotCondvar::new()),
            cancel_streaming: Arc::new(AtomicBool::new(false)),
            clone_token: Arc::new(()),
        };

        // Start the idle watcher
        {
            let app_handle_cloned = app_handle.clone();
            let manager_cloned = manager.clone();
            let shutdown_signal = manager.shutdown_signal.clone();
            let handle = thread::spawn(move || {
                debug!("Idle watcher thread started");
                while !shutdown_signal.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(10)); // Check every 10 seconds

                    // Check shutdown signal again after sleep
                    if shutdown_signal.load(Ordering::Relaxed) {
                        break;
                    }

                    let settings = get_settings(&app_handle_cloned);
                    let timeout = settings.model_unload_timeout;

                    // Skip Immediately — that variant is handled by
                    // maybe_unload_immediately() after each transcription.
                    // Treating it as 0s here would unload the model mid-recording.
                    if timeout == ModelUnloadTimeout::Immediately {
                        continue;
                    }

                    // While recording or transcribing a file, keep the idle
                    // timer fresh so the model is never unloaded mid-session.
                    let is_recording = app_handle_cloned
                        .try_state::<Arc<AudioRecordingManager>>()
                        .is_some_and(|a| a.is_recording());
                    if is_recording || manager_cloned.job_active() {
                        manager_cloned.touch_activity();
                        continue;
                    }

                    // Proactive background watchdog: recover a wedged transcription
                    // slot even when no waiter is currently blocked on it.
                    manager_cloned.check_and_force_release_transcribing_slot();

                    if let Some(limit_seconds) = timeout.to_seconds() {
                        let last = manager_cloned.last_activity.load(Ordering::Relaxed);
                        let now_ms = TranscriptionManager::now_ms();
                        let idle_ms = now_ms.saturating_sub(last);
                        let limit_ms = limit_seconds * 1000;

                        if idle_ms > limit_ms {
                            // idle -> unload
                            if manager_cloned.is_model_loaded() {
                                let unload_start = std::time::Instant::now();
                                info!(
                                    "Model idle for {}s (limit: {}s), unloading",
                                    idle_ms / 1000,
                                    limit_seconds
                                );
                                match manager_cloned.unload_model() {
                                    Ok(()) => {
                                        let unload_duration = unload_start.elapsed();
                                        info!(
                                            "Model unloaded due to inactivity (took {}ms)",
                                            unload_duration.as_millis()
                                        );
                                    }
                                    Err(e) => {
                                        error!("Failed to unload idle model: {}", e);
                                    }
                                }
                            }
                        }
                    }
                }
                debug!("Idle watcher thread shutting down gracefully");
            });
            *manager.watcher_handle.lock().unwrap() = Some(handle);
        }

        Ok(manager)
    }

    pub fn is_model_loaded(&self) -> bool {
        // A transcribe-cpp model stays loaded (in its worker) while it is
        // busy, so a batch run or stream in progress never reads as
        // "unloaded". The sherpa slot counts too: its engine sits in-process
        // across sessions — finalize recycles it in place and returns it to
        // the slot warm (see `run_sherpa_stream_worker`). The tinyasr slot
        // counts the same way: the models sit in-process across sessions.
        self.engine.loaded().is_some() || self.sherpa_loaded() || self.tinyasr_loaded()
    }

    /// Whether the in-process sherpa engine slot holds a model.
    fn sherpa_loaded(&self) -> bool {
        self.sherpa_engine.lock().unwrap().is_some()
    }

    /// Whether the in-process tinyasr slot holds models (mirrors
    /// `sherpa_loaded`).
    fn tinyasr_loaded(&self) -> bool {
        self.tinyasr_engine.lock().unwrap().is_some()
    }

    /// Best-effort variant of [`is_model_loaded`] that never blocks. Used by
    /// the tray menu rebuild, which runs on the main thread and must not
    /// freeze the UI. `engine.loaded()` is a worker snapshot, so this is
    /// already non-blocking.
    pub fn try_is_model_loaded(&self) -> bool {
        self.is_model_loaded()
    }

    pub fn is_model_loading(&self) -> bool {
        *self.is_loading.lock().unwrap()
    }

    /// Set a pending model request. Called when a switch is requested while
    /// another load is in progress. The pending model will auto-load when the
    /// current load completes.
    pub fn set_pending_model(&self, model_id: &str) {
        let mut pending = self.pending_model_id.lock().unwrap();
        *pending = Some(model_id.to_string());
        info!("Pending model request queued: {}", model_id);
    }

    /// Take the pending model ID (returns None if no pending request).
    pub fn take_pending_model(&self) -> Option<String> {
        let mut pending = self.pending_model_id.lock().unwrap();
        pending.take()
    }

    /// Accelerator changes should not disturb the current transcription. Mark
    /// the cached engine stale; the next model-use path reloads it with the
    /// latest settings.
    pub fn reload_model_on_next_use(&self) {
        self.reload_model_on_next_use.store(true, Ordering::Release);
    }

    /// An explicit transcribe.cpp accelerator or GPU device change is the
    /// user's way of trying the GPU again: forget every GPU failure so far,
    /// so the next load may use (and list) the GPU.
    pub fn retry_transcribe_gpu(&self, reason: &str) {
        self.engine.retry_gpu(reason);
    }

    /// The engine gives up on a model by itself when its worker can't be
    /// restarted (e.g. the file is gone, or it crashes on CPU too). Keep the
    /// loaded model id and the UI in step, so the next use loads the model
    /// again and reports why it can't.
    fn forget_model_if_engine_dropped(&self, model_id: &str, error: &str) {
        if self.engine.loaded().is_some() {
            return;
        }
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            if current_model.as_deref() != Some(model_id) {
                return;
            }
            *current_model = None;
        }
        warn!(
            "Transcription model '{}' is no longer loaded: {}",
            model_id, error
        );
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "unloaded".to_string(),
                model_id: None,
                model_name: None,
                error: Some(error.to_string()),
            },
        );
    }

    /// Atomically check whether a model load is in progress and, if not, mark
    /// one as starting. Returns a [`LoadingGuard`] whose [`Drop`] impl will
    /// clear the flag and wake waiters. Returns `None` if a load is already in
    /// progress.
    pub fn try_start_loading(&self) -> Option<LoadingGuard> {
        let mut is_loading = self.is_loading.lock().unwrap();
        if *is_loading {
            return None;
        }
        *is_loading = true;
        Some(LoadingGuard {
            is_loading: self.is_loading.clone(),
            loading_condvar: self.loading_condvar.clone(),
            pending_model_id: self.pending_model_id.clone(),
            app_handle: self.app_handle.clone(),
        })
    }

    /// Unload the model. Returns once the transcribe-cpp worker has exited,
    /// which frees all of its memory (e.g. before its file is deleted).
    pub fn unload_model(&self) -> Result<()> {
        let unload_start = std::time::Instant::now();
        debug!("Starting to unload model");
        self.begin_unload().wait();
        debug!(
            "Model unloaded manually (took {}ms)",
            unload_start.elapsed().as_millis()
        );
        Ok(())
    }

    /// Unload the model without waiting for the transcribe-cpp worker to
    /// exit, so it never blocks the caller (e.g. the event loop) behind a
    /// transcription in progress. The model reads as unloaded at once.
    pub fn request_unload(&self) {
        drop(self.begin_unload());
    }

    /// Every state change of an unload, done now on the caller's thread: a
    /// dictation started right after sees no model and loads it again, and
    /// its load is queued behind this unload, so the unload can never affect
    /// it. Only the worker's exit is left to wait for.
    fn begin_unload(&self) -> Unloading {
        let unloading = self.engine.unload();
        // The sherpa slot unloads synchronously: dropping the engine frees
        // the in-process model. (Batch transcription never runs against a
        // sherpa model in M2, so no in-flight work can hold it here; a
        // streaming session holds the engine OUT of the slot and unload
        // during an active stream is the pre-existing cancel-path concern.)
        {
            let mut slot = self.sherpa_engine.lock().unwrap();
            *slot = None;
        }
        // The tinyasr slot unloads the same way: dropping the models frees
        // the pack. Same in-flight caveat as sherpa — a streaming session
        // holds the models out of the slot while running.
        {
            let mut slot = self.tinyasr_engine.lock().unwrap();
            *slot = None;
        }
        // Any explicit unload resets the engine-health failure counter so a
        // manual retry or model switch starts from a clean slate.
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }

        // Emit unloaded event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "unloaded".to_string(),
                model_id: None,
                model_name: None,
                error: None,
            },
        );
        unloading
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// Reset the idle timer to now.
    fn touch_activity(&self) {
        self.last_activity.store(Self::now_ms(), Ordering::Relaxed);
    }

    /// Request cancellation of any in-progress streaming transcription.
    /// Called when recording stops to prevent wasted work on partial audio.
    pub fn cancel_streaming(&self) {
        self.cancel_streaming.store(true, Ordering::Release);
        debug!("Streaming cancellation requested");
    }

    /// Clear the streaming cancellation flag.
    /// Should be called when starting a new recording session.
    pub fn clear_streaming_cancel(&self) {
        self.cancel_streaming.store(false, Ordering::Release);
    }

    /// Check if streaming cancellation has been requested.
    #[allow(dead_code)]
    pub fn is_streaming_cancelled(&self) -> bool {
        self.cancel_streaming.load(Ordering::Acquire)
    }

    /// Get a clone of the streaming cancel flag.
    pub fn streaming_cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_streaming)
    }

    /// Proactive background recovery for the `is_transcribing` slot. Called by
    /// the idle watcher every 10s when not recording. Uses a much longer
    /// threshold than the waiter-side watchdog so it never interrupts a
    /// legitimate long final transcription; it only catches slots left stuck
    /// during an idle gap. When force-releasing, also clears the cached model
    /// and resets engine-health counters so the next transcription reloads a
    /// fresh engine instead of re-entering the wedged one.
    pub fn check_and_force_release_transcribing_slot(&self) {
        let mut is_transcribing = self.is_transcribing.lock();
        if !*is_transcribing {
            return;
        }
        let held_for = {
            let guard = self.is_transcribing_since.lock();
            guard
                .as_ref()
                .copied()
                .map(|s| Instant::now().duration_since(s))
        };
        if held_for.map_or(false, |d| d >= TRANSCRIBING_SLOT_BG_FORCE_RELEASE_AFTER) {
            warn!(
                "[SLOT-WATCHDOG-BG] proactive force-release of is_transcribing held for {:?}; clearing cached model and failure counter",
                held_for
            );
            *is_transcribing = false;
            *self.is_transcribing_since.lock() = None;
            self.transcribing_condvar.notify_all();

            // A slot held this long means the engine call is wedged (e.g.
            // GPU context loss, never-returning callback). Clear the cached
            // model so the next transcription actually reloads a fresh engine
            // instead of reusing the wedged one.
            {
                let mut current_model = self
                    .current_model_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                *current_model = None;
            }
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "unloaded".to_string(),
                    model_id: None,
                    model_name: None,
                    error: Some(
                        "Transcription slot watchdog recovered from wedged engine".to_string(),
                    ),
                },
            );
        }
    }

    /// Unloads the model immediately if the setting is enabled and the model
    /// is loaded. Never waits for the worker to exit, so it is safe on any
    /// thread, including the event loop.
    pub fn maybe_unload_immediately(&self, context: &str) {
        // A background file job keeps the model for its remaining chunks; it
        // unloads the model itself when it ends.
        if self.job_active() {
            return;
        }
        let settings = get_settings(&self.app_handle);
        if settings.model_unload_timeout == ModelUnloadTimeout::Immediately
            && self.is_model_loaded()
        {
            info!("Immediately unloading model after {}", context);
            self.request_unload();
        }
    }

    pub fn load_model(&self, model_id: &str) -> Result<()> {
        self.load_model_with_device(model_id, None)
    }

    /// Like [`load_model`](Self::load_model), but lets a caller hard-select the
    /// compute device for this one load by its transcribe-cpp device
    /// registry index (the index shown by `--list-devices`). `None` keeps the
    /// persisted accelerator setting (which may be Auto). Only affects
    /// transcribe-cpp (whisper-family) models; the selection is not persisted.
    pub fn load_model_with_device(
        &self,
        model_id: &str,
        device_index: Option<usize>,
    ) -> Result<()> {
        let load_start = std::time::Instant::now();
        debug!("Starting to load model: {}", model_id);

        // Emit loading started event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_started".to_string(),
                model_id: Some(model_id.to_string()),
                model_name: None,
                error: None,
            },
        );
        debug!(
            "[LOAD-TRACE] loading_started event emitted for {}",
            model_id
        );

        let model_info = self
            .model_manager
            .get_model_info(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;
        debug!(
            "[LOAD-TRACE] got model_info for {} ({})",
            model_id, model_info.name
        );

        // Every failure after loading starts must emit a terminal event so the
        // frontend can never remain in its loading state.
        let emit_loading_failed = |error_msg: &str| {
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_info.name.clone()),
                    error: Some(error_msg.to_string()),
                },
            );
        };

        if !model_info.is_downloaded {
            let error_msg = "Model not downloaded";
            emit_loading_failed(error_msg);
            return Err(anyhow::anyhow!(error_msg));
        }

        // Tinyasr registry models load into their own in-process slot,
        // parallel to the sherpa one. Checked before the sherpa branch: the
        // id families (`dkaraush/tinyasr-*` vs bundle ids) are disjoint, so
        // order only matters for readability.
        if self.model_manager.is_tinyasr_model(model_id) {
            return self.load_tinyasr_model(model_id, &model_info.name);
        }

        // Sherpa bundle models load into the in-process engine (their own
        // slot) — never into the transcribe-cpp supervisor. Moonshine ids
        // never take this branch (`is_sherpa_model` is bundle-gated), so
        // every existing transcribe-cpp behavior is untouched.
        if self.model_manager.is_sherpa_model(model_id) {
            return self.load_sherpa_model(model_id, &model_info.name);
        }

        let model_path = self
            .model_manager
            .get_model_path(model_id)
            .inspect_err(|error| emit_loading_failed(&error.to_string()))?;
        debug!("[LOAD-TRACE] got model_path: {:?}", model_path);

        // Drop the current engine BEFORE building the new one so the previous
        // model is freed first — avoids holding two models at once (peak memory
        // on large GGUFs). Clear the id too: if the new load fails, status
        // should read "no loaded model", not the dropped engine.
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }
        debug!(
            "[LOAD-TRACE] old engine dropped, loading via supervisor for {}",
            model_id
        );

        // The backend is chosen at load time (transcribe-cpp has no
        // runtime global). With an explicit `device_index` (the
        // --device-index flag) hard-select that registered device;
        // otherwise re-read the persisted accelerator preference (so an
        // accelerator change marked for reload takes effect here). The
        // worker resolves the selector to a device handle, and rejects
        // an index that isn't a loadable device.
        let (backend, device) = match device_index {
            Some(index) => (Backend::Auto, DeviceSelector::Index(index)),
            None => {
                let settings = get_settings(&self.app_handle);
                let accelerator = settings.transcribe_accelerator;
                match resolve_gpu_device(accelerator, settings.transcribe_gpu_device.as_deref()) {
                    // Backend::Auto accepts an exact GPU device.
                    Some(key) => (Backend::Auto, DeviceSelector::Key(key)),
                    // Without a valid exact device, backend selection
                    // handles the retired generic GPU state and host
                    // CPU guard.
                    None => (select_transcribe_backend(accelerator), DeviceSelector::Auto),
                }
            }
        };
        let requested_device = format!("{:?}", device);
        debug!(
            "[LOAD-TRACE] backend resolved: {:?}, requested_device='{}'",
            backend, requested_device
        );
        // Log transcribe-cpp version for debugging load failures
        let tc_version = transcribe_cpp::version();
        info!(
            "Loading model '{}' via transcribe-cpp (runtime={}, backend={:?}, requested_device='{}')",
            model_id, tc_version, backend, requested_device
        );
        let info = self
            .engine
            .load(LoadSpec {
                path: model_path.clone(),
                backend,
                device,
            })
            .map_err(|e| {
                // The worker's error already says it failed to load.
                let error_msg = e.to_string();
                emit_loading_failed(&error_msg);
                anyhow::anyhow!(error_msg)
            })?;
        // Reconcile the registry's advertised capabilities with the
        // loaded model's real ones (GGUF metadata) so badges/gating
        // reflect runtime truth, not the pre-download probe. The
        // load-completed event below triggers the frontend refresh.
        let caps = &info.capabilities;
        self.model_manager.set_runtime_capabilities(
            model_id,
            caps.supports_streaming,
            caps.supports_translate,
            caps.supports_language_detect,
            caps.languages.clone(),
        );
        // The bound backend may differ from the request (e.g. CPU
        // fallback under Auto or after a GPU crash); log what loaded.
        info!(
            "Loaded transcribe-cpp model '{}' (requested {:?}, requested device {}, \
             bound backend '{}', bound device '{}' (uuid {}), supports_streaming={}, \
             supports_translate={}, supports_language_detect={})",
            model_id,
            backend,
            requested_device,
            info.backend,
            info.device,
            info.device_uuid.as_deref().unwrap_or("none"),
            caps.supports_streaming,
            caps.supports_translate,
            caps.supports_language_detect
        );
        info!(
            "Successfully loaded model '{}' via transcribe-cpp",
            model_id
        );

        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = Some(model_id.to_string());
        }

        // Reset idle timer so the watcher doesn't immediately unload a just-loaded model
        self.touch_activity();

        // Emit loading completed event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_completed".to_string(),
                model_id: Some(model_id.to_string()),
                model_name: Some(model_info.name.clone()),
                error: None,
            },
        );

        self.clear_model_selection_notices();

        let load_duration = load_start.elapsed();
        debug!(
            "Successfully loaded transcription model: {} (took {}ms)",
            model_id,
            load_duration.as_millis()
        );

        Ok(())
    }

    /// A successful main-model load ends the model-selection notices,
    /// whichever load path succeeded. Only these codes: the source's other
    /// notices aren't about the model.
    fn clear_model_selection_notices(&self) {
        let codes = [NoticeCode::ModelLoadFailed, NoticeCode::NoModelSelected];
        for source in [NoticeSource::Dictation, NoticeSource::Model] {
            for code in codes {
                notices::clear_matching(&self.app_handle, source, Some(code));
            }
        }
    }

    /// Load a sherpa bundle model into the in-process engine slot. Event
    /// contract mirrors the transcribe-cpp load: `loading_started` was
    /// already emitted by the shared prelude; this emits
    /// `loading_completed`/`loading_failed` around the actual load and never
    /// touches `self.engine` or `device_index` (the in-process engine runs
    /// CPU-only; there is no worker process to select a device for).
    fn load_sherpa_model(&self, model_id: &str, model_name: &str) -> Result<()> {
        #[cfg(not(target_os = "macos"))]
        {
            // Unreachable off-macOS (no bundle model is ever registered), but
            // fail cleanly rather than lying about success.
            let error_msg = "Streaming engine is only available on macOS";
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_name.to_string()),
                    error: Some(error_msg.to_string()),
                },
            );
            anyhow::bail!(error_msg);
        }

        #[cfg(target_os = "macos")]
        {
            let emit_loading_failed = |error_msg: &str| {
                let _ = self.app_handle.emit(
                    "model-state-changed",
                    ModelStateEvent {
                        event_type: "loading_failed".to_string(),
                        model_id: Some(model_id.to_string()),
                        model_name: Some(model_name.to_string()),
                        error: Some(error_msg.to_string()),
                    },
                );
            };
            let load_start = std::time::Instant::now();
            // Bundle models resolve to the bundle directory (see
            // `get_model_path`).
            let model_dir = self
                .model_manager
                .get_model_path(model_id)
                .map_err(|error| {
                    let error_msg = format!("Failed to resolve sherpa model: {}", error);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;

            // Drop the previous engine BEFORE building the new one so the
            // previous model is freed first, and clear the id: if the new
            // load fails, status should read "no loaded model".
            {
                *self.current_model_id.lock().unwrap() = None;
                *self.sherpa_engine.lock().unwrap() = None;
                // Cross-switch free: a tinyasr pack sitting in its parallel
                // slot must be freed too (the slots are mutually exclusive).
                *self.tinyasr_engine.lock().unwrap() = None;
            }
            let engine = crate::sherpa::engine::SherpaEngine::new(&model_dir).map_err(|error| {
                let error_msg = format!("Failed to load sherpa model {}: {}", model_id, error);
                emit_loading_failed(&error_msg);
                anyhow::anyhow!(error_msg)
            })?;
            {
                *self.sherpa_engine.lock().unwrap() = Some(engine);
                *self.current_model_id.lock().unwrap() = Some(model_id.to_string());
            }

            // Reset idle timer so the watcher doesn't immediately unload a
            // just-loaded model.
            self.touch_activity();

            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_completed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_name.to_string()),
                    error: None,
                },
            );
            info!(
                "Loaded sherpa streaming model '{}' (took {}ms)",
                model_id,
                load_start.elapsed().as_millis()
            );
            self.clear_model_selection_notices();
            Ok(())
        }
    }

    /// Load a tinyasr registry model into its in-process slot, mirroring
    /// `load_sherpa_model` (the tinyasr slot is sherpa's structural twin —
    /// see `tinyasr_engine`). Flat Url-source files resolve via
    /// `tinyasr_model_files`: the ASR `.tzf.gz` primary plus the VAD
    /// `.onnx.gz` bundle, in registry order.
    fn load_tinyasr_model(&self, model_id: &str, model_name: &str) -> Result<()> {
        #[cfg(not(target_os = "macos"))]
        {
            // Unreachable off-macOS (`is_tinyasr_model` never matches), but
            // fail cleanly rather than lying about success.
            let error_msg = "Tinyasr streaming engine is only available on macOS";
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_name.to_string()),
                    error: Some(error_msg.to_string()),
                },
            );
            anyhow::bail!(error_msg);
        }

        #[cfg(target_os = "macos")]
        {
            let emit_loading_failed = |error_msg: &str| {
                let _ = self.app_handle.emit(
                    "model-state-changed",
                    ModelStateEvent {
                        event_type: "loading_failed".to_string(),
                        model_id: Some(model_id.to_string()),
                        model_name: Some(model_name.to_string()),
                        error: Some(error_msg.to_string()),
                    },
                );
            };
            let load_start = std::time::Instant::now();

            let mut files = self
                .model_manager
                .tinyasr_model_files(model_id)
                .map_err(|error| {
                    let error_msg = format!("Failed to resolve tinyasr model: {}", error);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
            // The registry guarantees exactly two files per tinyasr pack:
            // the ASR primary (`.tzf.gz`) then the VAD bundle (`.onnx.gz`).
            if files.len() != 2 {
                let error_msg = format!(
                    "Tinyasr model {} must consist of an ASR pack and a VAD bundle, got {} files",
                    model_id,
                    files.len()
                );
                emit_loading_failed(&error_msg);
                anyhow::bail!(error_msg);
            }
            let vad_path = files.pop().expect("checked len == 2");
            let asr_path = files.pop().expect("checked len == 2");

            // Drop the previous pack BEFORE loading the new one so the old
            // model is freed first (peak memory), and clear BOTH slots —
            // switching from a sherpa model must free its engine too. Clear
            // the id: if the new load fails, status should read "no loaded
            // model".
            {
                *self.current_model_id.lock().unwrap() = None;
                *self.sherpa_engine.lock().unwrap() = None;
                *self.tinyasr_engine.lock().unwrap() = None;
            }
            let models = crate::tinyasr::engine::TinyasrModels::load(&asr_path, &vad_path)
                .map_err(|error| {
                    let error_msg = format!("Failed to load tinyasr model {}: {}", model_id, error);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
            {
                *self.tinyasr_engine.lock().unwrap() = Some(models);
                *self.current_model_id.lock().unwrap() = Some(model_id.to_string());
            }

            // Reset idle timer so the watcher doesn't immediately unload a
            // just-loaded model.
            self.touch_activity();

            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_completed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_name.to_string()),
                    error: None,
                },
            );
            info!(
                "Loaded tinyasr model '{}' (took {}ms)",
                model_id,
                load_start.elapsed().as_millis()
            );
            self.clear_model_selection_notices();
            Ok(())
        }
    }

    /// Starts loading the user's selected model in the background unless it's
    /// loaded or loading, and returns whether it did. Only a dictation sets
    /// `raise_notice`: file jobs and Settings report their own failures.
    pub fn initiate_model_load(&self, raise_notice: bool) -> bool {
        let settings = get_settings(&self.app_handle);
        self.initiate_model_load_inner(&settings.selected_model, raise_notice)
    }

    /// Kicks off loading of a specific model ID in a background thread.
    ///
    /// This is the model-agnostic core used by `initiate_model_load` (which
    /// loads the user's selected model) and by the live captions path, which
    /// may need a different model loaded in a second TranscriptionManager.
    /// The load runs in a detached thread so callers never block on the
    /// potentially multi-second model initialization.
    pub fn initiate_model_load_for(&self, model_id: &str) -> bool {
        self.initiate_model_load_inner(model_id, false)
    }

    fn initiate_model_load_inner(&self, model_id: &str, raise_notice: bool) -> bool {
        let mut is_loading = self.is_loading.lock().unwrap();
        if *is_loading {
            return false;
        }

        let reload_pending = self.reload_model_on_next_use.load(Ordering::Acquire);
        // If a specific model is already loaded and matches the request, skip.
        let already_loaded = !reload_pending
            && self.is_model_loaded()
            && self.get_current_model().as_deref() == Some(model_id);
        if already_loaded {
            return false;
        }

        *is_loading = true;
        let model_id = model_id.to_string();
        let self_clone = self.clone();
        thread::spawn(move || {
            // This guard guarantees that `is_loading` is cleared and waiters
            // are notified in every exit path, including panics inside the load
            // thread. It deliberately runs *after* any pending-model auto-load
            // recursion in LoadingGuard::drop so that nested failures still
            // release the slot.
            struct ResetLoadingGuard {
                is_loading: Arc<Mutex<bool>>,
                loading_condvar: Arc<Condvar>,
            }
            impl Drop for ResetLoadingGuard {
                fn drop(&mut self) {
                    let mut guard = match self.is_loading.lock() {
                        Ok(g) => g,
                        Err(e) => {
                            warn!("Recovered poisoned is_loading mutex during model-load thread exit — a panic occurred earlier this session");
                            e.into_inner()
                        }
                    };
                    *guard = false;
                    self.loading_condvar.notify_all();
                }
            }
            let _reset_guard = ResetLoadingGuard {
                is_loading: self_clone.is_loading.clone(),
                loading_condvar: self_clone.loading_condvar.clone(),
            };

            if reload_pending {
                self_clone
                    .reload_model_on_next_use
                    .store(false, Ordering::Release);
            }

            // A sherpa (bundle) model selected as the live-captions model may
            // not be on disk: every surface that offers a download button
            // filters those ids out, so selecting one used to end in the
            // "Model not downloaded" bail inside `load_model`. Fetch the
            // bundle here with the same path, progress events and cancel
            // token the Models tab uses, then load as usual. This is the
            // detached load thread, so the manager mutex is never held across
            // the network transfer; `is_loading` stays set while it runs,
            // making a re-selection a no-op instead of a second download.
            let model_info = self_clone.model_manager.get_model_info(&model_id);
            let needs_auto_download = match &model_info {
                Some(info) => ModelManager::needs_auto_download_before_load(info),
                None => false,
            };
            if needs_auto_download {
                info!(
                    "Streaming model '{}' not downloaded; auto-downloading before load",
                    model_id
                );
                if let Err(e) = tauri::async_runtime::block_on(
                    self_clone
                        .model_manager
                        .ensure_auto_download_before_load(&model_id),
                ) {
                    error!("Auto-download failed for model '{}': {}", model_id, e);
                    let _ = self_clone.app_handle.emit(
                        "model-state-changed",
                        ModelStateEvent {
                            event_type: "loading_failed".to_string(),
                            model_id: Some(model_id.clone()),
                            model_name: model_info.map(|info| info.name),
                            error: Some(e.to_string()),
                        },
                    );
                    return;
                }
                info!("Streaming model '{}' downloaded; continuing load", model_id);
            }

            let load_result = catch_unwind(AssertUnwindSafe(|| self_clone.load_model(&model_id)));
            match load_result {
                Ok(Ok(())) => {
                    info!("Model '{}' loaded successfully", model_id);
                }
                Ok(Err(e)) => {
                    error!("Failed to load model '{}': {}", model_id, e);
                    if raise_notice {
                        self_clone.raise_model_load_failed(&model_id, &e);
                    }
                }
                Err(_) => {
                    error!("[MODEL-LOAD] load thread panicked for model '{}'", model_id);
                }
            }
        });
        true
    }

    /// Ends when a model next loads.
    pub fn model_load_notice(
        &self,
        model_id: &str,
        error: &anyhow::Error,
        source: NoticeSource,
    ) -> Notice {
        let detail = match self.model_manager.get_model_info(model_id) {
            Some(model) => format!("{}: {error}", model.name),
            None => error.to_string(),
        };
        Notice::new(NoticeCode::ModelLoadFailed, source).with_detail(detail)
    }

    pub fn raise_model_load_failed(&self, model_id: &str, error: &anyhow::Error) {
        // Fork adaptation: the notice never replaces the overlay (see
        // notices.rs), so this is a plain raise for both sources.
        let notice = self.model_load_notice(model_id, error, NoticeSource::Dictation);
        notices::raise(&self.app_handle, notice);
    }

    /// The selection is empty (its files were gone at startup), so there is
    /// nothing to load. Ends when a model next loads.
    pub fn raise_no_model_selected(&self) {
        notices::raise(
            &self.app_handle,
            Notice::new(NoticeCode::NoModelSelected, NoticeSource::Dictation),
        );
    }

    pub fn get_current_model(&self) -> Option<String> {
        let current_model = self.current_model_id.lock().unwrap();
        current_model.clone()
    }

    /// Wait at most `timeout` for any in-progress model load to finish.
    /// Returns `true` once `is_loading` has cleared (load finished —
    /// successfully or not), `false` on timeout. Never holds the manager
    /// mutex, so Finalize/Cancel sent by the caller stay deliverable; their
    /// replies may wait up to `timeout` for this wait to end, which is why
    /// every caller must pass a small, bounded duration.
    fn wait_for_model_load(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut is_loading = self.is_loading.lock().unwrap();
        while *is_loading {
            if Instant::now() >= deadline {
                return false;
            }
            // Drop the lock while sleeping so the loader thread can
            // acquire it to set `is_loading = false`.
            let guard = self
                .loading_condvar
                .wait_timeout(is_loading, Duration::from_millis(100))
                .unwrap();
            is_loading = guard.0;
        }
        true
    }

    /// The compute backend the currently-loaded engine is bound to, for
    /// diagnostics (e.g. confirming a GPU load actually bound a GPU rather
    /// than falling back to CPU/auto). transcribe-cpp (whisper-family) reports
    /// its real backend string; `None` when no model is loaded.
    pub fn current_backend(&self) -> Option<String> {
        self.engine.loaded().map(|info| info.backend)
    }

    /// Whether a live streaming run is currently in flight.
    pub fn is_streaming(&self) -> bool {
        self.stream_active.load(Ordering::Acquire)
    }

    /// Whether a background file job is queued or running, which holds the
    /// model.
    pub fn job_active(&self) -> bool {
        self.job_active.load(Ordering::Acquire)
    }

    pub fn set_job_active(&self, active: bool) {
        self.job_active.store(active, Ordering::Release);
    }

    /// Refuses a model switch, unload or delete while a background file job
    /// holds the model.
    pub fn ensure_model_unlocked(&self) -> std::result::Result<(), String> {
        if self.job_active() {
            return Err("The model can't change while a file is transcribing".to_string());
        }
        Ok(())
    }

    /// Shared handle to the stream router, used by the audio recorder to feed
    /// real-time frames without going through Tauri state on every frame.
    pub fn stream_router(&self) -> Arc<StreamRouter> {
        Arc::clone(&self.router)
    }

    /// Stop the transcription in progress (a batch run or stream work) in the
    /// transcribe-cpp worker, and anything queued behind it, for an explicit
    /// user cancel. The worker doing it is stopped; the model stays loaded and
    /// the next use starts a fresh worker for it. Never blocks and never takes
    /// the manager lock, so it is safe from the cancel path.
    pub fn cancel_transcription(&self) {
        self.engine.cancel();
    }

    /// A lock-free handle to the engine supervisor, for cancel paths that must
    /// not wait on the manager mutex (see `utils::cancel_current_operation`).
    pub fn engine_supervisor(&self) -> EngineSupervisor {
        self.engine.clone()
    }

    /// Begin a live streaming transcription on the transcribe-cpp worker's
    /// stream. Audio frames pushed via [`StreamRouter::feed`] (captured
    /// directly by the audio recorder) cross the process boundary and are
    /// decoded incrementally; preview text is emitted to the overlay as
    /// [`StreamTextEvent`].
    ///
    /// Non-blocking: spawns a worker that waits for any in-progress model load,
    /// verifies the model supports streaming, then begins the stream. If the
    /// model can't stream, the worker idles until finalize/cancel and reports
    /// `None` so the caller falls back to batch transcription. Frames sent
    /// before the stream begins queue on the channel and are not lost.
    pub fn start_stream(&self) {
        if self.router.is_open() {
            warn!("start_stream called while a stream worker is already active");
            return;
        }
        if self.active_stream_worker.load(Ordering::Acquire) != 0 {
            // Router closed but the previous session's worker is still
            // exiting (finalizing/returning the engine). Wait (bounded) for
            // it to clear the flag instead of silently dropping this
            // session's captions — the START-KICK thread blocks on the
            // manager lock upstream, so a silent return here loses the whole
            // recording's live captions.
            let deadline = Instant::now() + CLOSING_STREAM_WORKER_WAIT;
            while self.active_stream_worker.load(Ordering::Acquire) != 0
                && Instant::now() < deadline
            {
                thread::sleep(Duration::from_millis(50));
            }
            if self.active_stream_worker.load(Ordering::Acquire) != 0 {
                warn!(
                    "start_stream: previous stream worker still active after {:?}; dropping this session's captions",
                    CLOSING_STREAM_WORKER_WAIT
                );
                return;
            }
        }
        let worker_id = self.next_stream_worker_id.fetch_add(1, Ordering::Relaxed);
        if self
            .active_stream_worker
            .compare_exchange(0, worker_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("start_stream lost a race with another stream worker");
            return;
        }
        let rx = self.router.open();
        self.stream_active.store(false, Ordering::Release);

        let manager = self.clone();
        thread::spawn(move || manager.run_stream_worker(rx, worker_id));
    }

    fn run_stream_worker(&self, rx: mpsc::Receiver<StreamCmd>, worker_id: u64) {
        let _worker = StreamWorkerGuard {
            worker_id,
            active_stream_worker: Arc::clone(&self.active_stream_worker),
            stream_active: Arc::clone(&self.stream_active),
        };

        // Wait for any in-progress model load to finish (start_stream races the
        // background load kicked off when recording starts). We cannot block
        // indefinitely on the condvar: if the user stops the recording
        // immediately after starting it, `finalize_stream()`/`cancel_stream()`
        // close the router and send a command, but this worker would still be
        // asleep on `is_loading` and unable to reply. That produces a 30-second
        // hang waiting for a finalize reply.
        //
        // Fix: wait with a short timeout and poll `rx.try_recv()` between
        // sleeps. If a `Finalize` or `Cancel` arrives before the model has
        // loaded, reply with `None` (no usable stream) and exit cleanly.
        // Feeds that arrive during the load are buffered (capped) and
        // replayed once the stream starts, so the first words are not lost
        // while the model cold-loads.
        let mut pending: VecDeque<Vec<f32>> = VecDeque::new();
        let mut dropped_while_loading: usize = 0;
        {
            let mut is_loading = self.is_loading.lock().unwrap();
            while *is_loading {
                // Drop the lock while sleeping so the loader thread can
                // acquire it to set `is_loading = false`.
                let guard = self
                    .loading_condvar
                    .wait_timeout(is_loading, Duration::from_millis(100))
                    .unwrap();
                is_loading = guard.0;

                // Check whether the caller already gave up on this stream.
                while let Ok(cmd) = rx.try_recv() {
                    match cmd {
                        StreamCmd::Feed(pcm) => {
                            // Buffer audio that arrived before the stream
                            // could begin; replay it once the model loads.
                            dropped_while_loading +=
                                ring_push(&mut pending, pcm, MAX_PENDING_STREAM_SAMPLES);
                        }
                        StreamCmd::Finalize(reply) => {
                            info!(
                                "Live preview: finalize received while model still loading; aborting stream"
                            );
                            let _ = reply.send(Ok(None));
                            self.router.clear();
                            return;
                        }
                        StreamCmd::Cancel => {
                            info!(
                                "Live preview: cancel received while model still loading; aborting stream"
                            );
                            self.router.clear();
                            return;
                        }
                    }
                }
            }
        }

        if dropped_while_loading > 0 {
            debug!(
                "Live preview: {} sample(s) buffered while the model loaded ({} oldest dropped over the {}-sample cap)",
                pending.iter().map(|c| c.len()).sum::<usize>(),
                dropped_while_loading,
                MAX_PENDING_STREAM_SAMPLES
            );
        }

        // Resolve which model serves this stream. After an idle-unload the
        // id is empty and no engine is loaded; instead of silently draining
        // to batch, reload the configured model (bounded wait) and retry
        // resolution once.
        let settings = get_settings(&self.app_handle);
        let mut resolution = resolve_stream_model_id(
            self.get_current_model().as_deref(),
            &settings.live_captions_model,
            self.is_model_loaded(),
        );
        if resolution == StreamModelResolution::RetryLoad {
            info!(
                "Live preview: model not loaded (current id {:?}, configured '{}'); reloading before streaming",
                self.get_current_model(),
                settings.live_captions_model
            );
            self.initiate_model_load_for(&settings.live_captions_model);
            let settled = self.wait_for_model_load(LIVE_STREAM_RELOAD_WAIT);
            resolution = resolve_stream_model_id(
                self.get_current_model().as_deref(),
                &settings.live_captions_model,
                self.is_model_loaded(),
            );
            match resolution {
                StreamModelResolution::Stream => {
                    info!(
                        "Live preview: model '{}' loaded after in-stream retry",
                        settings.live_captions_model
                    );
                }
                _ => {
                    let reason = if settled {
                        "load failed".to_string()
                    } else {
                        format!("load still in progress after {:?}", LIVE_STREAM_RELOAD_WAIT)
                    };
                    warn!(
                        "Live preview: live-captions model '{}' not loaded ({}); \
                         falling back to batch transcription for this session",
                        settings.live_captions_model, reason
                    );
                }
            }
        }
        if resolution != StreamModelResolution::Stream {
            self.router.clear();
            drain_until_finalize(rx);
            return;
        }

        let model_id = self.get_current_model().unwrap_or_default();

        // Tinyasr registry models stream through their own in-process
        // engine (models slot + worker-local `Session`), structurally
        // parallel to the sherpa branch below.
        if self.model_manager.is_tinyasr_model(&model_id) {
            return self.run_tinyasr_stream_worker(rx, &model_id, pending);
        }

        // Sherpa bundle models stream through the in-process engine instead
        // of the transcribe-cpp supervisor. Moonshine ids never take this
        // branch (`is_sherpa_model` is bundle-gated).
        if self.model_manager.is_sherpa_model(&model_id) {
            return self.run_sherpa_stream_worker(rx, &model_id, pending);
        }

        // Only a loaded transcribe-cpp model can stream. The loaded model (not
        // the ModelManager copy) is the source of truth for run-path
        // capabilities. (Resolution above guarantees a load happened; this
        // re-check covers a model that finished loading but isn't a
        // transcribe-cpp streamer.)
        let Some(info) = self.engine.loaded() else {
            warn!(
                "Live preview: model '{}' is not a loaded transcribe-cpp model; \
                 streaming is unavailable, using batch transcription",
                model_id
            );
            self.router.clear();
            drain_until_finalize(rx);
            return;
        };
        let caps = &info.capabilities;
        info!(
            "Live preview: model '{}' arch='{}' variant='{}' supports_streaming={} \
             supports_translate={} languages={:?}",
            model_id,
            info.arch,
            info.variant,
            caps.supports_streaming,
            caps.supports_translate,
            caps.languages,
        );
        if !caps.supports_streaming {
            self.router.clear();
            drain_until_finalize(rx);
            return;
        }
        let languages = caps.languages.clone();

        // Build run options mirroring the offline transcribe-cpp path: task +
        // language gated against what the model actually advertises.
        let settings = get_settings(&self.app_handle);
        let effective_language =
            effective_language_for_model(&settings, self.model_manager.as_ref(), &model_id);
        let run_plan = transcribe_cpp_run_plan(
            settings.translate_to_english,
            &effective_language,
            &languages,
            caps.supports_translate,
        );
        let output_language = resolve_output_language_evidence(
            &settings,
            run_plan.language.as_deref(),
            &languages,
            run_plan.target_language.as_deref() == Some("en"),
        );
        let vocabulary = vocabulary_for_model(info.supports_vocabulary, &settings.custom_words);
        let custom_words_prompted = !vocabulary.is_empty();
        let run_options = RunOptions {
            task: run_plan.task,
            language: run_plan.language,
            target_language: run_plan.target_language,
            vocabulary,
            ..Default::default()
        };

        // Feed results arrive on the engine's owner thread; this callback only
        // converts and emits preview text. It must not block or call back into
        // the supervisor.
        let perf = Arc::new(Mutex::new(StreamPerf::new()));
        let on_progress = {
            let perf = Arc::clone(&perf);
            let app_handle = self.app_handle.clone();
            let router = Arc::clone(&self.router);
            let preview_script = PreviewScript::new(settings.chinese_script, &output_language);
            move |progress: StreamProgress| {
                let mut perf = lock_perf(&perf);
                perf.record_compute(progress.elapsed);
                perf.record_update(&progress.update);
                if let Some(text) = progress.text {
                    // Suppress the emission once the stream router is closed
                    // (finalize/cancel already ran): a late result arriving
                    // after the session ended must not land in the next
                    // recording's captions. Compute/update bookkeeping stays
                    // unconditional.
                    if router.is_open() {
                        perf.record_emit();
                        let (committed, tentative) =
                            preview_script.convert(&text.committed, &text.tentative);
                        // Transcribe-cpp streams carry no word timings.
                        emit_stream_text(&app_handle, &committed, &tentative, None);
                    }
                }
                perf.maybe_log();
            }
        };

        // Run the stream in the engine's worker process. Feeds are queued
        // without waiting; a crashed or hung worker makes finalize report no
        // result, and the caller falls back to batch transcription.
        // StreamOptions::default() uses CommitPolicy::Auto and lets the family
        // pick its own streaming strategy (no family-specific ext).
        let stream =
            match self
                .engine
                .start_stream(run_options, StreamOptions::default(), on_progress)
            {
                Ok(stream) => stream,
                Err(e) => {
                    error!("Failed to begin stream: {}", e);
                    self.forget_model_if_engine_dropped(&model_id, &e.to_string());
                    drain_until_finalize(rx);
                    return;
                }
            };

        self.stream_active.store(true, Ordering::Release);
        self.touch_activity();
        info!(
            "Live streaming transcription started (model '{}', backend '{}')",
            model_id, info.backend
        );

        // Replay audio buffered during the model load, in order, before any
        // live frames are consumed so the committed prefix starts at the
        // first recorded word.
        for pcm in pending.drain(..) {
            self.touch_activity();
            lock_perf(&perf).record_feed(pcm.len());
            stream.feed(pcm);
        }

        while let Ok(cmd) = rx.recv() {
            match cmd {
                StreamCmd::Feed(pcm) => {
                    self.touch_activity();
                    lock_perf(&perf).record_feed(pcm.len());
                    stream.feed(pcm);
                }
                StreamCmd::Finalize(reply) => {
                    // In auto mode the model's own LID is the best remaining
                    // evidence; the snapshot is only materialized when it can
                    // change the outcome.
                    let want_language = matches!(output_language, OutputLanguageEvidence::Unknown);
                    let result = match stream.finalize(want_language) {
                        // After finalize the committed prefix holds the full
                        // text; display() = committed + tentative is the safe read.
                        Ok(Some(finalized)) => {
                            let mut perf = lock_perf(&perf);
                            perf.record_compute(finalized.elapsed);
                            perf.record_update(&finalized.update);
                            // D4 diagnosis: the engine's own three-way split
                            // (full vs committed vs tentative) at finalize —
                            // a phantom space here points at the StreamText
                            // full() concat. Grep tag: [D4-TRACE].
                            debug!(
                                "[D4-TRACE] transcribe-cpp finalize full={:?} committed={:?} tentative={:?}",
                                finalized.text.full,
                                finalized.text.committed,
                                finalized.text.tentative
                            );
                            let output_language = match &output_language {
                                OutputLanguageEvidence::Unknown => with_model_detected_language(
                                    OutputLanguageEvidence::Unknown,
                                    finalized.language,
                                ),
                                resolved => resolved.clone(),
                            };
                            perf.log_finalized(finalized.text.full.len());
                            Ok(Some(FinalizedStreamText {
                                text: finalized.text.full,
                                output_language,
                                supported_languages: languages.clone(),
                                custom_words_prompted,
                            }))
                        }
                        Ok(None) => {
                            error!(
                                "Live transcription could not be finalized; \
                                 falling back to batch transcription"
                            );
                            self.forget_model_if_engine_dropped(
                                &model_id,
                                "live transcription failed and the model could not be restarted",
                            );
                            Ok(None)
                        }
                        Err(e) => {
                            info!("Live transcription finalize stopped: {}", e);
                            Err(e)
                        }
                    };
                    let _ = reply.send(result);
                    return;
                }
                // Dropping the stream handle resets the worker's stream.
                StreamCmd::Cancel => return,
            }
        }
        // The channel closed without finalize/cancel; dropping the stream
        // handle resets the worker's stream. `_worker` drops after, clearing
        // this worker's flags.
    }

    /// Stream a sherpa bundle model through the in-process engine. Takes the
    /// engine out of the slot for the session so a concurrent unload can't
    /// drop it mid-stream. Finalize recycles the engine in place
    /// (`SherpaEngine::finalize`) and returns it to the slot so the next
    /// session reuses the warm model; cancel likewise returns it, but only
    /// after a discard-finalize that clears the session's text state.
    /// Emissions reuse the Moonshine preview pipeline (Chinese-script
    /// conversion + `emit_stream_text`), attaching word timings only when
    /// voice-insert tokens are inactive. Text is display-only — the final
    /// paste path is the caller's unchanged batch flow.
    #[cfg(target_os = "macos")]
    fn run_sherpa_stream_worker(
        &self,
        rx: mpsc::Receiver<StreamCmd>,
        model_id: &str,
        mut pending: VecDeque<Vec<f32>>,
    ) {
        // Blind take is safe: the slot+id pair is written together by
        // `load_sherpa_model` (slot first), and we only get here after
        // `resolve_stream_model_id` confirmed current == configured and
        // loaded — so the engine found (if any) belongs to `model_id`. An
        // empty slot means an unload/switch raced us: batch fallback below.
        let mut engine = match self.sherpa_engine.lock().unwrap().take() {
            Some(engine) => engine,
            None => {
                // Slot empty (unload raced the stream start): same fallback
                // semantics as a failed transcribe-cpp stream.
                info!(
                    "Live preview: sherpa engine slot empty for '{}'; using batch transcription",
                    model_id
                );
                self.router.clear();
                drain_until_finalize(rx);
                return;
            }
        };

        let languages = vec!["en".to_string()];
        let settings = get_settings(&self.app_handle);
        // A single-language model has a known output language without a
        // hint — the same evidence the Moonshine path derives for
        // monolingual models.
        let output_language = resolve_output_language_evidence(&settings, None, &languages, false);
        let preview_script = PreviewScript::new(settings.chinese_script, &output_language);

        self.stream_active.store(true, Ordering::Release);
        self.touch_activity();
        info!(
            "Live streaming transcription started (model '{}', in-process sherpa engine)",
            model_id
        );

        // Replay audio buffered while the model loaded, before any live
        // frames, so the committed prefix starts at the first recorded word.
        for pcm in pending.drain(..) {
            self.touch_activity();
            sherpa_feed_and_emit(
                &mut engine,
                &preview_script,
                &self.app_handle,
                &pcm,
                self.router.is_open(),
            );
        }

        while let Ok(cmd) = rx.recv() {
            match cmd {
                StreamCmd::Feed(pcm) => {
                    self.touch_activity();
                    sherpa_feed_and_emit(
                        &mut engine,
                        &preview_script,
                        &self.app_handle,
                        &pcm,
                        self.router.is_open(),
                    );
                }
                StreamCmd::Finalize(reply) => {
                    let snapshot = engine.finalize();
                    // `finalize` folds the open segment into `committed`;
                    // that prefix now holds the full text.
                    let text = snapshot.committed;
                    info!(
                        "Live sherpa stream finalized ({} chars); engine recycled in place, model stays warm",
                        text.chars().count()
                    );
                    let _ = reply.send(Ok(Some(FinalizedStreamText {
                        text,
                        output_language,
                        supported_languages: languages,
                        // M2 has no vocabulary hook in the sherpa engine;
                        // fuzzy correction stays active, as for
                        // non-vocabulary transcribe-cpp models.
                        custom_words_prompted: false,
                    })));
                    // `finalize` recycled the engine in place — return it to
                    // the slot so the next session skips the ~1 s reload
                    // (never resurrecting it over an unload/model switch
                    // that won the race).
                    self.reinsert_sherpa_engine(engine, model_id);
                    return;
                }
                // Cancel: the engine is still loaded — return it to the
                // slot so the next stream reuses it without a reload, but
                // never resurrect it over an unload/model switch that won
                // the race.
                StreamCmd::Cancel => {
                    // Snapshot discarded (cancel must not produce text):
                    // finalize recycles the engine in place so no text
                    // state (`protocol`, `fed_samples`, `last_emitted`,
                    // `scratch`) rides back into the slot.
                    let _ = engine.finalize();
                    self.reinsert_sherpa_engine(engine, model_id);
                    return;
                }
            }
        }
        // Channel closed without finalize/cancel: return the engine (same
        // guarded reinsert — an unload/switch that raced us wins).
        // Snapshot discarded (cancel must not produce text): finalize
        // recycles the engine in place so no text state (`protocol`,
        // `fed_samples`, `last_emitted`, `scratch`) rides back into the slot.
        let _ = engine.finalize();
        self.reinsert_sherpa_engine(engine, model_id);
    }

    /// Return a still-loaded sherpa engine to its slot after a stream ends
    /// without finalize (cancel / dropped channel — both discard the
    /// session's text state via a thrown-away finalize before reinserting),
    /// unless the slot state has moved on:
    /// - a model switch already loaded a different engine into the slot, or
    /// - an explicit unload (or a switch's "drop previous engine first"
    ///   step) emptied it deliberately.
    ///
    /// In either case the session's engine is stale — dropping it frees the
    /// model, matching Moonshine cancel semantics (plain cancel keeps the
    /// engine; explicit unload/switch wins).
    ///
    /// Lock order is current_model_id → sherpa_engine, taken sequentially
    /// (the id guard drops before the slot guard is acquired); these two
    /// locks are never nested anywhere else, so no cycle is possible.
    ///
    /// Safety invariant: `load_sherpa_model` writes the slot BEFORE
    /// `current_model_id`, and `resolve_stream_model_id` only reaches the
    /// Stream branch when `current == Some(configured)` and the model is
    /// loaded — so a session that resolved `model_id` can only find in the
    /// slot an engine built for exactly that model (the engine carries no
    /// model identity of its own; the id+slot pair written together is the
    /// identity). Reinserting only into an EMPTY slot while the id is
    /// unchanged can therefore never overwrite a just-inserted newer
    /// engine, and an unload/switch that lands after the insert clears or
    /// overwrites the slot unconditionally — stale resurrection is
    /// impossible without holding both locks.
    #[cfg(target_os = "macos")]
    fn reinsert_sherpa_engine(&self, engine: SherpaStreamEngine, model_id: &str) {
        let model_still_current =
            self.current_model_id.lock().unwrap().as_deref() == Some(model_id);
        if model_still_current {
            let mut slot = self.sherpa_engine.lock().unwrap();
            if slot.is_none() {
                *slot = Some(engine);
                return;
            }
            // Slot occupied by a newer engine (a switch landed first).
        }
        drop(engine);
    }

    /// Non-macOS fallback: no sherpa bundle model is ever registered
    /// off-macOS, so this branch is unreachable. Degrade exactly like a
    /// failed transcribe-cpp stream (drain to `Ok(None)` batch fallback).
    #[cfg(not(target_os = "macos"))]
    fn run_sherpa_stream_worker(
        &self,
        rx: mpsc::Receiver<StreamCmd>,
        model_id: &str,
        pending: VecDeque<Vec<f32>>,
    ) {
        let _ = model_id;
        drop(pending);
        self.router.clear();
        drain_until_finalize(rx);
    }

    /// Tinyasr stream worker: structural twin of [`run_sherpa_stream_worker`]
    /// over a worker-local [`tinyasr::Session`]. `tinyasr::Session<'m>`
    /// borrows the models, so the session is built here per stream over the
    /// slot-taken models and dropped on every exit; only the MODELS return
    /// to the slot. tinyasr has no in-place recycle (unlike the sherpa
    /// engine's `finalize` — it never resets its word timeline), so
    /// drop-and-recreate of session + tracker IS the recycle pattern, and
    /// it is cheap next to holding the decoded pack.
    #[cfg(target_os = "macos")]
    fn run_tinyasr_stream_worker(
        &self,
        rx: mpsc::Receiver<StreamCmd>,
        model_id: &str,
        mut pending: VecDeque<Vec<f32>>,
    ) {
        // Blind take is safe — same argument as `run_sherpa_stream_worker`:
        // the slot+id pair is written together by `load_tinyasr_model`, and
        // we only get here after resolution confirmed current == configured
        // and loaded. Empty slot (unload/switch raced us) = batch fallback.
        let models = match self.tinyasr_engine.lock().unwrap().take() {
            Some(models) => models,
            None => {
                info!(
                    "Live preview: tinyasr models slot empty for '{}'; using batch transcription",
                    model_id
                );
                self.router.clear();
                drain_until_finalize(rx);
                return;
            }
        };

        let languages = vec!["en".to_string()];
        let settings = get_settings(&self.app_handle);
        // A single-language model has a known output language without a
        // hint — the same evidence the Moonshine path derives for
        // monolingual models.
        let output_language = resolve_output_language_evidence(&settings, None, &languages, false);
        let preview_script = PreviewScript::new(settings.chinese_script, &output_language);

        self.stream_active.store(true, Ordering::Release);
        self.touch_activity();
        info!(
            "Live streaming transcription started (model '{}', in-process tinyasr engine)",
            model_id
        );

        // Worker-local session: fresh per stream, dropped on every exit
        // path. The clock feeds tinyasr's re-decode spacing (monotonic
        // seconds); Handy's `mono_ms` keeps tinyasr's pacing tied to the
        // same clock as Handy's trace markers.
        let mut session = tinyasr::Session::new(
            models.models(),
            &["en"],
            tinyasr::Options {
                clock: Some(Box::new(|| (crate::logging::mono_ms() as f64) / 1000.0)),
                ..Default::default()
            },
        );
        let mut tracker = crate::tinyasr::engine::TinyasrTracker::new();
        let mut prof = TinyasrProf::default();
        info!(
            "[TINYASR-PROF] session start (model '{}', chunk_ms={})",
            model_id,
            models.chunk_ms()
        );

        // Replay audio buffered while the model loaded, before any live
        // frames, so the committed prefix starts at the first recorded word.
        for pcm in pending.drain(..) {
            self.touch_activity();
            tinyasr_feed_and_emit(
                &mut session,
                &mut tracker,
                &preview_script,
                &self.app_handle,
                &pcm,
                self.router.is_open(),
                &mut prof,
            );
        }

        while let Ok(cmd) = rx.recv() {
            match cmd {
                StreamCmd::Feed(pcm) => {
                    self.touch_activity();
                    tinyasr_feed_and_emit(
                        &mut session,
                        &mut tracker,
                        &preview_script,
                        &self.app_handle,
                        &pcm,
                        self.router.is_open(),
                        &mut prof,
                    );
                }
                StreamCmd::Finalize(reply) => {
                    // `finish` re-decodes the open region with full context;
                    // its events fold the final text into the tracker.
                    let final_events = session.finish();
                    let _ = tracker.on_events(final_events.into_iter());
                    let text = tracker.committed_text().to_string();
                    info!(
                        "[TINYASR-PROF] finalize ({} chars): {}ms push over {:.2}s fed → rtf={:.3}",
                        text.chars().count(),
                        prof.push_ms,
                        prof.fed_s,
                        if prof.fed_s > 0.0 {
                            prof.push_ms as f64 / (prof.fed_s * 1000.0)
                        } else {
                            0.0
                        },
                    );
                    info!(
                        "Live tinyasr stream finalized ({} chars); models recycled to slot",
                        text.chars().count()
                    );
                    let _ = reply.send(Ok(Some(FinalizedStreamText {
                        text,
                        output_language,
                        supported_languages: languages,
                        // No vocabulary hook in the tinyasr engine; fuzzy
                        // correction stays active, as for non-vocabulary
                        // transcribe-cpp models.
                        custom_words_prompted: false,
                    })));
                    // Drop the session (ends the models borrow) and return
                    // the models to the slot so the next session skips the
                    // pack decode (never resurrecting them over an
                    // unload/model switch that won the race).
                    drop(session);
                    self.reinsert_tinyasr_models(models, model_id);
                    return;
                }
                // Cancel: the models are still loaded — return them to the
                // slot so the next stream reuses them without re-decoding
                // the pack, but never resurrect them over an unload/switch
                // that won the race. Dropping the session discards all text
                // state (cancel must not produce text).
                StreamCmd::Cancel => {
                    drop(session);
                    self.reinsert_tinyasr_models(models, model_id);
                    return;
                }
            }
        }
        // Channel closed without finalize/cancel: return the models (same
        // guarded reinsert — an unload/switch that raced us wins). Dropping
        // the session discards all text state.
        drop(session);
        self.reinsert_tinyasr_models(models, model_id);
    }

    /// Return still-loaded tinyasr models to their slot after a stream
    /// ends — twin of [`reinsert_sherpa_engine`] (same current-id guard +
    /// empty-slot guard; see its doc for the slot/id pairing safety
    /// invariant).
    #[cfg(target_os = "macos")]
    fn reinsert_tinyasr_models(&self, models: TinyasrStreamModels, model_id: &str) {
        let model_still_current =
            self.current_model_id.lock().unwrap().as_deref() == Some(model_id);
        if model_still_current {
            let mut slot = self.tinyasr_engine.lock().unwrap();
            if slot.is_none() {
                *slot = Some(models);
                return;
            }
            // Slot occupied by a newer pack (a switch landed first).
        }
        drop(models);
    }

    /// Non-macOS fallback: no tinyasr model is ever registered off-macOS,
    /// so this branch is unreachable. Degrade exactly like a failed
    /// transcribe-cpp stream (drain to `Ok(None)` batch fallback).
    #[cfg(not(target_os = "macos"))]
    fn run_tinyasr_stream_worker(
        &self,
        rx: mpsc::Receiver<StreamCmd>,
        model_id: &str,
        pending: VecDeque<Vec<f32>>,
    ) {
        let _ = model_id;
        drop(pending);
        self.router.clear();
        drain_until_finalize(rx);
    }

    /// Take the finalize handshake off the router: close the channel to new
    /// feeds, send `Finalize`, and return the reply receiver. `None` when no
    /// stream is active or the worker already exited (send fails).
    fn begin_finalize(&self) -> Option<mpsc::Receiver<StreamFinalizeReply>> {
        let tx = self.router.take()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx.send(StreamCmd::Finalize(reply_tx)).is_err() {
            return None;
        }
        Some(reply_rx)
    }

    /// Flush the active stream and return its final, post-filtered text.
    ///
    /// `Ok(None)` means no usable stream result exists and the caller should
    /// fall back to batch transcription. `Err` means the transcription was
    /// cancelled. There is no timeout here: waiting behind a model load is a
    /// queue position, not a failure, and the engine bounds the finalize
    /// itself by the audio it still has to decode (a hung worker is killed at
    /// that deadline and reported as no result).
    pub fn finalize_stream(&self) -> Result<Option<String>> {
        let Some(reply_rx) = self.begin_finalize() else {
            return Ok(None);
        };
        let finalized = match reply_rx.recv() {
            Ok(Ok(Some(finalized))) => finalized,
            Ok(Ok(None)) | Err(_) => return Ok(None),
            Ok(Err(e)) => return Err(e.into()),
        };

        let settings = get_settings(&self.app_handle);
        // Skip fuzzy correction if the model already got the custom words.
        let filtered = post_process_transcription_text(
            finalized.text,
            &settings,
            finalized.custom_words_prompted,
            &finalized.output_language,
            &finalized.supported_languages,
        );

        self.maybe_unload_immediately("streaming transcription");
        Ok(Some(filtered))
    }

    /// Fire-and-forget finalize for the recording stop flow: hand the flush
    /// to a detached waiter and return immediately, so the batch
    /// transcription (the paste path) is never queued behind the live
    /// stream's finalize. The live-captions text is display-only; the waiter
    /// runs the same post-process + unload tail as [`Self::finalize_stream`]
    /// on a manager CLONE — no outer manager mutex is held while waiting on
    /// the reply (re-blocking that lock would stall the next session's
    /// START-KICK). The wait is bounded by [`LIVE_STREAM_RELOAD_WAIT`]; on
    /// timeout the waiter gives up while the worker completes on its own.
    ///
    /// Accepted race (by design, documented): with
    /// `model_unload_timeout == Immediately`, the waiter's
    /// `maybe_unload_immediately` can land while a rapid stop→restart of
    /// the next session is already using the warm engine — the unload wins,
    /// that next session degrades gracefully to batch captions and pays a
    /// model reload on its following use. Trading one degraded rapid
    /// restart for never blocking the paste path is deliberate.
    pub fn detach_finalize_stream(&self) {
        let Some(reply_rx) = self.begin_finalize() else {
            return;
        };
        let manager = self.clone();
        thread::spawn(
            move || match reply_rx.recv_timeout(LIVE_STREAM_RELOAD_WAIT) {
                Ok(Ok(Some(finalized))) => {
                    let settings = get_settings(&manager.app_handle);
                    // Skip fuzzy correction if the model already got the words.
                    let filtered = post_process_transcription_text(
                        finalized.text,
                        &settings,
                        finalized.custom_words_prompted,
                        &finalized.output_language,
                        &finalized.supported_languages,
                    );
                    debug!(
                        "Live captions stream finalized in background ({} chars)",
                        filtered.chars().count()
                    );
                    manager.maybe_unload_immediately("streaming transcription");
                }
                Ok(Ok(None)) => {
                    debug!("No live captions stream result (background finalize)");
                }
                Ok(Err(e)) => {
                    warn!("Live captions stream background finalize failed: {}", e);
                }
                Err(_) => {
                    warn!(
                        "Live captions stream background finalize timed out after {:?} \
                     (the worker completes on its own)",
                        LIVE_STREAM_RELOAD_WAIT
                    );
                }
            },
        );
    }

    /// Abandon any active stream without producing text (e.g. on cancel).
    pub fn cancel_stream(&self) {
        if let Some(tx) = self.router.take() {
            let _ = tx.send(StreamCmd::Cancel);
        }
        self.stream_active.store(false, Ordering::Release);
    }

    /// Emit a working-phase event to the streaming overlay (spinner + label).
    pub fn emit_stream_working(&self, kind: StreamWorkKind) {
        let _ = StreamPhaseEvent {
            phase: StreamPhase::Working,
            kind: Some(kind),
        }
        .emit(&self.app_handle);
    }

    /// Acquire the `is_transcribing` slot, waiting up to `max_wait`. If the slot
    /// is currently held and the hold duration has exceeded
    /// `TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER`, the slot is force-released so
    /// the caller can proceed.
    ///
    /// `cancel_check` is called between waits; if it returns true, acquisition
    /// is aborted with `AppError::TranscriptionBusy`.
    fn try_acquire_transcribing_slot<F>(
        &self,
        max_wait: Duration,
        cancel_check: F,
    ) -> AppResult<TranscribingGuard>
    where
        F: Fn() -> bool,
    {
        let wait_start = Instant::now();
        let deadline = wait_start + max_wait;
        let mut force_released_once = false;

        let mut is_transcribing = self.is_transcribing.lock();
        while *is_transcribing {
            // Watchdog: if the current owner has held the slot for too long,
            // force-release it. This recovers from a wedged worker without
            // killing legitimate long transcriptions.
            let held_for = {
                let guard = self.is_transcribing_since.lock();
                guard
                    .as_ref()
                    .copied()
                    .map(|s| Instant::now().duration_since(s))
            };
            if held_for.map_or(false, |d| d >= TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER) {
                error!(
                    "[SLOT-WATCHDOG] force-releasing is_transcribing held for {:?}",
                    held_for
                );
                *is_transcribing = false;
                *self.is_transcribing_since.lock() = None;
                self.transcribing_condvar.notify_all();
            }

            if cancel_check() {
                debug!("[SLOT] aborting acquisition: cancellation requested while waiting");
                return Err(AppError::TranscriptionBusy);
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let held_for = {
                    let guard = self.is_transcribing_since.lock();
                    guard
                        .as_ref()
                        .copied()
                        .map(|s| Instant::now().duration_since(s))
                };
                if !force_released_once
                    && held_for.map_or(false, |d| {
                        d >= TRANSCRIBING_SLOT_FORCE_RELEASE_ON_OWN_TIMEOUT
                    })
                {
                    warn!(
                        "[SLOT-RECOVER] force-releasing is_transcribing held for {:?} after wait timeout",
                        held_for
                    );
                    *is_transcribing = false;
                    *self.is_transcribing_since.lock() = None;
                    self.transcribing_condvar.notify_all();
                    force_released_once = true;
                    continue;
                }
                warn!(
                    "[SLOT-BUSY] returning TranscriptionBusy; held_for={:?}",
                    held_for
                );
                return Err(AppError::TranscriptionBusy);
            }

            // Wait in small slices so we can re-check the watchdog and cancel
            // flag without blocking until the full remaining timeout.
            let slice = remaining.min(Duration::from_millis(100));
            let timed_out = self
                .transcribing_condvar
                .wait_for(&mut is_transcribing, slice)
                .timed_out();
            if timed_out && cancel_check() {
                return Err(AppError::TranscriptionBusy);
            }
        }

        // Own the slot.
        *is_transcribing = true;
        let acquired_at = Instant::now();
        *self.is_transcribing_since.lock() = Some(acquired_at);
        drop(is_transcribing);

        let guard = TranscribingGuard {
            flag: self.is_transcribing.clone(),
            timestamp: self.is_transcribing_since.clone(),
            condvar: self.transcribing_condvar.clone(),
            acquired_at,
        };

        debug!(
            "[SLOT] acquired is_transcribing after {:?}",
            acquired_at.duration_since(wait_start)
        );
        Ok(guard)
    }

    /// Run a full batch transcription.
    ///
    /// Streaming callers (live captions) should use [`transcribe`], which
    /// respects the streaming-cancellation flag and returns early when cancelled.
    ///
    /// Final-transcription callers (after the user stops recording) should use
    /// this variant. It ignores the cancellation flag while waiting for the
    /// `is_transcribing` slot so that a stop-induced cancellation does not abort
    /// the user's own transcription. The caller-supplied hook is invoked only
    /// after the slot has been acquired, which is the only safe moment to clear
    /// the streaming-cancellation flag. Clearing it earlier lets queued
    /// streaming callbacks race ahead and steal the slot, producing
    /// `AppError::TranscriptionBusy`.
    pub fn transcribe_with_hook<F>(
        &self,
        audio: Vec<f32>,
        clear_cancel_after_slot: F,
    ) -> AppResult<TranscriptionOutput>
    where
        F: FnOnce(),
    {
        #[cfg(debug_assertions)]
        if std::env::var("HANDY_FORCE_TRANSCRIPTION_FAILURE").is_ok() {
            return Err(AppError::Transcription {
                message: "Simulated transcription failure (HANDY_FORCE_TRANSCRIPTION_FAILURE)"
                    .to_string(),
                source: anyhow::anyhow!("Simulated failure for testing"),
            });
        }

        let guard = match self.try_acquire_transcribing_slot(
            TRANSCRIBING_SLOT_WAIT_TIMEOUT,
            || false, // final transcription ignores the streaming cancel flag
        ) {
            Ok(guard) => guard,
            Err(AppError::TranscriptionBusy) => {
                // The slot is wedged by a prior streaming/batch transcription
                // that never released it. Force-recover the slot, clear the
                // cached engine state, and retry once so the user's final
                // transcription can proceed instead of failing immediately.
                warn!(
                    "[SLOT-RECOVER] final transcription busy; force-releasing wedged slot and retrying once"
                );
                self.check_and_force_release_transcribing_slot();
                self.try_acquire_transcribing_slot(Duration::from_secs(5), || false)
                    .map_err(|_| AppError::TranscriptionBusy)?
            }
            Err(e) => return Err(e),
        };

        // NOW it is safe to clear the streaming cancel flag: we own the
        // `is_transcribing` slot, so any queued streaming callback that checks
        // the flag and the slot will see the slot is taken and abort instead of
        // racing into the engine.
        clear_cancel_after_slot();

        self.transcribe_internal(audio, guard)
    }

    /// Convenience wrapper for streaming callers that respect the cancellation
    /// flag. Returns `TranscriptionBusy` while the flag is set so the audio
    /// streaming path can skip work when recording has stopped.
    pub fn transcribe(&self, audio: Vec<f32>) -> AppResult<TranscriptionOutput> {
        #[cfg(debug_assertions)]
        if std::env::var("HANDY_FORCE_TRANSCRIPTION_FAILURE").is_ok() {
            return Err(AppError::Transcription {
                message: "Simulated transcription failure (HANDY_FORCE_TRANSCRIPTION_FAILURE)"
                    .to_string(),
                source: anyhow::anyhow!("Simulated failure for testing"),
            });
        }

        let guard = self.try_acquire_transcribing_slot(TRANSCRIBING_SLOT_WAIT_TIMEOUT, || {
            self.is_streaming_cancelled()
        })?;

        // Cancelled after acquiring the slot: bail out without touching the engine.
        if self.is_streaming_cancelled() {
            debug!("Transcribe aborted: streaming cancellation requested after acquiring transcribing slot");
            return Err(AppError::TranscriptionBusy);
        }

        self.transcribe_internal(audio, guard)
    }

    /// Shared body of `transcribe` / `transcribe_with_hook`.
    /// Kept as a private helper so the public API stays simple while the hook
    /// variant can inject work immediately after acquiring the slot.
    fn transcribe_internal(
        &self,
        audio: Vec<f32>,
        _guard: TranscribingGuard,
    ) -> AppResult<TranscriptionOutput> {
        // A cancel from here on — during the model-load wait, between the
        // chunks of a long recording, or inside any run — stops every run of
        // this transcription.
        let mark = self.engine.cancel_mark();

        // Update last activity timestamp
        self.touch_activity();

        let st = std::time::Instant::now();
        let audio_len = audio.len();

        debug!("Audio vector length: {}", audio_len);

        if audio.is_empty() {
            debug!("Empty audio vector");
            self.maybe_unload_immediately("empty audio");
            return Ok(TranscriptionOutput {
                text: String::new(),
                model_id: self.get_current_model().unwrap_or_default(),
                chunk_timeline: None,
            });
        }

        // Check if model is loaded, if not try to load it
        {
            // If the model is loading, wait bounded for it to complete. The
            // watchdog below prevents a wedged loader thread from blocking the
            // final-transcription path forever. On timeout we defensively clear
            // the flag and fail fast.
            let mut is_loading = match self.is_loading.lock() {
                Ok(g) => g,
                Err(e) => {
                    warn!("Recovered poisoned is_loading mutex in transcribe_internal — a panic occurred earlier this session");
                    e.into_inner()
                }
            };
            let wait_start = Instant::now();
            while *is_loading {
                if wait_start.elapsed() >= MODEL_LOAD_WAIT_TIMEOUT {
                    error!("[IS_LOADING-WATCHDOG] timed out waiting for model load");
                    *is_loading = false;
                    self.loading_condvar.notify_all();
                    // Clear any pending model request so a stale LoadingGuard::drop
                    // does not spawn another load after this watchdog fires.
                    self.take_pending_model();
                    return Err(AppError::ModelNotLoaded);
                }

                let guard = self
                    .loading_condvar
                    .wait_timeout(is_loading, Duration::from_millis(100))
                    .unwrap();
                is_loading = guard.0;
            }

            if !self.is_model_loaded() {
                return Err(AppError::ModelNotLoaded);
            }
        }

        // Get current settings for configuration
        let settings = get_settings(&self.app_handle);

        // Validate selected language against the model's supported languages.
        // If the language isn't supported, fall back to "auto" to prevent errors.
        // Validate against the model that's actually loaded (which can differ
        // from settings.selected_model when a caller loaded a specific model —
        // e.g. an experiment command's --model), not the persisted selection.
        let active_model = self
            .get_current_model()
            .unwrap_or_else(|| settings.selected_model.clone());

        // Sherpa bundle models (Kroko) are live-captions-only: they load
        // into the in-process streaming engine and have no batch
        // transcription path. The main-model surfaces hide them (store
        // filter + this guard), so reaching here means a stale selection or
        // a tray pick — fail with a clear message instead of the misleading
        // ModelNotLoaded that `engine.loaded()` would produce below.
        if self.model_manager.is_sherpa_model(&active_model) {
            return Err(AppError::Transcription {
                message: format!(
                    "'{}' is a live-captions-only model and cannot be used \
                     as the main transcription model",
                    active_model
                ),
                source: anyhow::anyhow!("sherpa streaming models have no batch transcription path"),
            });
        }

        // Resolve the persisted language *intent* into the language this model
        // will actually use. The coercion is capability-aware (a must-pick model
        // never receives "auto") and computed fresh here — it is never written
        // back to settings, so the intent survives switching models and back.
        let validated_language =
            effective_language_for_model(&settings, self.model_manager.as_ref(), &active_model);
        if validated_language != settings.selected_language {
            debug!(
                "Language intent '{}' resolved to '{}' for model '{}'",
                settings.selected_language, validated_language, active_model
            );
        }

        // Perform transcription with the appropriate engine.
        debug!(
            "[ENGINE] starting transcription for model '{}' on {:.2}s of audio",
            active_model,
            audio_len as f64 / 16_000.0
        );
        // The transcribe-cpp model runs in the supervisor's worker process,
        // which recovers from its own crashes and hangs.
        let info = self.engine.loaded().ok_or(AppError::ModelNotLoaded)?;
        let run = self.transcribe_cpp(
            mark,
            info,
            audio,
            &settings,
            &validated_language,
            &active_model,
        )?;

        let output_language = with_model_detected_language(
            resolve_output_language_evidence(
                &settings,
                run.applied_language_hint.as_deref(),
                &run.languages,
                run.output_was_translated,
            ),
            run.model_detected_language,
        );
        debug!("Output language evidence: {:?}", output_language);

        // Skip fuzzy correction if the model already got the custom words.
        let filtered_result = post_process_transcription_text(
            run.text,
            &settings,
            run.custom_words_prompted,
            &output_language,
            &run.languages,
        );

        if filtered_result.is_empty() {
            info!("Transcription result is empty");
        } else {
            // Redacted: transcription content must not leak into logs.
            info!(
                "Transcription result: {}",
                crate::utils::redact_text(&filtered_result)
            );
        }

        let et = std::time::Instant::now();
        let translation_note = if settings.translate_to_english {
            " (translated)"
        } else {
            ""
        };
        // Real-time factor. Input PCM is 16 kHz mono, so audio length in seconds
        // is samples / 16000. `speedup` is audio_secs / elapsed_secs — e.g. 4.00x
        // means transcribed 4x faster than real time
        let elapsed_secs = (et - st).as_secs_f64();
        let audio_secs = audio_len as f64 / 16_000.0;
        let speedup = real_time_factor(audio_secs, elapsed_secs);
        info!(
            "[ENGINE] transcription completed for model '{}' in {:.2}s for {:.2}s of audio ({:.2}x real-time){}",
            active_model, elapsed_secs, audio_secs, speedup, translation_note
        );

        self.maybe_unload_immediately("transcription");

        Ok(TranscriptionOutput {
            text: filtered_result,
            model_id: active_model,
            chunk_timeline: run.chunk_timeline,
        })
    }

    /// transcribe-cpp: the model runs in the engine's worker process, which
    /// recovers from crashes and hangs itself. Long audio is decoded in
    /// chunks cut at pauses, unless the model handles it in one run.
    fn transcribe_cpp(
        &self,
        mark: CancelMark,
        info: LoadedInfo,
        audio: Vec<f32>,
        settings: &AppSettings,
        validated_language: &str,
        active_model: &str,
    ) -> AppResult<RunOutcome> {
        let model_supports_translate = info.capabilities.supports_translate;
        let languages = info.capabilities.languages.clone();

        let vocabulary = vocabulary_for_model(info.supports_vocabulary, &settings.custom_words);
        let custom_words_prompted = !vocabulary.is_empty();

        debug!(
            "transcribe-cpp model '{}' on '{}': initial_prompt={}, vocabulary={}, translate={}, languages={:?}",
            active_model,
            info.backend,
            info.supports_initial_prompt,
            info.supports_vocabulary,
            model_supports_translate,
            languages
        );

        let run_plan = transcribe_cpp_run_plan(
            settings.translate_to_english,
            validated_language,
            &languages,
            model_supports_translate,
        );
        let output_was_translated = run_plan.target_language.as_deref() == Some("en");
        let applied_language_hint = run_plan.language.clone();

        let run_options = RunOptions {
            task: run_plan.task,
            language: run_plan.language,
            target_language: run_plan.target_language,
            vocabulary,
            ..Default::default()
        };

        debug!(
            "transcribe-cpp run: task={:?}, language={:?}, vocabulary_terms={}",
            run_options.task,
            run_options.language,
            run_options.vocabulary.len()
        );

        // `mark` covers every chunk, so a cancel between two stops the rest.
        // A failed chunk fails the whole transcription.
        let transcripts = match batch_decode(ModelTraits::of(&info), settings.long_form_chunking) {
            BatchDecode::Chunked => ChunkedDecode::decode_clip(
                self,
                mark,
                run_options,
                audio,
                active_model,
                settings.vad_backend,
            )
            .map_err(engine_cancel_error)?,
            BatchDecode::Whole => {
                // Whole-run's voice-insert timeline comes from the final
                // model's own word/segment timestamps (transcript_spans in
                // join_chunks_with_spans' single-transcript fast path). The
                // zero range is discarded there; the pair only satisfies the
                // shared signature.
                let transcript = self
                    .run_batch(mark, audio, &run_options, active_model)
                    .map_err(engine_cancel_error)?;
                vec![(transcript, (0, 0))]
            }
        };
        let (text, model_detected_language, chunk_spans) = join_chunks_with_spans(transcripts);

        Ok(RunOutcome {
            text,
            languages,
            applied_language_hint,
            output_was_translated,
            // Whisper's audio-based LID (auto mode only; `None` when a
            // language hint was passed).
            model_detected_language,
            custom_words_prompted,
            chunk_timeline: chunk_spans.map(|spans| ChunkTimeline { spans }),
        })
    }

    /// One batch run of a transcription that began at `mark`, so a cancel
    /// since then stops it. Keeps the idle watcher from unloading the model
    /// between the runs of a chunked transcription. Also one chunk of a
    /// background job (`transcription_jobs` holds the manager lock only for
    /// this call, so dictation can slip in between chunks).
    pub(crate) fn run_batch(
        &self,
        mark: CancelMark,
        pcm: Vec<f32>,
        run_options: &RunOptions,
        active_model: &str,
    ) -> Result<Transcript, EngineError> {
        self.touch_activity();
        self.engine
            .transcribe_since(mark, pcm, run_options.clone())
            .inspect_err(|e| {
                if !matches!(e, EngineError::Cancelled) {
                    self.forget_model_if_engine_dropped(active_model, &e.to_string());
                }
            })
            // A model that takes the custom words as a prompt can answer a
            // recording with no speech in it by repeating the list (#2498).
            // Checked per run, so a silent chunk of a long recording is
            // covered too. Clearing only the text keeps
            // `custom_words_prompted` (computed from the vocabulary being
            // non-empty) untouched, so the empty result still skips fuzzy
            // correction instead of re-triggering custom-word prompting
            // (upstream 1e10e719).
            .map(|mut transcript| {
                if echoes_vocabulary(&transcript.text, &run_options.vocabulary) {
                    info!("The model returned the custom words, not speech; dropping them");
                    transcript.text.clear();
                }
                transcript
            })
    }

    /// Read everything a background chunked transcription runs with, waiting
    /// out any model load first. One call per job, before its first chunk:
    /// the model can't change until the job ends (`job_active` holds it).
    ///
    /// Fork adaptation of upstream's `TranscriptionManager::batch_context` +
    /// `transcribe_in_chunks` (managers/transcription/job.rs): the fork's
    /// `TranscriptionManager` sits behind a `parking_lot::Mutex` that the
    /// dictation path only acquires with a bounded wait, so the chunk loop
    /// lives in `transcription_jobs` and takes this lock per chunk instead
    /// of holding it across a whole file. Follows the fork's
    /// `transcribe_internal` shape (bounded load wait, AppError, sherpa
    /// guard).
    pub fn prepare_background_transcription(&self) -> AppResult<BackgroundSetup> {
        self.touch_activity();

        // Wait out any model load, bounded like the final-transcription path:
        // the watchdog prevents a wedged loader thread from blocking a job
        // forever.
        {
            let mut is_loading = match self.is_loading.lock() {
                Ok(g) => g,
                Err(e) => {
                    warn!("Recovered poisoned is_loading mutex in prepare_background_transcription — a panic occurred earlier this session");
                    e.into_inner()
                }
            };
            let wait_start = Instant::now();
            while *is_loading {
                if wait_start.elapsed() >= MODEL_LOAD_WAIT_TIMEOUT {
                    error!("[IS_LOADING-WATCHDOG] timed out waiting for model load");
                    *is_loading = false;
                    self.loading_condvar.notify_all();
                    self.take_pending_model();
                    return Err(AppError::ModelNotLoaded);
                }
                let guard = self
                    .loading_condvar
                    .wait_timeout(is_loading, Duration::from_millis(100))
                    .unwrap();
                is_loading = guard.0;
            }
        }
        let Some(info) = self.engine.loaded() else {
            return Err(AppError::ModelNotLoaded);
        };

        let settings = get_settings(&self.app_handle);
        let active_model = self
            .get_current_model()
            .unwrap_or_else(|| settings.selected_model.clone());

        // Sherpa bundle models (Kroko) are live-captions-only: they load
        // into the in-process streaming engine and have no batch
        // transcription path (same guard as `transcribe_internal`).
        if self.model_manager.is_sherpa_model(&active_model) {
            return Err(AppError::Transcription {
                message: format!(
                    "'{}' is a live-captions-only model and cannot be used \
                     as the main transcription model",
                    active_model
                ),
                source: anyhow::anyhow!("sherpa streaming models have no batch transcription path"),
            });
        }

        let validated_language =
            effective_language_for_model(&settings, self.model_manager.as_ref(), &active_model);

        // Read once, before the first chunk.
        let model_supports_translate = info.capabilities.supports_translate;
        let languages = info.capabilities.languages.clone();
        let vocabulary = vocabulary_for_model(info.supports_vocabulary, &settings.custom_words);
        let custom_words_prompted = !vocabulary.is_empty();
        let run_plan = transcribe_cpp_run_plan(
            settings.translate_to_english,
            &validated_language,
            &languages,
            model_supports_translate,
        );
        let output_was_translated = run_plan.target_language.as_deref() == Some("en");
        let applied_language_hint = run_plan.language.clone();
        let run_options = RunOptions {
            task: run_plan.task,
            language: run_plan.language,
            target_language: run_plan.target_language,
            vocabulary,
            ..Default::default()
        };

        Ok(BackgroundSetup {
            settings,
            active_model,
            languages,
            applied_language_hint,
            output_was_translated,
            custom_words_prompted,
            run_options,
        })
    }

    /// Post-process the transcripts of a background chunked transcription:
    /// one paragraph per chunk, each with the fork's full text pipeline and
    /// per-chunk language evidence, joined the way the final paste joins
    /// them.
    pub(crate) fn finish_background_transcription(
        setup: &BackgroundSetup,
        transcripts: Vec<Transcript>,
    ) -> String {
        transcripts
            .into_iter()
            .map(|t| {
                let output_language = with_model_detected_language(
                    resolve_output_language_evidence(
                        &setup.settings,
                        setup.applied_language_hint.as_deref(),
                        &setup.languages,
                        setup.output_was_translated,
                    ),
                    t.language,
                );
                post_process_transcription_text(
                    t.text,
                    &setup.settings,
                    setup.custom_words_prompted,
                    &output_language,
                    &setup.languages,
                )
            })
            .filter(|p| !p.trim().is_empty())
            .collect::<Vec<String>>()
            .join("\n\n")
    }

    /// Run a full transcription synchronously and return only the text.
    /// Used by experiment commands to generate variants for the same audio.
    pub fn transcribe_for_benchmark(&self, audio: Vec<f32>) -> Result<String> {
        match self.transcribe(audio) {
            Ok(output) => Ok(output.text),
            Err(e) => Err(anyhow::anyhow!("Benchmark transcription failed: {e}")),
        }
    }
}

/// Cuts audio at pauses as it arrives and decodes each chunk once its cut is
/// certain, so a recording has only its last chunk left when it stops.
/// Fork re-skin of upstream's `transcription/chunked.rs`: it decodes through
/// the fork's `run_batch` (run-plan + translation-task semantics per chunk),
/// and a cancel maps to both the fork's `StreamingCancelFlag` (checked
/// between chunks) and the supervisor's `CancelMark` (checked inside each
/// run by the engine).
struct ChunkedDecode<'a> {
    tm: &'a TranscriptionManager,
    /// Every chunk's run stops with one cancel.
    mark: CancelMark,
    run_options: RunOptions,
    model_id: String,
    chunker: Chunker,
    transcripts: Vec<Transcript>,
    /// One sample range per transcript, in push order: where the chunk's
    /// audio sits on the padded clip. Feeds the voice-insert chunk
    /// timeline.
    chunk_ranges: Vec<(usize, usize)>,
    /// Samples of the padded clip already accounted into ranges.
    running_offset: usize,
    /// The first run that failed or was cancelled; nothing more is decoded
    /// after it.
    failure: Option<EngineError>,
}

impl<'a> ChunkedDecode<'a> {
    fn new(
        tm: &'a TranscriptionManager,
        mark: CancelMark,
        run_options: RunOptions,
        model_id: &str,
        backend: VadBackend,
    ) -> Self {
        // The VAD is only loaded if the audio turns out long enough to cut.
        let app_handle = tm.app_handle.clone();
        Self {
            tm,
            mark,
            run_options,
            model_id: model_id.to_string(),
            chunker: Chunker::new(Box::new(move || create_detector(backend, &app_handle))),
            transcripts: Vec::new(),
            chunk_ranges: Vec::new(),
            running_offset: 0,
            failure: None,
        }
    }

    /// A whole clip's chunks, decoded in order, each with its sample range
    /// on the padded clip.
    fn decode_clip(
        tm: &'a TranscriptionManager,
        mark: CancelMark,
        run_options: RunOptions,
        audio: Vec<f32>,
        model_id: &str,
        backend: VadBackend,
    ) -> Result<Vec<(Transcript, (usize, usize))>, EngineError> {
        let mut decode = Self::new(tm, mark, run_options, model_id, backend);
        decode.push(audio);
        decode.finish()
    }

    /// Samples pushed so far.
    fn samples(&self) -> usize {
        self.chunker.samples()
    }

    /// Chunks decoded so far.
    #[allow(dead_code)] // progress accessor; reserved for the live decode path the plan may wire
    fn decoded(&self) -> usize {
        self.transcripts.len()
    }

    /// Whether a failure already ended the decode; [`finish`](Self::finish)
    /// reports it.
    #[allow(dead_code)] // progress accessor; reserved for the live decode path the plan may wire
    fn failed(&self) -> bool {
        self.failure.is_some()
    }

    /// Adds audio, decoding each chunk it makes certain.
    fn push(&mut self, pcm: Vec<f32>) {
        if self.failure.is_some() {
            return;
        }
        let chunks = self.chunker.push(pcm);
        self.decode(chunks);
    }

    /// Decodes what is left. Every chunk's transcript in order, or the run
    /// that failed or was cancelled.
    fn finish(mut self) -> Result<Vec<(Transcript, (usize, usize))>, EngineError> {
        if self.failure.is_none() {
            let chunks = self.chunker.finish();
            self.decode(chunks);
        }
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        debug_assert_eq!(
            self.transcripts.len(),
            self.chunk_ranges.len(),
            "one sample range per transcript"
        );
        if self.transcripts.len() > 1 {
            info!(
                "Decoded {:.1}s of audio in {} chunks",
                self.samples() as f64 / 16_000.0,
                self.transcripts.len()
            );
        }
        // The final range was flushed by `decode` alongside its transcript;
        // the zip here pairs them up in push order.
        Ok(self
            .transcripts
            .into_iter()
            .zip(self.chunk_ranges)
            .collect())
    }

    fn decode(&mut self, chunks: Vec<Vec<f32>>) {
        for chunk in chunks {
            if self.failure.is_some() {
                return;
            }
            // The fork's streaming-cancel flag: an explicit user cancel sets
            // it and cancels the engine; between chunks it stops the rest
            // before another run is queued.
            if self.tm.is_streaming_cancelled() {
                self.failure = Some(EngineError::Cancelled);
                return;
            }
            let audio_secs = chunk.len() as f64 / 16_000.0;
            let started = Instant::now();
            // The range advances with the chunk regardless of the run's
            // outcome, but is only pushed alongside a successful transcript
            // so the pairing stays one-to-one.
            let range = (self.running_offset, self.running_offset + chunk.len());
            self.running_offset = range.1;
            match self
                .tm
                .run_batch(self.mark, chunk, &self.run_options, &self.model_id)
            {
                Ok(transcript) => {
                    self.chunk_ranges.push(range);
                    self.transcripts.push(transcript);
                    // Real-time factor: audio seconds decoded per second of
                    // wall clock. Floored so a near-instant decode reports a
                    // large factor instead of infinity.
                    let elapsed_secs = started.elapsed().as_secs_f64().max(1e-6);
                    info!(
                        "Decoded long-form chunk {} ({:.1}s of audio) in {:.2}s ({:.0}x real time)",
                        self.transcripts.len(),
                        audio_secs,
                        elapsed_secs,
                        audio_secs / elapsed_secs
                    );
                }
                Err(e) => {
                    info!("Chunk decoding stopped: {}", e);
                    self.failure = Some(e);
                }
            }
        }
    }
}

/// One transcription's text from its chunks, in order, and the model's
/// detected language (Whisper's audio-based LID, auto mode only; `None` when
/// a language hint was passed). Chunks that disagree leave it unknown. A
/// single transcript passes through untouched — no join.
///
/// Every run also produces audio↔char spans for the voice-insert splice:
/// per-word/per-segment spans built from the model's own timestamps
/// ([`transcript_spans`]), degrading to whole-chunk spans for untimed
/// families. A chunk's padded-clip sample range converts to ms, and its
/// char range comes from the same join rules as the text.
fn join_chunks_with_spans(
    transcripts: Vec<(Transcript, (usize, usize))>,
) -> (String, Option<String>, Option<Vec<AudioChunkSpan>>) {
    let mut detected = transcripts
        .iter()
        .map(|(transcript, _)| transcript.language.clone());
    let language = detected
        .next()
        .flatten()
        .filter(|first| detected.all(|language| language.as_ref() == Some(first)));
    if let [(transcript, _)] = &transcripts[..] {
        // D4 diagnosis: single-chunk final text passes through unjoined —
        // log it anyway so joined-vs-single comparisons are possible.
        // Grep tag: [D4-TRACE].
        debug!(
            "[D4-TRACE] final chunk passthrough (single) text={:?}",
            transcript.text
        );
        let spans = transcript_spans(transcript, &transcript.text, 0, 0);
        return (transcript.text.clone(), language, spans);
    }
    let texts: Vec<&str> = transcripts
        .iter()
        .map(|(transcript, _)| transcript.text.as_str())
        .collect();
    let (joined, char_ranges) = join_transcripts_with_spans(&texts);
    // D4 diagnosis: escaped reprs of the per-chunk inputs and the joined
    // final text — an extra/missing space at a join boundary shows up here
    // as a mismatch between the escaped pieces and the joined string.
    // Grep tag: [D4-TRACE].
    debug!(
        "[D4-TRACE] final chunk join inputs={:?} joined={:?}",
        texts, joined
    );
    // The ranges follow the input order; an empty-text transcript keeps its
    // (zero-width) range, so no skip shifts the pairings.
    debug_assert_eq!(char_ranges.len(), transcripts.len());
    // Word-level spans refine each timed chunk inside its joined-text range;
    // an untimed (or non-tiling) chunk keeps its whole-chunk span.
    let spans = transcripts
        .iter()
        .zip(char_ranges)
        .flat_map(|((transcript, (start, end)), chars)| {
            transcript_spans(
                transcript,
                transcript.text.trim(),
                chunk_samples_to_ms(*start),
                chars.start,
            )
            .unwrap_or_else(|| {
                vec![AudioChunkSpan {
                    audio_start_ms: chunk_samples_to_ms(*start),
                    audio_end_ms: chunk_samples_to_ms(*end),
                    char_start: chars.start,
                    char_end: chars.end,
                    // Whole-chunk span: interpolate presses across it.
                    word_granularity: false,
                }]
            })
        })
        .collect();
    (joined, language, Some(spans))
}

/// 16 kHz sample offsets of the padded clip → clip-relative milliseconds.
fn chunk_samples_to_ms(samples: usize) -> u64 {
    samples as u64 * 1000 / constants::WHISPER_SAMPLE_RATE as u64
}

/// Per-word (or per-segment) audio↔char spans of one transcript, built from
/// the final model's own word/segment timestamps: the timeline the
/// voice-insert splice maps audio-time presses through. Parakeet TDT emits
/// real word times, Whisper fills SEGMENT rows; untimed families (all-zero
/// rows) and any non-tiling shape return `None` and the caller falls back to
/// its whole-span fraction.
///
/// `audio_offset_ms` shifts row times onto the padded clip (the chunk's
/// start), `char_offset` shifts char ranges into the joined text.
fn transcript_spans(
    transcript: &Transcript,
    text: &str,
    audio_offset_ms: u64,
    char_offset: usize,
) -> Option<Vec<AudioChunkSpan>> {
    let timestamp_kind = transcript.timestamp_kind;
    let rows: Vec<(&str, i64, i64)> = if timestamp_kind == TimestampKind::None {
        Vec::new()
    } else if !transcript.words.is_empty() {
        transcript
            .words
            .iter()
            .map(|word| (word.text.as_str(), word.t0_ms, word.t1_ms))
            .collect()
    } else {
        transcript
            .segments
            .iter()
            .map(|segment| (segment.text.as_str(), segment.t0_ms, segment.t1_ms))
            .collect()
    };
    // Blank rows never survive family post-processing, but a stray one must
    // not break the tiling.
    let rows: Vec<(&str, i64, i64)> = rows
        .into_iter()
        .filter(|(row_text, _, _)| !row_text.trim().is_empty())
        .collect();
    let kept = rows.len();
    let spans = tile_timed_rows(&rows, text, audio_offset_ms, char_offset);
    if spans.is_none() {
        debug!(
            "voice-insert: no word timeline for a final transcript (kind={:?}, kept rows {}) \
             — whole-span linear fraction applies",
            timestamp_kind, kept
        );
    }
    spans
}

/// Tile timed rows onto `text`: skip whitespace runs, then each row's
/// trimmed text must match EXACTLY at the cursor (never a substring search —
/// any mismatch degrades to `None`). Rows tile the text: a row's char range
/// starts at the previous row's end, so the separator between rows rides
/// with the following row and a press landing before a word resolves to that
/// separator, not past it. Audio ends stay monotonic with positive width
/// (zero-duration TDT rows exist).
fn tile_timed_rows(
    rows: &[(&str, i64, i64)],
    text: &str,
    audio_offset_ms: u64,
    char_offset: usize,
) -> Option<Vec<AudioChunkSpan>> {
    let last = rows.last()?;
    // Untimed family dressed as timed: every row carries zero times.
    if last.2 <= 0 {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut spans = Vec::with_capacity(rows.len());
    let mut cursor = 0usize;
    let mut prev_char_end: Option<usize> = None;
    let mut prev_audio_end = 0u64;
    for (row_text, t0_ms, t1_ms) in rows {
        let word: Vec<char> = row_text.trim().chars().collect();
        while cursor < chars.len() && chars[cursor].is_whitespace() {
            cursor += 1;
        }
        let end = cursor + word.len();
        if chars.get(cursor..end)? != word.as_slice() {
            return None;
        }
        cursor = end;
        let char_end = end + char_offset;
        let char_start = prev_char_end.unwrap_or(char_end - word.len());
        prev_char_end = Some(char_end);
        let t0 = (*t0_ms).max(0) as u64;
        let t1 = (*t1_ms).max((*t0_ms).saturating_add(1)).max(0) as u64;
        let audio_start = audio_offset_ms.saturating_add(t0).max(prev_audio_end);
        let audio_end = audio_offset_ms
            .saturating_add(t1)
            .max(audio_start.saturating_add(1));
        prev_audio_end = audio_end;
        // No whitespace because the script writes without spaces (a whole
        // CJK or Thai sentence can be one row): that is not a single word.
        let unspaced_script = word.iter().any(|c| c.is_alphanumeric() && is_unspaced(*c));
        spans.push(AudioChunkSpan {
            audio_start_ms: audio_start,
            audio_end_ms: audio_end,
            char_start,
            char_end,
            // A row whose trimmed text has no internal whitespace is a word
            // row: the splice resolves presses inside its audio after that
            // word. Multi-word segment rows and unspaced-script rows
            // (CJK/Thai) keep interpolation.
            word_granularity: !word.iter().any(|c| c.is_whitespace()) && !unspaced_script,
        });
    }
    Some(spans)
}

/// A batch run's error mapped for the caller: a cancel stays recognisable as
/// one (the stop action surfaces it instead of starting a fallback run), and
/// any other failure carries the engine's message.
fn engine_cancel_error(e: EngineError) -> AppError {
    match e {
        EngineError::Cancelled => AppError::Transcription {
            message: "Transcription was cancelled".to_string(),
            source: anyhow::anyhow!("transcription cancelled"),
        },
        e => AppError::Transcription {
            message: format!("transcribe-cpp transcription failed: {}", e),
            source: anyhow::anyhow!("transcribe-cpp transcription failed: {}", e),
        },
    }
}

/// RAII guard that clears the `is_transcribing` flag and notifies waiters on drop.
/// Critical invariant: if the slot was force-released by a later waiter while this
/// guard's owner was still running, the stale Drop must be a no-op. It must NOT
/// overwrite the new owner's timestamp. We detect this by recording the instant
/// at which we acquired the slot and only clearing if that same instant is still
/// stored in `is_transcribing_since`.
struct TranscribingGuard {
    flag: Arc<ParkingLotMutex<bool>>,
    timestamp: Arc<ParkingLotMutex<Option<Instant>>>,
    condvar: Arc<ParkingLotCondvar>,
    acquired_at: Instant,
}

impl Drop for TranscribingGuard {
    fn drop(&mut self) {
        let mut flag = self.flag.lock();
        // Only clear the slot if it is still held *and* still owned by this guard.
        // If a later acquire force-released the slot and started a new
        // transcription, `is_transcribing_since` will contain a different
        // instant (or None), so this stale Drop must not clobber the new owner.
        let still_mine = *self.timestamp.lock() == Some(self.acquired_at);
        if *flag && still_mine {
            *flag = false;
            *self.timestamp.lock() = None;
            self.condvar.notify_all();
            debug!(
                "[SLOT] released is_transcribing after {:?}",
                self.acquired_at.elapsed()
            );
        } else {
            warn!(
                "[SLOT-STALE-DROP] stale TranscribingGuard drop skipped (wedged owner recovered)"
            );
        }
    }
}

fn lock_perf(perf: &Mutex<StreamPerf>) -> MutexGuard<'_, StreamPerf> {
    perf.lock().unwrap_or_else(|e| e.into_inner())
}

struct StreamPerf {
    feed_count: u64,
    emit_count: u64,
    streamed_samples: u64,
    stream_compute_elapsed: Duration,
    last_log: Instant,
    latest_revision: i32,
    latest_input_received_ms: i64,
    latest_audio_committed_ms: i64,
    latest_buffered_ms: i64,
}

impl StreamPerf {
    fn new() -> Self {
        Self {
            feed_count: 0,
            emit_count: 0,
            streamed_samples: 0,
            stream_compute_elapsed: Duration::ZERO,
            last_log: Instant::now(),
            latest_revision: 0,
            latest_input_received_ms: 0,
            latest_audio_committed_ms: 0,
            latest_buffered_ms: 0,
        }
    }

    fn record_feed(&mut self, samples: usize) {
        self.feed_count += 1;
        self.streamed_samples += samples as u64;
    }

    fn record_compute(&mut self, elapsed: Duration) {
        self.stream_compute_elapsed += elapsed;
    }

    fn record_update(&mut self, update: &transcribe_cpp::StreamUpdate) {
        self.latest_revision = update.revision;
        self.latest_input_received_ms = update.input_received_ms;
        self.latest_audio_committed_ms = update.audio_committed_ms;
        self.latest_buffered_ms = update.buffered_ms;
    }

    fn record_emit(&mut self) {
        self.emit_count += 1;
    }

    fn maybe_log(&mut self) {
        if self.last_log.elapsed() < STREAM_PERF_LOG_INTERVAL {
            return;
        }

        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        debug!(
            "Live preview perf: {:.2}s streamed audio, {:.2}s model compute ({:.2}x real-time), \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted",
            audio_secs,
            compute_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
        );
        self.last_log = Instant::now();
    }

    fn log_finalized(&self, chars: usize) {
        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        info!(
            "Live preview finalized in {:.2}s model compute for {:.2}s streamed audio ({:.2}x real-time): \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted, {} chars",
            compute_secs,
            audio_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
            chars
        );
    }

    fn audio_secs(&self) -> f64 {
        self.streamed_samples as f64 / 16_000.0
    }

    fn compute_secs(&self) -> f64 {
        self.stream_compute_elapsed.as_secs_f64()
    }
}

fn real_time_factor(audio_secs: f64, compute_secs: f64) -> f64 {
    if compute_secs > 0.0 {
        audio_secs / compute_secs
    } else {
        0.0
    }
}

fn normalize_cjk_language(language: &str) -> &str {
    match language {
        "zh-Hans" | "zh-Hant" => "zh",
        other => other,
    }
}

/// Resolve the persisted language intent into the language a specific model can
/// use without writing the coerced value back to settings.
fn effective_language_for_model(
    settings: &AppSettings,
    model_manager: &ModelManager,
    model_id: &str,
) -> String {
    match model_manager.get_model_info(model_id) {
        Some(info) => crate::managers::model::effective_language(
            &settings.selected_language,
            &info.supported_languages,
            info.supports_language_detection,
        ),
        None => settings.selected_language.clone(),
    }
}

/// Resolve how confidently Handy knows the language of the text produced by a
/// transcription run. The UI language is deliberately not part of this
/// decision.
fn resolve_output_language_evidence(
    settings: &AppSettings,
    applied_language_hint: Option<&str>,
    supported_languages: &[String],
    translated_to_english: bool,
) -> OutputLanguageEvidence {
    if translated_to_english {
        return OutputLanguageEvidence::TranslatedToEnglish;
    }

    // Stored language intent is only evidence when this specific engine run
    // actually received the hint. Some multilingual engines (notably Parakeet
    // V3) always auto-detect and ignore Handy's selection; transcribe-cpp also
    // drops a requested hint when the loaded model does not advertise it.
    if let Some(language) = applied_language_hint.filter(|lang| !lang.is_empty() && *lang != "auto")
    {
        if settings.selected_language != "auto"
            && crate::managers::model::canonical_language_code(&settings.selected_language)
                == crate::managers::model::canonical_language_code(language)
        {
            return OutputLanguageEvidence::UserSelected(language.to_string());
        }

        // The engine may have required a concrete fallback even though the
        // user's persisted language was auto or unsupported.
        return OutputLanguageEvidence::ModelConstrained(language.to_string());
    }

    // A single-language model has a known output language without needing a
    // selectable language hint.
    if let [language] = supported_languages {
        return OutputLanguageEvidence::ModelConstrained(language.clone());
    }

    OutputLanguageEvidence::Unknown
}

/// Upgrade [`OutputLanguageEvidence::Unknown`] with the language the model
/// itself detected during the run (audio-based LID, e.g. Whisper in auto
/// mode). Stronger evidence resolved before the run is never overridden.
fn with_model_detected_language(
    evidence: OutputLanguageEvidence,
    detected: Option<String>,
) -> OutputLanguageEvidence {
    match (evidence, detected) {
        (OutputLanguageEvidence::Unknown, Some(language))
            if !language.is_empty() && language != "auto" =>
        {
            OutputLanguageEvidence::ModelDetected(language)
        }
        (evidence, _) => evidence,
    }
}

/// What a batch transcription produced, plus what post-processing needs to
/// know about how it was produced.
struct RunOutcome {
    text: String,
    /// The model's supported languages.
    languages: Vec<String>,
    applied_language_hint: Option<String>,
    output_was_translated: bool,
    /// The language the model itself detected, if it reported one.
    model_detected_language: Option<String>,
    /// Custom words went to the model as vocabulary; skip fuzzy correction.
    custom_words_prompted: bool,
    /// Per-word/whole-chunk audio↔char spans of the final text, for the
    /// voice-insert audio anchors.
    chunk_timeline: Option<ChunkTimeline>,
}

/// What a background chunked transcription runs with, read once before its
/// first chunk (fork counterpart of upstream's `BatchContext` + `RunSetup`).
pub(crate) struct BackgroundSetup {
    pub(crate) settings: AppSettings,
    pub(crate) active_model: String,
    languages: Vec<String>,
    applied_language_hint: Option<String>,
    output_was_translated: bool,
    custom_words_prompted: bool,
    pub(crate) run_options: RunOptions,
}

/// Fork transcription post-processing: last-resort language evidence from the
/// text itself, Chinese script conversion (before custom words, so they match
/// in the script the user writes in), then the fork's full text pipeline with
/// real output-language evidence replacing the old UserSelected(app_language)
/// stand-in.
fn post_process_transcription_text(
    raw: String,
    settings: &AppSettings,
    custom_words_prompted: bool,
    output_language: &OutputLanguageEvidence,
    supported_languages: &[String],
) -> String {
    fail_open_text_transform(raw, |raw| {
        // Last-resort language evidence: confidence-gated detection from the
        // transcribed text itself, constrained to the model's languages. Only
        // consulted when it can change the outcome (built-in gated fillers).
        let output_language = match output_language {
            OutputLanguageEvidence::Unknown
                if settings.filler_word_removal_enabled
                    && settings.custom_filler_words.is_none() =>
            {
                match detect_output_language(&raw, supported_languages) {
                    Some(language) => {
                        debug!("Text-based language detection resolved '{}'", language);
                        OutputLanguageEvidence::TextDetected(language)
                    }
                    None => OutputLanguageEvidence::Unknown,
                }
            }
            other => other.clone(),
        };

        // Convert the script before custom words so they match in the script
        // the user writes in. Decided from the text, since mixed Mandarin/English
        // is often detected as English; Japanese is never rewritten.
        let raw = match chinese_variety_for_text(&raw, &output_language) {
            Some(variety) => convert_chinese_script(&raw, variety, settings.chinese_script),
            None => raw,
        };

        process_transcription_text(
            &raw,
            settings.word_correction_mode,
            &settings.custom_words,
            &settings.advanced_custom_words,
            &settings.word_replacements,
            settings.word_correction_threshold,
            custom_words_prompted,
            &output_language,
            &settings.app_language,
            &settings.custom_filler_words,
            settings.filler_word_removal_enabled,
            settings.convert_us_to_british,
            settings.convert_number_words_to_digits,
            settings.spelling_dictionary,
            settings.repetition_suppression_level,
        )
    })
}

/// Converts live-preview text into the configured Chinese script as it
/// streams, by the same rule as the final paste so the two agree.
struct PreviewScript {
    script: ChineseScript,
    output_language: OutputLanguageEvidence,
}

impl PreviewScript {
    fn new(script: ChineseScript, output_language: &OutputLanguageEvidence) -> Self {
        Self {
            script,
            output_language: output_language.clone(),
        }
    }

    /// Converts the model's raw committed/tentative text. Always fed the raw
    /// text, never a previous conversion.
    fn convert(&self, committed: &str, tentative: &str) -> (String, String) {
        let text = format!("{committed}{tentative}");
        match chinese_variety_for_text(&text, &self.output_language) {
            Some(variety) => (
                convert_chinese_script(committed, variety, self.script),
                convert_chinese_script(tentative, variety, self.script),
            ),
            None => (committed.to_string(), tentative.to_string()),
        }
    }
}

fn emit_stream_text(
    app_handle: &AppHandle,
    committed: &str,
    tentative: &str,
    words: Option<Vec<StreamWordTiming>>,
) {
    // D4 diagnosis: escaped reprs of exactly what the engines produced,
    // before any voice-insert splicing. Lazy format — costs nothing unless
    // debug logging is on. Grep tag: [D4-TRACE].
    // `t`/`dt`: file log timestamps are second-resolution, so sub-second
    // emit gaps (the cadence this trace exists to diagnose) are otherwise
    // unmeasurable from the log.
    static LAST_STREAM_EMIT: ParkingLotMutex<Option<Instant>> = ParkingLotMutex::new(None);
    let since_prev_ms = LAST_STREAM_EMIT
        .lock()
        .replace(Instant::now())
        .map(|prev| prev.elapsed().as_millis());
    // C/O split of the `words` list (committed words first, per-word
    // `tentative` flag): correlates a skipped emission against the sherpa
    // per-pass lines (grep tag: [PASS-DIAG] in `sherpa/engine.rs`).
    // 0+0 for transcribe-cpp streams (no timings).
    let word_split = words.as_ref().map_or((0, 0), |list| {
        (
            list.iter().filter(|w| !w.tentative).count(),
            list.iter().filter(|w| w.tentative).count(),
        )
    });
    debug!(
        "[D4-TRACE] emit_stream_text committed={:?} tentative={:?} words={}+{} t=+{}ms dt={}",
        committed,
        tentative,
        word_split.0,
        word_split.1,
        crate::logging::mono_ms(),
        match since_prev_ms {
            Some(delta) => delta.to_string(),
            None => "first".to_string(),
        }
    );
    // Voice insert: cache the raw pair (with word timings) for the
    // insert-path refresh, then splice submitted tokens into the display.
    // Word-timed placement puts each token at the word being spoken at its
    // press across the committed+tentative tiers; without usable timings
    // the legacy committed-prefix char meter applies. Every emission
    // re-derives from the same base, so the splice is stable across the
    // stream. No-op when the voice-insert registry is not managed (feature
    // unused).
    let tokens =
        match app_handle.try_state::<std::sync::Arc<crate::voice_insert::VoiceInsertRegistry>>() {
            Some(registry) => {
                // Cache the raw pair for the insert-path refresh BEFORE the
                // locals below are shadowed by their spliced forms.
                registry.note_display_base(committed, tentative, words.as_deref());
                registry.note_display_chars(committed.chars().count());
                registry.tokens_for_display()
            }
            None => Vec::new(),
        };
    let (committed, tentative) = crate::voice_insert::splice_display_with_words(
        committed,
        tentative,
        words.as_deref(),
        &tokens,
    );
    let _ = StreamTextEvent {
        committed,
        tentative,
        // Word timings are display-only. When voice-insert tokens are
        // active the display text gets spliced, shifting the coordinates
        // the timings refer to — omit them and let the frontend fall back
        // to diff segmentation. Transcribe-cpp streams always pass `None`
        // here (no timings from that engine).
        words: if tokens.is_empty() { words } else { None },
    }
    .emit(app_handle);
}

/// Custom words for transcribe-cpp's `vocabulary` slot, in priority order.
/// Empty for models without Feature::Vocabulary, which would warn on every run
/// and rely on fuzzy correction instead.
fn vocabulary_for_model(supports_vocabulary: bool, custom_words: &[String]) -> Vec<String> {
    if supports_vocabulary {
        custom_words.to_vec()
    } else {
        Vec::new()
    }
}

/// Whether `text` is the custom words read back instead of a transcript. A
/// model that takes them as a prompt can answer audio with no speech in it by
/// repeating the list, or the end of it, in order.
fn echoes_vocabulary(text: &str, vocabulary: &[String]) -> bool {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let said = words(text);
    // Walk the text once, finding the custom words in the order of the list.
    let (mut at, mut found, mut covered) = (0, 0, 0);
    for term in vocabulary.iter().map(|term| words(term)) {
        if term.is_empty() {
            continue;
        }
        if let Some(offset) = said[at..].windows(term.len()).position(|w| w == term) {
            at += offset + term.len();
            found += 1;
            covered += term.len();
        }
    }
    // A sentence that uses a few custom words is speech. Three or more of
    // them in list order, with next to nothing else, is the list.
    found >= 3 && covered * 4 >= said.len() * 3
}

struct TranscribeCppRunPlan {
    task: Task,
    language: Option<String>,
    target_language: Option<String>,
}

/// Build the transcribe-cpp language/task options shared by batch and live
/// streaming paths.
fn transcribe_cpp_run_plan(
    translate_to_english: bool,
    effective_language: &str,
    model_languages: &[String],
    model_supports_translate: bool,
) -> TranscribeCppRunPlan {
    let requested_language = match effective_language {
        "auto" => None,
        other => Some(normalize_cjk_language(other).to_string()),
    };
    // Only pass a language the loaded model actually advertises (per
    // capabilities().languages); otherwise auto-detect rather than failing with
    // UNSUPPORTED_LANGUAGE. Language-agnostic models report an empty list, so
    // they always stay on auto.
    let language = requested_language.filter(|lang| model_languages.iter().any(|l| l == lang));
    let (task, target_language) = cpp_translation_task(
        translate_to_english,
        model_supports_translate,
        language.as_deref(),
    );

    TranscribeCppRunPlan {
        task,
        language,
        target_language,
    }
}

/// Decide a transcribe-cpp run's task + translation target from settings.
///
/// "Translate to English" only fires where the model advertises translation.
/// transcribe-cpp requires an explicit `target_language`: a null target
/// defaults to the *source*, so a non-English source silently becomes e.g.
/// es→es and Canary rejects the unadvertised pair.
/// An English source is skipped entirely — en→en is not a real translation, and
/// it's reachable by default since auto-detect-less models coerce intent to "en".
///
/// Returns `(task, target_language)` ready to drop into `RunOptions`.
fn cpp_translation_task(
    translate_to_english: bool,
    model_supports_translate: bool,
    source_language: Option<&str>,
) -> (Task, Option<String>) {
    let translate_to_en =
        translate_to_english && model_supports_translate && source_language != Some("en");
    if translate_to_en {
        (Task::Translate, Some("en".to_string()))
    } else {
        (Task::Transcribe, None)
    }
}

/// Push a chunk onto a sample-capped FIFO queue, dropping the OLDEST chunks
/// first when the cap would be exceeded. Returns the number of samples
/// dropped (including the tail of `chunk` itself when it alone exceeds the
/// cap). Order of retained chunks is preserved.
fn ring_push(queue: &mut VecDeque<Vec<f32>>, chunk: Vec<f32>, cap_samples: usize) -> usize {
    let mut dropped = 0usize;
    let mut incoming = chunk;
    // A single chunk larger than the whole cap: keep only its tail.
    if incoming.len() > cap_samples {
        dropped += incoming.len() - cap_samples;
        incoming = incoming.split_off(incoming.len() - cap_samples);
    }
    let mut queued: usize = queue.iter().map(|c| c.len()).sum();
    while queued + incoming.len() > cap_samples {
        match queue.pop_front() {
            Some(old) => {
                dropped += old.len();
                queued -= old.len();
            }
            None => break,
        }
    }
    if !incoming.is_empty() {
        queue.push_back(incoming);
    }
    dropped
}

/// Decision for how a live-captions stream request can be served.
#[derive(Debug, PartialEq, Eq)]
enum StreamModelResolution {
    /// The configured model isn't loaded (or its id is unknown): attempt a
    /// reload, then re-resolve once.
    RetryLoad,
    /// A model id is resolved and loaded — stream with it.
    Stream,
    /// Fall back to batch transcription for this session.
    Batch,
}

/// Pure decision for the live-captions stream model. `configured` is the
/// settings' `live_captions_model` (empty = no dedicated model), `current`
/// the manager's resolved current model id, `loaded` whether a model is
/// actually loaded in an engine (`is_model_loaded()`, engine-agnostic).
///
/// Streaming requires the loaded/current id to EQUAL `configured`: a
/// foreign load (e.g. the main model winning a race during the RetryLoad
/// window) falls through to RetryLoad rather than streaming the wrong
/// model. The caller treats a persistent RetryLoad as batch fallback.
fn resolve_stream_model_id(
    current: Option<&str>,
    configured: &str,
    loaded: bool,
) -> StreamModelResolution {
    if configured.is_empty() {
        // No dedicated live-captions model: streaming was never configured,
        // batch fallback is the intended behavior.
        return StreamModelResolution::Batch;
    }
    match current {
        // The resolved id must be the CONFIGURED model: a foreign load
        // racing the RetryLoad window must not stream with the wrong model.
        Some(id) if !id.is_empty() && loaded && id == configured => StreamModelResolution::Stream,
        // Idle-unload (or a failed load) left the id dangling or cleared:
        // the configured model can be loaded on demand.
        _ => StreamModelResolution::RetryLoad,
    }
}

/// Feed one chunk into the sherpa engine and emit any snapshot it produced.
/// Shared by the live consume loop and the replay of chunks buffered while
/// the model was still loading.
#[cfg(target_os = "macos")]
fn sherpa_feed_and_emit(
    engine: &mut SherpaStreamEngine,
    preview_script: &PreviewScript,
    app_handle: &AppHandle,
    pcm: &[f32],
    emit: bool,
) {
    if let Some(snapshot) = engine.feed(pcm) {
        if !emit {
            // The engine is still fed so a following `Finalize` flushes the
            // full audio, but the display emission is suppressed: the stream
            // session already ended (router closed) and this text must not
            // land in the next recording's captions.
            return;
        }
        let (committed, tentative) =
            preview_script.convert(&snapshot.committed, &snapshot.tentative);
        // Word timings are display-only; `emit_stream_text`
        // drops them whenever voice-insert tokens are
        // active (splicing shifts display coordinates).
        let words = stream_word_timings(&snapshot.committed_words, &snapshot.tentative_words);
        emit_stream_text(
            app_handle,
            &committed,
            &tentative,
            (!words.is_empty()).then_some(words),
        );
    }
}

/// Per-session tinyasr worker profiler: cumulative `Session::push` time and
/// fed audio seconds, logged as RTF at finalize (`[TINYASR-PROF]` markers).
#[cfg(target_os = "macos")]
#[derive(Default)]
struct TinyasrProf {
    push_ms: u128,
    fed_s: f64,
}

/// tinyasr's fixed input sample rate (16 kHz mono; `tinyasr::SR` is
/// crate-private) — used only for the profiler's fed-seconds accounting.
#[cfg(target_os = "macos")]
const TINYASR_SAMPLE_RATE: f64 = 16_000.0;

/// Feed one chunk into the worker-local tinyasr session and emit any
/// snapshot it produced. Structural twin of [`sherpa_feed_and_emit`]: the
/// same preview conversion, word timings, and `emit=false` suppression —
/// the session is still fed so `finish` flushes the full audio, but the
/// display emission is suppressed once the router closed (this text must
/// not land in the next recording's captions).
#[cfg(target_os = "macos")]
fn tinyasr_feed_and_emit(
    session: &mut tinyasr::Session<'_>,
    tracker: &mut crate::tinyasr::engine::TinyasrTracker,
    preview_script: &PreviewScript,
    app_handle: &AppHandle,
    pcm: &[f32],
    emit: bool,
    prof: &mut TinyasrProf,
) {
    let start = std::time::Instant::now();
    let events = session.push(pcm);
    let push_ms = start.elapsed().as_millis();
    prof.push_ms += push_ms;
    prof.fed_s += pcm.len() as f64 / TINYASR_SAMPLE_RATE;
    debug!(
        "[TINYASR-PROF] push {}ms (cum {}ms over {:.2}s fed)",
        push_ms, prof.push_ms, prof.fed_s
    );

    let snapshot = tracker.on_events(events.into_iter());
    // Sherpa's twin gates emissions inside the engine feed (see
    // `SherpaStreamEngine::feed`'s `last_emitted`): a snapshot identical to
    // the last emitted one is dropped so the event channel only carries
    // real changes. The gate runs BEFORE the `emit` suppression check, same
    // as sherpa, and only skips the display emission — the [TINYASR-PROF]
    // accounting above and the state feeding stay untouched.
    let snapshot = match tracker.snapshot_if_changed(snapshot) {
        Some(snapshot) => snapshot,
        None => return,
    };
    if !emit {
        return;
    }
    let (committed, tentative) = preview_script.convert(&snapshot.committed, &snapshot.tentative);
    // Word timings are display-only; `emit_stream_text`
    // drops them whenever voice-insert tokens are
    // active (splicing shifts display coordinates).
    let words = stream_word_timings(&snapshot.committed_words, &snapshot.tentative_words);
    emit_stream_text(
        app_handle,
        &committed,
        &tentative,
        // Empty-words→None: no timings, no `Some([])` noise (same guard as
        // the sherpa worker).
        (!words.is_empty()).then_some(words),
    );
}

/// Drain a stream command channel, ignoring fed audio, until the caller
/// finalizes or cancels. Used when streaming can't actually run (model not
/// loaded / not streaming-capable) so the finalize handshake still completes
/// and the caller falls back to batch transcription.
fn drain_until_finalize(rx: mpsc::Receiver<StreamCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            StreamCmd::Feed(_) => {}
            StreamCmd::Finalize(reply) => {
                let _ = reply.send(Ok(None));
                break;
            }
            StreamCmd::Cancel => break,
        }
    }
}

/// Log the compute devices transcribe-cpp registers.
///
/// Devices are listed by a transcription worker process (see
/// [`crate::engine_supervisor`]), so GPU driver initialization never runs in
/// the app process. Listing opens the GPU, which on macOS loads ggml's Metal
/// library and compiles it when the system shader cache does not hold it yet
/// (the first launch after an install or update), so the app calls this from
/// a background thread instead of its startup path.
/// Log the transcribe-cpp worker's compute devices once at startup (lib.rs
/// prewarm thread). Takes a detached [`EngineSupervisor`] handle so the caller
/// does not hold the `TranscriptionManager` mutex while the probe runs: the
/// probe is served by the worker process and can block up to the cold-start
/// hello timeout.
pub fn report_compute_devices_on(engine: &EngineSupervisor) {
    if transcribe_gpu_disabled_for_host() {
        warn!(
            "Windows x64 build is running under emulation on an ARM64 host; \
             disabling transcribe.cpp GPU acceleration and using CPU"
        );
    }
    match transcribe_compute_devices(engine) {
        Ok(devices) => info!(
            "transcribe-cpp initialized with {} compute device(s): [{}]",
            devices.len(),
            devices
                .iter()
                .map(|d| format!("{} ({})", d.name, d.kind))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Err(e) => warn!("transcribe-cpp compute devices are unavailable: {}", e),
    }
}

/// Map Handy's whisper accelerator setting to a transcribe-cpp [`Backend`].
///
/// `Auto` lets the library pick the best device (with CPU fallback), while
/// `Cpu` forces strict CPU. `Gpu` only remains as the companion setting for an
/// exact device; without a valid exact device it has the retired generic GPU
/// state's new Auto semantics. An emulated x64 process on Windows ARM64 forces
/// strict CPU for every setting.
fn select_transcribe_backend(setting: TranscribeAcceleratorSetting) -> Backend {
    select_transcribe_backend_for_host(setting, transcribe_gpu_disabled_for_host())
}

fn select_transcribe_backend_for_host(
    setting: TranscribeAcceleratorSetting,
    gpu_disabled: bool,
) -> Backend {
    match effective_transcribe_accelerator(setting, gpu_disabled) {
        TranscribeAcceleratorSetting::Cpu => Backend::Cpu,
        TranscribeAcceleratorSetting::Auto | TranscribeAcceleratorSetting::Gpu => Backend::Auto,
    }
}

/// Resolve the user's persisted GPU choice to the device key the worker
/// should load on. Registry indices and handles are process-local, so
/// settings store a key based on the backend's stable `device_id` (falling
/// back to name for backends such as Metal that do not report one). The
/// worker falls back to automatic selection if that device is gone.
fn resolve_gpu_device(
    setting: TranscribeAcceleratorSetting,
    gpu_device: Option<&str>,
) -> Option<String> {
    if transcribe_gpu_disabled_for_host() || setting != TranscribeAcceleratorSetting::Gpu {
        return None;
    }
    gpu_device.map(str::to_string)
}

/// transcribe-cpp's backend is chosen at model-load time from
/// [`select_transcribe_backend`], so changing the accelerator only needs a
/// model reload (see `reload_model_on_next_use`).

#[derive(Serialize, Clone, Debug, Type)]
pub struct GpuDeviceOption {
    pub id: String,
    pub name: String,
    pub total_vram_mb: usize,
}

fn transcribe_gpu_disabled_for_host() -> bool {
    crate::utils::is_windows_x64_emulated_on_arm64()
}

fn effective_transcribe_accelerator(
    setting: TranscribeAcceleratorSetting,
    gpu_disabled: bool,
) -> TranscribeAcceleratorSetting {
    if gpu_disabled {
        TranscribeAcceleratorSetting::Cpu
    } else {
        setting
    }
}

/// The compute devices the latest worker listed. On a host without GPU
/// access every worker is CPU-only, so it lists no GPU.
fn transcribe_compute_devices(engine: &EngineSupervisor) -> Result<Vec<DeviceInfo>> {
    engine
        .devices()
        .ok_or_else(|| anyhow::anyhow!("compute devices could not be listed (see the log for why)"))
}

fn available_transcribe_accelerators(gpu_disabled: bool) -> Vec<String> {
    if gpu_disabled {
        vec!["cpu".to_string()]
    } else {
        vec!["auto".to_string(), "cpu".to_string(), "gpu".to_string()]
    }
}

fn gpu_device_options(engine: &EngineSupervisor) -> Vec<GpuDeviceOption> {
    // GPU compute devices as the latest worker listed them, so a GPU that
    // comes back is picked up. `id` is a persistent identity key, never the
    // process-local registry index. It uses the backend's device_id where
    // available and its name otherwise (Metal). `total_vram_mb` is 0 when the
    // backend does not report capacity. Empty if listing failed.
    transcribe_compute_devices(engine)
        .unwrap_or_default()
        .into_iter()
        .filter(|d| d.is_gpu())
        .map(|d| GpuDeviceOption {
            id: d.key.clone(),
            name: d.label().to_string(),
            total_vram_mb: (d.memory_total / (1024 * 1024)) as usize,
        })
        .collect()
}

#[derive(Serialize, Clone, Debug, Type)]
pub struct AvailableAccelerators {
    pub transcribe: Vec<String>,
    pub gpu_devices: Vec<GpuDeviceOption>,
}

/// Return the accelerators available to this process on its current host.
pub fn get_available_accelerators(tm: &TranscriptionManager) -> AvailableAccelerators {
    get_available_accelerators_on(&tm.engine)
}

/// [`get_available_accelerators`] on a detached [`EngineSupervisor`] handle —
/// see [`report_compute_devices_on`] for why the caller may want the detached
/// form.
pub fn get_available_accelerators_on(engine: &EngineSupervisor) -> AvailableAccelerators {
    let transcribe_options = available_transcribe_accelerators(transcribe_gpu_disabled_for_host());

    AvailableAccelerators {
        transcribe: transcribe_options,
        gpu_devices: gpu_device_options(engine),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Transcript/Segment/Word are only constructed on the timeline tests.
    use transcribe_cpp::{Segment, Word};

    #[test]
    fn ring_push_preserves_order_and_respects_cap() {
        let mut q: VecDeque<Vec<f32>> = VecDeque::new();
        // Total pushed: 10 + 20 + 5 = 35; cap 30. Eviction is chunk-granular:
        // adding the 5-chunk to a full queue evicts the whole oldest 10-chunk.
        assert_eq!(ring_push(&mut q, vec![0.0; 10], 30), 0);
        assert_eq!(ring_push(&mut q, vec![1.0; 20], 30), 0);
        assert_eq!(ring_push(&mut q, vec![2.0; 5], 30), 10);
        assert_eq!(q.len(), 2);
        assert_eq!(q[0], vec![1.0; 20]);
        assert_eq!(q[1], vec![2.0; 5]);
        assert_eq!(q.iter().map(|c| c.len()).sum::<usize>(), 25);
    }

    #[test]
    fn ring_push_oversized_chunk_keeps_only_tail() {
        let mut q: VecDeque<Vec<f32>> = VecDeque::new();
        assert_eq!(ring_push(&mut q, vec![0.0; 4], 30), 0);
        // Chunk alone exceeds the cap: everything before the last `cap`
        // samples is dropped, and prior queued content is evicted too.
        assert_eq!(
            ring_push(&mut q, (0..40).map(|i| i as f32).collect(), 30),
            14
        );
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].len(), 30);
        assert_eq!(q[0][0], 10.0);
        assert_eq!(q[0][29], 39.0);
    }

    #[test]
    fn ring_push_zero_cap_drops_everything() {
        let mut q: VecDeque<Vec<f32>> = VecDeque::new();
        assert_eq!(ring_push(&mut q, vec![0.0; 8], 0), 8);
        assert!(q.is_empty());
    }

    /// Pull the next `Feed` payload off a router channel, failing the test on
    /// anything else (Finalize/Cancel or a closed/empty channel).
    fn expect_feed(rx: &mpsc::Receiver<StreamCmd>) -> Vec<f32> {
        match rx.try_recv() {
            Ok(StreamCmd::Feed(pcm)) => pcm,
            Ok(_) => panic!("expected a Feed command"),
            Err(e) => panic!("expected a Feed command, channel state: {e}"),
        }
    }

    fn expect_empty(rx: &mpsc::Receiver<StreamCmd>) {
        assert!(
            matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "expected no further commands"
        );
    }

    #[test]
    fn stream_router_parks_closed_feeds_and_replays_them_first_on_open() {
        let router = StreamRouter::new();
        router.feed(&[0.0; 4]);
        router.feed(&[1.0; 4]);
        assert!(!router.is_open());

        let rx = router.open();
        assert_eq!(expect_feed(&rx), vec![0.0; 4]);
        assert_eq!(expect_feed(&rx), vec![1.0; 4]);
        expect_empty(&rx);

        // A feed after open lands after the replay, never before it.
        router.feed(&[2.0; 4]);
        assert_eq!(expect_feed(&rx), vec![2.0; 4]);
        expect_empty(&rx);
    }

    #[test]
    fn stream_router_pre_buffer_drain_leads_replay_order() {
        let router = StreamRouter::new();
        // The arm-time pre-buffer drain is fed first, then the armed chunks'
        // own frames — all while the channel is still closed.
        router.feed(&[9.0; 8]);
        router.feed(&[1.0; 4]);
        router.feed(&[2.0; 4]);

        let rx = router.open();
        assert_eq!(expect_feed(&rx), vec![9.0; 8], "drain chunk replays first");
        assert_eq!(expect_feed(&rx), vec![1.0; 4]);
        assert_eq!(expect_feed(&rx), vec![2.0; 4]);
        expect_empty(&rx);
    }

    #[test]
    fn stream_router_begin_session_drops_stale_parked_audio() {
        let router = StreamRouter::new();
        // Session N frames park while the channel is closed.
        router.feed(&[9.0; 8]);

        // The next session arms: the parked audio from session N must die.
        router.begin_session();
        router.feed(&[1.0; 4]);
        router.feed(&[2.0; 4]);

        let rx = router.open();
        assert_eq!(expect_feed(&rx), vec![1.0; 4]);
        assert_eq!(expect_feed(&rx), vec![2.0; 4]);
        expect_empty(&rx);
    }

    #[test]
    fn stream_router_take_clears_parked_audio() {
        let router = StreamRouter::new();
        router.feed(&[0.0; 4]);
        // Stopping before start_stream: no sender exists yet, and the parked
        // audio must not survive into the next session's channel.
        assert!(router.take().is_none());

        router.feed(&[1.0; 4]);
        router.begin_session();
        let rx = router.open();
        expect_empty(&rx);
    }

    #[test]
    fn stream_router_parked_cap_drops_oldest() {
        let router = StreamRouter::new();
        // One chunk exactly at the cap, then one more sample: the whole
        // oldest chunk is evicted (chunk-granular, like the worker's buffer).
        router.feed(&[0.0; MAX_PENDING_STREAM_SAMPLES]);
        router.feed(&[1.0]);

        let rx = router.open();
        assert_eq!(expect_feed(&rx), vec![1.0]);
        expect_empty(&rx);
    }

    /// Concurrency regression for the replay-ordering invariant: a fast-path
    /// feed that observes `open == true` must never land between — or ahead
    /// of — the replayed parked frames. Thread A opens the route; thread B
    /// spins until it sees the route open, then feeds immediately (the
    /// earliest a fast-path feed can race the replay). Under the current
    /// implementation `open()` holds the `tx` slot while replaying, so B's
    /// feed blocks on that mutex and lands after every replayed frame. Under
    /// a flip-before-drain mutation, B's early sends would either hit a
    /// `None` slot and vanish (the drain below comes up short) or interleave
    /// ahead of the parked chunks (the order assertions fail).
    #[test]
    fn stream_router_concurrent_fast_path_never_interleaves_replay() {
        let router = Arc::new(StreamRouter::new());
        const PARKED: usize = 8;
        const LATE: usize = 4;

        // Distinguishable parked chunks: chunk i carries the value i.
        for i in 0..PARKED {
            router.feed(&[i as f32; 4]);
        }
        assert!(!router.is_open());

        let opener = {
            let router = Arc::clone(&router);
            thread::spawn(move || router.open())
        };
        let feeder = {
            let router = Arc::clone(&router);
            thread::spawn(move || {
                // CI-friendly spin: yield-poll until the route is visibly
                // open, bounded so a regression fails fast instead of
                // hanging the suite.
                let deadline = Instant::now() + Duration::from_secs(5);
                while !router.is_open() {
                    assert!(
                        Instant::now() < deadline,
                        "router never opened within 5s; the opener thread stalled"
                    );
                    thread::yield_now();
                }
                for i in 0..LATE {
                    router.feed(&[(100 + i) as f32; 4]);
                }
            })
        };

        let rx = opener.join().expect("opener thread panicked");
        feeder.join().expect("feeder thread panicked");

        // Drain exactly PARKED + LATE Feed commands, bounded so a missing
        // send fails fast instead of hanging CI.
        let mut received: Vec<Vec<f32>> = Vec::new();
        for _ in 0..PARKED + LATE {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(StreamCmd::Feed(pcm)) => received.push(pcm),
                Ok(_) => panic!("expected a Feed command, got finalize/cancel"),
                Err(e) => panic!(
                    "expected {} Feed commands, channel ended early after {}: {e}",
                    PARKED + LATE,
                    received.len()
                ),
            }
        }
        expect_empty(&rx);

        // (1) Every parked chunk replays first, in FIFO feed order.
        for (i, pcm) in received[..PARKED].iter().enumerate() {
            assert_eq!(
                pcm,
                &vec![i as f32; 4],
                "parked chunk {i} out of order: replayed frames must lead, FIFO"
            );
        }
        // (2) Every fast-path chunk lands strictly after ALL parked chunks.
        for (i, pcm) in received[PARKED..].iter().enumerate() {
            assert_eq!(
                pcm,
                &vec![(100 + i) as f32; 4],
                "fast-path chunk {i} out of order: it must follow every parked chunk"
            );
        }
        // (3) Total is exact: nothing vanished into a None slot (the drain
        // loop above would have failed early) and nothing extra appeared
        // (expect_empty).
    }

    #[test]
    fn resolve_stream_model_id_all_branches() {
        use StreamModelResolution::{Batch, RetryLoad, Stream};
        // No dedicated model configured: batch is intended, whatever is loaded.
        assert_eq!(resolve_stream_model_id(None, "", false), Batch);
        assert_eq!(resolve_stream_model_id(Some("parakeet"), "", true), Batch);
        // Happy path: id resolved, loaded, AND matches the configured model.
        assert_eq!(
            resolve_stream_model_id(Some("kroko"), "kroko", true),
            Stream
        );
        // Foreign load racing the RetryLoad window: never stream with the
        // wrong model — retry the configured load instead.
        assert_eq!(
            resolve_stream_model_id(Some("other-model"), "kroko", true),
            RetryLoad
        );
        // Idle-unload cleared the id, or the id dangles without a load.
        assert_eq!(resolve_stream_model_id(None, "kroko", false), RetryLoad);
        assert_eq!(
            resolve_stream_model_id(Some("kroko"), "kroko", false),
            RetryLoad
        );
        // Empty-string id counts as unresolved.
        assert_eq!(resolve_stream_model_id(Some(""), "kroko", true), RetryLoad);
    }

    fn languages(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| (*code).to_string()).collect()
    }

    #[test]
    fn stream_word_timings_flags_committed_then_tentative() {
        let word = |text: &str, start: u64| crate::sherpa::protocol::WordTiming {
            text: text.to_string(),
            start_ms: start,
            end_ms: None,
        };
        let timings = stream_word_timings(
            &[word("hello", 100), word("world", 300)],
            &[word("how", 700)],
        );
        assert_eq!(
            timings
                .iter()
                .map(|w| (w.text.as_str(), w.start_ms, w.tentative))
                .collect::<Vec<_>>(),
            [
                ("hello", 100, false),
                ("world", 300, false),
                ("how", 700, true),
            ]
        );
        // Committed words come first — the flag flips exactly once.
        let flip_positions = timings
            .windows(2)
            .position(|pair| pair[0].tentative != pair[1].tentative);
        assert_eq!(flip_positions, Some(1));
    }

    #[test]
    fn stream_word_timings_empty_is_empty() {
        assert!(stream_word_timings(&[], &[]).is_empty());
    }

    #[test]
    fn normal_hosts_preserve_every_transcribe_accelerator_setting() {
        for setting in [
            TranscribeAcceleratorSetting::Auto,
            TranscribeAcceleratorSetting::Cpu,
            TranscribeAcceleratorSetting::Gpu,
        ] {
            assert_eq!(effective_transcribe_accelerator(setting, false), setting);
        }
        assert_eq!(
            available_transcribe_accelerators(false),
            ["auto", "cpu", "gpu"]
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAcceleratorSetting::Auto, false),
            Backend::Auto
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAcceleratorSetting::Cpu, false),
            Backend::Cpu
        );
        assert_eq!(
            select_transcribe_backend_for_host(TranscribeAcceleratorSetting::Gpu, false),
            Backend::Auto
        );
    }

    #[test]
    fn emulated_x64_on_arm64_forces_every_transcribe_setting_to_cpu() {
        for setting in [
            TranscribeAcceleratorSetting::Auto,
            TranscribeAcceleratorSetting::Cpu,
            TranscribeAcceleratorSetting::Gpu,
        ] {
            assert_eq!(
                effective_transcribe_accelerator(setting, true),
                TranscribeAcceleratorSetting::Cpu
            );
            assert_eq!(
                select_transcribe_backend_for_host(setting, true),
                Backend::Cpu
            );
        }
        assert_eq!(available_transcribe_accelerators(true), ["cpu"]);
    }

    #[test]
    fn optional_text_transform_falls_back_to_raw_text_after_panic() {
        let raw = "原始轉錄。".to_string();
        let result = fail_open_text_transform(raw.clone(), |_| {
            panic!("simulated optional cleanup failure")
        });

        assert_eq!(result, raw);
    }

    #[test]
    fn transcribe_cpp_run_plan_maps_chinese_variants() {
        let plan = transcribe_cpp_run_plan(false, "zh-Hant", &languages(&["zh"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("zh"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_skips_english_translation() {
        let plan = transcribe_cpp_run_plan(true, "en", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("en"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_translates_supported_non_english() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Translate));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language.as_deref(), Some("en"));
    }

    #[test]
    fn transcribe_cpp_run_plan_requires_model_translation_support() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), false);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn fuzzy_correction_is_skipped_exactly_when_vocabulary_was_sent() {
        let settings = AppSettings {
            selected_language: "en".to_string(),
            custom_words: vec!["Handy".to_string()],
            ..Default::default()
        };
        let evidence = OutputLanguageEvidence::UserSelected("en".to_string());
        let supported = languages(&["en"]);

        // The model was already prompted with the term: leave its output alone.
        let prompted = post_process_transcription_text(
            "i use handy every day".to_string(),
            &settings,
            true,
            &evidence,
            &supported,
        );
        assert_eq!(prompted, "i use handy every day");

        // No vocabulary sent: the fuzzy post-correction fixes the casing.
        let corrected = post_process_transcription_text(
            "i use handy every day".to_string(),
            &settings,
            false,
            &evidence,
            &supported,
        );
        assert_eq!(corrected, "i use Handy every day");
    }

    #[test]
    fn custom_words_read_back_are_not_a_transcript() {
        let words = [
            "Handy",
            "Qwen",
            "VRAM",
            "Claude",
            "Opus",
            "Codex",
            "GPT-6.1 Sol",
        ]
        .map(String::from);

        // The shapes Qwen3-ASR returned for recordings of room noise (#2498).
        for echo in [
            "Handy Qwen VRAM Claude Opus Codex GPT-6.1 Sol.",
            "手 Handy Qwen VRAM Claude Opus Codex GPT-6.1 Sol.",
            // Only the end of the list, as with a long one.
            "Claude Opus Codex GPT-6.1 Sol",
            // With a word of its own in front.
            "Ich bin ein Handy Qwen VRAM Claude Opus Codex GPT-6.1 Sol",
        ] {
            assert!(echoes_vocabulary(echo, &words), "{echo}");
        }

        for speech in [
            "",
            "Okay.",
            "I asked Claude to compare Opus and Codex on my Handy fork.",
            // Too few of them to tell from someone saying them.
            "Claude Opus",
            "GPT-6.1 Sol",
            // Not the order of the list.
            "Codex, Opus, Claude",
        ] {
            assert!(!echoes_vocabulary(speech, &words), "{speech}");
        }
        assert!(!echoes_vocabulary("Handy Qwen VRAM", &[]));
    }

    #[test]
    fn unapplied_transcribe_cpp_language_is_not_output_evidence() {
        let settings = AppSettings {
            selected_language: "en".to_string(),
            ..Default::default()
        };
        let supported = languages(&[]);
        let plan = transcribe_cpp_run_plan(false, "en", &supported, false);

        assert_eq!(plan.language, None);
        assert_eq!(
            resolve_output_language_evidence(
                &settings,
                plan.language.as_deref(),
                &supported,
                false,
            ),
            OutputLanguageEvidence::Unknown
        );
    }

    #[test]
    fn translated_output_is_treated_as_english() {
        let settings = AppSettings {
            selected_language: "pt".to_string(),
            ..Default::default()
        };

        let evidence = resolve_output_language_evidence(
            &settings,
            Some("pt"),
            &languages(&["en", "pt"]),
            true,
        );

        assert_eq!(evidence, OutputLanguageEvidence::TranslatedToEnglish);
    }

    #[test]
    fn norwegian_alias_is_recorded_as_user_selected_evidence() {
        let settings = AppSettings {
            selected_language: "no".to_string(),
            ..Default::default()
        };

        let evidence =
            resolve_output_language_evidence(&settings, Some("nb"), &languages(&["nb"]), false);

        assert_eq!(
            evidence,
            OutputLanguageEvidence::UserSelected("nb".to_string())
        );
    }

    #[test]
    fn portuguese_transcription_does_not_use_english_ui_filler_words() {
        let settings = AppSettings {
            app_language: "en".to_string(),
            selected_language: "pt-BR".to_string(),
            ..Default::default()
        };
        let supported = languages(&["en", "pt"]);
        let evidence = resolve_output_language_evidence(&settings, Some("pt"), &supported, false);

        let result = post_process_transcription_text(
            "eu vi um carro".to_string(),
            &settings,
            false,
            &evidence,
            &supported,
        );

        assert_eq!(
            evidence,
            OutputLanguageEvidence::UserSelected("pt".to_string())
        );
        assert_eq!(result, "eu vi um carro");
    }

    #[test]
    fn auto_language_without_detection_skips_gated_filler_removal() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };
        let evidence =
            resolve_output_language_evidence(&settings, None, &languages(&["en", "pt"]), false);

        // Too short for a reliable text detection, so the gated "um" must
        // survive; the universal "uhm" is removed regardless.
        let result = post_process_transcription_text(
            "um uhm ok".to_string(),
            &settings,
            false,
            &evidence,
            &languages(&["en", "pt"]),
        );

        assert_eq!(evidence, OutputLanguageEvidence::Unknown);
        assert_eq!(result, "um ok");
    }

    #[test]
    fn unknown_evidence_with_confident_text_detection_removes_gated_fillers() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };

        let result = post_process_transcription_text(
            "um so the weather forecast said it would probably rain throughout the whole weekend"
                .to_string(),
            &settings,
            false,
            &OutputLanguageEvidence::Unknown,
            &languages(&["en", "pt", "es", "de"]),
        );

        assert_eq!(
            result,
            "so the weather forecast said it would probably rain throughout the whole weekend"
        );
    }

    #[test]
    fn unknown_evidence_with_portuguese_text_preserves_um() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };

        let result = post_process_transcription_text(
            "eu vi um carro na rua ontem de manhã quando fui ao mercado".to_string(),
            &settings,
            false,
            &OutputLanguageEvidence::Unknown,
            &languages(&["en", "pt", "es", "de"]),
        );

        assert_eq!(
            result,
            "eu vi um carro na rua ontem de manhã quando fui ao mercado"
        );
    }

    #[test]
    fn model_detected_language_upgrades_unknown_evidence_only() {
        assert_eq!(
            with_model_detected_language(OutputLanguageEvidence::Unknown, Some("en".to_string())),
            OutputLanguageEvidence::ModelDetected("en".to_string())
        );
        assert_eq!(
            with_model_detected_language(OutputLanguageEvidence::Unknown, Some("auto".to_string())),
            OutputLanguageEvidence::Unknown
        );
        assert_eq!(
            with_model_detected_language(OutputLanguageEvidence::Unknown, None),
            OutputLanguageEvidence::Unknown
        );
        assert_eq!(
            with_model_detected_language(
                OutputLanguageEvidence::UserSelected("pt".to_string()),
                Some("en".to_string())
            ),
            OutputLanguageEvidence::UserSelected("pt".to_string())
        );
    }

    #[test]
    fn auto_language_uses_single_language_model_as_evidence() {
        let settings = AppSettings {
            selected_language: "auto".to_string(),
            ..Default::default()
        };

        let evidence =
            resolve_output_language_evidence(&settings, None, &languages(&["en"]), false);

        assert_eq!(
            evidence,
            OutputLanguageEvidence::ModelConstrained("en".to_string())
        );
    }

    #[test]
    fn unsupported_explicit_language_uses_model_fallback_as_evidence() {
        let settings = AppSettings {
            selected_language: "pt".to_string(),
            ..Default::default()
        };

        let evidence = resolve_output_language_evidence(
            &settings,
            Some("en"),
            &languages(&["en", "de"]),
            false,
        );

        assert_eq!(
            evidence,
            OutputLanguageEvidence::ModelConstrained("en".to_string())
        );
    }

    #[test]
    fn ignored_user_language_is_not_output_evidence() {
        let settings = AppSettings {
            // Parakeet V3 ignores language hints and auto-detects even when a
            // selection from the previously active model remains persisted.
            selected_language: "en".to_string(),
            ..Default::default()
        };
        let supported = languages(&["en", "de", "pt"]);

        let evidence = resolve_output_language_evidence(&settings, None, &supported, false);
        assert_eq!(evidence, OutputLanguageEvidence::Unknown);

        let result = post_process_transcription_text(
            "eu vi um carro".to_string(),
            &settings,
            false,
            &evidence,
            &supported,
        );
        assert_eq!(result, "eu vi um carro");
    }

    #[test]
    fn non_chinese_output_is_never_converted() {
        let settings = AppSettings {
            chinese_script: ChineseScript::Traditional,
            ..Default::default()
        };
        for evidence in [
            OutputLanguageEvidence::ModelDetected("ja".to_string()),
            OutputLanguageEvidence::UserSelected("en".to_string()),
            OutputLanguageEvidence::TranslatedToEnglish,
        ] {
            let result = post_process_transcription_text(
                "学校に行きます".to_string(),
                &settings,
                false,
                &evidence,
                &languages(&["zh", "ja", "en"]),
            );

            assert_eq!(result, "学校に行きます", "{evidence:?}");
        }
    }

    #[test]
    fn auto_detected_chinese_text_is_converted() {
        let settings = AppSettings {
            chinese_script: ChineseScript::Simplified,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let result = post_process_transcription_text(
            "我們今天下午一起去學校圖書館看書，然後再去吃晚飯。".to_string(),
            &settings,
            false,
            &OutputLanguageEvidence::Unknown,
            &languages(&["zh", "en", "ja"]),
        );

        assert_eq!(result, "我们今天下午一起去学校图书馆看书，然后再去吃晚饭。");
    }

    #[test]
    fn mixed_chinese_english_detected_as_english_is_converted() {
        // #2239: Whisper tags mixed Mandarin/English runs as English.
        let settings = AppSettings {
            chinese_script: ChineseScript::Traditional,
            filler_word_removal_enabled: false,
            ..Default::default()
        };
        let result = post_process_transcription_text(
            "欸我跟你说，我今天早上本来想要去咖啡厅工作，结果一打开电脑就发现，Oh my god, I forgot to charge my laptop last night.".to_string(),
            &settings,
            false,
            &OutputLanguageEvidence::ModelDetected("en".to_string()),
            &languages(&["zh", "en", "ja"]),
        );

        assert_eq!(
            result,
            "欸我跟你說，我今天早上本來想要去咖啡廳工作，結果一打開電腦就發現，Oh my god, I forgot to charge my laptop last night."
        );
    }

    #[test]
    fn preview_converts_mixed_text_but_not_japanese() {
        let preview =
            PreviewScript::new(ChineseScript::Traditional, &OutputLanguageEvidence::Unknown);
        assert_eq!(
            preview.convert("我跟你说，", "I forgot my laptop"),
            ("我跟你說，".to_string(), "I forgot my laptop".to_string())
        );
        assert_eq!(
            preview.convert("学校に", "行きます"),
            ("学校に".to_string(), "行きます".to_string())
        );
    }

    #[test]
    fn punctuation_only_transcript_is_treated_as_empty() {
        let settings = AppSettings {
            selected_language: "en".to_string(),
            ..Default::default()
        };
        let supported = languages(&["en"]);
        let evidence = OutputLanguageEvidence::UserSelected("en".to_string());

        // A short noise clip is zero-padded to 1.25s and Whisper often
        // returns "." or "?" for it; that is not speech, so it must paste
        // nothing (post-processing and history see the empty string too).
        let lone_period = post_process_transcription_text(
            ".".to_string(),
            &settings,
            false,
            &evidence,
            &supported,
        );
        assert_eq!(lone_period, "");

        let punctuation_only = post_process_transcription_text(
            "?! ... ,".to_string(),
            &settings,
            false,
            &evidence,
            &supported,
        );
        assert_eq!(punctuation_only, "");

        // The guard keys on any alphanumeric character, so CJK output without
        // ASCII letters or digits is never dropped.
        let cjk = post_process_transcription_text(
            "你好".to_string(),
            &settings,
            false,
            &evidence,
            &supported,
        );
        assert_eq!(cjk, "你好");
    }

    // ── Slot watchdog tests: these exercise the pure mutex/condvar state
    // without constructing a full TranscriptionManager (which requires an
    // AppHandle). The same primitives are used by `try_acquire_transcribing_slot`.

    /// A held-too-long `is_transcribing` slot is force-released by the next
    /// waiter so a wedged worker cannot block transcription forever.
    #[test]
    fn transcription_slot_force_releases_after_watchdog_threshold() {
        use parking_lot::{Condvar as ParkingLotCondvar, Mutex as ParkingLotMutex};

        let flag = Arc::new(ParkingLotMutex::new(false));
        let since = Arc::new(ParkingLotMutex::new(None::<Instant>));
        let condvar = Arc::new(ParkingLotCondvar::new());

        // Simulate a transcription that grabbed the slot long ago and vanished.
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(Instant::now() - TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER);
        }

        // A waiter should observe the stale hold, force-release it, and acquire.
        let wait_start = Instant::now();
        let deadline = wait_start + Duration::from_secs(30);
        let mut is_transcribing = flag.lock();
        while *is_transcribing {
            let held_for = {
                let guard = since.lock();
                guard
                    .as_ref()
                    .copied()
                    .map(|s| Instant::now().duration_since(s))
            };
            if held_for.map_or(false, |d| d >= TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER) {
                *is_transcribing = false;
                *since.lock() = None;
                condvar.notify_all();
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for slot");
            }
            let slice = remaining.min(Duration::from_millis(100));
            condvar.wait_for(&mut is_transcribing, slice);
        }
        *is_transcribing = true;
        *since.lock() = Some(Instant::now());
        drop(is_transcribing);

        // Slot acquired; clean it up.
        {
            let mut g = flag.lock();
            *g = false;
            *since.lock() = None;
            condvar.notify_all();
        }
    }

    /// If a model load never finishes, the `is_loading` wait eventually times
    /// out, clears the flag, and returns `ModelNotLoaded` rather than hanging.
    /// This test uses a shortened timeout so it does not run for 60 seconds.
    #[test]
    fn is_loading_wait_returns_model_not_loaded_after_timeout() {
        let is_loading = Arc::new(std::sync::Mutex::new(true));
        let condvar = Arc::new(std::sync::Condvar::new());

        let mut guard = is_loading.lock().unwrap();
        let wait_start = Instant::now();
        let mut timed_out = false;
        // Use a short test timeout so this remains a unit test; the production
        // constant is 60s, which is intentionally too long to exercise here.
        let test_timeout = Duration::from_millis(250);
        while *guard {
            if wait_start.elapsed() >= test_timeout {
                *guard = false;
                condvar.notify_all();
                timed_out = true;
                break;
            }
            let result = condvar
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap();
            guard = result.0;
        }

        assert!(timed_out, "expected the is_loading wait to time out");
        assert!(!*guard, "is_loading should have been cleared on timeout");
    }

    /// Dropping a guard whose slot was already force-released by a later owner
    /// must not clear the new owner's flag or overwrite its timestamp.
    #[test]
    fn stale_transcribing_guard_drop_does_not_clobber_new_owner() {
        use parking_lot::{Condvar as ParkingLotCondvar, Mutex as ParkingLotMutex};

        let flag = Arc::new(ParkingLotMutex::new(false));
        let since = Arc::new(ParkingLotMutex::new(None::<Instant>));
        let condvar = Arc::new(ParkingLotCondvar::new());

        // Owner A acquires the slot and stores its timestamp.
        let a_acquired_at = Instant::now();
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(a_acquired_at);
        }
        let a_guard = TranscribingGuard {
            flag: flag.clone(),
            timestamp: since.clone(),
            condvar: condvar.clone(),
            acquired_at: a_acquired_at,
        };
        // Keep A's guard alive by moving it into a variable that outlives B.
        let _a_holder = a_guard;

        // Simulate the slot being force-released by setting the timestamp to an
        // old instant, then a new owner B acquires the slot with a fresh timestamp.
        let b_acquired_at = Instant::now() - Duration::from_secs(5);
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(b_acquired_at);
        }

        // Drop owner A's stale guard.
        drop(_a_holder);

        // Owner B's slot must still be held and the timestamp must not be clobbered.
        let flag_after = *flag.lock();
        let since_after = *since.lock();
        assert!(flag_after, "stale TranscribingGuard drop cleared the slot");
        assert_eq!(
            since_after,
            Some(b_acquired_at),
            "stale TranscribingGuard drop overwrote the new owner's timestamp"
        );

        // Clean up.
        {
            let mut g = flag.lock();
            *g = false;
            *since.lock() = None;
            condvar.notify_all();
        }
    }

    #[test]
    fn slot_force_releases_on_wait_timeout_then_acquires() {
        let flag = Arc::new(ParkingLotMutex::new(false));
        let since = Arc::new(ParkingLotMutex::new(None::<Instant>));
        let condvar = Arc::new(ParkingLotCondvar::new());

        // Simulate a transcription that grabbed the slot 5s ago. The inner 60s
        // watchdog cannot fire during a 30s wait, but the outer
        // FORCE_RELEASE_ON_OWN_TIMEOUT path (>=30s held at timeout) will fire
        // at the 30s deadline (held = 35s) and let us acquire the slot.
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(Instant::now() - Duration::from_secs(5));
        }

        let guard = TranscribingGuard {
            flag: flag.clone(),
            timestamp: since.clone(),
            condvar: condvar.clone(),
            acquired_at: Instant::now(),
        };

        // Helper mirrors try_acquire_transcribing_slot's timeout branch.
        let acquired =
            try_acquire_test_slot(&flag, &since, &condvar, Duration::from_secs(30), || false);

        assert!(
            acquired.is_some(),
            "should acquire via the outer FORCE_RELEASE_ON_OWN_TIMEOUT path"
        );
        let new_guard = acquired.unwrap();
        assert!(*flag.lock(), "slot should be held by the new guard");
        assert_eq!(*since.lock(), Some(new_guard.acquired_at));

        // Clean up: drop old guard then new guard.
        drop(guard);
        drop(new_guard);
        {
            let mut g = flag.lock();
            *g = false;
            *since.lock() = None;
            condvar.notify_all();
        }
    }

    #[test]
    fn slot_returns_busy_if_retaken_after_force_release() {
        let flag = Arc::new(ParkingLotMutex::new(false));
        let since = Arc::new(ParkingLotMutex::new(None::<Instant>));
        let condvar = Arc::new(ParkingLotCondvar::new());

        // First stale owner held for 31s.
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(Instant::now() - Duration::from_secs(31));
        }

        // A second owner retakes the slot inside the on_force_release hook.
        // Because the helper drops its lock before invoking the hook, this
        // second owner can acquire the same outer lock, set the flag, and
        // release it. When the helper re-acquires the lock, the slot is busy
        // and the helper returns None.
        let second_owner_timestamp = Instant::now();
        let flag_for_hook = flag.clone();
        let since_for_hook = since.clone();
        let b_took = Arc::new(ParkingLotMutex::new(false));
        let b_took_for_hook = b_took.clone();

        let acquired = try_acquire_test_slot_with_hook(
            &flag,
            &since,
            &condvar,
            Duration::from_millis(10),
            || false,
            || {
                let mut g = flag_for_hook.lock();
                *g = true;
                *since_for_hook.lock() = Some(second_owner_timestamp);
                *b_took_for_hook.lock() = true;
                // g drops here, releasing the lock.
            },
        );

        assert!(*b_took.lock(), "second owner should have retaken the slot");
        assert!(
            acquired.is_none(),
            "should return busy when another owner retakes the slot after force-release"
        );

        // Clean up.
        {
            let mut g = flag.lock();
            *g = false;
            *since.lock() = None;
            condvar.notify_all();
        }
    }

    #[test]
    fn background_watchdog_force_releases_idle_held_slot() {
        let flag = Arc::new(ParkingLotMutex::new(false));
        let since = Arc::new(ParkingLotMutex::new(None::<Instant>));
        let condvar = Arc::new(ParkingLotCondvar::new());

        // Stale owner held for 70s.
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(Instant::now() - Duration::from_secs(70));
        }

        check_and_force_release_test_slot(&flag, &since, &condvar);

        assert!(!*flag.lock(), "watchdog should clear the stale slot");
        assert_eq!(*since.lock(), None);
    }

    #[test]
    fn stale_guard_drop_after_background_force_release_is_noop() {
        let flag = Arc::new(ParkingLotMutex::new(false));
        let since = Arc::new(ParkingLotMutex::new(None::<Instant>));
        let condvar = Arc::new(ParkingLotCondvar::new());

        // Owner A acquires the slot.
        let a_acquired_at = Instant::now();
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(a_acquired_at);
        }
        let a_guard = TranscribingGuard {
            flag: flag.clone(),
            timestamp: since.clone(),
            condvar: condvar.clone(),
            acquired_at: a_acquired_at,
        };

        // Background watchdog force-releases A's slot.
        check_and_force_release_test_slot(&flag, &since, &condvar);

        // New owner B acquires with a fresh timestamp.
        let b_acquired_at = Instant::now();
        {
            let mut g = flag.lock();
            *g = true;
            *since.lock() = Some(b_acquired_at);
            condvar.notify_all();
        }

        // Dropping the stale A guard must not clobber B.
        drop(a_guard);
        assert!(
            *flag.lock(),
            "stale guard drop should not clear the active slot"
        );
        assert_eq!(
            *since.lock(),
            Some(b_acquired_at),
            "stale guard drop should not overwrite the new owner's timestamp"
        );

        // Clean up.
        {
            let mut g = flag.lock();
            *g = false;
            *since.lock() = None;
            condvar.notify_all();
        }
    }

    /// Helpers for the slot-recovery tests above. They mirror the production
    /// logic in `try_acquire_transcribing_slot` and
    /// `check_and_force_release_transcribing_slot` but do not need an AppHandle.
    fn try_acquire_test_slot(
        flag: &Arc<ParkingLotMutex<bool>>,
        since: &Arc<ParkingLotMutex<Option<Instant>>>,
        condvar: &Arc<ParkingLotCondvar>,
        max_wait: Duration,
        cancel_check: impl Fn() -> bool,
    ) -> Option<TranscribingGuard> {
        try_acquire_test_slot_with_hook(flag, since, condvar, max_wait, cancel_check, || {})
    }

    fn try_acquire_test_slot_with_hook(
        flag: &Arc<ParkingLotMutex<bool>>,
        since: &Arc<ParkingLotMutex<Option<Instant>>>,
        condvar: &Arc<ParkingLotCondvar>,
        max_wait: Duration,
        cancel_check: impl Fn() -> bool,
        on_force_release: impl FnMut(),
    ) -> Option<TranscribingGuard> {
        let wait_start = Instant::now();
        let deadline = wait_start + max_wait;
        let mut force_released_once = false;
        let mut on_force_release = on_force_release;

        let mut is_transcribing = flag.lock();
        while *is_transcribing {
            let held_for = {
                let guard = since.lock();
                guard
                    .as_ref()
                    .copied()
                    .map(|s| Instant::now().duration_since(s))
            };

            // Inner watchdog: force-release if the owner has held far too long.
            if held_for.map_or(false, |d| d >= TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER) {
                *is_transcribing = false;
                *since.lock() = None;
                condvar.notify_all();
            }

            if cancel_check() {
                return None;
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Outer recovery: this waiter's own timeout has expired. If the
                // slot has been held for at least the wait timeout, force-release
                // it once and retry acquisition.
                if !force_released_once
                    && held_for.map_or(false, |d| {
                        d >= TRANSCRIBING_SLOT_FORCE_RELEASE_ON_OWN_TIMEOUT
                    })
                {
                    *is_transcribing = false;
                    *since.lock() = None;
                    condvar.notify_all();
                    force_released_once = true;
                    drop(is_transcribing);
                    on_force_release();
                    is_transcribing = flag.lock();
                    continue;
                }
                return None;
            }

            let slice = remaining.min(Duration::from_millis(100));
            let timed_out = condvar.wait_for(&mut is_transcribing, slice).timed_out();
            if timed_out && cancel_check() {
                return None;
            }
        }

        let acquired_at = Instant::now();
        *is_transcribing = true;
        *since.lock() = Some(acquired_at);
        drop(is_transcribing);

        Some(TranscribingGuard {
            flag: flag.clone(),
            timestamp: since.clone(),
            condvar: condvar.clone(),
            acquired_at,
        })
    }

    fn check_and_force_release_test_slot(
        flag: &Arc<ParkingLotMutex<bool>>,
        since: &Arc<ParkingLotMutex<Option<Instant>>>,
        condvar: &Arc<ParkingLotCondvar>,
    ) {
        let mut is_transcribing = flag.lock();
        if !*is_transcribing {
            return;
        }
        let held_for = {
            let guard = since.lock();
            guard
                .as_ref()
                .copied()
                .map(|s| Instant::now().duration_since(s))
        };
        if held_for.map_or(false, |d| d >= TRANSCRIBING_SLOT_FORCE_RELEASE_AFTER) {
            *is_transcribing = false;
            *since.lock() = None;
            condvar.notify_all();
        }
    }

    /// A panic inside the model-load thread still clears `is_loading` and wakes
    /// waiters, because the thread's reset guard runs on unwind.
    #[test]
    fn model_load_thread_panic_clears_is_loading() {
        let is_loading = Arc::new(std::sync::Mutex::new(true));
        let condvar = Arc::new(std::sync::Condvar::new());

        let is_loading_clone = is_loading.clone();
        let condvar_clone = condvar.clone();

        std::thread::spawn(move || {
            struct ResetLoadingGuard {
                is_loading: Arc<std::sync::Mutex<bool>>,
                loading_condvar: Arc<std::sync::Condvar>,
            }
            impl Drop for ResetLoadingGuard {
                fn drop(&mut self) {
                    let mut guard = match self.is_loading.lock() {
                        Ok(g) => g,
                        Err(e) => {
                            warn!(
                                "Recovered poisoned is_loading mutex during model-load thread exit"
                            );
                            e.into_inner()
                        }
                    };
                    *guard = false;
                    self.loading_condvar.notify_all();
                }
            }
            let _reset_guard = ResetLoadingGuard {
                is_loading: is_loading_clone,
                loading_condvar: condvar_clone,
            };

            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                panic!("simulated model load panic");
            }))
            .ok();
            // _reset_guard drops here and must clear is_loading.
        });

        // Wait up to a few seconds for the panic thread to finish.
        let mut guard = is_loading.lock().unwrap();
        let wait_start = Instant::now();
        while *guard {
            let result = condvar
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap();
            guard = result.0;
            if wait_start.elapsed() > Duration::from_secs(5) {
                panic!("is_loading was not cleared after model-load panic");
            }
        }

        assert!(!*guard);
    }

    // --- Voice-insert timelines: transcript_spans / join_chunks_with_spans ---

    use crate::voice_insert::splice::{splice_tokens_with_timeline, AnchorTotals, InjectedToken};

    fn word(text: &str, t0_ms: i64, t1_ms: i64) -> Word {
        Word {
            text: text.to_string(),
            t0_ms,
            t1_ms,
            ..Default::default()
        }
    }

    fn timed_transcript(text: &str, words: Vec<Word>) -> Transcript {
        Transcript {
            text: text.to_string(),
            timestamp_kind: TimestampKind::Word,
            words,
            ..Default::default()
        }
    }

    #[test]
    fn transcript_spans_tile_text_with_separators() {
        let transcript = timed_transcript(
            "alpha beta",
            vec![word("alpha", 0, 320), word("beta", 400, 720)],
        );
        let spans = transcript_spans(&transcript, "alpha beta", 0, 0).unwrap();
        assert_eq!(spans.len(), 2);
        // alpha owns its own chars; beta starts at alpha's end — the
        // separator space rides with the following row — and ends at the
        // match cursor. Together the spans tile the whole text.
        assert_eq!(spans[0].char_start, 0);
        assert_eq!(spans[0].char_end, 5);
        assert_eq!(spans[1].char_start, 5);
        assert_eq!(spans[1].char_end, 10);
        assert_eq!(spans.last().unwrap().char_end, "alpha beta".chars().count());
        // Word rows carry the flag the splice's after-the-word rule keys on.
        assert!(spans.iter().all(|span| span.word_granularity));
    }

    #[test]
    fn transcript_spans_apply_audio_and_char_offsets() {
        let transcript =
            timed_transcript("one two", vec![word("one", 0, 300), word("two", 400, 600)]);
        let spans = transcript_spans(&transcript, "one two", 10_000, 40).unwrap();
        // Audio times shift by the chunk start; the first row's char range
        // shifts by the joined-text offset.
        assert_eq!(spans[0].audio_start_ms, 10_000);
        assert_eq!(spans[0].audio_end_ms, 10_300);
        assert_eq!(spans[0].char_start, 40);
        assert_eq!(spans[0].char_end, 43);
        assert_eq!(spans[1].audio_start_ms, 10_400);
        assert_eq!(spans[1].audio_end_ms, 10_600);
        assert_eq!(spans[1].char_start, 43);
        assert_eq!(spans[1].char_end, 47);
    }

    #[test]
    fn transcript_spans_fall_back_to_segments_without_words() {
        let transcript = Transcript {
            text: "one two".to_string(),
            timestamp_kind: TimestampKind::Segment,
            segments: vec![
                Segment {
                    text: "one".to_string(),
                    t0_ms: 0,
                    t1_ms: 1_000,
                    ..Default::default()
                },
                Segment {
                    text: "two".to_string(),
                    t0_ms: 1_000,
                    t1_ms: 2_000,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let spans = transcript_spans(&transcript, "one two", 0, 0).unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[1].audio_start_ms, 1_000);
        assert_eq!(spans[1].audio_end_ms, 2_000);
        assert_eq!(spans[1].char_start, 3);
        assert_eq!(spans[1].char_end, 7);
        // Single-word segment rows are word-granularity too: a press inside
        // their audio resolves after that word.
        assert!(spans.iter().all(|span| span.word_granularity));
    }

    #[test]
    fn transcript_spans_flag_word_vs_segment_rows() {
        // A multi-word segment row keeps interpolation, so it is NOT flagged
        // word-granularity — the after-the-word rule keys on the flag.
        let segments = Transcript {
            text: "one two three".to_string(),
            timestamp_kind: TimestampKind::Segment,
            segments: vec![Segment {
                text: "one two three".to_string(),
                t0_ms: 0,
                t1_ms: 1_000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let spans = transcript_spans(&segments, "one two three", 0, 0).unwrap();
        assert_eq!(spans.len(), 1);
        assert!(!spans[0].word_granularity);
    }

    #[test]
    fn transcript_spans_keeps_unspaced_script_rows_unflagged() {
        // A whole CJK sentence is one whitespace-free row but not one word:
        // unspaced-script rows keep interpolation, so the after-the-word
        // rule must not fire for them.
        let segments = Transcript {
            text: "你好世界这是测试文本".to_string(),
            timestamp_kind: TimestampKind::Segment,
            segments: vec![Segment {
                text: "你好世界这是测试文本".to_string(),
                t0_ms: 0,
                t1_ms: 5_000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let spans = transcript_spans(&segments, "你好世界这是测试文本", 0, 0).unwrap();
        assert_eq!(spans.len(), 1);
        assert!(!spans[0].word_granularity);
    }

    #[test]
    fn transcript_spans_flags_latin_with_fullwidth_punct_and_korean_rows() {
        // The `is_alphanumeric() &&` half of the unspaced-script gate:
        // fullwidth CJK punctuation is unspaced per the regex but is not
        // alphanumeric, so a Latin word followed by it (`OK。`) stays a
        // flagged word row and the after-the-word rule applies. Korean is
        // likewise not in the unspaced-script set (it writes with spaces),
        // so a Korean row stays flagged too.
        for text in ["OK。", "한국어"] {
            let segments = Transcript {
                text: text.to_string(),
                timestamp_kind: TimestampKind::Segment,
                segments: vec![Segment {
                    text: text.to_string(),
                    t0_ms: 0,
                    t1_ms: 1_000,
                    ..Default::default()
                }],
                ..Default::default()
            };
            let spans = transcript_spans(&segments, text, 0, 0).unwrap();
            assert_eq!(spans.len(), 1);
            assert!(spans[0].word_granularity, "row {text:?} must stay flagged");
        }
    }

    #[test]
    fn transcript_spans_none_for_untimed_and_empty_inputs() {
        // Untimed timestamp kind.
        let untimed = Transcript {
            text: "alpha".to_string(),
            timestamp_kind: TimestampKind::None,
            words: vec![word("alpha", 0, 100)],
            ..Default::default()
        };
        assert_eq!(transcript_spans(&untimed, "alpha", 0, 0), None);
        // All-zero times: an untimed family dressed as timed.
        let zeroed = timed_transcript("alpha beta", vec![word("alpha", 0, 0), word("beta", 0, 0)]);
        assert_eq!(transcript_spans(&zeroed, "alpha beta", 0, 0), None);
        // Empty text cannot host any row.
        let timed = timed_transcript("", vec![word("alpha", 0, 100)]);
        assert_eq!(transcript_spans(&timed, "", 0, 0), None);
        // No rows at all.
        let empty = Transcript {
            text: "alpha".to_string(),
            timestamp_kind: TimestampKind::Word,
            ..Default::default()
        };
        assert_eq!(transcript_spans(&empty, "alpha", 0, 0), None);
    }

    #[test]
    fn transcript_spans_none_when_a_row_fails_to_tile() {
        // The timeline disagrees with the text (a rewritten word): the
        // tiling is exact — never a substring search anywhere.
        let mismatched = timed_transcript(
            "alpha beta",
            vec![word("alpha", 0, 320), word("gamma", 400, 720)],
        );
        assert_eq!(transcript_spans(&mismatched, "alpha beta", 0, 0), None);
        // A row past the text's end cannot tile either.
        let overflowing =
            timed_transcript("alpha", vec![word("alpha", 0, 320), word("beta", 400, 720)]);
        assert_eq!(transcript_spans(&overflowing, "alpha", 0, 0), None);
    }

    #[test]
    fn transcript_spans_keep_ends_monotonic_with_positive_width() {
        // TDT emits zero-duration rows and the synthetic times here are
        // non-monotonic: audio ends must stay strictly increasing with
        // positive width regardless.
        let transcript = timed_transcript(
            "a b c",
            vec![word("a", 0, 0), word("b", 100, 100), word("c", 50, 200)],
        );
        let spans = transcript_spans(&transcript, "a b c", 0, 0).unwrap();
        // Zero-duration row → clamped to a 1 ms width.
        assert_eq!(spans[0].audio_start_ms, 0);
        assert_eq!(spans[0].audio_end_ms, 1);
        for pair in spans.windows(2) {
            assert!(
                pair[1].audio_start_ms >= pair[0].audio_end_ms,
                "start {} before previous end {}",
                pair[1].audio_start_ms,
                pair[0].audio_end_ms
            );
            assert!(pair[1].audio_end_ms > pair[1].audio_start_ms);
        }
    }

    #[test]
    fn transcript_spans_skip_blank_rows() {
        let transcript = timed_transcript(
            "alpha beta",
            vec![
                word("alpha", 0, 320),
                word("", 100, 150),
                word("  ", 350, 360),
                word("beta", 400, 720),
            ],
        );
        let spans = transcript_spans(&transcript, "alpha beta", 0, 0).unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[1].char_start, 5);
        assert_eq!(spans[1].char_end, 10);
        assert_eq!(spans[1].audio_start_ms, 400);
        assert_eq!(spans[1].audio_end_ms, 720);
    }

    #[test]
    fn single_transcript_join_yields_word_spans_and_identical_text() {
        let transcript = timed_transcript(
            "alpha beta",
            vec![word("alpha", 0, 320), word("beta", 400, 720)],
        );
        let (text, _language, spans) = join_chunks_with_spans(vec![(transcript, (0, 0))]);
        // The single transcript passes through byte-identical…
        assert_eq!(text, "alpha beta");
        // …and now also yields per-word spans instead of None.
        let spans = spans.expect("word spans for a timed single transcript");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].audio_end_ms, 320);
        assert_eq!(spans[1].char_end, 10);
    }

    #[test]
    fn voice_insert_pause_press_lands_after_the_gap() {
        // Regression: a press fired during the long pause before "delta"
        // used to land at its linear audio fraction (inside "alpha"); the
        // per-word timeline pins it to the separator before "delta".
        let transcript = timed_transcript(
            "alpha beta gamma delta epsilon",
            vec![
                word("alpha", 0, 320),
                word("beta", 400, 720),
                word("gamma", 800, 1_120),
                word("delta", 19_000, 19_320),
                word("epsilon", 19_400, 19_800),
            ],
        );
        let (_text, _, spans) = join_chunks_with_spans(vec![(transcript, (0, 0))]);
        let timeline = spans.map(|spans| ChunkTimeline { spans }).unwrap();
        let totals = AnchorTotals {
            total_chars: 0,
            total_ms: 0,
            total_clip_ms: Some(20_000),
            leading_pad_ms: 0,
        };
        let tokens = [InjectedToken {
            text: "[[T]]".to_string(),
            chars_anchor: 0,
            ms_anchor: 0,
            clip_anchor_ms: Some(1_300),
            stream_anchor_ms: None,
        }];
        let out = splice_tokens_with_timeline(
            "alpha beta gamma delta epsilon",
            &tokens,
            &totals,
            Some(&timeline),
        );
        assert_eq!(out, "alpha beta gamma [[T]] delta epsilon");
    }

    #[test]
    fn voice_insert_unspaced_script_press_interpolates_proportionally() {
        // A press inside a whole-sentence CJK segment must interpolate
        // proportionally (as before the word-granularity flag), not jump to
        // the segment's end: 2000/5000 → char 4 of the 10-char row.
        let transcript = Transcript {
            text: "你好世界这是测试文本".to_string(),
            timestamp_kind: TimestampKind::Segment,
            segments: vec![Segment {
                text: "你好世界这是测试文本".to_string(),
                t0_ms: 0,
                t1_ms: 5_000,
                ..Default::default()
            }],
            ..Default::default()
        };
        let (_text, _, spans) = join_chunks_with_spans(vec![(transcript, (0, 0))]);
        let timeline = spans.map(|spans| ChunkTimeline { spans }).unwrap();
        let totals = AnchorTotals {
            total_chars: 0,
            total_ms: 0,
            total_clip_ms: Some(5_000),
            leading_pad_ms: 0,
        };
        let tokens = [InjectedToken {
            text: "[[T]]".to_string(),
            chars_anchor: 0,
            ms_anchor: 0,
            clip_anchor_ms: Some(2_000),
            stream_anchor_ms: None,
        }];
        let out =
            splice_tokens_with_timeline("你好世界这是测试文本", &tokens, &totals, Some(&timeline));
        assert_eq!(out, "你好世界 [[T]] 这是测试文本");
    }

    #[test]
    fn voice_insert_mid_word_press_lands_after_that_word() {
        // Production-shaped after-word check: a press inside a long word's
        // audio (real word rows through `join_chunks_with_spans`) resolves
        // after that word — the interpolation+snap backstop alone would
        // splice mid-word on a word this long.
        let transcript = timed_transcript(
            "one incomprehensibilities indeed",
            vec![
                word("one", 0, 300),
                word("incomprehensibilities", 400, 1_400),
                word("indeed", 1_600, 2_000),
            ],
        );
        let (_text, _, spans) = join_chunks_with_spans(vec![(transcript, (0, 0))]);
        let timeline = spans.map(|spans| ChunkTimeline { spans }).unwrap();
        let totals = AnchorTotals {
            total_chars: 0,
            total_ms: 0,
            total_clip_ms: Some(2_000),
            leading_pad_ms: 0,
        };
        let tokens = [InjectedToken {
            text: "[[T]]".to_string(),
            chars_anchor: 0,
            ms_anchor: 0,
            clip_anchor_ms: Some(500),
            stream_anchor_ms: None,
        }];
        let out = splice_tokens_with_timeline(
            "one incomprehensibilities indeed",
            &tokens,
            &totals,
            Some(&timeline),
        );
        assert_eq!(out, "one incomprehensibilities [[T]] indeed");
    }

    #[test]
    fn multi_chunk_join_refines_timed_chunks_to_word_spans() {
        // Both chunks carry word timestamps: each chunk's spans keep their
        // intra-chunk audio times (offset by the chunk's clip start) and
        // nest inside the chunk's joined-text char range.
        let chunk_a = timed_transcript(
            "alpha beta",
            vec![word("alpha", 0, 320), word("beta", 400, 720)],
        );
        let chunk_b = timed_transcript("gamma", vec![word("gamma", 0, 500)]);
        let (text, _, spans) = join_chunks_with_spans(vec![
            (chunk_a, (0, 160_000)),       // 0..10 s on the padded clip
            (chunk_b, (160_000, 320_000)), // 10..20 s
        ]);
        assert_eq!(text, "alpha beta gamma");
        let spans = spans.expect("word spans refine both timed chunks");
        assert_eq!(spans.len(), 3);
        // Chunk A: intra-chunk word times (chunk starts at clip ms 0).
        assert_eq!(spans[0].audio_start_ms, 0);
        assert_eq!(spans[0].audio_end_ms, 320);
        assert_eq!(spans[0].char_start, 0);
        assert_eq!(spans[1].char_end, 10);
        // Chunk B: word times are chunk-relative → offset by 10 s.
        let gamma = &spans[2];
        assert_eq!(gamma.audio_start_ms, 10_000);
        assert_eq!(gamma.audio_end_ms, 10_500);
        assert_eq!(gamma.char_start, 11);
        assert_eq!(gamma.char_end, 16);
        // Every word span nests inside its chunk's whole range.
        assert!(spans[2].char_end <= text.chars().count());
    }

    #[test]
    fn multi_chunk_join_keeps_whole_chunk_span_for_untimed_chunk() {
        // The timed chunk refines to word spans; the untimed chunk (kind
        // None) falls back to its whole-chunk span unchanged.
        let chunk_a = timed_transcript("alpha", vec![word("alpha", 0, 320)]);
        let chunk_b = Transcript {
            text: "gamma".to_string(),
            timestamp_kind: TimestampKind::None,
            ..Default::default()
        };
        let (text, _, spans) =
            join_chunks_with_spans(vec![(chunk_a, (0, 160_000)), (chunk_b, (160_000, 320_000))]);
        assert_eq!(text, "alpha gamma");
        let spans = spans.expect("timed chunk yields word spans");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].audio_start_ms, 0);
        assert_eq!(spans[0].audio_end_ms, 320);
        let gamma = &spans[1];
        assert_eq!(gamma.audio_start_ms, 10_000);
        assert_eq!(gamma.audio_end_ms, 20_000);
        assert_eq!(gamma.char_start, 6);
        assert_eq!(gamma.char_end, text.chars().count());
        // Mixed timeline: the word row is flagged, the whole-chunk fallback
        // span is not.
        assert!(spans[0].word_granularity);
        assert!(!gamma.word_granularity);
    }
}

impl Drop for TranscriptionManager {
    fn drop(&mut self) {
        // Skip shutdown unless this is the very last clone. TranscriptionManager
        // is cloned by initiate_model_load_for() and the watcher thread — those
        // clones dropping must not kill the watcher. The watcher thread holds
        // its own clone, so clone_token's strong_count is always >= 2 while the
        // watcher is alive. When it reaches 1, only this instance remains and we
        // can safely shut down.
        if Arc::strong_count(&self.clone_token) > 1 {
            return;
        }

        // Signal the watcher thread to shutdown
        self.shutdown_signal.store(true, Ordering::Relaxed);

        // Wait for the thread to finish gracefully.
        // Use match instead of unwrap to avoid panicking if the mutex is
        // poisoned — a panic inside Drop calls abort().
        let mut guard = match self.watcher_handle.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned watcher_handle mutex during TranscriptionManager drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        if let Some(handle) = guard.take() {
            if let Err(e) = handle.join() {
                warn!("Failed to join idle watcher thread: {:?}", e);
            } else {
                debug!("Idle watcher thread joined successfully");
            }
        }
    }
}

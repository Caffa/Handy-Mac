// TranscribeAction: recording start/stop for standard transcription
// (with and without post-processing). Includes session tracking, audio
// feedback, WAV saving, error handling, and retry queue integration.

use crate::audio_feedback::{play_feedback_sound, play_feedback_sound_blocking, SoundType};
use crate::audio_toolkit::VadPolicy;
use crate::errors::{AppError, AppResult};
use crate::logging::{self, AppEvent, SessionId};
use crate::managers::audio::recording_notice_code;
use crate::managers::audio::should_attach_router;
use crate::managers::audio::AudioRecordingManager;
use crate::managers::history::HistoryManager;
use crate::managers::model::ModelManager;
use crate::managers::transcription::{
    TranscriptionManager, TranscriptionOutput, TRANSCRIBING_SLOT_WAIT_TIMEOUT,
};
use crate::managers::transcription_retry::{TranscriptionFailure, TranscriptionRetryQueue};
use crate::notices::{Notice, NoticeCode, NoticeSource};
use crate::session::SessionTracker;
use crate::settings::get_settings;
use crate::shortcut;
use crate::streaming_cancel_flag::StreamingCancelFlag;
use crate::tray::{set_tray_state, TrayIconState};
use crate::utils::{
    self, show_processing_overlay, show_recording_overlay, show_transcribing_overlay,
};
use crate::LiveCaptionsTranscriptionManager;
use crate::TranscriptionCoordinator;
use log::{debug, error, info, warn};
use parking_lot::Mutex;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager};

use super::post_process::process_transcription_output;

/// Warn once per session when the configured live-captions model is not
/// streaming-capable and captions therefore fall back to the main model.
/// One-shot: a recording start is infrequent, but this keeps a repeated
/// misconfiguration from spamming the log on every hotkey press.
fn warn_non_streaming_live_model_once(model_id: &str) {
    static WARNED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if WARNED.set(()).is_ok() {
        warn!(
            "Live captions model '{}' is not a streaming model; live captions use the main transcription model's batch fallback",
            model_id
        );
    }
}

/// Outcome of asking the dedicated live-captions model to finalize its stream
/// when a recording stops: either its finished text IS the transcription
/// (live-as-final substitution), or the main-model batch path takes over.
enum LiveFinalOutcome {
    LiveText(String),
    FallBackToMain,
}

/// Classify a live stream finalize reply. A non-blank text becomes the final
/// transcription; a blank text, a missing reply, or an error each warn once
/// and fall back to the main transcription model's batch path.
fn classify_live_finalize_reply(reply: anyhow::Result<Option<String>>) -> LiveFinalOutcome {
    match reply {
        Ok(Some(text)) if !text.trim().is_empty() => LiveFinalOutcome::LiveText(text),
        Ok(Some(text)) => {
            warn!(
                "Live captions finalize returned blank text; falling back to the main transcription model"
            );
            debug!("Blank live finalize text: {:?}", text);
            LiveFinalOutcome::FallBackToMain
        }
        Ok(None) => {
            warn!(
                "Live captions stream produced no finalized reply; falling back to the main transcription model"
            );
            LiveFinalOutcome::FallBackToMain
        }
        Err(e) => {
            warn!(
                "Live captions stream finalize failed ({}); falling back to the main transcription model",
                e
            );
            LiveFinalOutcome::FallBackToMain
        }
    }
}

/// Drop guard that notifies the [`TranscriptionCoordinator`] when the
/// transcription pipeline finishes — whether it completes normally or panics.
/// Also unloads the model immediately on early exits so an empty/cancelled
/// recording does not leave a loaded model resident.
///
/// FIXED: Only notifies if we're still in the Processing stage. This prevents
/// race conditions where:
/// 1. User starts recording → stage = Recording
/// 2. User stops → stage = Processing, async task starts
/// 3. User cancels → stage = Idle
/// 4. User starts new recording → stage = Recording
/// 5. Async task from step 2 finishes → FinishGuard fires
/// 6. stage transitions to Idle (wrong!)
///
/// With this fix, FinishGuard only fires if stage is still Processing,
/// preventing the race condition.
pub(crate) struct FinishGuard(
    pub AppHandle,
    pub Arc<Mutex<TranscriptionManager>>,
    /// Owning overlay session, captured at construction time so a superseded
    /// session's teardown cannot clobber a newer recording's visualizer.
    pub Option<u64>,
);
impl Drop for FinishGuard {
    fn drop(&mut self) {
        // Unload the model immediately so a recording that produced no audio
        // (or was cancelled early) does not keep the model resident.
        self.1
            .lock()
            .maybe_unload_immediately("transcription session");
        let has_coordinator = self.0.try_state::<TranscriptionCoordinator>().is_some();
        info!(
            "[FINISH-GUARD] drop firing — requesting Processing→Idle reset for session {:?} (coordinator handle: {})",
            self.2,
            if has_coordinator { "present" } else { "absent" }
        );
        // The coordinator will only transition from Processing to Idle,
        // so if we're already Idle (due to cancel), this is a no-op.
        // This prevents race conditions between cancel and finish.
        if let Some(c) = self.0.try_state::<TranscriptionCoordinator>() {
            c.notify_processing_finished(self.2);
        }
    }
}

// Transcribe Action
pub(super) struct TranscribeAction {
    pub post_process: bool,
}

impl super::ShortcutAction for TranscribeAction {
    fn start(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        let start_time = Instant::now();
        debug!("TranscribeAction::start called for binding: {}", binding_id);

        // ── Structured session tracking ──
        let settings = get_settings(app);
        let is_always_on = settings.always_on_microphone;
        let mic_name = settings
            .selected_microphone
            .clone()
            .unwrap_or_else(|| "default".to_string());

        if let Some(tracker) = app.try_state::<Arc<SessionTracker>>() {
            let sid = tracker.start_session(&mic_name, is_always_on);
            // Voice insert: start a fresh token buffer for this recording.
            // Self-cleaning — a previous recording's leftover buffer is replaced.
            if let Some(registry) = app.try_state::<Arc<crate::voice_insert::VoiceInsertRegistry>>()
            {
                // Audio-time anchors: the resolved capture control lets
                // presses anchor in processed-sample ms and `finalize` read
                // the stamped clip totals.
                let capture = app
                    .try_state::<Arc<AudioRecordingManager>>()
                    .map(|rm| rm.capture_control());
                registry.begin(sid.clone(), capture);
            }
            logging::emit(AppEvent::ShortcutTriggered {
                binding_id: binding_id.to_string(),
                action: if self.post_process {
                    "transcribe_with_post_process".to_string()
                } else {
                    "transcribe".to_string()
                },
            });
            debug!("Session {} started", sid);
        }

        // Load model in the background
        let Some(tm) = app.try_state::<Arc<Mutex<TranscriptionManager>>>() else {
            warn!("TranscriptionManager not available, skipping recording start");
            return;
        };
        let Some(rm) = app.try_state::<Arc<AudioRecordingManager>>() else {
            warn!("AudioRecordingManager not available, skipping recording start");
            return;
        };

        // Clear any previous streaming cancellation flag when starting a new recording.
        // The cancel flag fast path is intentionally kept lock-free so it can never
        // block the coordinator thread even when the TM mutex is held by a GPU callback.
        if let Some(cancel_flag) = app.try_state::<StreamingCancelFlag>() {
            cancel_flag.set(false, "transcribe_start");
        }

        let settings = get_settings(app);
        let live_captions_model = settings.live_captions_model.clone();

        // Capability gate (mirrors change_live_captions_model_setting): a
        // configured model that is not streaming-capable must not get its
        // stream kicked — it can never serve it. Treat as main-model mode.
        let live_captions_streaming = should_attach_router(&live_captions_model, |id| {
            app.try_state::<Arc<ModelManager>>()
                .map(|mm| mm.model_supports_streaming(id))
                .unwrap_or_else(|| crate::catalog::catalog_supports_streaming(id))
        });
        if !live_captions_model.is_empty() && !live_captions_streaming {
            warn_non_streaming_live_model_once(&live_captions_model);
        }

        // Live-as-final: when enabled AND a streaming-capable live model is
        // attached, the live stream's finalized text IS the transcription —
        // the main model never decodes this take (see stop()).
        let use_live_final = settings.live_captions_as_transcription && live_captions_streaming;

        // Kick model load entirely off the coordinator thread. The coordinator's
        // only job during start is to open the mic and show the overlay; waiting on
        // the TM mutex here could delay recording by up to 2 seconds.
        let tm_for_kick = Arc::clone(&tm);
        // An empty selection has nothing to load; the start gate below says
        // so with a NoModelSelected notice instead of a doomed load attempt
        // (upstream d6543027).
        let selected_model_empty = get_settings(app).selected_model.is_empty();
        let live_tm_for_kick = if live_captions_streaming {
            app.try_state::<LiveCaptionsTranscriptionManager>()
                .map(|live_tm| Arc::clone(&live_tm.0))
        } else {
            None
        };
        let live_model_id_for_kick = if live_captions_streaming {
            Some(live_captions_model.clone())
        } else {
            None
        };
        std::thread::spawn(move || {
            // Live-as-final skips the main-model kick entirely: the main
            // engine is not decoding this take, and the stop path's fallback
            // chain (blank/failed live finalize → main batch) cold-loads it
            // lazily if it is ever needed.
            if !use_live_final {
                // The try-lock can lose to a transcription still winding down;
                // retry once before giving up so a recording start is not left
                // without a model-load kick. `initiate_model_load` is idempotent,
                // so a double kick is harmless.
                let mut kicked = false;
                for attempt in 0..2 {
                    if let Some(guard) = tm_for_kick.try_lock_for(Duration::from_secs(2)) {
                        guard.clear_streaming_cancel();
                        // Only a dictation raises the load-failure notice; the
                        // bool says whether a load actually started. An empty
                        // selection skips the pointless load attempt.
                        let load_started = !selected_model_empty && guard.initiate_model_load(true);
                        debug!(
                            "[START-KICK] main model load kicked (attempt {}, started: {})",
                            attempt + 1,
                            load_started
                        );
                        kicked = true;
                        break;
                    }
                }
                if !kicked {
                    warn!(
                        "[START-KICK] main TM lock NOT acquired within 2s (retried once) on start — model-load kick skipped; the first transcription will start a cold load itself"
                    );
                }
            } else {
                debug!("[START-KICK] live-as-final: main model kick skipped");
            }

            if let Some((live_tm, live_model_id)) = live_tm_for_kick.zip(live_model_id_for_kick) {
                let guard = live_tm.lock();
                guard.clear_streaming_cancel();
                guard.initiate_model_load_for(&live_model_id);
                guard.start_stream();
                debug!("[START-KICK] live-captions model load and stream kicked");
            }
        });

        let rm_clone = Arc::clone(&rm);
        std::thread::spawn(move || {
            if let Err(e) = rm_clone.preload_vad() {
                debug!("VAD pre-load failed: {}", e);
            }
        });

        // Don't open the mic if nothing can transcribe the recording; the load
        // kicked off above fails and reports why. The check is bounded: a
        // background job's chunk or its setup load can hold the manager lock
        // for up to 40s (chunk cap) or 60s (load wait), and the hotkey must
        // not freeze behind it. On a timeout, skip the pre-check and start
        // anyway — a lock held that long means a job or dictation is running
        // on a loaded (or loading) model, and the transcription paths handle
        // a missing model themselves.
        //
        // Live-as-final skips this main-model pre-check: the live model is
        // the transcription source and its fallback chain (blank/failed
        // finalize → main batch, cold-loading lazily with proper notices)
        // is the safety net.
        if !use_live_final {
            match tm.try_lock_for(Duration::from_secs(2)) {
                Some(guard) if !guard.is_model_loaded() => {
                    let selected_model = get_settings(app).selected_model;
                    // An empty selection has nothing to load: say so instead of
                    // a blank "Model not found: " (upstream d6543027).
                    if selected_model.is_empty() {
                        warn!("Not starting recording: no model is selected");
                        guard.raise_no_model_selected();
                        return;
                    }
                    if let Err(e) = app
                        .state::<Arc<ModelManager>>()
                        .get_model_path(&selected_model)
                    {
                        warn!("Not starting recording: no model can transcribe it ({})", e);
                        // The kick above reports its own failure only when it
                        // started a load; if none is in flight, nothing would
                        // ever explain why the hotkey did nothing.
                        if !guard.is_model_loading() {
                            guard.raise_model_load_failed(&selected_model, &e);
                        }
                        return;
                    }
                }
                None => {
                    debug!(
                        "Model check skipped: manager lock busy after 2s — a job or dictation holds the model, starting anyway"
                    );
                }
                _ => {}
            }
        }

        let binding_id = binding_id.to_string();
        set_tray_state(app, TrayIconState::Recording);
        show_recording_overlay(app);

        // Get the microphone mode to determine audio feedback timing
        let settings = get_settings(app);
        let is_always_on = settings.always_on_microphone;
        debug!("Microphone mode - always_on: {}", is_always_on);

        let mut recording_error: Option<anyhow::Error> = None;
        if is_always_on {
            // Always-on mode: Play audio feedback immediately, then apply mute after sound finishes
            debug!("Always-on mode: Playing audio feedback immediately");
            let rm_clone = Arc::clone(&rm);
            let app_clone = app.clone();
            // The blocking helper exits immediately if audio feedback is disabled,
            // so we can always reuse this thread to ensure mute happens right after playback.
            std::thread::spawn(move || {
                play_feedback_sound_blocking(&app_clone, SoundType::Start);
                rm_clone.apply_mute();
            });

            match rm.try_start_recording(&binding_id, VadPolicy::Offline) {
                Ok(readiness) => {
                    // The chime is a readiness cue: it follows the first real
                    // microphone chunk rather than a fixed delay (upstream).
                    let generation = readiness.generation();
                    let app_clone = app.clone();
                    let rm_clone = Arc::clone(&rm);
                    std::thread::spawn(move || {
                        if !readiness.wait() {
                            debug!("Microphone readiness wait ended without receiving samples");
                            return;
                        }
                        if !rm_clone.is_recording_readiness_current(generation) {
                            debug!("Microphone became ready for an inactive recording");
                            return;
                        }
                        debug!("Microphone is receiving samples; recording is ready");
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                        if rm_clone.is_recording_readiness_current(generation) {
                            rm_clone.apply_mute();
                        }
                    });
                }
                Err(e) => {
                    debug!("Recording failed: {e:#}");
                    recording_error = Some(e);
                }
            }
        } else {
            // On-demand mode: Start recording first, then play audio feedback, then apply mute
            debug!("On-demand mode: Starting recording first, then audio feedback");
            let recording_start_time = Instant::now();
            match rm.try_start_recording(&binding_id, VadPolicy::Offline) {
                Ok(readiness) => {
                    debug!(
                        "Recording requested in {:?}; waiting for first microphone samples",
                        recording_start_time.elapsed()
                    );
                    let generation = readiness.generation();
                    let app_clone = app.clone();
                    let rm_clone = Arc::clone(&rm);
                    std::thread::spawn(move || {
                        if !readiness.wait() {
                            debug!("Microphone readiness wait ended without receiving samples");
                            return;
                        }
                        if !rm_clone.is_recording_readiness_current(generation) {
                            debug!("Microphone became ready for an inactive recording");
                            return;
                        }
                        debug!("Microphone is receiving samples; recording is ready");
                        play_feedback_sound_blocking(&app_clone, SoundType::Start);
                        if rm_clone.is_recording_readiness_current(generation) {
                            rm_clone.apply_mute();
                        }
                    });
                }
                Err(e) => {
                    debug!("Failed to start recording: {e:#}");
                    recording_error = Some(e);
                }
            }
        }

        if recording_error.is_none() {
            // Dynamically register the cancel shortcut in a separate task to avoid deadlock
            shortcut::register_cancel_shortcut(app);
        } else {
            // Starting failed (for example due to blocked microphone permissions).
            // Revert UI state so we don't stay stuck in the recording overlay.
            utils::hide_recording_overlay(app);
            set_tray_state(app, TrayIconState::Idle);
            if let Some(err) = recording_error {
                // ── Structured event: recording failed ──
                if let Some(tracker) = app.try_state::<Arc<SessionTracker>>() {
                    if let Some(sid) = tracker.current_session_id() {
                        tracker.fail_session(&sid, &format!("{err:#}"));
                    }
                }

                // Fork adaptation: the dictation notice never replaces the
                // overlay (see notices.rs), so the hide above stays.
                crate::notices::raise(
                    app,
                    Notice::new(recording_notice_code(&err), NoticeSource::Dictation)
                        .with_detail(format!("{err:#}")),
                );

                // Emit a recoverable error for the error dialog system
                let error_type = recording_notice_code(&err);
                crate::error_events::emit_audio_device_error(
                    app,
                    crate::error_events::audio_device_error_type(error_type),
                    &format!("{err:#}"),
                    error_type == NoticeCode::MicPermissionDenied,
                );
            }
        }

        debug!(
            "TranscribeAction::start completed in {:?}",
            start_time.elapsed()
        );
    }

    fn stop(&self, app: &AppHandle, binding_id: &str, _shortcut_str: &str) {
        // Unregister the cancel shortcut when transcription stops
        shortcut::unregister_cancel_shortcut(app);

        // Cancel any in-progress streaming transcription to prevent wasted work.
        // IMPORTANT: Use the streaming_cancel_flag managed separately in app state
        // instead of tm.lock().cancel_streaming() to avoid blocking.
        if let Some(cancel_flag) = app.try_state::<StreamingCancelFlag>() {
            cancel_flag.set(true, "transcribe_stop");
        } else {
            warn!("Streaming cancel flag not available in app state");
        }

        let stop_time = Instant::now();
        debug!("TranscribeAction::stop called for binding: {}", binding_id);

        let ah = app.clone();
        let settings = get_settings(app);
        let live_captions_model = settings.live_captions_model.clone();
        let live_captions_enabled = !live_captions_model.is_empty();

        // Capability gate, computed the way start() does: a configured live
        // model that is not streaming-capable never had a stream attached,
        // so the live-as-final substitution must not try to finalize it.
        let live_captions_streaming = should_attach_router(&live_captions_model, |id| {
            app.try_state::<Arc<ModelManager>>()
                .map(|mm| mm.model_supports_streaming(id))
                .unwrap_or_else(|| crate::catalog::catalog_supports_streaming(id))
        });
        let use_live_final = settings.live_captions_as_transcription && live_captions_streaming;
        // History provenance: when the live stream's finalized text is the
        // transcription, the entry records the live model, not the main one.
        let live_model_id = live_captions_model.clone();

        let Some(rm) = app.try_state::<Arc<AudioRecordingManager>>() else {
            warn!("AudioRecordingManager not available, cannot stop recording");
            utils::hide_recording_overlay(app);
            set_tray_state(app, TrayIconState::Idle);
            return;
        };
        let rm = Arc::clone(&rm);
        // Keep a second Arc handle for the fire-and-forget mute thread used after spawning.
        let rm_mute = Arc::clone(&rm);
        let Some(tm) = app.try_state::<Arc<Mutex<TranscriptionManager>>>() else {
            warn!("TranscriptionManager not available, cannot stop transcription");
            utils::hide_recording_overlay(app);
            set_tray_state(app, TrayIconState::Idle);
            return;
        };
        let tm = Arc::clone(&tm);
        let live_captions_tm: Option<Arc<Mutex<TranscriptionManager>>> = app
            .try_state::<LiveCaptionsTranscriptionManager>()
            .map(|s| Arc::clone(&s.0));
        let Some(hm) = app.try_state::<Arc<HistoryManager>>() else {
            warn!("HistoryManager not available, cannot save recording");
            utils::hide_recording_overlay(app);
            set_tray_state(app, TrayIconState::Idle);
            return;
        };
        let hm = Arc::clone(&hm);

        // Capture the current session ID for structured tracking in the async task
        let sid: Option<SessionId> = app
            .try_state::<Arc<SessionTracker>>()
            .and_then(|t| t.current_session_id());

        let binding_id_spawn = binding_id.to_string(); // Clone binding_id for the async task
        let post_process = self.post_process;

        // CRITICAL: Spawn the recording-stop work IMMEDIATELY, before any UI/feedback
        // call that might synchronously block (e.g. AppleScript mute, overlay JS).
        // Previously, set_tray_state / show_transcribing_overlay / remove_mute /
        // play_feedback_sound ran before the spawn, and when any of them hung after
        // sleep/wake, the stop recording task never started and the visualizer stayed
        // open forever. The UI/feedback updates below are fire-and-forget and must not
        // delay the actual stop_recording() call.
        info!(
            "[STOP-DIAGNOSTIC] Spawning async stop task for binding: {}",
            binding_id_spawn
        );
        tauri::async_runtime::spawn(async move {
            let _guard = FinishGuard(
                ah.clone(),
                Arc::clone(&tm),
                Some(crate::overlay::current_overlay_session()),
            );

            // Hide the visualizer immediately so the app feels responsive,
            // before transcription runs and regardless of success or failure.
            utils::hide_recording_overlay(&ah);

            let async_start = Instant::now();
            info!(
                "[STOP-DIAGNOSTIC] Async transcription task started for binding: {}",
                binding_id_spawn
            );

            let stop_recording_time = Instant::now();
            let recording_result = rm.stop_recording(&binding_id_spawn);
            // Voice insert: freeze the anchor totals now — the recording is
            // over, so token anchors stop moving here.
            if let Some(ref s) = sid {
                if let Some(registry) =
                    ah.try_state::<Arc<crate::voice_insert::VoiceInsertRegistry>>()
                {
                    registry.finalize(s);
                }
            }
            info!(
                "[STOP-DIAGNOSTIC] rm.stop_recording returned in {:?} for binding: {} (result_is_some={})",
                stop_recording_time.elapsed(),
                binding_id_spawn,
                recording_result.is_some()
            );

            // Finalize the live captions stream. Default (live-as-final off):
            // the live-captions text is display-only, so `detach_finalize_stream`
            // hands the flush to a detached waiter (post-process + unload run
            // there; bounded by the manager's LIVE_STREAM_RELOAD_WAIT), and the
            // batch transcription starts immediately instead of waiting behind
            // the flush.
            //
            // Live-as-final on: the finalized stream text IS the transcription,
            // so the flush is awaited here — `finalize_stream` holds the
            // live-TM mutex during it, the same blocking style the main-TM
            // batch path below uses on this thread. (Never detach AND await:
            // that double-handshakes the stream worker.)
            let mut live_final = LiveFinalOutcome::FallBackToMain;
            if live_captions_enabled {
                if let Some(ref live_tm) = live_captions_tm {
                    if use_live_final {
                        let reply = live_tm.lock().finalize_stream();
                        live_final = classify_live_finalize_reply(reply);
                    } else {
                        // Brief lock: only to grab a manager clone — no outer
                        // mutex is held while the background waiter waits on the
                        // finalize reply.
                        let guard = live_tm.lock();
                        guard.detach_finalize_stream();
                        drop(guard);
                        debug!("Live captions stream finalize detached to background");
                    }
                }
            }

            if let Some((processed_samples, raw_samples)) = recording_result {
                debug!(
                    "Recording stopped and samples retrieved in {:?}, processed: {}, raw: {}",
                    stop_recording_time.elapsed(),
                    processed_samples.len(),
                    raw_samples.len()
                );

                if processed_samples.is_empty() {
                    warn!("[STOP-DIAGNOSTIC] Recording produced no audio samples; hiding overlay");
                    // Hardware-muted-since-boot mics land here with no
                    // liveness abort earlier in the pipeline, so raise
                    // the same notice as the other silent-take paths.
                    crate::notices::raise(
                        &ah,
                        Notice::new(NoticeCode::MicrophoneSilent, NoticeSource::Dictation),
                    );
                    // Finalize the tracker session (same pattern as the
                    // None-branch below) so an empty stop cannot leak a
                    // ghost "still active" session.
                    if let (Some(ref s), Some(tracker)) =
                        (&sid, ah.try_state::<Arc<SessionTracker>>())
                    {
                        tracker.fail_session(s, "Recording produced no audio samples");
                    }
                    utils::hide_recording_overlay(&ah);
                    set_tray_state(&ah, TrayIconState::Idle);
                } else {
                    info!(
                        "[STOP-DIAGNOSTIC] Recording has {} processed / {} raw samples; continuing transcription pipeline",
                        processed_samples.len(),
                        raw_samples.len()
                    );
                    // Save RAW WAV (what the mic actually captured — unfiltered)
                    let raw_sample_count = raw_samples.len();
                    let file_name = format!("handy-{}.wav", chrono::Utc::now().timestamp());
                    let wav_path = hm.recordings_dir().join(&file_name);
                    let wav_path_for_verify = wav_path.clone();
                    let samples_for_wav = raw_samples;
                    let wav_handle = tauri::async_runtime::spawn_blocking(move || {
                        crate::audio_toolkit::save_wav_file(&wav_path, &samples_for_wav)
                    });

                    // Save VAD-filtered WAV (for debugging VAD quality)
                    let vad_file_name = format!("handy-{}-vad.wav", chrono::Utc::now().timestamp());
                    let vad_wav_path = hm.recordings_dir().join(&vad_file_name);
                    let vad_samples = processed_samples.clone();
                    let vad_wav_handle = tauri::async_runtime::spawn_blocking(move || {
                        crate::audio_toolkit::save_wav_file(&vad_wav_path, &vad_samples)
                    });

                    // Transcribe concurrently with WAV save (using VAD-filtered
                    // samples). Live-as-final with a usable finalize reply
                    // skips the main model entirely — the finalized stream
                    // text IS the transcription. Otherwise the main-model
                    // batch path runs unchanged.
                    let transcription_time = Instant::now();
                    let transcription_result: AppResult<TranscriptionOutput> = match live_final {
                        LiveFinalOutcome::LiveText(text) => {
                            // Mirror transcribe_with_hook's hook: clear the
                            // shared cancel flag before the post-process
                            // phase, so a queued streaming callback cannot
                            // race a flag the next recording just set.
                            if let Some(cancel_flag) = ah.try_state::<StreamingCancelFlag>() {
                                cancel_flag.set(false, "live-final");
                            }
                            debug!(
                                "Using live captions finalize as the transcription in {:?}",
                                transcription_time.elapsed()
                            );
                            Ok(TranscriptionOutput {
                                text,
                                model_id: live_model_id,
                                chunk_timeline: None,
                            })
                        }
                        LiveFinalOutcome::FallBackToMain => {
                            // Use a bounded lock timeout to avoid indefinite blocking when a streaming
                            // transcription is in-flight holding the TM lock (1-5s of GPU work).
                            match tm.try_lock_for(TRANSCRIBING_SLOT_WAIT_TIMEOUT) {
                                Some(guard) => {
                                    // Capture the shared streaming cancel flag so it can be cleared
                                    // only after the final transcription acquires the `is_transcribing`
                                    // slot. Clearing it before the slot is owned lets queued streaming
                                    // callbacks race ahead and steal the slot, causing
                                    // `AppError::TranscriptionBusy`.
                                    let cancel_flag = guard.streaming_cancel_flag();
                                    guard.transcribe_with_hook(processed_samples, move || {
                                        cancel_flag.store(false, Ordering::Release);
                                        debug!("Cleared streaming cancel flag after acquiring transcription slot");
                                    })
                                }
                                None => {
                                    warn!("Timed out waiting for TranscriptionManager lock after {:?} — aborting transcription", TRANSCRIBING_SLOT_WAIT_TIMEOUT);
                                    Err(AppError::TranscriptionBusy)
                                }
                            }
                        }
                    };

                    if matches!(transcription_result, Err(AppError::TranscriptionBusy)) {
                        warn!(
                            "[TRANSCRIBE-STOP] TranscriptionBusy returned — the TM is_transcribing slot may be wedged"
                        );
                    }

                    // ── Structured session tracking: advance to Transcribing phase ──
                    let model_id = transcription_result
                        .as_ref()
                        .map(|r| r.model_id.clone())
                        .unwrap_or_else(|e| {
                            warn!("Transcription failed: {}", e);
                            "unknown".to_string()
                        });

                    if let (Some(ref s), Some(tracker)) =
                        (&sid, ah.try_state::<Arc<SessionTracker>>())
                    {
                        tracker.advance_to_transcribing(
                            s,
                            &model_id,
                            raw_sample_count,
                            stop_recording_time.elapsed().as_millis() as u64,
                        );
                    }

                    // Await RAW WAV save and verify
                    let wav_saved = match wav_handle.await {
                        Ok(Ok(())) => {
                            match crate::audio_toolkit::verify_wav_file(
                                &wav_path_for_verify,
                                raw_sample_count,
                            ) {
                                Ok(()) => true,
                                Err(e) => {
                                    error!("RAW WAV verification failed: {}", e);
                                    false
                                }
                            }
                        }
                        Ok(Err(e)) => {
                            error!("Failed to save RAW WAV file: {}", e);
                            false
                        }
                        Err(e) => {
                            error!("RAW WAV save task panicked: {}", e);
                            false
                        }
                    };

                    // Await VAD WAV save (best-effort, non-critical)
                    match vad_wav_handle.await {
                        Ok(Ok(())) => {
                            debug!("VAD-filtered WAV saved: {}", vad_file_name);
                        }
                        Ok(Err(e)) => {
                            error!("Failed to save VAD WAV file: {}", e);
                        }
                        Err(e) => {
                            error!("VAD WAV save task panicked: {}", e);
                        }
                    };

                    match transcription_result {
                        Ok(transcription) => {
                            debug!(
                                "Transcription completed in {:?}: '{}' (model: {})",
                                transcription_time.elapsed(),
                                crate::utils::redact_text(&transcription.text),
                                transcription.model_id,
                            );

                            // ── Structured session tracking: transcription completed ──
                            if let (Some(ref s), Some(tracker)) =
                                (&sid, ah.try_state::<Arc<SessionTracker>>())
                            {
                                tracker.advance_to_post_processing(
                                    s,
                                    transcription.text.len(),
                                    transcription_time.elapsed().as_millis() as u64,
                                );
                            }

                            if post_process {
                                show_processing_overlay(&ah);
                            }
                            let mut processed = process_transcription_output(
                                &ah,
                                &transcription.text,
                                post_process,
                            )
                            .await;

                            // Voice insert: splice externally submitted tokens into
                            // the final text. Strictly AFTER post-processing so the
                            // LLM never rewrites token content. Also intentional:
                            // a recording with tokens but no speech still pastes —
                            // the dead-mic skip below is bypassed when tokens exist.
                            let mut delivered_text: Option<String> = None;
                            if let Some(ref s) = sid {
                                if let Some(registry) =
                                    ah.try_state::<Arc<crate::voice_insert::VoiceInsertRegistry>>()
                                {
                                    if let Some((tokens, totals)) = registry.take_final(s) {
                                        if !tokens.is_empty() {
                                            processed.final_text =
                                                crate::voice_insert::splice_tokens_with_timeline(
                                                    &processed.final_text,
                                                    &tokens,
                                                    &totals,
                                                    transcription.chunk_timeline.as_ref(),
                                                );
                                            debug!(
                                                "voice-insert: session {:?} spliced {} tokens (clip total {}ms + {}ms pad, {} timeline spans, first press {}ms)",
                                                s,
                                                tokens.len(),
                                                totals.total_clip_ms.unwrap_or(0),
                                                totals.leading_pad_ms,
                                                transcription
                                                    .chunk_timeline
                                                    .as_ref()
                                                    .map_or(0, |timeline| timeline.spans.len()),
                                                tokens
                                                    .iter()
                                                    .find_map(|token| token.clip_anchor_ms)
                                                    .unwrap_or(0),
                                            );
                                            // Clone before `final_text` is moved into
                                            // the paste closure below.
                                            delivered_text = Some(processed.final_text.clone());
                                        }
                                    }
                                }
                            }

                            // Save to history if WAV was saved
                            if wav_saved {
                                if let Err(err) = hm.save_entry_with_vad(
                                    file_name,
                                    transcription.text.clone(),
                                    post_process,
                                    processed.post_processed_text.clone(),
                                    processed.post_process_prompt.clone(),
                                    Some(transcription.model_id.clone()),
                                    false, // routed: not sent to router
                                    Some(vad_file_name),
                                    delivered_text,
                                ) {
                                    error!("Failed to save history entry: {}", err);
                                }
                            }

                            if processed.final_text.is_empty() {
                                // Transcription returned empty text - may indicate dead mic
                                warn!("Transcription returned empty text - checking if USB watchdog should cycle");
                                // Fork adaptation of upstream 70f490ec: an
                                // empty take raises MicrophoneSilent. The
                                // blank-rescue in process_transcription_output
                                // already ran, so reaching here means the RAW
                                // dictation was empty — a rescued blank
                                // post-process reply pastes the original and
                                // never lands on this path.
                                crate::notices::raise(
                                    &ah,
                                    Notice::new(
                                        NoticeCode::MicrophoneSilent,
                                        NoticeSource::Dictation,
                                    ),
                                );
                                let duration_secs = raw_sample_count as f32 / 16000.0;
                                if rm.usb_watchdog.on_silent_transcription(duration_secs) {
                                    if let Err(e) = rm.restart_microphone_if_needed() {
                                        error!("Failed to restart microphone after silent transcription USB cycle: {}", e);
                                    }
                                }
                                utils::hide_recording_overlay(&ah);
                                set_tray_state(&ah, TrayIconState::Idle);
                            } else {
                                let ah_clone = ah.clone();
                                let paste_time = Instant::now();
                                let final_text = processed.final_text;
                                let post_process_failed = processed.post_process_failed;
                                info!(
                                    "Submitting paste to main thread, text length={}",
                                    final_text.len()
                                );
                                let result = ah.run_on_main_thread(move || {
                                    info!("Paste function starting on main thread...");
                                    match utils::paste(final_text, ah_clone.clone()) {
                                        Ok(()) => {
                                            info!(
                                                "Text pasted successfully in {:?}",
                                                paste_time.elapsed()
                                            );
                                            info!("[PASTE-FLOW] paste() returned Ok on main thread; finishing session");
                                            // The dictation succeeded: end any
                                            // notice an earlier session left
                                            // before this one can add its own.
                                            crate::notices::clear(
                                                &ah_clone,
                                                NoticeSource::Dictation,
                                            );
                                            // ── Structured event: paste succeeded, finish session ──
                                            if let (Some(ref s), Some(tracker)) =
                                                (&sid, ah_clone.try_state::<Arc<SessionTracker>>())
                                            {
                                                tracker.finish_session(
                                                    s,
                                                    paste_time.elapsed().as_millis() as u64,
                                                );
                                                info!("[PASTE-FLOW] finish_session done (PasteSucceeded emitted)");
                                            }
                                            if post_process_failed {
                                                // The dictation succeeded, just
                                                // not the polish: a warning,
                                                // not an error.
                                                crate::notices::raise(
                                                    &ah_clone,
                                                    Notice::new(
                                                        NoticeCode::PostProcessFailed,
                                                        NoticeSource::Dictation,
                                                    ),
                                                );
                                            }
                                        }
                                        Err(e) => {
                                            error!("Failed to paste transcription (clipboard fallback also failed): {}", e);
                                            info!("[PASTE-FLOW] paste() returned Err on main thread; failing session");

                                            // ── Structured event: paste failed ──
                                            if let (Some(ref s), Some(tracker)) =
                                                (&sid, ah_clone.try_state::<Arc<SessionTracker>>())
                                            {
                                                tracker.fail_session(
                                                    s,
                                                    &format!("Paste failed: {}", e),
                                                );
                                                info!("[PASTE-FLOW] fail_session done (PasteFailed emitted)");
                                            }

                                            // Both paste and clipboard fallback failed.
                                            crate::notices::raise(
                                                &ah_clone,
                                                Notice::new(
                                                    NoticeCode::PasteFailed,
                                                    NoticeSource::Dictation,
                                                ),
                                            );
                                        }
                                    }
                                    info!("[PASTE-FLOW] hiding recording overlay");
                                    utils::hide_recording_overlay(&ah_clone);
                                    info!("[PASTE-FLOW] resetting tray to Idle");
                                    set_tray_state(&ah_clone, TrayIconState::Idle);
                                    info!("[PASTE-FLOW] paste closure complete (overlay hidden, tray Idle)");
                                });

                                match result {
                                    Ok(()) => {
                                        info!("Main thread paste task submitted successfully")
                                    }
                                    Err(e) => {
                                        error!("Failed to run paste on main thread: {:?}", e);
                                        utils::hide_recording_overlay(&ah);
                                        set_tray_state(&ah, TrayIconState::Idle);
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            debug!("Global Shortcut Transcription error: {}", err);
                            // ── Structured event: transcription failed ──
                            if let (Some(ref s), Some(tracker)) =
                                (&sid, ah.try_state::<Arc<SessionTracker>>())
                            {
                                tracker.fail_session(s, &err.to_string());
                            }

                            // The full message goes to handy.log with the
                            // error! below; the notice carries it for the
                            // footer's detail row.
                            crate::notices::raise(
                                &ah,
                                Notice::new(
                                    NoticeCode::TranscriptionFailed,
                                    NoticeSource::Dictation,
                                )
                                .with_detail(err.to_string()),
                            );

                            // Get settings for error classification and fallback models
                            let settings = get_settings(&ah);

                            // Classify the error for retry handling
                            let failure_type = if err.to_string().contains("Model is not loaded")
                                || err.to_string().contains("failed to load")
                                || err.to_string().contains("Timed out waiting for model")
                            {
                                TranscriptionFailure::ModelLoadFailure {
                                    model_id: settings.selected_model.clone(),
                                    error: err.to_string(),
                                }
                            } else if err.to_string().contains("timed out") {
                                TranscriptionFailure::Timeout {
                                    model_id: settings.selected_model.clone(),
                                    duration_secs: 120,
                                }
                            } else {
                                TranscriptionFailure::Unknown {
                                    error: err.to_string(),
                                }
                            };

                            let fallback_models: Vec<String> = Vec::new();

                            // Save entry with empty text so user can retry
                            let history_entry_id = if wav_saved {
                                let entry_result = hm.save_entry(
                                    file_name.clone(),
                                    String::new(),
                                    post_process,
                                    None,
                                    None,
                                    None,
                                    false, // routed: not sent to router
                                    None,  // delivered_text: nothing was pasted
                                );

                                match entry_result {
                                    Ok(entry) => {
                                        info!(
                                            "Saved history entry {} for failed transcription",
                                            entry.id
                                        );
                                        Some(entry.id)
                                    }
                                    Err(save_err) => {
                                        error!("Failed to save failed history entry: {}", save_err);
                                        None
                                    }
                                }
                            } else {
                                None
                            };

                            // Add to retry queue for automatic retry
                            if wav_saved {
                                if let Some(retry_queue) =
                                    ah.try_state::<Arc<Mutex<TranscriptionRetryQueue>>>()
                                {
                                    let wav_path = hm.recordings_dir().join(&file_name);
                                    let model_id = {
                                        let settings = get_settings(&ah);
                                        settings.selected_model.clone()
                                    };

                                    if let Err(retry_err) =
                                        retry_queue.lock().add_failed_transcription(
                                            wav_path,
                                            model_id,
                                            fallback_models,
                                            failure_type,
                                            post_process,
                                            None, // post_process_prompt
                                            history_entry_id,
                                        )
                                    {
                                        error!(
                                            "Failed to add transcription to retry queue: {}",
                                            retry_err
                                        );
                                    } else {
                                        info!("Added failed transcription to retry queue for automatic retry");
                                    }
                                }
                            }

                            utils::hide_recording_overlay(&ah);
                            set_tray_state(&ah, TrayIconState::Idle);

                            // Play the failure/dismissal sound so the user hears
                            // that the transcription did not complete. We reuse the
                            // existing stop asset as a fallback because no error
                            // asset exists yet; the path resolution layer will
                            // fall back automatically.
                            play_feedback_sound(&ah, SoundType::Error);

                            // Emit a recoverable transcription error for the error dialog system
                            let model_id_for_error = {
                                let settings = get_settings(&ah);
                                settings.selected_model.clone()
                            };
                            crate::error_events::emit_transcription_error(
                                &ah,
                                &err.to_string(),
                                Some(&model_id_for_error),
                                true, // Transcription errors are generally retriable
                            );

                            // Explicitly drop the FinishGuard so the coordinator
                            // transitions out of Processing immediately. This is
                            // idempotent and avoids relying on the 30s processing
                            // timeout if any of the cleanup above stalls.
                            drop(_guard);
                        }
                    }
                }

                // After the main transcription pipeline completes (success or
                // failure), cancel the live captions stream if it is still
                // active. This releases the live captions engine lease so the
                // next recording starts fresh and does not feed leftover frames.
                if live_captions_enabled {
                    if let Some(ref live_tm) = live_captions_tm {
                        let live = live_tm.clone();
                        std::thread::spawn(move || {
                            let guard = live.lock();
                            guard.cancel_stream();
                        });
                    }
                }
            } else {
                warn!(
                    "[STOP-DIAGNOSTIC] rm.stop_recording returned None (no samples or binding mismatch) for binding: {}",
                    binding_id_spawn
                );
                // ── Structured event: no samples ──
                if let (Some(ref s), Some(tracker)) = (&sid, ah.try_state::<Arc<SessionTracker>>())
                {
                    tracker.fail_session(s, "No audio samples from recording stop");
                }
                utils::hide_recording_overlay(&ah);
                set_tray_state(&ah, TrayIconState::Idle);

                // If no samples were captured, make sure the live captions
                // stream is cancelled rather than left dangling.
                if live_captions_enabled {
                    if let Some(ref live_tm) = live_captions_tm {
                        let live = live_tm.clone();
                        std::thread::spawn(move || {
                            let guard = live.lock();
                            guard.cancel_stream();
                        });
                    }
                }
            }

            info!(
                "[STOP-DIAGNOSTIC] Async transcription task finishing for binding: {} (total elapsed {:?})",
                binding_id_spawn,
                async_start.elapsed()
            );
        });

        info!(
            "[STOP-DIAGNOSTIC] TranscribeAction::stop spawn completed in {:?}",
            stop_time.elapsed()
        );

        // Play audio feedback immediately so the user hears that stop was
        // registered even if transcription later fails or UI cleanup stalls.
        // This must happen on the main thread right after spawning the stop work.
        play_feedback_sound(app, SoundType::Stop);

        // UI/feedback updates are intentionally dispatched AFTER spawning the stop work.
        // They are best-effort: if any of them hangs (e.g. AppleScript mute after
        // sleep/wake, or overlay JS evaluation), it must not prevent the recording
        // from stopping and the visualizer from eventually hiding.
        set_tray_state(app, TrayIconState::Transcribing);
        show_transcribing_overlay(app);

        // Unmute in a detached thread so a stuck osascript/System Events cannot block
        // the stop path. The stop sound may be slightly delayed, but that is far
        // preferable to a hung recording.
        std::thread::spawn(move || {
            rm_mute.remove_mute();
        });

        info!(
            "[STOP-DIAGNOSTIC] TranscribeAction::stop UI/feedback dispatched in {:?}",
            stop_time.elapsed()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A non-blank finalize reply is adopted as the transcription verbatim.
    #[test]
    fn classify_adopts_non_blank_live_text() {
        match classify_live_finalize_reply(Ok(Some("hello".to_string()))) {
            LiveFinalOutcome::LiveText(text) => assert_eq!(text, "hello"),
            LiveFinalOutcome::FallBackToMain => {
                panic!("non-blank text must become the transcription")
            }
        }
    }

    /// Whitespace-only text is blank: fall back to the main model.
    #[test]
    fn classify_falls_back_on_blank_live_text() {
        assert!(matches!(
            classify_live_finalize_reply(Ok(Some("  ".to_string()))),
            LiveFinalOutcome::FallBackToMain
        ));
    }

    /// No finalized reply (stream never produced one) falls back.
    #[test]
    fn classify_falls_back_on_missing_reply() {
        assert!(matches!(
            classify_live_finalize_reply(Ok(None)),
            LiveFinalOutcome::FallBackToMain
        ));
    }

    /// A failed finalize falls back instead of erroring the session.
    #[test]
    fn classify_falls_back_on_error() {
        assert!(matches!(
            classify_live_finalize_reply(Err(anyhow::anyhow!("stream worker died"))),
            LiveFinalOutcome::FallBackToMain
        ));
    }
}

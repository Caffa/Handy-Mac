use crate::managers::history::{HistoryEntry, HistoryManager};
use crate::managers::model::ModelManager;
use crate::managers::transcription::TranscriptionManager;
use crate::settings;
use crate::tray_i18n::get_tray_translations;
use log::{debug, error, info, warn};
use parking_lot::Mutex;
use std::sync::Arc;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIcon;
use tauri::{AppHandle, Manager, Theme};
use tauri_plugin_clipboard_manager::ClipboardExt;

/// Global lock to prevent concurrent tray icon operations that cause RefCell panics.
/// The tray-icon crate uses RefCell internally, which panics on double-borrow.
/// This mutex serializes all tray operations to prevent the race condition.
static TRAY_LOCK: once_cell::sync::Lazy<Mutex<()>> = once_cell::sync::Lazy::new(|| Mutex::new(()));

/// Fire-and-forget dispatch of a tray operation to the main thread.
///
/// Every tray entry point must go through this: Tauri's tray icon/menu APIs
/// internally do `run_item_main_thread!` (dispatch to the main thread + a
/// *blocking* `rx.recv()`), so calling them from a background thread parks the
/// caller until the main loop drains the request. If the main thread is wedged,
/// every background caller wedges with it while holding `TRAY_LOCK` and the
/// coordinator thread stops dequeuing commands (see
/// `research/main-thread-hang-tray-lock-wedge-2026-10-23.md`). Dispatching
/// fire-and-forget keeps every caller park-free; ordering between tray ops is
/// preserved because they all drain from the same main-thread queue.
fn dispatch_tray_op<F: FnOnce() + Send + 'static>(app: &AppHandle, label: &str, op: F) {
    match app.run_on_main_thread(op) {
        Ok(()) => debug!("dispatched {label}"),
        Err(e) => error!("Failed to dispatch {label} to main thread: {}", e),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TrayIconState {
    Idle,
    Recording,
    Transcribing,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppTheme {
    Dark,
    Light,
    Colored, // Pink/colored theme for Linux
}

/// Gets the current app theme, with Linux defaulting to Colored theme
pub fn get_current_theme(app: &AppHandle) -> AppTheme {
    if cfg!(target_os = "linux") {
        // On Linux, always use the colored theme
        AppTheme::Colored
    } else {
        // On other platforms, map system theme to our app theme
        if let Some(main_window) = app.get_webview_window("main") {
            match main_window.theme().unwrap_or(Theme::Dark) {
                Theme::Light => AppTheme::Light,
                Theme::Dark => AppTheme::Dark,
                _ => AppTheme::Dark, // Default fallback
            }
        } else {
            AppTheme::Dark
        }
    }
}

/// Tracks the current tray icon state so `refresh_tray_icon` can re-render
/// the icon without callers needing to know the state (used by the Secure
/// Input monitor when the warning badge appears or disappears).
#[derive(Debug)]
pub struct CurrentTrayIconState(Mutex<TrayIconState>);

impl CurrentTrayIconState {
    pub fn new(initial: TrayIconState) -> Self {
        Self(Mutex::new(initial))
    }

    pub fn get(&self) -> TrayIconState {
        self.0.lock().clone()
    }
}

/// Gets the appropriate icon path for the given theme and state.
///
/// `badge` marks the idle icon while something needs attention (a notice, or
/// macOS Secure Input). Busy states keep their normal icons; the menu line
/// says what's wrong, so the badge doesn't vary by level.
pub fn get_icon_path(theme: AppTheme, state: TrayIconState, badge: bool) -> &'static str {
    if badge && state == TrayIconState::Idle {
        return match theme {
            AppTheme::Dark => "resources/tray_idle_warning.png",
            AppTheme::Light => "resources/tray_idle_warning_dark.png",
            AppTheme::Colored => "resources/handy_warning.png",
        };
    }
    match (theme, state) {
        // Dark theme uses light icons
        (AppTheme::Dark, TrayIconState::Idle) => "resources/tray_idle.png",
        (AppTheme::Dark, TrayIconState::Recording) => "resources/tray_recording.png",
        (AppTheme::Dark, TrayIconState::Transcribing) => "resources/tray_transcribing.png",
        // Light theme uses dark icons
        (AppTheme::Light, TrayIconState::Idle) => "resources/tray_idle_dark.png",
        (AppTheme::Light, TrayIconState::Recording) => "resources/tray_recording_dark.png",
        (AppTheme::Light, TrayIconState::Transcribing) => "resources/tray_transcribing_dark.png",
        // Colored theme uses pink icons (for Linux)
        (AppTheme::Colored, TrayIconState::Idle) => "resources/handy.png",
        (AppTheme::Colored, TrayIconState::Recording) => "resources/recording.png",
        (AppTheme::Colored, TrayIconState::Transcribing) => "resources/transcribing.png",
    }
}

pub fn set_tray_state(app: &AppHandle, icon: TrayIconState) {
    // Synchronously remember the state FIRST so a transition is never lost
    // (refresh_tray_icon reads it back, and a failed dispatch must not drop
    // e.g. Recording → Idle). This is a plain parking_lot mutex around an
    // enum clone — no main-thread hop involved.
    if let Some(current) = app.try_state::<CurrentTrayIconState>() {
        *current.0.lock() = icon.clone();
    }

    dispatch_tray_op(app, "set_tray_state", {
        let app = app.clone();
        move || {
            // Wrap in catch_unwind so any unexpected panic in tray operations
            // doesn't crash the app. The cancel button calls this, and a crash
            // here would leave the recording stuck with no way to recover.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Lock must never span a main-thread hop; RefCell safety comes
                // from main-thread serialization (this closure IS on the main
                // thread). try_lock so even a future off-main holder can never
                // wedge the main thread — the same guard pattern as
                // try_update_tray_menu.
                let Some(_guard) = TRAY_LOCK.try_lock() else {
                    warn!("TRAY_LOCK already held; skipping best-effort tray icon update");
                    return;
                };

                let Some(tray) = app.try_state::<TrayIcon>() else {
                    warn!("TrayIcon not available for icon change");
                    return;
                };
                let theme = get_current_theme(&app);
                // The badge marks anything needing attention: a notice, or
                // macOS Secure Input blocking the shortcuts.
                let badge = crate::secure_input::tray_warning_active(&app)
                    || crate::notices::tray_headline(&app).is_some();
                let icon_path = get_icon_path(theme, icon.clone(), badge);

                let resolved = app
                    .path()
                    .resolve(icon_path, tauri::path::BaseDirectory::Resource);
                match resolved {
                    Ok(path) => match Image::from_path(&path) {
                        Ok(img) => {
                            // Keep the template flag in lockstep with the icon. Upstream
                            // 37a26fd6 uses tauri 2.11's atomic set_icon_with_as_template;
                            // the fork's lockfile pins tauri 2.10.2 which lacks it, so
                            // the two calls stay adjacent (template is re-asserted on
                            // every icon refresh).
                            if let Err(e) = tray.set_icon(Some(img)) {
                                error!("Failed to set tray icon: {}", e);
                            }
                        }
                        Err(e) => error!("Failed to load tray icon image: {}", e),
                    },
                    Err(e) => error!("Failed to resolve tray icon path: {}", e),
                }
                if let Err(e) = tray.set_icon_as_template(true) {
                    error!("Failed to set tray icon as template: {}", e);
                }

                // Update menu based on state (internal version that doesn't re-acquire lock)
                update_tray_menu_internal(&app, &icon, None);
            }));
        }
    });
}

pub fn tray_tooltip() -> String {
    version_label()
}

/// Whether a dictation is recording, transcribing or delivering. Every start,
/// finish and cancel sets the tray state, so it's the record of that.
/// Background file jobs poll this to yield to dictation between chunks.
pub fn dictation_in_progress(app: &AppHandle) -> bool {
    app.try_state::<CurrentTrayIconState>()
        .is_some_and(|state| state.get() != TrayIconState::Idle)
}

/// Re-renders the tray icon + menu for the current state. Used by the Secure
/// Input monitor so the warning badge/menu entry appear and disappear without
/// a recording-state transition. No-op when the state was never tracked.
pub fn refresh_tray_icon(app: &AppHandle) {
    let current = app.try_state::<CurrentTrayIconState>().map(|s| s.get());
    if let Some(state) = current {
        set_tray_state(app, state);
    }
}

fn version_label() -> String {
    if cfg!(debug_assertions) {
        format!("Handy v{} (Dev)", env!("CARGO_PKG_VERSION"))
    } else {
        format!("Handy v{}", env!("CARGO_PKG_VERSION"))
    }
}

/// Internal implementation that updates the tray menu without acquiring the lock.
/// Called from within lock-holding functions like set_tray_state.
///
/// This rebuild is best-effort: it uses non-blocking reads for backend locks
/// (transcription engine, available models). If those locks are currently held
/// by streaming, model loading, or model scanning threads, the menu rebuild is
/// skipped for this cycle rather than blocking the main thread and freezing
/// the UI. The next refresh (e.g. on tray icon change or model-state-changed
/// event) will pick up the updated menu.
fn update_tray_menu_internal(app: &AppHandle, state: &TrayIconState, locale: Option<&str>) {
    let settings = settings::get_settings_safe(app);

    let locale = locale.unwrap_or(&settings.app_language);
    let strings = get_tray_translations(Some(locale.to_string()));

    // Platform-specific accelerators
    #[cfg(target_os = "macos")]
    let (settings_accelerator, quit_accelerator) = (Some("Cmd+,"), Some("Cmd+Q"));
    #[cfg(not(target_os = "macos"))]
    let (settings_accelerator, quit_accelerator) = (Some("Ctrl+,"), Some("Ctrl+Q"));

    // Create common menu items
    let version_label = version_label();
    let version_i = match MenuItem::with_id(app, "version", &version_label, false, None::<&str>) {
        Ok(item) => item,
        Err(e) => {
            error!("Failed to create version menu item: {}", e);
            return;
        }
    };
    let settings_i = match MenuItem::with_id(
        app,
        "settings",
        &strings.settings,
        true,
        settings_accelerator,
    ) {
        Ok(item) => item,
        Err(e) => {
            error!("Failed to create settings menu item: {}", e);
            return;
        }
    };
    let check_updates_i = match MenuItem::with_id(
        app,
        "check_updates",
        &strings.check_updates,
        settings.update_checks_enabled,
        None::<&str>,
    ) {
        Ok(item) => item,
        Err(e) => {
            error!("Failed to create check updates menu item: {}", e);
            return;
        }
    };
    let copy_last_transcript_i = match MenuItem::with_id(
        app,
        "copy_last_transcript",
        &strings.copy_last_transcript,
        true,
        None::<&str>,
    ) {
        Ok(item) => item,
        Err(e) => {
            error!("Failed to create copy last transcript menu item: {}", e);
            return;
        }
    };
    let model_loaded = app
        .try_state::<Arc<Mutex<TranscriptionManager>>>()
        .map(|tm| {
            tm.try_lock()
                .map(|guard| guard.try_is_model_loaded())
                .unwrap_or(false)
        })
        .unwrap_or(false);
    // A background file job holds the model: switching and unloading are
    // disabled until it ends. Read best-effort so a contended jobs lock can
    // never freeze the menu rebuild (it reads as busy, which only delays the
    // unlock by one refresh).
    let models_locked = app
        .try_state::<Arc<crate::managers::transcription_jobs::TranscriptionJobManager>>()
        .is_some_and(|jobs| jobs.try_is_busy());
    let quit_i = match MenuItem::with_id(app, "quit", &strings.quit, true, quit_accelerator) {
        Ok(item) => item,
        Err(e) => {
            error!("Failed to create quit menu item: {}", e);
            return;
        }
    };
    let separator = || PredefinedMenuItem::separator(app).expect("failed to create separator");

    // Build model submenu — label is the active model name
    let Some(model_manager) = app.try_state::<Arc<ModelManager>>() else {
        warn!("ModelManager not available for tray menu");
        return;
    };
    let Some(models) = model_manager.try_get_available_models() else {
        debug!("available_models lock is contended; skipping tray menu rebuild this cycle");
        return;
    };
    let current_model_id = &settings.selected_model;

    let mut downloaded: Vec<_> = models.into_iter().filter(|m| m.is_downloaded).collect();
    downloaded.sort_by(|a, b| a.name.cmp(&b.name));

    let submenu_label = downloaded
        .iter()
        .find(|m| m.id == *current_model_id)
        .map(|m| m.name.clone())
        .unwrap_or_else(|| strings.model.clone());

    let model_submenu = {
        let submenu = match Submenu::with_id(app, "model_submenu", &submenu_label, !models_locked) {
            Ok(s) => s,
            Err(e) => {
                error!("Failed to create model submenu: {}", e);
                return;
            }
        };

        for model in &downloaded {
            let is_active = model.id == *current_model_id;
            let item_id = format!("model_select:{}", model.id);
            let item = match CheckMenuItem::with_id(
                app,
                &item_id,
                &model.name,
                true,
                is_active,
                None::<&str>,
            ) {
                Ok(i) => i,
                Err(e) => {
                    error!("Failed to create model menu item: {}", e);
                    continue;
                }
            };
            let _ = submenu.append(&item);
        }

        submenu
    };

    let unload_model_i = match MenuItem::with_id(
        app,
        "unload_model",
        &strings.unload_model,
        model_loaded && !models_locked,
        None::<&str>,
    ) {
        Ok(item) => item,
        Err(e) => {
            error!("Failed to create unload model menu item: {}", e);
            return;
        }
    };

    let menu = match state {
        TrayIconState::Recording | TrayIconState::Transcribing => {
            let cancel_i =
                match MenuItem::with_id(app, "cancel", &strings.cancel, true, None::<&str>) {
                    Ok(item) => item,
                    Err(e) => {
                        error!("Failed to create cancel menu item: {}", e);
                        return;
                    }
                };
            match Menu::with_items(
                app,
                &[
                    &version_i,
                    &separator(),
                    &cancel_i,
                    &separator(),
                    &copy_last_transcript_i,
                    &separator(),
                    &settings_i,
                    &check_updates_i,
                    &separator(),
                    &quit_i,
                ],
            ) {
                Ok(m) => m,
                Err(e) => {
                    error!("Failed to create recording/transcribing menu: {}", e);
                    return;
                }
            }
        }
        TrayIconState::Idle => match Menu::with_items(
            app,
            &[
                &version_i,
                &separator(),
                &copy_last_transcript_i,
                &separator(),
                &model_submenu,
                &unload_model_i,
                &separator(),
                &settings_i,
                &check_updates_i,
                &separator(),
                &quit_i,
            ],
        ) {
            Ok(m) => m,
            Err(e) => {
                error!("Failed to create idle menu: {}", e);
                return;
            }
        },
    };

    let Some(tray) = app.try_state::<TrayIcon>() else {
        warn!("TrayIcon not available");
        return;
    };

    // Secure Input warning entry (macOS): clicking opens the settings window
    // where the full warning banner explains the situation. Locales that
    // haven't translated the key yet get the English string rather than a
    // blank menu item (build.rs emits "" for missing keys).
    let mut tooltip = version_label;
    let mut insert_position = 2;
    if crate::secure_input::tray_warning_active(app) {
        let mut label = strings.secure_input_warning.clone();
        if label.is_empty() {
            label = get_tray_translations(Some("en".to_string())).secure_input_warning;
        }
        if let Ok(warning_item) =
            MenuItem::with_id(app, "secure_input_warning", &label, true, None::<&str>)
        {
            // Both layouts start with [version, separator, ...]; slot the
            // warning in right below the version line so it's the first
            // actionable thing seen.
            let _ = menu.insert(&warning_item, insert_position);
            let _ = menu.insert(
                &PredefinedMenuItem::separator(app).unwrap(),
                insert_position + 1,
            );
            tooltip = format!("{} — {}", tooltip, label);
            insert_position += 2;
        }
    }

    // The newest notice at the highest level: clicking opens the window,
    // where the footer has the details.
    if let Some(notice) = crate::notices::tray_headline(app) {
        let label = notice.code.tray_title(&strings);
        if let Ok(notice_item) = MenuItem::with_id(app, "notice", label, true, None::<&str>) {
            let _ = menu.insert(&notice_item, insert_position);
            let _ = menu.insert(
                &PredefinedMenuItem::separator(app).unwrap(),
                insert_position + 1,
            );
        }
    }

    let _ = tray.set_menu(Some(menu));
    let _ = tray.set_tooltip(Some(tooltip));
}

/// Public function to update tray menu. Acquires the global TRAY_LOCK to prevent
/// concurrent RefCell borrows that would cause panics.
pub fn update_tray_menu(app: &AppHandle, state: &TrayIconState, locale: Option<&str>) {
    dispatch_tray_op(app, "update_tray_menu", {
        let app = app.clone();
        let state = state.clone();
        let locale = locale.map(str::to_string);
        move || {
            // Wrap in catch_unwind so any unexpected panic in menu operations
            // doesn't crash the app. Defense-in-depth with the individual match/return
            // error handling in update_tray_menu_internal.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(_guard) = TRAY_LOCK.try_lock() else {
                    debug!("TRAY_LOCK already held; skipping tray menu update");
                    return;
                };
                update_tray_menu_internal(&app, &state, locale.as_deref());
            }));
        }
    });
}

/// Best-effort variant of [`update_tray_menu`] that skips the rebuild if the
/// global tray lock is already held. Use this for event-driven refreshes
/// (e.g. `model-state-changed`) where multiple events can arrive in quick
/// succession and waiting on an in-progress rebuild could deadlock with backend
/// locks held by the same thread.
pub fn try_update_tray_menu(app: &AppHandle, state: &TrayIconState, locale: Option<&str>) {
    dispatch_tray_op(app, "try_update_tray_menu", {
        let app = app.clone();
        let state = state.clone();
        let locale = locale.map(str::to_string);
        move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let Some(_guard) = TRAY_LOCK.try_lock() else {
                    debug!("TRAY_LOCK already held; skipping best-effort tray menu update");
                    return;
                };
                update_tray_menu_internal(&app, &state, locale.as_deref());
            }));
        }
    });
}

fn last_transcript_text(entry: &HistoryEntry) -> &str {
    entry
        .post_processed_text
        .as_deref()
        .unwrap_or(&entry.transcription_text)
}

/// Whether Handy shows a tray (menu bar) icon: the setting is on and
/// `--no-tray` wasn't passed. See AGENTS.md "Window and tray behavior".
pub fn tray_enabled(settings: &settings::AppSettings, cli: &crate::cli::CliArgs) -> bool {
    settings.show_tray_icon && !cli.no_tray
}

/// [`tray_enabled`] for the running app.
pub fn tray_enabled_for(app: &AppHandle) -> bool {
    let cli = app
        .try_state::<crate::cli::CliArgs>()
        .map(|args| args.inner().clone())
        .unwrap_or_default();
    tray_enabled(&settings::get_settings(app), &cli)
}

/// Whether this launch starts as if the window had been closed. The setting
/// needs somewhere to live (tray, or macOS Dock); `--start-hidden` always
/// applies.
pub fn starts_hidden(settings: &settings::AppSettings, cli: &crate::cli::CliArgs) -> bool {
    if cli.start_hidden {
        return true;
    }
    settings.start_hidden && (cfg!(target_os = "macos") || tray_enabled(settings, cli))
}

pub fn set_tray_visibility(app: &AppHandle, visible: bool) {
    dispatch_tray_op(app, "set_tray_visibility", {
        let app = app.clone();
        move || {
            // try_lock so a contended tray lock can never wedge the main
            // thread (same guard pattern as try_update_tray_menu).
            let Some(_guard) = TRAY_LOCK.try_lock() else {
                warn!("TRAY_LOCK already held; skipping best-effort tray visibility update");
                return;
            };

            let Some(tray) = app.try_state::<TrayIcon>() else {
                warn!("TrayIcon not available");
                return;
            };
            if let Err(e) = tray.set_visible(visible) {
                error!("Failed to set tray visibility: {}", e);
            } else {
                info!("Tray visibility set to: {}", visible);
            }
        }
    });
}

pub fn copy_last_transcript(app: &AppHandle) {
    let Some(history_manager) = app.try_state::<Arc<HistoryManager>>() else {
        warn!("HistoryManager not available, cannot copy last transcript");
        return;
    };
    let entry = match history_manager.get_latest_completed_entry() {
        Ok(Some(entry)) => entry,
        Ok(None) => {
            warn!("No completed transcription history entries available for tray copy.");
            return;
        }
        Err(err) => {
            error!(
                "Failed to fetch last completed transcription entry: {}",
                err
            );
            return;
        }
    };

    let text = last_transcript_text(&entry);
    if text.trim().is_empty() {
        warn!("Last completed transcription is empty; skipping tray copy.");
        return;
    }

    if let Err(err) = app.clipboard().write_text(text) {
        error!("Failed to copy last transcript to clipboard: {}", err);
        return;
    }

    info!("Copied last transcript to clipboard via tray.");
}

#[cfg(test)]
mod startup_tests {
    use super::{starts_hidden, tray_enabled};
    use crate::cli::CliArgs;
    use crate::settings::get_default_settings;

    fn case(tray_setting: bool, hidden_setting: bool, no_tray: bool, start_hidden: bool) -> bool {
        let mut settings = get_default_settings();
        settings.show_tray_icon = tray_setting;
        settings.start_hidden = hidden_setting;
        let cli = CliArgs {
            no_tray,
            start_hidden,
            ..Default::default()
        };
        starts_hidden(&settings, &cli)
    }

    #[test]
    fn no_tray_flag_turns_the_tray_off() {
        let settings = get_default_settings();
        assert!(tray_enabled(&settings, &CliArgs::default()));
        let cli = CliArgs {
            no_tray: true,
            ..Default::default()
        };
        assert!(!tray_enabled(&settings, &cli));
    }

    #[test]
    fn start_hidden_with_tray() {
        assert!(!case(true, false, false, false));
        assert!(case(true, true, false, false));
        assert!(case(true, false, false, true));
    }

    #[test]
    fn start_hidden_flag_is_honored_without_tray() {
        assert!(case(false, false, false, true));
        assert!(case(true, false, true, true));
    }

    #[test]
    fn start_hidden_setting_without_tray_depends_on_platform() {
        let expected = cfg!(target_os = "macos");
        assert_eq!(case(false, true, false, false), expected);
        assert_eq!(case(true, true, true, false), expected);
    }
}

#[cfg(test)]
mod tests {
    use super::{get_icon_path, last_transcript_text, AppTheme, TrayIconState};
    use crate::managers::history::HistoryEntry;

    fn build_entry(transcription: &str, post_processed: Option<&str>) -> HistoryEntry {
        HistoryEntry {
            id: 1,
            file_name: "handy-1.wav".to_string(),
            timestamp: 0,
            saved: false,
            title: "Recording".to_string(),
            transcription_text: transcription.to_string(),
            delivered_text: None,
            post_processed_text: post_processed.map(|text| text.to_string()),
            post_process_prompt: None,
            post_process_requested: false,
            model_id: None,
            routed: false,
            routing_result: None,
            file_name_vad: None,
            tags: None,
            ground_truth: None,
            quality: None,
            speech_speed: None,
            source_name: None,
        }
    }

    #[test]
    fn uses_post_processed_text_when_available() {
        let entry = build_entry("raw", Some("processed"));
        assert_eq!(last_transcript_text(&entry), "processed");
    }

    #[test]
    fn falls_back_to_raw_transcription() {
        let entry = build_entry("raw", None);
        assert_eq!(last_transcript_text(&entry), "raw");
    }

    #[test]
    fn the_badge_shows_at_idle_only_and_exists() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        for theme in [AppTheme::Dark, AppTheme::Light, AppTheme::Colored] {
            let badged = get_icon_path(theme.clone(), TrayIconState::Idle, true);
            assert_ne!(
                badged,
                get_icon_path(theme.clone(), TrayIconState::Idle, false)
            );
            assert!(root.join(badged).is_file(), "{badged} is missing");
            assert_eq!(
                get_icon_path(theme.clone(), TrayIconState::Recording, true),
                get_icon_path(theme, TrayIconState::Recording, false)
            );
        }
    }
}

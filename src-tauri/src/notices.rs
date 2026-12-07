//! Notices: how Handy reports a failure that happens in the background.
//! [`raise`] is the one way to do it.
//!
//! Fork adaptation of upstream b99b9af2: upstream's dictation notices replace
//! the overlay window. The fork's overlay visibility is owned by the
//! `AppState` machine (`useAppState` is the sole frontend authority), and a
//! dictation failure ends its session, so the overlay is gone by the time a
//! notice fires. Notices therefore never touch the overlay here — they
//! surface as a toast/panel in the main window, the footer chip and the tray
//! badge. There is no `raise_without_overlay` and no `dismiss_overlay_notice`.

use crate::tray;
use crate::tray_i18n::TrayStrings;
use log::warn;
use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{AppHandle, Manager, State};
use tauri_specta::Event;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum NoticeLevel {
    /// Nothing came out, or Handy can't do its job.
    Error,
    /// The user got a result, but not the one they set up.
    Warning,
}

/// Each source has one slot in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum NoticeSource {
    Dictation,
    File,
    Model,
}

/// The frontend maps each code to its text in `src/lib/notices.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub enum NoticeCode {
    TranscriptionFailed,
    PasteFailed,
    NoMicrophone,
    MicrophoneSilent,
    MicPermissionDenied,
    RecordingFailed,
    ModelLoadFailed,
    NoModelSelected,
    PostProcessFailed,
    FileTranscriptionFailed,
    FilePostProcessFailed,
}

impl NoticeCode {
    fn level(self) -> NoticeLevel {
        match self {
            Self::TranscriptionFailed
            | Self::PasteFailed
            | Self::NoMicrophone
            | Self::MicrophoneSilent
            | Self::MicPermissionDenied
            | Self::RecordingFailed
            | Self::ModelLoadFailed
            | Self::NoModelSelected
            | Self::FileTranscriptionFailed => NoticeLevel::Error,
            Self::PostProcessFailed | Self::FilePostProcessFailed => NoticeLevel::Warning,
        }
    }

    /// The same `errors.*Title` string the frontend shows (see `build.rs`).
    pub fn tray_title(self, strings: &TrayStrings) -> &str {
        match self {
            Self::TranscriptionFailed => &strings.transcription_failed_title,
            Self::PasteFailed => &strings.paste_failed_title,
            Self::NoMicrophone => &strings.no_input_device_title,
            Self::MicrophoneSilent => &strings.microphone_silent_title,
            Self::MicPermissionDenied => &strings.mic_permission_denied_title,
            Self::RecordingFailed => &strings.recording_failed_title,
            Self::ModelLoadFailed => &strings.model_load_failed_title,
            Self::NoModelSelected => &strings.no_model_selected_title,
            Self::PostProcessFailed => &strings.post_process_failed_title,
            Self::FileTranscriptionFailed => &strings.file_transcription_failed_title,
            Self::FilePostProcessFailed => &strings.file_post_process_failed_title,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct Notice {
    pub code: NoticeCode,
    pub level: NoticeLevel,
    pub source: NoticeSource,
    /// What only Rust knows, such as a model name or a raw error.
    pub detail: Option<String>,
}

impl Notice {
    pub fn new(code: NoticeCode, source: NoticeSource) -> Self {
        Self {
            code,
            level: code.level(),
            source,
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<Option<String>>) -> Self {
        self.detail = detail.into();
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct NoticesChanged {
    /// Every active notice, newest first.
    pub notices: Vec<Notice>,
    /// `None` when a notice was cleared.
    pub raised: Option<Notice>,
}

/// The active notices, newest first.
///
/// Fork convention: `parking_lot::Mutex` (upstream used `std::sync::Mutex`
/// with poison recovery; parking_lot doesn't poison, so the lock guard is
/// plain).
#[derive(Default)]
pub struct NoticeStore(parking_lot::Mutex<Vec<Notice>>);

fn insert(active: &mut Vec<Notice>, notice: Notice) {
    remove(active, notice.source, None);
    active.insert(0, notice);
}

/// Removes the source's notice, if it has `code` when one is given. Returns
/// whether one was removed.
fn remove(active: &mut Vec<Notice>, source: NoticeSource, code: Option<NoticeCode>) -> bool {
    let before = active.len();
    active.retain(|notice| notice.source != source || code.is_some_and(|code| notice.code != code));
    active.len() != before
}

/// The notice the tray shows: the newest at the highest level.
fn headline(active: &[Notice]) -> Option<&Notice> {
    active
        .iter()
        .find(|notice| notice.level == NoticeLevel::Error)
        .or(active.first())
}

/// Sent under the store's lock, so the last event always matches the store.
fn publish(app: &AppHandle, active: &[Notice], raised: Option<Notice>) {
    let event = NoticesChanged {
        notices: active.to_vec(),
        raised,
    };
    if let Err(e) = event.emit(app) {
        warn!("Failed to emit notices-changed: {e}");
    }
}

/// Replaces the source's previous notice.
pub fn raise(app: &AppHandle, notice: Notice) {
    let store = app.state::<NoticeStore>();
    let mut active = store.0.lock();
    insert(&mut active, notice.clone());
    publish(app, &active, Some(notice));
    drop(active);
    tray::refresh_tray_icon(app);
}

/// Call when `source` next succeeds, before raising anything about that run.
pub fn clear(app: &AppHandle, source: NoticeSource) {
    clear_matching(app, source, None);
}

/// Clears the source's notice, but only if it has `code` when one is given.
pub fn clear_matching(app: &AppHandle, source: NoticeSource, code: Option<NoticeCode>) {
    let cleared = {
        let store = app.state::<NoticeStore>();
        let mut active = store.0.lock();
        let cleared = remove(&mut active, source, code);
        if cleared {
            publish(app, &active, None);
        }
        cleared
    };
    if cleared {
        tray::refresh_tray_icon(app);
    }
}

pub fn tray_headline(app: &AppHandle) -> Option<Notice> {
    let store = app.state::<NoticeStore>();
    let active = store.0.lock();
    headline(&active).cloned()
}

#[tauri::command]
#[specta::specta]
pub fn get_active_notices(store: State<'_, NoticeStore>) -> Vec<Notice> {
    store.0.lock().clone()
}

/// The user is done with a notice. Matching the code leaves alone a newer
/// notice that replaced it after the user's view was drawn.
#[tauri::command]
#[specta::specta]
pub fn dismiss_notice(app: AppHandle, source: NoticeSource, code: NoticeCode) {
    clear_matching(&app, source, Some(code));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictation(code: NoticeCode) -> Notice {
        Notice::new(code, NoticeSource::Dictation)
    }

    fn file(code: NoticeCode) -> Notice {
        Notice::new(code, NoticeSource::File)
    }

    #[test]
    fn each_source_keeps_only_its_newest_notice_newest_first() {
        let mut active = Vec::new();
        insert(&mut active, dictation(NoticeCode::PasteFailed));
        insert(&mut active, file(NoticeCode::FileTranscriptionFailed));
        insert(&mut active, dictation(NoticeCode::PostProcessFailed));

        assert_eq!(
            active,
            vec![
                dictation(NoticeCode::PostProcessFailed),
                file(NoticeCode::FileTranscriptionFailed),
            ]
        );
    }

    #[test]
    fn no_model_selected_is_an_error() {
        assert_eq!(NoticeCode::NoModelSelected.level(), NoticeLevel::Error);
    }

    #[test]
    fn clearing_removes_only_that_source() {
        let mut active = vec![file(NoticeCode::FileTranscriptionFailed)];

        assert!(!remove(&mut active, NoticeSource::Dictation, None));
        assert!(remove(&mut active, NoticeSource::File, None));
        assert!(active.is_empty());
    }

    #[test]
    fn dismissing_spares_a_newer_notice_from_the_same_source() {
        let mut active = vec![dictation(NoticeCode::PasteFailed)];

        let stale = Some(NoticeCode::PostProcessFailed);
        assert!(!remove(&mut active, NoticeSource::Dictation, stale));
        assert_eq!(active, vec![dictation(NoticeCode::PasteFailed)]);

        let shown = Some(NoticeCode::PasteFailed);
        assert!(remove(&mut active, NoticeSource::Dictation, shown));
        assert!(active.is_empty());
    }

    #[test]
    fn headline_prefers_an_older_error_to_a_newer_warning() {
        let mut active = Vec::new();
        assert_eq!(headline(&active), None);

        insert(&mut active, file(NoticeCode::FileTranscriptionFailed));
        insert(&mut active, dictation(NoticeCode::PostProcessFailed));
        assert_eq!(
            headline(&active),
            Some(&file(NoticeCode::FileTranscriptionFailed))
        );
    }

    #[test]
    fn notice_new_sets_level_from_code() {
        let error = Notice::new(NoticeCode::TranscriptionFailed, NoticeSource::Dictation);
        assert_eq!(error.level, NoticeLevel::Error);
        assert_eq!(error.detail, None);

        let warning = Notice::new(NoticeCode::PostProcessFailed, NoticeSource::File)
            .with_detail("late".to_string());
        assert_eq!(warning.level, NoticeLevel::Warning);
        assert_eq!(warning.detail.as_deref(), Some("late"));
    }
}

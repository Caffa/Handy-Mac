use crate::input;
use crate::settings;
use crate::settings::{OverlayPosition, OverlayScreenTarget};
use crate::transcription_coordinator::{emit_app_state, AppState};
use log::{debug, info};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Runtime};

use crate::transcription_coordinator::TranscriptionCoordinator;

/// Session counter for overlay hide-guard. Incremented when a new recording
/// starts so any pending hide from a previous session is invalidated.
static OVERLAY_SESSION: AtomicU64 = AtomicU64::new(0);

/// Bump the overlay session counter. Called when a new recording starts.
/// Any pending hide operation from a previous session will see the session
/// has changed and will skip hiding the window.
///
/// NOTE: This is kept primarily for the existing overlay unit tests; new
/// callers should use `next_overlay_session()` to obtain the id of the
/// session that is starting.
#[allow(dead_code)]
pub fn bump_overlay_session() -> u64 {
    OVERLAY_SESSION.fetch_add(1, Ordering::SeqCst)
}

/// Return the next session id (post-increment value). Use this when you need
/// the id of the session that is starting.
pub fn next_overlay_session() -> u64 {
    OVERLAY_SESSION.fetch_add(1, Ordering::SeqCst) + 1
}

/// Return the current overlay session id without incrementing.
pub fn current_overlay_session() -> u64 {
    OVERLAY_SESSION.load(Ordering::SeqCst)
}

/// Global flag controlling whether the overlay can become the key window
/// (accept keyboard input). Set to true when the user is editing transcription
/// text in the overlay, and restored to false when editing ends.
/// On macOS, the RecordingOverlayPanel class has `can_become_key_window: false`
/// which prevents it from accepting keyboard input. When this flag is true,
/// the swizzled `canBecomeKeyWindow` method returns true, allowing the panel
/// to become key and accept keyboard focus for text editing.
#[cfg(target_os = "macos")]
static OVERLAY_CAN_BECOME_KEY: AtomicBool = AtomicBool::new(false);

/// Global flag for cursor tracking on macOS.
/// When the cursor enters the overlay (via NSTrackingArea), this flag is set
/// to true and `ignoresMouseEvents` is disabled, allowing mouse events to
/// reach the webview for interactive elements (cancel button, edit textarea).
/// When the cursor exits the overlay, the flag is set to false and
/// `ignoresMouseEvents` is re-enabled, making the panel click-through.
///
/// BUGFIX (Fix 5): This replaces the React onMouseEnter/onMouseLeave approach,
/// which has a chicken-and-egg problem: the panel is click-through, so mouse
/// events can't reach the webview to trigger the handlers. NSTrackingArea with
/// ActiveAlways fires cursor-tracking events even for click-through panels.
#[cfg(target_os = "macos")]
static OVERLAY_CURSOR_IN_PANEL: AtomicBool = AtomicBool::new(false);

/// When true, the mouseEntered callback does NOT disable ignoresMouseEvents.
/// This keeps the panel fully click-through during non-interactive phases
/// (router filing, result display) so the transparent window doesn't steal clicks.
static OVERLAY_FORCE_CLICK_THROUGH: AtomicBool = AtomicBool::new(false);

/// Measured live-caption content height, in logical points (webview CSS px),
/// reported by the frontend while live captions render. 0 = no override.
/// Only ever applied through [`overlay_window_height_for_state`], which
/// clamps it to the live-captions base height and the monitor.
static CAPTION_CONTENT_HEIGHT: AtomicU32 = AtomicU32::new(0);

/// Overlay session the stored [`CAPTION_CONTENT_HEIGHT`] belongs to. A
/// height measured during a previous recording must never resize the
/// current one — the frontend clears on deactivate, but this tag is the
/// belt-and-suspenders guard against a missed clear.
static CAPTION_HEIGHT_SESSION: AtomicUsize = AtomicUsize::new(0);

// Cached "overlay is enabled" flag, kept in sync with the overlay_position
// setting. Avoids reading the Tauri store on every audio callback (~24 Hz
// during recording). Defaults to false so the audio path doesn't emit until
// lib.rs::setup populates the cache from initial settings.
static OVERLAY_ENABLED: AtomicBool = AtomicBool::new(false);

// Throttle mic-level emission to ~30 FPS to mitigate the WebKitWebProcess
// memory leak (tauri-apps/wry#1489). The raw audio callback fires far faster
// than the UI needs; capping the rate cuts per-frame eval_script/IPC volume.
static LAST_MIC_LEVEL_EMIT: AtomicU64 = AtomicU64::new(0);
const EMIT_THROTTLE_MS: u64 = 33; // ~30 FPS

/// Swizzle the `canBecomeKeyWindow` method on the RecordingOverlayPanel class
/// to check the `OVERLAY_CAN_BECOME_KEY` global flag instead of always returning false.
/// This must be called once after the RecordingOverlayPanel class is registered
/// with the Objective-C runtime (i.e., after `create_recording_overlay` creates the panel).
///
/// # Safety
/// This uses the Objective-C runtime to replace a method implementation. It is safe
/// because:
/// - The RecordingOverlayPanel class exists (created by `tauri_panel!` macro)
/// - The replacement function has the correct signature for `canBecomeKeyWindow`
/// - The `OVERLAY_CAN_BECOME_KEY` flag is accessed with atomic ordering
#[cfg(target_os = "macos")]
fn swizzle_can_become_key_window() {
    use objc2::runtime::AnyClass;

    let class_name = c"RecordingOverlayPanel";
    let Some(class) = AnyClass::get(class_name) else {
        log::error!("swizzle_can_become_key_window: RecordingOverlayPanel class not found");
        return;
    };

    // Safety: We're replacing the `canBecomeKeyWindow` instance method on
    // RecordingOverlayPanel. This is an instance method that returns BOOL (bool).
    // Our replacement reads a global AtomicBool, which is thread-safe.
    unsafe {
        /// Replacement canBecomeKeyWindow implementation that reads the global flag.
        /// This is called by the Objective-C runtime when the window system checks
        /// whether this panel can become the key window.
        ///
        /// # Safety
        /// The Objective-C runtime passes `self` and `_cmd` as the first two
        /// arguments, matching the standard messaging convention.
        unsafe extern "C-unwind" fn overlay_can_become_key(
            _this: *mut objc2::runtime::AnyObject,
            _cmd: objc2::runtime::Sel,
        ) -> bool {
            OVERLAY_CAN_BECOME_KEY.load(Ordering::SeqCst)
        }

        let sel = objc2::sel!(canBecomeKeyWindow);
        // Type encoding for canBecomeKeyWindow method:
        // Return type: BOOL (encoded as "B" on macOS ARM64 where BOOL = bool)
        // The self and _cmd parameters are implicit in ObjC encoding.
        let types = c"B";
        let imp: objc2::runtime::Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(
                *mut objc2::runtime::AnyObject,
                objc2::runtime::Sel,
            ) -> bool,
            objc2::runtime::Imp,
        >(overlay_can_become_key);
        objc2::ffi::class_replaceMethod(
            class as *const AnyClass as *mut AnyClass,
            sel,
            imp,
            types.as_ptr(),
        );
    }

    log::info!("swizzle_can_become_key_window: Successfully swizzled canBecomeKeyWindow on RecordingOverlayPanel");
}

/// Swizzle `mouseEntered:` and `mouseExited:` on RecordingOverlayPanel to handle
/// cursor tracking for click-through overlays.
///
/// BUGFIX (Fix 5): The cancel button on the overlay relies on React `onMouseEnter`
/// to toggle click-through off, but `onMouseEnter` can't fire while the NSPanel is
/// click-through (`ignoresMouseEvents = true`). This is a chicken-and-egg problem.
///
/// The solution uses macOS's NSTrackingArea with `NSTrackingActiveAlways`, which
/// fires `mouseEntered:` and `mouseExited:` events even for click-through panels.
/// When the cursor enters the panel, we temporarily disable `ignoresMouseEvents`
/// so interactive elements can receive events. When the cursor exits, we re-enable
/// `ignoresMouseEvents` for click-through.
///
/// This is the standard pattern used by macOS HUD/floating-overlay apps.
#[cfg(target_os = "macos")]
fn swizzle_mouse_tracking() {
    use objc2::runtime::AnyClass;

    let class_name = c"RecordingOverlayPanel";
    let Some(class) = AnyClass::get(class_name) else {
        log::error!("swizzle_mouse_tracking: RecordingOverlayPanel class not found");
        return;
    };

    unsafe {
        // Swizzle mouseEntered: — called when the cursor enters the tracking area.
        // When the cursor enters the panel, we disable ignoresMouseEvents so the
        // webview can receive mouse events for interactive elements.
        unsafe extern "C-unwind" fn overlay_mouse_entered(
            this: &objc2::runtime::AnyObject,
            _cmd: objc2::runtime::Sel,
            _event: &objc2::runtime::AnyObject,
        ) {
            OVERLAY_CURSOR_IN_PANEL.store(true, Ordering::SeqCst);

            // If force click-through is enabled, don't disable ignoresMouseEvents.
            // This keeps the panel click-through during non-interactive phases
            // (router filing, result display) so the transparent window doesn't block clicks.
            if OVERLAY_FORCE_CLICK_THROUGH.load(Ordering::SeqCst) {
                log::debug!(
                    "Overlay mouse entered: force click-through active, keeping ignoresMouseEvents"
                );
                return;
            }

            // Disable ignoresMouseEvents so interactive elements (buttons,
            // textareas) can receive mouse events.
            let _: () = objc2::msg_send![this, setIgnoresMouseEvents: false];

            log::debug!("Overlay mouse entered: disabled ignoresMouseEvents");
        }

        let mouse_entered_sel = objc2::sel!(mouseEntered:);
        let types = c"v@:@";
        let imp: objc2::runtime::Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(
                &objc2::runtime::AnyObject,
                objc2::runtime::Sel,
                &objc2::runtime::AnyObject,
            ),
            objc2::runtime::Imp,
        >(overlay_mouse_entered);
        objc2::ffi::class_replaceMethod(
            class as *const AnyClass as *mut AnyClass,
            mouse_entered_sel,
            imp,
            types.as_ptr(),
        );

        // Swizzle mouseExited: — called when the cursor exits the tracking area.
        // When the cursor exits the panel, we re-enable ignoresMouseEvents for
        // click-through behavior.
        unsafe extern "C-unwind" fn overlay_mouse_exited(
            this: &objc2::runtime::AnyObject,
            _cmd: objc2::runtime::Sel,
            _event: &objc2::runtime::AnyObject,
        ) {
            OVERLAY_CURSOR_IN_PANEL.store(false, Ordering::SeqCst);

            // Only re-enable click-through if the overlay doesn't need keyboard focus.
            // If the user is editing text (can_become_key), we keep mouse events enabled
            // so they can continue interacting with the text area.
            if !OVERLAY_CAN_BECOME_KEY.load(Ordering::SeqCst) {
                let _: () = objc2::msg_send![this, setIgnoresMouseEvents: true];
            }

            log::debug!("Overlay mouse exited: re-enabled ignoresMouseEvents");
        }

        let mouse_exited_sel = objc2::sel!(mouseExited:);
        let types = c"v@:@";
        let imp: objc2::runtime::Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(
                &objc2::runtime::AnyObject,
                objc2::runtime::Sel,
                &objc2::runtime::AnyObject,
            ),
            objc2::runtime::Imp,
        >(overlay_mouse_exited);
        objc2::ffi::class_replaceMethod(
            class as *const AnyClass as *mut AnyClass,
            mouse_exited_sel,
            imp,
            types.as_ptr(),
        );
    }

    log::info!("swizzle_mouse_tracking: Successfully swizzled mouseEntered:/mouseExited: on RecordingOverlayPanel");
}

/// Add an NSTrackingArea to the overlay panel so that mouseEntered:/mouseExited:
/// are called even when the panel is click-through (ignoresMouseEvents = true).
///
/// BUGFIX (Fix 5): Without this tracking area, the swizzled mouseEntered:/mouseExited:
/// methods would never be called, and we'd have no way to detect when the cursor
/// enters/exits the overlay while it's click-through.
///
/// The NSTrackingActiveAlways option ensures tracking works regardless of the
/// panel's active state, which is critical for a floating overlay that should
/// work even when another app is frontmost.
#[cfg(target_os = "macos")]
fn add_cursor_tracking_area(app_handle: &AppHandle) {
    use objc2_app_kit::NSTrackingAreaOptions;

    let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") else {
        log::debug!("add_cursor_tracking_area: overlay window not found");
        return;
    };

    let Ok(panel) = overlay_window.to_panel::<RecordingOverlayPanel>() else {
        log::debug!("add_cursor_tracking_area: could not convert to panel");
        return;
    };

    // Get the content view of the panel. This is the NSView that fills the
    // panel and is where we add the tracking area.
    let content_view = panel.content_view();

    // Get the window (panel) from the content view. The window IS the
    // RecordingOverlayPanel, which is where we swizzled mouseEntered:/mouseExited:.
    // We set the window as the tracking area's owner so that mouse tracking events
    // are delivered to the panel (where our swizzled handlers are), not to the
    // content view.
    //
    // BUGFIX: Previously, the content_view was set as the owner, which meant
    // mouseEntered:/mouseExited: were delivered to the content view (NSView).
    // But we swizzled these methods on RecordingOverlayPanel (NSPanel), so the
    // events never reached our handlers. Setting the panel as the owner ensures
    // the events go to the right place.
    let window: Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> =
        unsafe { objc2::msg_send![&content_view, window] };
    let Some(window) = window else {
        log::error!("add_cursor_tracking_area: content view has no window");
        return;
    };

    // Create NSTrackingArea options:
    // MouseEnteredAndExited: fire when cursor enters/exits the tracking rect
    // ActiveAlways: fire even when the app is inactive or the panel is click-through
    // InVisibleRect: automatically update the tracking rect when the view resizes
    let options = NSTrackingAreaOptions::MouseEnteredAndExited
        | NSTrackingAreaOptions::ActiveAlways
        | NSTrackingAreaOptions::InVisibleRect;

    // Create the tracking area covering the entire content view.
    // The window (panel) is the owner — mouseEntered:/mouseExited: messages will be
    // delivered to the panel, where our swizzled handlers will toggle ignoresMouseEvents.
    //
    // NOTE: The owner is NOT retained by the tracking area on macOS 10.10+.
    // The window outlives the tracking area (the tracking area is added to the
    // content view, which is owned by the window), so this is safe.
    //
    // We use raw msg_send! because NSTrackingArea::alloc() requires a
    // MainThreadMarker which is awkward to obtain in this context.
    // Since this code runs on the main thread (via run_on_main_thread), this is safe.
    let bounds: objc2_foundation::NSRect = unsafe { objc2::msg_send![&content_view, bounds] };
    let tracking_area: objc2::rc::Retained<objc2_app_kit::NSTrackingArea> = unsafe {
        let alloc: *mut objc2_app_kit::NSTrackingArea =
            objc2::msg_send![objc2_app_kit::NSTrackingArea::class(), alloc];
        let area: *mut objc2_app_kit::NSTrackingArea = objc2::msg_send![
            alloc,
            initWithRect: bounds,
            options: options.bits(),
            owner: &*window as *const _,
            userInfo: objc2::ffi::nil
        ];
        objc2::rc::Retained::from_raw(area).expect("NSTrackingArea init failed")
    };

    // Add the tracking area to the content view.
    // SAFETY: addTrackingArea retains the tracking area for the view's lifetime.
    unsafe {
        let _: () = objc2::msg_send![&content_view, addTrackingArea: &*tracking_area];
    }

    log::info!("add_cursor_tracking_area: added NSTrackingArea to overlay panel");
}

/// Tauri command to toggle the overlay window's ability to become the key window
/// (accept keyboard input). On macOS, this swizzles the RecordingOverlayPanel's
/// `canBecomeKeyWindow` method to check a global flag.
///
/// When `can_become_key` is true, the overlay can accept keyboard focus,
/// enabling text editing in the transcription preview. When false, the overlay
/// returns to its default behavior of not accepting keyboard input.
///
/// On non-macOS platforms, this is a no-op (keyboard input works by default).
#[tauri::command]
#[specta::specta]
pub fn set_overlay_can_become_key(app: AppHandle, can_become_key: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        OVERLAY_CAN_BECOME_KEY.store(can_become_key, Ordering::SeqCst);

        if let Some(overlay_window) = app.get_webview_window("recording_overlay") {
            let window = overlay_window.clone();
            let _ = overlay_window.run_on_main_thread(move || {
                if let Ok(panel) = window.to_panel::<RecordingOverlayPanel>() {
                    if can_become_key {
                        // Make the panel the key window so it receives keyboard input.
                        // This is necessary because the overlay is normally non-activating
                        // and cannot become key by default.
                        panel.make_key_and_order_front();
                    } else {
                        // Resign key window status when editing ends, restoring
                        // the overlay's normal click-through behavior.
                        panel.resign_key_window();
                    }
                }
            });
        }

        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, can_become_key);
        Ok(())
    }
}

/// Tauri command to force the overlay panel to stay click-through regardless
/// of cursor position. When force_click_through is true, the mouseEntered
/// callback does NOT disable ignoresMouseEvents, so the panel never steals
/// clicks even when the cursor enters the panel area.
///
/// Used during non-interactive phases (router filing, result display) where
/// the overlay shows status text but nothing the user needs to interact with.
#[tauri::command]
#[specta::specta]
pub fn set_overlay_force_click_through(
    app: AppHandle,
    force_click_through: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        OVERLAY_FORCE_CLICK_THROUGH.store(force_click_through, Ordering::SeqCst);
        log::debug!("set_overlay_force_click_through: {}", force_click_through);

        // When enabling force click-through, also restore ignoresMouseEvents(true)
        // in case the NSTrackingArea's mouseEntered already disabled it.
        if force_click_through {
            if let Some(overlay_window) = app.get_webview_window("recording_overlay") {
                let window = overlay_window.clone();
                let _ = overlay_window.run_on_main_thread(move || {
                    if let Ok(panel) = window.to_panel::<RecordingOverlayPanel>() {
                        panel.set_ignores_mouse_events(true);
                    }
                });
            }
        }
    }
    Ok(())
}

/// Tauri command to record the live caption box's measured content height
/// and grow the overlay panel to fit it.
///
/// The frontend (`useCaptionPanelGrow`) measures the caption box with a
/// ResizeObserver and reports its height in logical points (webview CSS px,
/// already scale-aware — see [`overlay_window_height_for_state`]'s units
/// contract). The height is stored session-tagged (`0` is an explicit
/// clear/no override) and applied by resizing the panel to the clamped
/// result, with y recomputed by the SAME formula
/// `position_overlay_on_monitor` uses so the pill never moves.
///
/// Fire-and-forget by design: this is a background resize during active
/// dictation, so set_position + set_size are applied in one main-thread
/// closure with no blocking wait on completion.
#[tauri::command]
#[specta::specta]
pub fn set_overlay_caption_content_height(app: AppHandle, height: f64) -> Result<(), String> {
    let height = height.round().max(0.0);

    // Persist: session-tagged. 0.0 is an explicit clear/no override.
    if height > 0.0 {
        let session = current_overlay_session();
        CAPTION_CONTENT_HEIGHT.store(height as u32, Ordering::SeqCst);
        CAPTION_HEIGHT_SESSION.store(session as usize, Ordering::SeqCst);
        info!(
            "set_overlay_caption_content_height: stored {} for session {}",
            height, session
        );
    } else {
        CAPTION_CONTENT_HEIGHT.store(0, Ordering::SeqCst);
        CAPTION_HEIGHT_SESSION.store(0, Ordering::SeqCst);
        debug!("set_overlay_caption_content_height: cleared override");
    }

    // Apply: fused recompute of y + set_position + set_size. The x/y math
    // mirrors `position_overlay_on_monitor` exactly (the two must stay in
    // sync — see the comment there). How y reacts to the window's height
    // depends on the anchor: Top fixes the window's top edge (growth
    // extends downward, off the pill); macOS Bottom|None fixes the window's
    // BOTTOM edge (growth extends upward, the pill stays put); non-mac
    // Bottom|None keeps the legacy top-anchored y.
    if let Some(overlay_window) = app.get_webview_window("recording_overlay") {
        let Some(monitor) = get_target_overlay_monitor(&app) else {
            debug!("set_overlay_caption_content_height: no monitor, skipping resize");
            return Ok(());
        };

        let scale = monitor.scale_factor();
        let monitor_x = monitor.position().x as f64 / scale;
        let monitor_y = monitor.position().y as f64 / scale;
        let monitor_width = monitor.size().width as f64 / scale;
        let monitor_height = monitor.size().height as f64 / scale;

        let settings = settings::get_settings_safe(&app);
        let overlay_scale = settings.overlay_scale;

        // Live captions only render during Recording in a transcribe/post-
        // process flow, so the router arms of the height fn never apply here.
        let actual_height = overlay_window_height_for_state(
            "recording",
            &OverlayMode::Transcribe,
            overlay_scale,
            monitor_height,
            Some(height),
        );
        let actual_width = OVERLAY_WINDOW_WIDTH_BASE * overlay_scale;

        let x = monitor_x + (monitor_width - actual_width) / 2.0;
        // Single source of truth for the y formula (see overlay_window_y):
        // this command must position the pill exactly where
        // `position_overlay_on_monitor` does. Live captions only render
        // during Recording in a transcribe/post-process flow, so the router
        // arm never applies here — this is always live-captions geometry.
        let y = overlay_window_y(
            &settings.overlay_position,
            monitor_y,
            monitor_height,
            overlay_scale,
            !is_router_preview_state("recording", &OverlayMode::Transcribe),
            actual_height,
        );

        let apply_resize = {
            let window = overlay_window.clone();
            move || {
                let _ =
                    window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
                let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                    width: actual_width,
                    height: actual_height,
                }));
            }
        };

        if std::thread::current().name() == Some("main") {
            apply_resize();
        } else {
            let _ = overlay_window.run_on_main_thread(apply_resize);
        }
        debug!(
            "set_overlay_caption_content_height: applied panel height {}",
            actual_height
        );
    }

    Ok(())
}

/// Tauri command to toggle whether the overlay panel accepts mouse events.
///
/// When `enabled` is true, the overlay panel accepts mouse events (for interactive
/// elements like buttons and textareas). When `enabled` is false, all mouse events
/// (clicks, scrolls, hovers) pass through to apps below the overlay.
///
/// This implements the standard macOS pattern for click-through overlays:
/// - Default: ignores_mouse_events = true (click-through)
/// - Mouse enters interactive element: ignores_mouse_events = false (accept events)
/// - Mouse leaves interactive element: ignores_mouse_events = true (click-through)
///
/// BUGFIX (Fix 5): On macOS, the previous approach relied on React onMouseEnter/
/// onMouseLeave to toggle click-through. This has a chicken-and-egg problem: the
/// panel is click-through, so mouse events can't reach the webview to trigger
/// onMouseEnter. The NSTrackingArea approach works at the OS level and fires
/// cursorUpdate: events even for click-through panels.
///
/// On non-macOS platforms, this is a no-op (CSS pointer-events handles this).
#[tauri::command]
#[specta::specta]
pub fn set_overlay_mouse_passthrough(app: AppHandle, enabled: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if let Some(overlay_window) = app.get_webview_window("recording_overlay") {
            let window = overlay_window.clone();
            let _ = overlay_window.run_on_main_thread(move || {
                if let Ok(panel) = window.to_panel::<RecordingOverlayPanel>() {
                    // When enabled=true, the panel should accept mouse events
                    // (ignores_mouse_events = false).
                    // When enabled=false, mouse events pass through
                    // (ignores_mouse_events = true).
                    panel.set_ignores_mouse_events(!enabled);
                }
            });
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, enabled);
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
use tauri::WebviewWindowBuilder;

#[cfg(target_os = "macos")]
use tauri::WebviewUrl;

#[cfg(target_os = "macos")]
use tauri_nspanel::{tauri_panel, CollectionBehavior, PanelBuilder, PanelLevel, WebviewWindowExt};

#[cfg(target_os = "linux")]
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

#[cfg(target_os = "linux")]
use std::env;

#[cfg(target_os = "macos")]
tauri_panel! {
    panel!(RecordingOverlayPanel {
        config: {
            can_become_key_window: false,
            is_floating_panel: true
        }
    })
}

/// Native window width for transcription preview — needs to accommodate
/// the live captions box which can be up to 600px (or 1200px at 2x scale).
/// Also accommodates the preview text which is ~3x wider than the visualizer pill (516px).
const OVERLAY_WINDOW_WIDTH: f64 = 800.0;
/// Base window width (used for scaled calculations).
const OVERLAY_WINDOW_WIDTH_BASE: f64 = 800.0;
/// Minimum window height for the recording pill (just the pill, no preview).
const OVERLAY_WINDOW_MIN_HEIGHT: f64 = 100.0;
/// Visible pill height used for position calculations.
const OVERLAY_PILL_HEIGHT: f64 = 50.0;
/// Maximum percentage of screen height to use for the overlay window.
const OVERLAY_MAX_SCREEN_RATIO: f64 = 0.85;
/// Window height for live captions mode (taller to show multi-line text)
const OVERLAY_LIVE_CAPTIONS_HEIGHT: f64 = 280.0;

#[cfg(target_os = "macos")]
const OVERLAY_TOP_OFFSET: f64 = 46.0;
#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_TOP_OFFSET: f64 = 4.0;

#[cfg(target_os = "macos")]
const OVERLAY_BOTTOM_OFFSET: f64 = 15.0;

#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_BOTTOM_OFFSET: f64 = 40.0;

#[cfg(target_os = "linux")]
fn update_gtk_layer_shell_anchors(overlay_window: &tauri::webview::WebviewWindow) {
    let window_clone = overlay_window.clone();
    let _ = overlay_window.run_on_main_thread(move || {
        // Try to get the GTK window from the Tauri webview
        if let Ok(gtk_window) = window_clone.gtk_window() {
            let settings = settings::get_settings_safe(window_clone.app_handle());
            match settings.overlay_position {
                OverlayPosition::Top => {
                    gtk_window.set_anchor(Edge::Top, true);
                    gtk_window.set_anchor(Edge::Bottom, false);
                }
                OverlayPosition::Bottom | OverlayPosition::None => {
                    gtk_window.set_anchor(Edge::Bottom, true);
                    gtk_window.set_anchor(Edge::Top, false);
                }
            }
        }
    });
}

/// Returns true when the environment variable is set to a truthy value
/// (e.g. "1", "true", "yes", "on").
/// "0", "false", "no", "off" and empty string are treated as falsy (case-insensitive).
/// Returns false when the variable is not set.
#[cfg(target_os = "linux")]
fn env_flag_enabled(name: &str) -> bool {
    match env::var(name) {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off"
        ),
        Err(_) => false,
    }
}

/// Initializes GTK layer shell for Linux overlay window
/// Returns true if layer shell was successfully initialized, false otherwise
#[cfg(target_os = "linux")]
fn init_gtk_layer_shell(overlay_window: &tauri::webview::WebviewWindow) -> bool {
    if env_flag_enabled("HANDY_NO_GTK_LAYER_SHELL") {
        debug!("Skipping GTK layer shell init (HANDY_NO_GTK_LAYER_SHELL is enabled)");
        return false;
    }

    if !gtk_layer_shell::is_supported() {
        return false;
    }

    // Try to get the GTK window from the Tauri webview
    if let Ok(gtk_window) = overlay_window.gtk_window() {
        // Initialize layer shell
        gtk_window.init_layer_shell();
        gtk_window.set_layer(Layer::Overlay);
        gtk_window.set_keyboard_mode(KeyboardMode::None);
        gtk_window.set_exclusive_zone(0);

        update_gtk_layer_shell_anchors(overlay_window);

        return true;
    }
    false
}

/// Forces a window to be topmost using Win32 API (Windows only)
/// This is more reliable than Tauri's set_always_on_top which can be overridden
#[cfg(target_os = "windows")]
fn force_overlay_topmost(overlay_window: &tauri::webview::WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    };

    // Clone because run_on_main_thread takes 'static
    let overlay_clone = overlay_window.clone();

    // Make sure the Win32 call happens on the UI thread
    let _ = overlay_clone.clone().run_on_main_thread(move || {
        if let Ok(hwnd) = overlay_clone.hwnd() {
            unsafe {
                // Force Z-order: make this window topmost without changing size/pos or stealing focus
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    });
}

/// Upper bound for waiting on a main-thread hop result. Matches the
/// position-confirmation wait in `position_overlay_on_monitor`.
const MAIN_THREAD_HOP_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);

/// Runs `f` on the main thread and waits (bounded) for its result.
///
/// Monitor and cursor queries touch NSScreen and the CG display list, which
/// AppKit wants on the main thread (upstream cf49ab35 moves the whole overlay
/// show path there). The fork keeps its geometry on the calling thread —
/// `position_overlay_on_monitor` blocks on a oneshot reply from the main
/// thread — so only the queries hop. Returns `None` when the hop cannot
/// complete in time; callers fall back to the primary monitor.
fn run_on_main_with_result<T: Send + 'static>(
    app_handle: &AppHandle,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = app_handle.run_on_main_thread(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(MAIN_THREAD_HOP_TIMEOUT).ok()
}

fn get_monitor_with_cursor(app_handle: &AppHandle) -> Option<tauri::Monitor> {
    if let Some(mouse_location) = input::get_cursor_position(app_handle) {
        if let Ok(monitors) = app_handle.available_monitors() {
            for monitor in monitors {
                // Tauri's monitor position/size are physical pixels, but enigo
                // may return logical coordinates (confirmed on macOS via
                // NSEvent::mouseLocation; on Windows, GetCursorPos behavior
                // depends on the process DPI-awareness context). Dividing by
                // scale_factor normalizes to logical, which is safe regardless:
                // if enigo returns logical it matches directly, and if it returns
                // physical on a scale=1 monitor the division is a no-op.
                let scale = monitor.scale_factor();
                let pos = PhysicalPosition::new(
                    (monitor.position().x as f64 / scale) as i32,
                    (monitor.position().y as f64 / scale) as i32,
                );
                let size = PhysicalSize::new(
                    (monitor.size().width as f64 / scale) as u32,
                    (monitor.size().height as f64 / scale) as u32,
                );
                if is_mouse_within_monitor(mouse_location, &pos, &size) {
                    return Some(monitor);
                }
            }
        }
    }

    app_handle.primary_monitor().ok().flatten()
}

/// Returns the monitor on which the overlay should appear, based on the
/// `overlay_screen_target` setting:
/// - `Cursor` (default): same monitor as the mouse cursor.
/// - `SideScreen`: the first monitor that is NOT the cursor's monitor.
///   Falls back to the cursor monitor (then primary) if no other monitor exists.
fn get_target_overlay_monitor(app_handle: &AppHandle) -> Option<tauri::Monitor> {
    let screen_target = settings::get_settings_safe(app_handle).overlay_screen_target;

    // The query body touches NSScreen/cursor state and is main-thread-affine.
    // Setup-time callers (overlay creation in lib.rs setup) already run on the
    // main thread; queueing a hop from there would stall the bounded wait, so
    // they run inline exactly as before.
    let app = app_handle.clone();
    let query = move || target_monitor_for_screen_target(&app, screen_target);

    if std::thread::current().name() == Some("main") {
        query()
    } else {
        run_on_main_with_result(app_handle, query).flatten()
    }
}

/// Body of [`get_target_overlay_monitor`], run on the main thread.
///
/// Returns the monitor on which the overlay should appear, based on the
/// `overlay_screen_target` setting:
/// - `Cursor` (default): same monitor as the mouse cursor.
/// - `SideScreen`: the first monitor that is NOT the cursor's monitor.
///   Falls back to the cursor monitor (then primary) if no other monitor exists.
fn target_monitor_for_screen_target(
    app_handle: &AppHandle,
    screen_target: OverlayScreenTarget,
) -> Option<tauri::Monitor> {
    match screen_target {
        OverlayScreenTarget::Cursor => {
            let monitor = get_monitor_with_cursor(app_handle);
            debug!(
                "get_target_overlay_monitor: Cursor target, using monitor at ({:?})",
                monitor.as_ref().map(|m| m.position())
            );
            monitor
        }
        OverlayScreenTarget::SideScreen => {
            let cursor_monitor = get_monitor_with_cursor(app_handle);

            if let Some(ref cm) = cursor_monitor {
                // Find the first monitor whose position differs from the cursor monitor
                if let Ok(monitors) = app_handle.available_monitors() {
                    for monitor in &monitors {
                        if monitor.position() != cm.position() {
                            debug!(
                                "get_target_overlay_monitor: SideScreen target, cursor at ({}, {}), using side monitor at ({}, {})",
                                cm.position().x, cm.position().y,
                                monitor.position().x, monitor.position().y
                            );
                            return Some(monitor.clone());
                        }
                    }
                }
                debug!(
                    "get_target_overlay_monitor: SideScreen target but no other monitor found, falling back to cursor monitor"
                );
                cursor_monitor
            } else {
                debug!(
                    "get_target_overlay_monitor: SideScreen target but cursor monitor unknown, falling back to primary"
                );
                app_handle.primary_monitor().ok().flatten()
            }
        }
    }
}

/// Calculate the overlay window height based on monitor height.
/// Uses a percentage of screen height to accommodate variable-length
/// transcription text without clipping, with a minimum for the pill.
fn calculate_overlay_window_height(monitor_height: f64) -> f64 {
    (monitor_height * OVERLAY_MAX_SCREEN_RATIO).max(OVERLAY_WINDOW_MIN_HEIGHT)
}

/// Whether `state`/`mode` select the router's tall transcription-preview
/// canvas (full-height window, rendered from the window's top edge).
///
/// Kept as a predicate so the height decision
/// ([`overlay_window_height_for_state`]) and the y decision
/// ([`overlay_window_y`]) derive the live-captions geometry from the SAME
/// branch and cannot drift apart.
fn is_router_preview_state(state: &str, mode: &OverlayMode) -> bool {
    matches!(mode, OverlayMode::Router) && (state == "confirming" || state == "processing")
}

/// Height decision for the overlay window, as a pure function of state.
///
/// Units contract: `caption_content_height` arrives in logical points
/// (webview CSS px — what `getBoundingClientRect().height` reports).
/// `overlay_scale` applies ONLY to the `OVERLAY_LIVE_CAPTIONS_HEIGHT` base
/// constant, mirroring how every other overlay constant is scaled; the
/// measured content height is already in final logical points and must not
/// be scaled again.
///
/// - Router confirming/processing keeps the full transcription-preview
///   height; the caption override is never read for router states (this
///   mirrors exactly how `position_overlay_on_monitor` distinguishes them).
/// - Every other state uses the live-captions base height, grown to
///   `caption_content_height` when the caption box measured taller. The
///   result never shrinks below the base (the pill must not move), never
///   exceeds `monitor_height - OVERLAY_TOP_OFFSET` (must stay on screen),
///   and a `None`/zero override is a no-op.
fn overlay_window_height_for_state(
    state: &str,
    mode: &OverlayMode,
    overlay_scale: f64,
    monitor_height: f64,
    caption_content_height: Option<f64>,
) -> f64 {
    if is_router_preview_state(state, mode) {
        return calculate_overlay_window_height(monitor_height) * overlay_scale;
    }
    let base = OVERLAY_LIVE_CAPTIONS_HEIGHT * overlay_scale;
    let requested = caption_content_height.unwrap_or(base);
    let cap = (monitor_height - OVERLAY_TOP_OFFSET).max(base);
    base.max(requested.min(cap))
}

/// Top-edge y for the live-captions canvas in `OverlayPosition::Bottom|None`.
///
/// macOS pins the window's BOTTOM edge at the constant
/// `W_b = y0 + OVERLAY_LIVE_CAPTIONS_HEIGHT * overlay_scale` (see
/// [`overlay_window_y`]): growth moves only the window's top, upward.
/// Other platforms keep the legacy top-anchored `y0` — the frontend layout
/// flip that pairs with the anchor is macOS-gated (`useOsType()` in
/// `RecordingOverlay.tsx`), so an unflipped pill would drift upward if the
/// window grew with a fixed bottom edge.
#[cfg(target_os = "macos")]
fn live_captions_window_y(y0: f64, overlay_scale: f64, actual_height: f64) -> f64 {
    y0 + OVERLAY_LIVE_CAPTIONS_HEIGHT * overlay_scale - actual_height
}

/// Non-macOS fallback for [`live_captions_window_y`]: the legacy
/// top-anchored `y0`, byte-identical to the pre-bottom-anchor behavior.
#[cfg(not(target_os = "macos"))]
fn live_captions_window_y(y0: f64, _overlay_scale: f64, _actual_height: f64) -> f64 {
    y0
}

/// Overlay window top-edge y (logical points) as a pure function of the
/// position setting, monitor geometry, and the window height decision.
///
/// `position_overlay_on_monitor` and `set_overlay_caption_content_height`
/// must agree on this formula — they previously duplicated it inline, and
/// drift between the two would jump the pill mid-recording — so both call
/// this single source of truth.
///
/// - `Top`: pinned under the menu bar area (`OVERLAY_TOP_OFFSET`). The pill
///   renders at the window's top edge, so y is independent of the window
///   height (extra height extends downward, off the pill).
/// - `Bottom`/`None`, router preview canvas (`is_live_captions_geometry ==
///   false`): legacy top-anchored `y0`. The router's confirming/processing
///   UI renders from the window's top edge, so growth must extend downward.
/// - `Bottom`/`None`, live-captions canvas (`true`): on macOS the window's
///   BOTTOM edge is pinned at the constant
///   `W_b = y0 + OVERLAY_LIVE_CAPTIONS_HEIGHT * overlay_scale`, i.e.
///   `y = W_b - actual_height`. The frontend renders this layout flipped
///   (`.overlay-position-bottom` in RecordingOverlay.css): the pill
///   container spans window rows [216·s, 276·s] measured from the window
///   bottom — screen rows [y0 + 4·s, y0 + 64·s] for ANY window height, the
///   exact rows the top-anchored layout renders at base geometry — and the
///   caption box rides at window-relative bottom 292·s, extending upward.
///   Because `W_b` is constant, growth moves only the window top (up by
///   exactly `actual_height − base`): the pill is pixel-invariant across
///   heights, which is what fixes live captions rendering BELOW the screen
///   bottom edge in Bottom position (the legacy top-anchored 280·s window
///   put them ~11·s px off-screen). Non-macOS keeps the legacy top-anchored
///   `y0` — the pairing frontend layout flip is macOS-only.
fn overlay_window_y(
    position: &OverlayPosition,
    monitor_y: f64,
    monitor_height: f64,
    overlay_scale: f64,
    is_live_captions_geometry: bool,
    actual_height: f64,
) -> f64 {
    match position {
        OverlayPosition::Top => monitor_y + OVERLAY_TOP_OFFSET,
        OverlayPosition::Bottom | OverlayPosition::None => {
            let y0 = monitor_y + monitor_height
                - OVERLAY_BOTTOM_OFFSET
                - (OVERLAY_PILL_HEIGHT + 4.0) * overlay_scale;
            if is_live_captions_geometry {
                // Bottom-anchored live-captions window on macOS: bottom
                // edge fixed at W_b, top rises as the panel grows (see
                // doc comment). Non-mac keeps the legacy top-anchored y0.
                live_captions_window_y(y0, overlay_scale, actual_height)
            } else {
                // Router preview window: legacy top-anchored y.
                y0
            }
        }
    }
}

/// Returns the session-valid live-caption content height override, if any.
///
/// `Some` only when a height was stored (> 0) AND it was stored for the
/// overlay session that is current right now — a stale height from a
/// previous recording must not resize this session's overlay.
fn read_caption_content_height() -> Option<f64> {
    let height = CAPTION_CONTENT_HEIGHT.load(Ordering::SeqCst);
    if height == 0 {
        return None;
    }
    let session = CAPTION_HEIGHT_SESSION.load(Ordering::SeqCst) as u64;
    if session != OVERLAY_SESSION.load(Ordering::SeqCst) {
        return None;
    }
    Some(f64::from(height))
}

fn is_mouse_within_monitor(
    mouse_pos: (i32, i32),
    monitor_pos: &PhysicalPosition<i32>,
    monitor_size: &PhysicalSize<u32>,
) -> bool {
    let (mouse_x, mouse_y) = mouse_pos;
    let PhysicalPosition {
        x: monitor_x,
        y: monitor_y,
    } = *monitor_pos;
    let PhysicalSize {
        width: monitor_width,
        height: monitor_height,
    } = *monitor_size;

    mouse_x >= monitor_x
        && mouse_x < (monitor_x + monitor_width as i32)
        && mouse_y >= monitor_y
        && mouse_y < (monitor_y + monitor_height as i32)
}

/// Returns overlay position and window height in logical coordinates (points on macOS).
///
/// The Y coordinate calculation in this function must stay in sync with
/// `position_overlay_on_monitor()`. The creation-time position is used by
/// macOS `create_recording_overlay`, while the runtime function repositions the
/// overlay every time it is shown. If the two formulas differ, the visualizer
/// will jump/shift the first time it appears after startup or after router use.
///
/// We must use LogicalPosition (not PhysicalPosition) because Tauri/tao
/// converts PhysicalPosition using the scale factor of the monitor the window
/// is *currently* on, which is wrong when moving cross-monitor.
fn calculate_overlay_position(app_handle: &AppHandle) -> Option<(f64, f64, f64)> {
    let monitor = get_target_overlay_monitor(app_handle)?;
    let scale = monitor.scale_factor();
    let monitor_x = monitor.position().x as f64 / scale;
    let monitor_y = monitor.position().y as f64 / scale;
    let monitor_width = monitor.size().width as f64 / scale;
    let monitor_height = monitor.size().height as f64 / scale;

    // Dynamic window height based on screen size (85% of screen height)
    let window_height = calculate_overlay_window_height(monitor_height);

    let settings = settings::get_settings_safe(app_handle);
    let overlay_scale = settings.overlay_scale;

    debug!(
        "calculate_overlay_position: overlay_position={:?}, overlay_scale={}, monitor=({},{}) {}x{}",
        settings.overlay_position, overlay_scale, monitor_x, monitor_y, monitor_width, monitor_height
    );

    // Center the window which is wider than the pill
    let x = monitor_x + (monitor_width - OVERLAY_WINDOW_WIDTH) / 2.0;
    let y = match settings.overlay_position {
        OverlayPosition::Top => {
            let pos_y = monitor_y + OVERLAY_TOP_OFFSET;
            debug!("calculate_overlay_position: Top position, y={}", pos_y);
            pos_y
        }
        OverlayPosition::Bottom | OverlayPosition::None => {
            // Anchor the pill to the bottom of the screen using the exact same
            // formula as `position_overlay_on_monitor()`. This prevents the
            // visualizer from jumping the first time the overlay is shown after
            // creation or after the router hides the window. Both pill height
            // and the CSS top margin are scaled to match runtime behavior.
            let pill_height = OVERLAY_PILL_HEIGHT * overlay_scale;
            let pill_margin = 4.0 * overlay_scale;
            let pos_y =
                monitor_y + monitor_height - OVERLAY_BOTTOM_OFFSET - pill_height - pill_margin;
            debug!(
                "calculate_overlay_position: Bottom/None position, y={}",
                pos_y
            );
            pos_y
        }
    };

    debug!("calculate_overlay_position: final position ({}, {})", x, y);
    Some((x, y, window_height))
}

/// Creates the recording overlay window and keeps it hidden by default
#[cfg(not(target_os = "macos"))]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    // Get initial monitor to determine window height
    let (initial_height, has_monitor) = match get_target_overlay_monitor(app_handle) {
        Some(monitor) => {
            let scale = monitor.scale_factor();
            let monitor_height = monitor.size().height as f64 / scale;
            (calculate_overlay_window_height(monitor_height), true)
        }
        None => {
            // On Linux Wayland, monitor detection may fail; use a reasonable default
            (calculate_overlay_window_height(1080.0), false)
        }
    };

    // On non-Linux, require a monitor
    #[cfg(not(target_os = "linux"))]
    if !has_monitor {
        debug!("Failed to determine overlay position, not creating overlay window");
        return;
    }

    // Position starts unset — update_overlay_position() sets the correct
    // LogicalPosition before the overlay is shown.
    let mut builder = WebviewWindowBuilder::new(
        app_handle,
        "recording_overlay",
        tauri::WebviewUrl::App("src/overlay/index.html".into()),
    )
    .title("Recording")
    .resizable(false)
    .inner_size(OVERLAY_WINDOW_WIDTH, initial_height)
    .shadow(false)
    .maximizable(false)
    .minimizable(false)
    .closable(false)
    .accept_first_mouse(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .transparent(true)
    .focused(false)
    .visible(false);

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    #[allow(unused_variables)]
    match builder.build() {
        Ok(window) => {
            #[cfg(target_os = "linux")]
            {
                // Try to initialize GTK layer shell, ignore errors if compositor doesn't support it
                if init_gtk_layer_shell(&window) {
                    debug!("GTK layer shell initialized for overlay window");
                } else {
                    debug!("GTK layer shell not available, falling back to regular window");
                }
            }

            debug!("Recording overlay window created successfully (hidden)");
        }
        Err(e) => {
            debug!("Failed to create recording overlay window: {}", e);
        }
    }
}

/// Creates the recording overlay panel and keeps it hidden by default (macOS)
#[cfg(target_os = "macos")]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    if let Some((x, y, window_height)) = calculate_overlay_position(app_handle) {
        // PanelBuilder creates a Tauri window then converts it to NSPanel.
        // The window remains registered, so get_webview_window() still works.
        match PanelBuilder::<_, RecordingOverlayPanel>::new(app_handle, "recording_overlay")
            .url(WebviewUrl::App("src/overlay/index.html".into()))
            .title("Recording")
            .position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))
            .level(PanelLevel::Status)
            .size(tauri::Size::Logical(tauri::LogicalSize {
                width: OVERLAY_WINDOW_WIDTH,
                height: window_height,
            }))
            .has_shadow(false)
            .transparent(true)
            .no_activate(true)
            .corner_radius(0.0)
            .with_window(|w| w.decorations(false).transparent(true))
            .collection_behavior(
                CollectionBehavior::new()
                    .can_join_all_spaces()
                    .full_screen_auxiliary(),
            )
            .build()
        {
            Ok(panel) => {
                panel.hide();

                // Swizzle canBecomeKeyWindow on the RecordingOverlayPanel class
                // so it checks OVERLAY_CAN_BECOME_KEY instead of always returning false.
                // This must happen after the class is registered by PanelBuilder::build()
                // which triggers define_class! registration.
                swizzle_can_become_key_window();

                // BUGFIX (Fix 5): Swizzle mouseEntered:/mouseExited: on the
                // RecordingOverlayPanel to handle cursor tracking for click-through.
                // When the cursor enters the panel, we temporarily disable
                // ignoresMouseEvents so interactive elements (cancel button,
                // edit textarea) can receive mouse events. When the cursor
                // exits, we re-enable click-through.
                //
                // NSTrackingArea with ActiveAlways fires these events even for
                // click-through panels, solving the chicken-and-egg problem
                // where onMouseEnter can't fire because the panel is click-through.
                swizzle_mouse_tracking();

                // Add an NSTrackingArea to the panel's content view so that
                // mouseEntered:/mouseExited: are called even when the panel
                // is click-through.
                add_cursor_tracking_area(app_handle);
            }
            Err(e) => {
                log::error!("Failed to create recording overlay panel: {}", e);
            }
        }
    }
}

/// Overlay action mode — determines which visual theme the frontend uses.
/// The payload emitted to the frontend is formatted as `"{state}:{action}"`
/// (e.g. `"recording:transcribe"`, `"transcribing:router"`), allowing the
/// overlay to vary icon/colours/labels based on the originating action.
#[derive(Clone, Copy)]
pub enum OverlayMode {
    Transcribe,
    #[allow(dead_code)]
    TranscribeWithPostProcess,
    Router,
}

impl std::fmt::Display for OverlayMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OverlayMode::Transcribe => write!(f, "transcribe"),
            OverlayMode::TranscribeWithPostProcess => write!(f, "post_process"),
            OverlayMode::Router => write!(f, "router"),
        }
    }
}

fn format_overlay_payload(state: &str, mode: &OverlayMode) -> String {
    format!("{}:{}", state, mode)
}

pub(crate) fn show_overlay_state(app_handle: &AppHandle, state: &str, mode: &OverlayMode) {
    // Robustness: ensure the *entire* show path (monitor detection + positioning
    // + OS-level show) runs on the main thread as a single queued closure.
    // Previously the app could run show_overlay_state from a worker thread,
    // leading to nested main-thread hops (monitor query + set_position) each
    // with 200ms timeouts; if the main thread was still draining the router's
    // hide closure queue, positioning silently timed out and the window was
    // shown at the OS default (center of screen) until the system stabilized.
    if std::thread::current().name() == Some("main") {
        show_overlay_state_main(app_handle, state, mode);
        return;
    }

    let app = app_handle.clone();
    let state_owned = state.to_string();
    let mode_owned = *mode;
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = app_handle.run_on_main_thread(move || {
        show_overlay_state_main(&app, &state_owned, &mode_owned);
        let _ = tx.send(());
    });
    // Give the main thread ample time to finish geometry + show.
    let _ = rx.recv_timeout(std::time::Duration::from_millis(1000));
}

pub fn position_overlay_fixed(app_handle: &AppHandle, state: &str, mode: &OverlayMode) {
    if std::thread::current().name() == Some("main") {
        position_overlay_fixed_main(app_handle, state, mode);
        return;
    }

    let app = app_handle.clone();
    let state_owned = state.to_string();
    let mode_owned = *mode;
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = app_handle.run_on_main_thread(move || {
        position_overlay_fixed_main(&app, &state_owned, &mode_owned);
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(std::time::Duration::from_millis(1000));
}

fn show_overlay_state_main(app_handle: &AppHandle, state: &str, mode: &OverlayMode) {
    // Check if overlay should be shown based on position setting
    let settings = settings::get_settings_safe(app_handle);
    if settings.overlay_position == OverlayPosition::None {
        return;
    }

    // Save the currently frontmost application BEFORE showing the overlay.
    // On macOS, orderFrontRegardless (called by tauri-nspanel's show())
    // activates the Handy app, stealing focus from the user's target app.
    crate::focus::save_frontmost_app(app_handle);

    // Set force click-through on the Rust side for non-interactive phases.
    // This eliminates the race where the NSTrackingArea's mouseEntered fires
    // before the frontend's useEffect can set the flag asynchronously.
    //
    // Non-interactive transcribe states ("transcribing", "processing",
    // "usb-cycling") keep the panel click-through regardless of cursor position,
    // so the 800x280 fixed canvas does not steal clicks.
    // "recording" keeps the enter-flip so .cancel-button / .recording-timeout-extend-button
    // remain clickable (DOM onMouseEnter cannot fire while the panel is pass-through).
    // "confirming" keeps the flip for router textarea/cards.
    // This predicate must stay in sync with the setOverlayForceClickThrough effect
    // in src/overlay/RecordingOverlay.tsx.
    #[cfg(target_os = "macos")]
    {
        let should_force = matches!(mode, OverlayMode::Router) && state == "processing"
            || matches!(
                mode,
                OverlayMode::Transcribe | OverlayMode::TranscribeWithPostProcess
            ) && matches!(state, "transcribing" | "processing" | "usb-cycling");
        OVERLAY_FORCE_CLICK_THROUGH.store(should_force, Ordering::SeqCst);
    }

    // Position the window with dynamic height based on state and mode.
    // Dynamic height ensures the window only covers what's needed, keeping
    // transparent areas click-through at the OS level. Position jumps are
    // prevented by combining set_position + set_size in a single atomic
    // run_on_main_thread closure.
    position_overlay_fixed_main(app_handle, state, mode);

    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        // NOTE: The 5ms sleep that was here has been replaced with a synchronous
        // wait inside position_overlay_on_monitor() using a oneshot channel.
        // position_overlay_on_monitor now blocks until the main thread confirms
        // the position has been applied, so the window is correctly positioned
        // before show() is called below. See position_overlay_on_monitor's
        // #[cfg(target_os = "macos")] block for the recv_timeout logic.

        let _ = overlay_window.show();

        // On Windows, aggressively re-assert "topmost" in the native Z-order after showing
        #[cfg(target_os = "windows")]
        force_overlay_topmost(&overlay_window);

        // On macOS, always set the entire overlay to click-through at the OS level.
        // This allows clicks and scrolls on transparent areas to pass through to apps
        // below. Interactive elements (cancel button, edit textarea) temporarily
        // disable click-through via set_overlay_mouse_passthrough when the mouse
        // enters them, and re-enable it when the mouse leaves.
        #[cfg(target_os = "macos")]
        {
            let window = overlay_window.clone();
            let _ = overlay_window.run_on_main_thread(move || {
                if let Ok(panel) = window.to_panel::<RecordingOverlayPanel>() {
                    panel.set_ignores_mouse_events(true);
                }
            });
        }

        let payload = format_overlay_payload(state, mode);
        let _ = overlay_window.emit("show-overlay", payload);

        // NOTE: We intentionally do NOT emit an app-state event here.
        // The TranscriptionCoordinator is the single source of truth for
        // AppState. Emitting from show_overlay_state would overwrite the
        // coordinator's state with incomplete data (e.g., missing binding_id).
        // The coordinator emits app-state for all transitions: Recording,
        // Processing, Confirming, UsbCycling, and Idle.
    }
}

/// Position the overlay window with dynamic height based on state and mode.
///
/// Uses dynamic window height so the window only covers what's needed — this
/// ensures transparent areas below the pill are click-through at the OS level
/// (on macOS, CSS pointer-events: none alone is insufficient; the NSPanel
/// still captures scroll/hover events on transparent regions).
///
/// Position jumps are prevented by combining set_position + set_size in a
/// single atomic run_on_main_thread closure, rather than using a fixed max-height
/// window approach (which broke click-through by making the window too tall).
///
/// Height varies by state and mode:
/// - Regular recording/transcribing: minimal height (100px, pill only)
/// - Recording with live captions: 280px for multi-line text
/// - Router confirming/processing: full height for transcription preview
///
/// Helper function to position overlay window on a specific monitor.
/// Used by update_overlay_position for both cursor-based and fallback positioning.
///
/// Calculates dynamic window height based on state and mode:
/// - Regular recording/transcribing: minimal height (pill only, 100px)
/// - Recording with live captions: 280px to show multi-line text
/// - Router confirming/processing: full height to show transcription preview
///
/// On macOS, set_position + set_size are combined in a single
/// run_on_main_thread closure to prevent position jumps caused by
/// async interleaving of separate main-thread calls.
fn position_overlay_on_monitor(
    overlay_window: &tauri::webview::WebviewWindow,
    monitor: &tauri::Monitor,
    app_handle: &AppHandle,
    state: &str,
    mode: &OverlayMode,
) {
    let scale = monitor.scale_factor();
    let monitor_x = monitor.position().x as f64 / scale;
    let monitor_y = monitor.position().y as f64 / scale;
    let monitor_width = monitor.size().width as f64 / scale;
    let monitor_height = monitor.size().height as f64 / scale;

    let overlay_scale = settings::get_settings_safe(app_handle).overlay_scale;

    // Dynamic window height based on state and mode:
    // - Router confirming/processing: full height for transcription preview
    // - All other non-router states: live-captions height (280px), grown to
    //   the caption box's measured content height for the current session
    //   when it measured taller (live captions expand with speech; older
    //   words stay visible instead of scrolling out). The height decision
    //   lives in `overlay_window_height_for_state` so the caption resize
    //   command and this path can never drift. The pill position stays
    //   identical whether live captions is on or off: Top anchors the
    //   window's top edge, so growth extends downward (extra space below
    //   the pill is unused when live captions is off); macOS Bottom|None
    //   anchors the window's BOTTOM edge, so growth extends upward; non-mac
    //   Bottom|None keeps the legacy top-anchored y. This prevents macOS
    //   position jumps from async set_position/set_size calls during
    //   recording → transcribing → processing.
    let actual_height = overlay_window_height_for_state(
        state,
        mode,
        overlay_scale,
        monitor_height,
        read_caption_content_height(),
    );

    let actual_width = OVERLAY_WINDOW_WIDTH_BASE * overlay_scale;

    // Center the window horizontally
    let x = monitor_x + (monitor_width - actual_width) / 2.0;

    // Calculate Y position so the pillbox stays fixed on screen.
    // The formula lives in the pure `overlay_window_y`, shared with
    // `set_overlay_caption_content_height`. The live-captions geometry flag
    // derives from the SAME predicate the height decision uses
    // (`is_router_preview_state`), so y and height can never disagree about
    // which canvas is showing: for live-captions geometry the window's
    // bottom edge is pinned at the constant `y0 + 280·s` — with the
    // frontend's flipped layout the pill stays glued to the screen bottom
    // and growth moves only the window top (up by actual_height − base);
    // for the router preview canvas the legacy top-anchored y0 is kept.
    let settings = settings::get_settings_safe(app_handle);
    let y = overlay_window_y(
        &settings.overlay_position,
        monitor_y,
        monitor_height,
        overlay_scale,
        !is_router_preview_state(state, mode),
        actual_height,
    );

    // On macOS, combine set_position + set_size in a SINGLE run_on_main_thread
    // closure to prevent position jumps caused by async interleaving of separate
    // main-thread calls. This is the actual fix for the position jump bug — the
    // Y calculation is independent of window height, so the jump was caused by
    // the position and size updates being applied asynchronously in separate calls.
    #[cfg(target_os = "macos")]
    {
        // When we are already on the main thread (the common case now that
        // show_overlay_state runs its whole body on the main thread as one
        // queued closure), apply the geometry directly. Going through
        // run_on_main_thread from the main thread can deadlock/timeout
        // because the queued closure never gets a chance to drain.
        if std::thread::current().name() == Some("main") {
            let _ = overlay_window
                .set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
            let _ = overlay_window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                width: actual_width,
                height: actual_height,
            }));
        } else {
            let window = overlay_window.clone();
            let (position_tx, position_rx) = std::sync::mpsc::channel();
            let _ = overlay_window.run_on_main_thread(move || {
                let _ =
                    window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
                let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                    width: actual_width,
                    height: actual_height,
                }));
                let _ = position_tx.send(());
            });
            // Wait for the main thread to apply the position before showing the window.
            // Without this, the window can appear at the wrong position (center of
            // screen) because show() is called before the async run_on_main_thread
            // completes.
            let _ = position_rx.recv_timeout(std::time::Duration::from_millis(500));
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ =
            overlay_window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
        let _ = overlay_window.set_size(tauri::Size::Logical(tauri::LogicalSize {
            width: actual_width,
            height: actual_height,
        }));
    }
}

fn position_overlay_fixed_main(app_handle: &AppHandle, state: &str, mode: &OverlayMode) {
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        #[cfg(target_os = "linux")]
        {
            update_gtk_layer_shell_anchors(&overlay_window);
        }

        // BUGFIX (2026-07-01): Visualizer Positioning Bug — Center Screen After Router
        // PROBLEM: When Handy finishes routing and the user immediately starts a new
        // transcription, the visualizer appears in the CENTER of the screen instead of
        // at the configured position (top or bottom). This happens because
        // get_monitor_with_cursor() can fail transiently during the hide/show cycle,
        // leaving the window unpositioned.
        //
        // ROOT CAUSE: get_monitor_with_cursor() has multiple failure points:
        // 1. input::get_cursor_position() returns None (cursor unavailable)
        // 2. available_monitors() fails
        // 3. No monitor contains the cursor
        // 4. primary_monitor() fallback also fails
        //
        // FIX: Add fallback to primary_monitor() when get_monitor_with_cursor() fails.
        // Also add logging to track positioning failures.
        //
        // See learning-log.md "Visualizer Positioning Bug — Center Screen After Router"
        // for full documentation.

        // Try to get the target overlay monitor (respects overlay_screen_target setting)
        if let Some(monitor) = get_target_overlay_monitor(app_handle) {
            debug!(
                "position_overlay_fixed: Using target monitor at ({}, {})",
                monitor.position().x,
                monitor.position().y
            );
            position_overlay_on_monitor(&overlay_window, &monitor, app_handle, state, mode);
        } else {
            // FALLBACK: Use primary monitor when target-based detection fails
            debug!("position_overlay_fixed: get_target_overlay_monitor returned None, falling back to primary monitor");

            if let Some(primary) = app_handle.primary_monitor().ok().flatten() {
                debug!(
                    "position_overlay_fixed: Using primary monitor at ({}, {})",
                    primary.position().x,
                    primary.position().y
                );
                position_overlay_on_monitor(&overlay_window, &primary, app_handle, state, mode);
            } else {
                log::error!("position_overlay_fixed: CRITICAL - No monitor available for positioning! Window will appear at default position.");
            }
        }

        // On macOS, make the window click-through during router "processing" state.
        // This allows clicks to pass through to the app below even on transparent areas.
        // Note: This is NOT in position_overlay_fixed() because it's state-dependent.
        // The initial position call should not assume any click-through state.
    }
}

/// Shows the recording overlay window with a specific mode.
pub fn show_recording_overlay_with_mode(app_handle: &AppHandle, mode: OverlayMode) {
    show_overlay_state(app_handle, "recording", &mode);
}

/// Shows the transcribing overlay window with a specific mode.
pub fn show_transcribing_overlay_with_mode(app_handle: &AppHandle, mode: OverlayMode) {
    show_overlay_state(app_handle, "transcribing", &mode);
}

/// Shows the processing overlay window with a specific mode.
pub fn show_processing_overlay_with_mode(app_handle: &AppHandle, mode: OverlayMode) {
    show_overlay_state(app_handle, "processing", &mode);
}

/// Shows the recording overlay window with default (transcribe) mode
pub fn show_recording_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "recording", &OverlayMode::Transcribe);
}

/// Shows the transcribing overlay window with default (transcribe) mode
pub fn show_transcribing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "transcribing", &OverlayMode::Transcribe);
}

/// Shows the processing overlay window with default (transcribe) mode
pub fn show_processing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "processing", &OverlayMode::Transcribe);
}

/// Updates the overlay window position and size based on current settings and mode.
/// Router mode uses a taller window to accommodate the transcription preview,
/// while regular transcription uses minimal height to avoid blocking click-through.
/// During processing (filing), the window stays tall to show the text preview,
/// but CSS makes it click-through and visually dimmed.
/// The overlay_scale setting (1.0 or 2.0) scales the window dimensions.
///
/// On macOS, set_position and set_size are combined in a single run_on_main_thread
/// closure to prevent position jumps caused by async interleaving.
pub fn update_overlay_position(app_handle: &AppHandle, state: &str, mode: &OverlayMode) {
    position_overlay_fixed(app_handle, state, mode);
}

/// Hides the recording overlay window with fade-out animation.
/// Emits `force: false` so the frontend respects the state check (won't hide
/// if a new recording is already active).
///
/// BUGFIX (2026-07-01): Race condition — Visualizer closing during new transcription.
/// The old implementation checked `is_active_use()` in actions.rs (too early)
/// then scheduled `window.hide()` via `run_on_main_thread`. If a new recording
/// started between the check and the actual hide, the new visualizer was
/// incorrectly closed.
///
/// FIX: Two-layer guard:
/// 1. Session ID: Capture OVERLAY_SESSION at call time, check it in the
///    closure. If a new recording started (bumped the session), the IDs
///    won't match, so we skip the hide.
/// 2. is_active_use(): Check inside the closure at the latest possible
///    moment, right before window.hide(). If still active, skip the hide.
///
/// Both checks must pass to hide the window.
///
/// NOTE: The `hide-overlay` event and `AppState::Idle` are still emitted
/// unconditionally because the frontend needs to know about the state
/// transition. The frontend's hide-overlay handler has its own guard
/// (checking if recording/transcription is active) and will ignore the
/// event if a new recording is in progress. Similarly, `AppState::Idle`
/// will be superseded by the next `AppState::Recording` when the new
/// recording's state is emitted.
pub fn hide_recording_overlay(app_handle: &AppHandle) {
    info!("hide_recording_overlay: called");
    // Always hide the overlay regardless of settings - if setting was changed while recording,
    // we still want to hide it properly
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        // Emit event to trigger fade-out animation
        // force: false means the frontend will check state before hiding
        let _ = overlay_window.emit("hide-overlay", serde_json::json!({ "force": false }));

        // NOTE: We intentionally do NOT emit AppState::Idle here.
        // The coordinator is the sole authority for state transitions, and it
        // already emits Idle on ProcessingFinished. Emitting Idle from here
        // causes Bug 2: when the router's delayed hide fires while a second
        // transcription is active, the spurious Idle emission overrides the
        // frontend's Recording state, collapsing the visualizer/volume bar.
        // The session guard below prevents the OS-level hide; the frontend
        // hide-overlay event (emitted above) is also gated by its own state
        // checks, so no explicit Idle emission is needed.

        // Capture session ID at call time — if a new recording starts between
        // now and the closure executing, the session will have been bumped.
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);

        // Schedule hide on main thread after delay for animation.
        // The closure checks BOTH the session ID and is_active_use() to
        // guard against the race condition where a new recording starts
        // between the caller's is_active_use() check and the actual hide.
        let app_handle_clone = app_handle.clone();
        let window_clone = overlay_window.clone();
        let _ = overlay_window.run_on_main_thread(move || {
            // GUARD 1: Session changed — a new recording started, keep overlay
            let session_now = OVERLAY_SESSION.load(Ordering::SeqCst);
            if session_now != session_at_call {
                log::info!(
                    "hide_recording_overlay: session changed ({} -> {}), keeping overlay",
                    session_at_call,
                    session_now
                );
                return;
            }

            // GUARD 2: Active use check at the latest possible moment
            let is_active = app_handle_clone
                .try_state::<Arc<TranscriptionCoordinator>>()
                .is_some_and(|coord| coord.is_active_use());

            if !is_active {
                // Reset force click-through so next show starts with clean state.
                OVERLAY_FORCE_CLICK_THROUGH.store(false, Ordering::SeqCst);

                // On macOS, leave the panel click-THROUGH when hiding: a hidden panel
                // must never intercept clicks. show_overlay_state_main re-arms
                // ignores_mouse_events(true) after show(), so this does not affect the
                // normal show path; it only makes a missed re-show come up pass-through
                // instead of click-blocking.
                #[cfg(target_os = "macos")]
                {
                    if let Ok(panel) = window_clone.to_panel::<RecordingOverlayPanel>() {
                        panel.set_ignores_mouse_events(true);
                    }
                }
                let _ = window_clone.hide();
            } else {
                log::info!("hide_recording_overlay: keeping overlay — new recording active");
            }
        });
    }
}

/// Force hide the recording overlay, bypassing state checks.
/// Used for cancel operation where the overlay must close regardless of state.
///
/// FIXED: Removed thread spawn to prevent orphaned threads on crash.
pub fn force_hide_recording_overlay<R: Runtime>(app_handle: &AppHandle<R>) {
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        // Emit force: true to bypass the frontend state check for cancel
        let _ = overlay_window.emit("hide-overlay", serde_json::json!({ "force": true }));

        // Also emit app-state: Idle for the new frontend state hook.
        // This ensures the frontend resets to Idle even if it misses the hide-overlay event.
        // Session 0 is accepted by the frontend as a baseline / forced reset.
        emit_app_state(app_handle, &AppState::Idle { session_id: 0 });

        // Hide immediately on main thread - no thread spawn, safer on crash
        let window_clone = overlay_window.clone();
        let _ = overlay_window.run_on_main_thread(move || {
            // Reset force click-through so next show starts with clean state.
            OVERLAY_FORCE_CLICK_THROUGH.store(false, Ordering::SeqCst);

            // Reset the key-window flag: while it is true, the swizzled
            // mouseExited skips restoring click-through, so a stale true from a
            // cancelled router edit keeps future sessions' panels click-accepting
            // after the cursor leaves. force_hide only fires on abort/terminal
            // transitions, never mid-edit (ProcessingFinished no-ops on Confirming).
            #[cfg(target_os = "macos")]
            {
                OVERLAY_CAN_BECOME_KEY.store(false, Ordering::SeqCst);
                // Leave the panel click-THROUGH while hidden: a hidden panel must
                // never block clicks. show_overlay_state_main always re-arms
                // ignores_mouse_events(true) after show(), so this is invisible to
                // the normal show path.
                if let Ok(panel) = window_clone.to_panel::<RecordingOverlayPanel<R>>() {
                    panel.set_ignores_mouse_events(true);
                }
            }
            let _ = window_clone.hide();
        });
    }
}

/// Update the cached overlay-enabled flag. Called from `lib.rs` at
/// startup after settings load, and from `change_overlay_position_setting`
/// whenever the user changes the overlay position.
pub fn update_overlay_enabled_cache(enabled: bool) {
    OVERLAY_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn emit_levels(app_handle: &AppHandle, levels: &Vec<f32>) {
    // Skip emission when the overlay is disabled. The recording_overlay
    // window is created at boot regardless of overlay_position, so
    // without this guard a hidden overlay's WebKit subprocess still
    // processes every event, driving unbounded memory growth (#1279).
    if !OVERLAY_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    // Throttle to ~30 FPS. Even with the overlay enabled, the raw audio
    // callback fires far faster than the UI needs; capping emission rate
    // cuts the per-frame `eval_script`/IPC volume that drives the wry
    // memory growth in issue #1279 (upstream tauri-apps/wry#1489).
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let last = LAST_MIC_LEVEL_EMIT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < EMIT_THROTTLE_MS {
        return;
    }
    LAST_MIC_LEVEL_EMIT.store(now, Ordering::Relaxed);

    // Target only the overlay window. In Tauri 2 both `AppHandle::emit`
    // and `WebviewWindow::emit` broadcast to all webviews; Tauri's
    // listener filter then skips webviews with no registered listener
    // for the event. `emit_to` produces a single eval_script call per
    // callback, cutting per-callback WebKit dispatch work in half.
    let _ = app_handle.emit_to("recording_overlay", "mic-level", levels);
}

// ---------------------------------------------------------------------------
// Test seams and test module for overlay session-guard logic.
//
// The session-guard in `hide_recording_overlay` prevents a stale hide from
// closing the overlay when a new recording has started.  The core logic is:
//
//   1. Capture OVERLAY_SESSION at call time.
//   2. In the closure, compare the captured value against the current value.
//   3. If they differ, a new recording started → skip the hide.
//
// Because `hide_recording_overlay` needs a full `AppHandle` (which can't be
// created in a unit test), we extract the session-guard decision into a pure
// function `should_hide_with_session` and test that.
//
// Test seams added:
// - `reset_overlay_session()` — resets the atomic counter to 0 for isolation.
// - `should_hide_with_session(session_at_call, is_active)` — pure function
//   implementing the same guard logic as `hide_recording_overlay`'s closure.
// ---------------------------------------------------------------------------

/// Test seam: Reset OVERLAY_SESSION to 0 for test isolation.
/// Production code never resets the counter (it only increments), so this is
/// strictly a `#[cfg(test)]` entry point.
#[cfg(test)]
fn reset_overlay_session() {
    OVERLAY_SESSION.store(0, Ordering::SeqCst);
}

/// Test seam: Reset the caption content-height override and its session tag
/// for test isolation. Production clears it via the command (0 = clear).
#[cfg(test)]
fn reset_caption_content_height() {
    CAPTION_CONTENT_HEIGHT.store(0, Ordering::SeqCst);
    CAPTION_HEIGHT_SESSION.store(0, Ordering::SeqCst);
}

/// Test seam: Pure decision function that mirrors the session-guard logic in
/// `hide_recording_overlay`'s `run_on_main_thread` closure.
///
/// Returns `true` if the hide should proceed (no session change, no active use),
/// or `false` if the hide should be suppressed (session bumped = new recording,
/// or still active).
///
/// This is the same logic as lines 1184–1213 of `hide_recording_overlay`, but
/// extracted into a testable pure function without AppHandle/NSWindow deps.
#[cfg(test)]
fn should_hide_with_session(session_at_call: u64, is_active: bool) -> bool {
    // GUARD 1: Session changed — a new recording started, keep overlay visible
    let session_now = OVERLAY_SESSION.load(Ordering::SeqCst);
    if session_now != session_at_call {
        return false;
    }

    // GUARD 2: Active use check at the latest possible moment
    if is_active {
        return false;
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::thread;

    /// Serialize all overlay tests so they don't race on the global
    /// OVERLAY_SESSION counter. Each test acquires this lock as its
    /// first action, runs reset_overlay_session(), and holds the lock
    /// for the entire test body.
    static TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    // -----------------------------------------------------------------------
    // Test 1: Session counter increments after bump_overlay_session
    // Guards: RECURRING_BUGS_CHECKLIST Bug #1 (session counter)
    // -----------------------------------------------------------------------
    #[test]
    fn session_counter_increments_on_bump() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();
        let before = OVERLAY_SESSION.load(Ordering::SeqCst);
        let returned = bump_overlay_session();
        let after = OVERLAY_SESSION.load(Ordering::SeqCst);

        // bump_overlay_session returns the *previous* value (fetch_add semantics)
        assert_eq!(
            returned, before,
            "bump_overlay_session should return the value before increment"
        );
        assert_eq!(
            after,
            before + 1,
            "OVERLAY_SESSION should increment by 1 after bump"
        );
    }

    // -----------------------------------------------------------------------
    // Test 2: Stale hide is suppressed (the core race fix)
    // Guards: RECURRING_BUGS_CHECKLIST Bug #1, learning-log 2026-06-15 and
    //         2026-06-17 (router filing race condition)
    //
    // Simulates the race: capture session, bump (new recording starts), then
    // attempt hide with the stale session. The hide must be suppressed.
    // -----------------------------------------------------------------------
    #[test]
    fn stale_hide_suppressed_when_session_changed() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Simulate: show overlay for recording #1 (session = 0)
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);

        // Simulate: new recording starts — session bumps to 1
        bump_overlay_session();

        // Simulate: stale hide arrives with session_at_call = 0
        let should_hide = should_hide_with_session(session_at_call, false);

        assert!(
            !should_hide,
            "Stale hide must be suppressed when session has changed"
        );
    }

    // -----------------------------------------------------------------------
    // Test 3: Non-stale hide succeeds (session unchanged, not active)
    // Guards: RECURRING_BUGS_CHECKLIST Bug #1 (happy path)
    //
    // When session hasn't changed and no recording is active, hide should
    // proceed normally.
    // -----------------------------------------------------------------------
    #[test]
    fn non_stale_hide_succeeds_when_session_unchanged() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Simulate: show overlay for recording (session = 0)
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);

        // No new recording — session stays at 0
        // No active recording — is_active = false
        let should_hide = should_hide_with_session(session_at_call, false);

        assert!(
            should_hide,
            "Non-stale hide should succeed when session unchanged and not active"
        );
    }

    // -----------------------------------------------------------------------
    // Test 4: New recording keeps visualizer visible (exact checklist scenario)
    // Guards: RECURRING_BUGS_CHECKLIST Bug #1, learning-log 2026-07-11
    //         (router post-filing bugs)
    //
    // Scenario: Start recording with routing → while routing is filing, start
    // a NEW recording → verify the NEW visualizer STAYS visible.
    //
    // Reproduces the session-counter logic: show overlay (session=N), start
    // new recording (session=N+1), stale hide arrives referencing session=N
    // → assert overlay is still visible (hide suppressed).
    // -----------------------------------------------------------------------
    #[test]
    fn new_recording_preserves_overlay_after_stale_hide() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Step 1: First recording starts — overlay shown, session bumps to 1
        let session_first = bump_overlay_session(); // returns 0, session now 1
        assert_eq!(session_first, 0);

        // Step 2: While routing is filing, a stale hide arrives from the first
        // recording's completion. It captured session = 0 (before the bump).
        let stale_hide_session = session_first; // 0

        // Step 3: New recording starts — session bumps to 2
        let session_second = bump_overlay_session(); // returns 1, session now 2
        assert_eq!(session_second, 1);

        // Step 4: Stale hide from first recording arrives with session_at_call = 0
        let should_hide = should_hide_with_session(stale_hide_session, false);
        assert!(
            !should_hide,
            "Stale hide from first recording must not dismiss second recording's overlay"
        );

        // Step 5: The new recording's own hide (with correct session) should work
        let current_session = OVERLAY_SESSION.load(Ordering::SeqCst);
        let should_hide_current = should_hide_with_session(current_session, false);
        assert!(
            should_hide_current,
            "Current recording's hide should succeed when recording finishes"
        );
    }

    // -----------------------------------------------------------------------
    // Test 5: Active-use guard also suppresses hide
    // Guards: learning-log 2026-06-15 (is_active_use guard)
    //
    // Even if the session matches, if is_active_use() returns true (a recording
    // is still in progress), the hide must be suppressed.
    // -----------------------------------------------------------------------
    #[test]
    fn active_use_guard_suppresses_hide() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);

        // Session hasn't changed, but recording is still active
        let should_hide = should_hide_with_session(session_at_call, true);

        assert!(
            !should_hide,
            "Hide must be suppressed when recording is still active (is_active_use = true)"
        );
    }

    // -----------------------------------------------------------------------
    // Test 6: Both guards combine — session changed AND active
    // Even if only one guard fires, the result should be suppressed.
    // Tests that both guards work together.
    // -----------------------------------------------------------------------
    #[test]
    fn both_guards_suppress_hide() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Session changes AND recording is active — both guards fire
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);
        bump_overlay_session(); // session changed

        assert!(
            !should_hide_with_session(session_at_call, true),
            "Both guards: session changed + active → suppress"
        );
        assert!(
            !should_hide_with_session(session_at_call, false),
            "One guard: session changed → suppress"
        );

        // Reset, now test session unchanged but active
        reset_overlay_session();
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);
        assert!(
            !should_hide_with_session(session_at_call, true),
            "One guard: active → suppress"
        );
        assert!(
            should_hide_with_session(session_at_call, false),
            "No guards: session same + not active → proceed"
        );
    }

    // -----------------------------------------------------------------------
    // Test 7b: next_overlay_session returns a value greater than current
    // -----------------------------------------------------------------------
    #[test]
    fn next_session_is_greater_than_current() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        let before = OVERLAY_SESSION.load(Ordering::SeqCst);
        let next = next_overlay_session();
        let after = OVERLAY_SESSION.load(Ordering::SeqCst);

        assert!(
            next > before,
            "next_overlay_session should return the new id"
        );
        assert_eq!(
            after, next,
            "current session should equal the returned next id"
        );
    }

    // -----------------------------------------------------------------------
    // Test 8: Concurrent show/hide interleaving
    // Guards: RECURRING_BUGS_CHECKLIST Bug #1, learning-log 2026-06-17
    //
    // Spawns threads that concurrently bump (show) and check (hide) the
    // session counter. Verifies no panic, no deadlock, and final consistency.
    // -----------------------------------------------------------------------
    #[test]
    fn concurrent_bump_and_check_no_panic_or_deadlock() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        const ITERATIONS: u64 = 1000;
        let bump_handles: Vec<_> = (0..2)
            .map(|_| {
                thread::spawn(|| {
                    for _ in 0..ITERATIONS {
                        bump_overlay_session();
                    }
                })
            })
            .collect();

        let check_counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let check_handles: Vec<_> = (0..2)
            .map(|_| {
                let counter = Arc::clone(&check_counter);
                thread::spawn(move || {
                    for _ in 0..ITERATIONS {
                        let session = OVERLAY_SESSION.load(Ordering::SeqCst);
                        // The session value should always be >= 0 and non-decreasing
                        // (we can't check monotonicity perfectly due to races, but
                        // we can check it never overflows or wraps)
                        assert!(
                            session < u64::MAX / 2,
                            "Session counter should not overflow"
                        );
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();

        for h in bump_handles {
            h.join().expect("Bump thread should not panic");
        }
        for h in check_handles {
            h.join().expect("Check thread should not panic");
        }

        // Final session should be >= 2 * ITERATIONS (two bump threads)
        let final_session = OVERLAY_SESSION.load(Ordering::SeqCst);
        assert!(
            final_session >= 2 * ITERATIONS,
            "Final session ({}) should be >= {} (2 threads × {} iterations)",
            final_session,
            2 * ITERATIONS,
            ITERATIONS
        );

        // All check iterations should have completed (2 check threads × ITERATIONS each)
        assert_eq!(
            check_counter.load(Ordering::SeqCst),
            2 * ITERATIONS,
            "All check iterations should complete"
        );
    }

    // -----------------------------------------------------------------------
    // Test 8: Multiple bumps — session is strictly monotonic
    // Verifies that sequential bumps produce strictly increasing session IDs.
    // -----------------------------------------------------------------------
    #[test]
    fn session_is_strictly_monotonic_across_bumps() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        let mut prev = OVERLAY_SESSION.load(Ordering::SeqCst);
        for i in 1..=100 {
            let returned = bump_overlay_session();
            assert_eq!(
                returned, prev,
                "bump_overlay_session should return the previous value"
            );
            let current = OVERLAY_SESSION.load(Ordering::SeqCst);
            assert_eq!(
                current,
                prev + 1,
                "After bump #{}, session should be {}",
                i,
                prev + 1
            );
            prev = current;
        }
    }

    // -----------------------------------------------------------------------
    // Test 9: Reset overlay session for test isolation
    // Verifies that reset_overlay_session correctly resets the counter,
    // ensuring test isolation between test runs.
    // -----------------------------------------------------------------------
    #[test]
    fn reset_overlay_session_works() {
        let _guard = TEST_LOCK.lock();
        OVERLAY_SESSION.store(42, Ordering::SeqCst);
        assert_eq!(
            OVERLAY_SESSION.load(Ordering::SeqCst),
            42,
            "Precondition: session should be 42"
        );

        reset_overlay_session();
        assert_eq!(
            OVERLAY_SESSION.load(Ordering::SeqCst),
            0,
            "After reset, session should be 0"
        );
    }

    // -----------------------------------------------------------------------
    // Test 10: Initial state — session 0, no bump, no active
    // Verifies the very first hide succeeds before any recording has started.
    // Guards: edge case for fresh-app launch.
    // -----------------------------------------------------------------------
    #[test]
    fn initial_state_hide_succeeds() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Before any recording, session = 0, captured = 0 → hide succeeds
        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);
        assert_eq!(session_at_call, 0);
        assert!(
            should_hide_with_session(session_at_call, false),
            "Hide should succeed in initial state (session=0, not active)"
        );
    }

    // -----------------------------------------------------------------------
    // Test 11: Triple recording — third recording's hide succeeds after two bumps
    // Scenario: Start rec1 (session 1), then rec2 (session 2), then rec3 (session 3).
    // Stale hides from rec1/rec2 are suppressed; rec3's own hide succeeds.
    // Guards: Regression test for multi-recording sequences.
    // -----------------------------------------------------------------------
    #[test]
    fn triple_recording_stale_hides_suppressed() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Rec 1 starts
        let s1 = bump_overlay_session(); // returns 0, session now 1

        // Rec 2 starts
        let s2 = bump_overlay_session(); // returns 1, session now 2

        // Rec 3 starts
        let s3 = bump_overlay_session(); // returns 2, session now 3

        // Stale hide from rec1 (session=0) should be suppressed
        assert!(
            !should_hide_with_session(s1, false),
            "Stale hide from rec1 should be suppressed"
        );
        // Stale hide from rec2 (session=1) should be suppressed
        assert!(
            !should_hide_with_session(s2, false),
            "Stale hide from rec2 should be suppressed"
        );
        // Rec3's own hide (session=2) should be suppressed — session is now 3
        assert!(
            !should_hide_with_session(s3, false),
            "Stale hide from rec3 should be suppressed (session advanced to 3)"
        );
        // Current session hide should succeed
        let current = OVERLAY_SESSION.load(Ordering::SeqCst);
        assert_eq!(current, 3);
        assert!(
            should_hide_with_session(current, false),
            "Current session hide should succeed"
        );
    }

    // -----------------------------------------------------------------------
    // Test 12: Router flow simulation — recording → processing → idle
    // Guards: Regression test for the router filing race condition.
    //
    // Simulates the exact router lifecycle:
    // 1. User triggers recording (session bumped to 1)
    // 2. Recording stops → Processing starts → coordinator goes Idle
    // 3. hide_recording_overlay is called → captures session_at_call = 1
    //    should_hide_with_session(1, false) → current session is 1 → hide succeeds
    // 4. User starts a new recording (session bumped to 2)
    // 5. A stale hide arrives with session_at_call=1 → session is now 2 → suppressed
    // -----------------------------------------------------------------------
    #[test]
    fn router_flow_stale_hide_suppressed() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        // Step 1: User triggers recording via router binding
        bump_overlay_session(); // returns 0, session now 1

        // Step 2: Recording finishes, router subprocess starts,
        // coordinator goes Idle (session stays at 1)

        // Step 3: hide_recording_overlay is called for the router recording.
        // In real code, session_at_call is captured at hide time (not show time).
        let session_at_call_step3 = OVERLAY_SESSION.load(Ordering::SeqCst);
        assert_eq!(session_at_call_step3, 1);
        let should_hide = should_hide_with_session(session_at_call_step3, false);
        assert!(
            should_hide,
            "Router's own hide should succeed (session matches, not active)"
        );

        // Step 4: User starts a new recording (session bumped to 2)
        bump_overlay_session(); // returns 1, session now 2
        let session_now = OVERLAY_SESSION.load(Ordering::SeqCst);
        assert_eq!(session_now, 2);

        // Step 5: A stale hide from the router arrives (captured session=1)
        // This is suppressed because session has advanced to 2.
        let should_hide_stale = should_hide_with_session(session_at_call_step3, false);
        assert!(
            !should_hide_stale,
            "Stale router hide must be suppressed after new recording starts"
        );
    }

    // -----------------------------------------------------------------------
    // Test 13: Hide suppressed when is_active=true regardless of session
    // Even with matching session, active recording must prevent hide.
    // Guards: Edge case for stop-command race.
    // -----------------------------------------------------------------------
    #[test]
    fn active_recording_blocks_hide_even_with_matching_session() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();

        let session_at_call = OVERLAY_SESSION.load(Ordering::SeqCst);

        // Session matches, but is_active=true → hide suppressed
        assert!(
            !should_hide_with_session(session_at_call, true),
            "Active recording must block hide even when session matches"
        );

        // Now deactivate, hide should succeed
        assert!(
            should_hide_with_session(session_at_call, false),
            "After deactivation, hide should succeed with matching session"
        );
    }

    // -----------------------------------------------------------------------
    // Tests 14–19: Live-caption panel growth — overlay_window_height_for_state
    // and read_caption_content_height (caption content-height override).
    //
    // The overlay window grows with the live caption box's measured content
    // height (frontend ResizeObserver → set_overlay_caption_content_height),
    // clamped to the screen; the override never applies to router states and
    // never survives a session change.
    // -----------------------------------------------------------------------

    /// Test 14: No override (None) → the live-captions base height, scaled.
    #[test]
    fn caption_height_none_falls_back_to_base() {
        let _guard = TEST_LOCK.lock();
        reset_caption_content_height();

        assert_eq!(
            overlay_window_height_for_state(
                "recording",
                &OverlayMode::Transcribe,
                1.0,
                1080.0,
                None
            ),
            OVERLAY_LIVE_CAPTIONS_HEIGHT,
            "scale 1: no override → 280 base"
        );
        assert_eq!(
            overlay_window_height_for_state(
                "recording",
                &OverlayMode::Transcribe,
                2.0,
                1080.0,
                None
            ),
            OVERLAY_LIVE_CAPTIONS_HEIGHT * 2.0,
            "scale 2: no override → scaled base"
        );
    }

    /// Test 15: A modest override grows the window to exactly the content
    /// height (600 < 1080 − OVERLAY_TOP_OFFSET, so no clamping binds).
    #[test]
    fn caption_height_override_grows_window() {
        let _guard = TEST_LOCK.lock();

        let height = overlay_window_height_for_state(
            "recording",
            &OverlayMode::Transcribe,
            1.0,
            1080.0,
            Some(600.0),
        );
        assert_eq!(height, 600.0, "override within clamp → applied as-is");
    }

    /// Test 16: An oversized override clamps to the screen minus the top
    /// offset, and the clamp never dips below the base on tiny monitors.
    #[test]
    fn caption_height_override_clamps_to_monitor() {
        let _guard = TEST_LOCK.lock();

        let clamped = overlay_window_height_for_state(
            "recording",
            &OverlayMode::Transcribe,
            1.0,
            1080.0,
            Some(2000.0),
        );
        assert_eq!(
            clamped,
            (1080.0 - OVERLAY_TOP_OFFSET).max(OVERLAY_LIVE_CAPTIONS_HEIGHT),
            "oversized override → monitor clamp"
        );
    }

    /// Test 17: The override never shrinks the window below the base — a
    /// shrunken window would move the pill.
    #[test]
    fn caption_height_override_never_below_base() {
        let _guard = TEST_LOCK.lock();

        for scale in [1.0, 2.0] {
            let height = overlay_window_height_for_state(
                "recording",
                &OverlayMode::Transcribe,
                scale,
                1080.0,
                Some(100.0),
            );
            assert_eq!(
                height,
                OVERLAY_LIVE_CAPTIONS_HEIGHT * scale,
                "tiny override → base wins (scale {})",
                scale
            );
        }
    }

    /// Test 18: Router confirming/processing ignore the override entirely —
    /// the transcription preview keeps the full-height canvas.
    #[test]
    fn caption_height_override_ignored_for_router() {
        let _guard = TEST_LOCK.lock();

        for state in ["confirming", "processing"] {
            let height = overlay_window_height_for_state(
                state,
                &OverlayMode::Router,
                1.0,
                1080.0,
                Some(600.0),
            );
            assert_eq!(
                height,
                calculate_overlay_window_height(1080.0),
                "router {} ignores the caption override",
                state
            );
        }
    }

    /// Test 19: read_caption_content_height is session-tagged. A stored
    /// height is readable for the current session only; a session bump
    /// (new recording) invalidates it, and 0 always reads as None.
    #[test]
    fn caption_content_height_respects_session_tag() {
        let _guard = TEST_LOCK.lock();
        reset_overlay_session();
        reset_caption_content_height();

        // Nothing stored → None.
        assert_eq!(read_caption_content_height(), None);

        // Stored for the current session → Some.
        CAPTION_CONTENT_HEIGHT.store(600, Ordering::SeqCst);
        CAPTION_HEIGHT_SESSION.store(
            OVERLAY_SESSION.load(Ordering::SeqCst) as usize,
            Ordering::SeqCst,
        );
        assert_eq!(read_caption_content_height(), Some(600.0));

        // New recording bumps the session → the stale height is invisible.
        bump_overlay_session();
        assert_eq!(
            read_caption_content_height(),
            None,
            "stale session's height must not leak into the new session"
        );

        // Zero height reads as None even with a matching session tag.
        CAPTION_CONTENT_HEIGHT.store(0, Ordering::SeqCst);
        CAPTION_HEIGHT_SESSION.store(
            OVERLAY_SESSION.load(Ordering::SeqCst) as usize,
            Ordering::SeqCst,
        );
        assert_eq!(read_caption_content_height(), None);
    }

    // -----------------------------------------------------------------------
    // Tests 20–22: overlay_window_y — the pure y formula shared by
    // position_overlay_on_monitor and set_overlay_caption_content_height
    // (previously duplicated inline at both sites).
    // Pure geometry: no global state, no TEST_LOCK needed.
    // -----------------------------------------------------------------------

    /// Test 20: Top pins the window at the monitor top + OVERLAY_TOP_OFFSET,
    /// independent of monitor height and overlay scale (the pill renders at
    /// the window's top edge, so extra height must not move it).
    #[test]
    fn overlay_window_y_top_pins_to_monitor_top() {
        assert_eq!(
            overlay_window_y(&OverlayPosition::Top, 100.0, 900.0, 1.0, true, 480.0),
            100.0 + OVERLAY_TOP_OFFSET,
            "Top: legacy value (monitor_y + OVERLAY_TOP_OFFSET)"
        );
        assert_eq!(
            overlay_window_y(&OverlayPosition::Top, 100.0, 2000.0, 2.0, false, 0.0),
            100.0 + OVERLAY_TOP_OFFSET,
            "Top: monitor height, scale, geometry flag and window height must not influence y"
        );
    }

    /// Test 21: Bottom equals the legacy inline formula at both scales —
    /// the router arm keeps the top-anchored y byte-preserved, and the
    /// live-captions arm reduces to it at the base window height (the
    /// anchor pins the BOTTOM edge at y0 + 280·s, so a 280·s window sits
    /// exactly where the legacy formula put it; on non-macOS the legacy
    /// fallback makes this trivial, so the assert doubles as fallback
    /// coverage).
    #[test]
    fn overlay_window_y_bottom_matches_legacy_formula() {
        for scale in [1.0, 2.0] {
            let expected =
                100.0 + 900.0 - OVERLAY_BOTTOM_OFFSET - OVERLAY_PILL_HEIGHT * scale - 4.0 * scale;
            assert_eq!(
                overlay_window_y(
                    &OverlayPosition::Bottom,
                    100.0,
                    900.0,
                    scale,
                    false,
                    12345.0
                ),
                expected,
                "Bottom router arm: legacy formula (scale {})",
                scale
            );
            assert_eq!(
                overlay_window_y(
                    &OverlayPosition::Bottom,
                    100.0,
                    900.0,
                    scale,
                    true,
                    OVERLAY_LIVE_CAPTIONS_HEIGHT * scale,
                ),
                expected,
                "Bottom live-captions arm at base height: legacy formula (scale {})",
                scale
            );
        }
    }

    /// Test 22: None behaves exactly like Bottom (the overlay setting
    /// "none" renders like Bottom where it renders at all).
    #[test]
    fn overlay_window_y_none_equals_bottom() {
        assert_eq!(
            overlay_window_y(&OverlayPosition::None, 100.0, 900.0, 1.0, false, 0.0),
            overlay_window_y(&OverlayPosition::Bottom, 100.0, 900.0, 1.0, false, 0.0),
            "None ≡ Bottom"
        );
    }

    /// Test 23: Bottom live-captions geometry anchors the window's BOTTOM
    /// edge: growing the window (e.g. 480·s on a 900-point monitor) lowers
    /// y by exactly the growth delta (480·s − 280·s) and the bottom edge
    /// (y + actual_height) stays constant at the legacy base value.
    /// macOS-only: the bottom-anchored arm is macOS-gated; non-macOS keeps
    /// the legacy top-anchored y, where growth moves the top DOWN.
    #[cfg(target_os = "macos")]
    #[test]
    fn overlay_window_y_bottom_grown_anchors_bottom_edge() {
        let (monitor_y, monitor_height, scale) = (100.0, 900.0, 1.0);
        let base = OVERLAY_LIVE_CAPTIONS_HEIGHT * scale;
        let y_base = overlay_window_y(
            &OverlayPosition::Bottom,
            monitor_y,
            monitor_height,
            scale,
            true,
            base,
        );
        let bottom_edge = y_base + base;

        let grown = 480.0 * scale;
        let y_grown = overlay_window_y(
            &OverlayPosition::Bottom,
            monitor_y,
            monitor_height,
            scale,
            true,
            grown,
        );
        assert_eq!(
            y_grown,
            y_base - (grown - base),
            "growth moves the top up by exactly the growth delta"
        );
        assert_eq!(
            y_grown + grown,
            bottom_edge,
            "the window bottom edge is height-invariant"
        );
    }

    /// Test 24: The router preview arm ignores actual_height entirely —
    /// the router's tall canvas keeps the legacy top-anchored y.
    #[test]
    fn overlay_window_y_bottom_router_arm_ignores_height() {
        assert_eq!(
            overlay_window_y(&OverlayPosition::Bottom, 100.0, 900.0, 1.0, false, 0.0),
            overlay_window_y(&OverlayPosition::Bottom, 100.0, 900.0, 1.0, false, 12345.0),
            "router arm: y independent of window height"
        );
    }

    /// Test 25: None ≡ Bottom for the live-captions arm too.
    /// macOS-only: exercises the macOS-gated bottom-anchored arm (with an
    /// actual_height above base, so the legacy-fallback coincidence of
    /// Test 21 does not apply).
    #[cfg(target_os = "macos")]
    #[test]
    fn overlay_window_y_none_equals_bottom_live_captions() {
        assert_eq!(
            overlay_window_y(&OverlayPosition::None, 100.0, 900.0, 2.0, true, 500.0),
            overlay_window_y(&OverlayPosition::Bottom, 100.0, 900.0, 2.0, true, 500.0),
            "None ≡ Bottom (live-captions arm)"
        );
    }
}

//! Delayed paste watcher.
//!
//! When transcription finishes and the focused element is not an editable text
//! field, the text is kept on the clipboard and a watcher arms. It polls the
//! focused element's AXRole and pastes once (and only once) the moment an
//! editable field becomes focused. If AX is unavailable, the focused app cannot
//! be determined, or the user manually pastes, the watcher disarms.
//!
//! App identity (arm time and fire time) is resolved AX-first: the app holding
//! key focus is read from the system-wide `AXFocusedApplication` attribute,
//! which sees non-activating launcher panels (Alfred, Raycast, Spotlight) that
//! `NSWorkspace::frontmostApplication` never reports because they are
//! LSUIElement apps. The saved frontmost app (recorded at overlay show time)
//! and a live NSWorkspace read remain as fallbacks. When a launcher holds key
//! focus, fields it cannot prove editable still fire after
//! `LAUNCHER_FIRE_GRACE_MS` — the launcher's whole purpose is its text field.

#[cfg(target_os = "macos")]
use crate::ax_focus::FocusChainEnd;
use crate::settings::{get_settings, PasteMethod};
use log::{debug, info, warn};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};
use tauri::AppHandle;
#[cfg(target_os = "macos")]
use tauri::Manager;

#[cfg(target_os = "macos")]
const POLL_MS: u64 = 250;
#[cfg(target_os = "macos")]
const PENDING_PASTE_TIMEOUT_SECS: u64 = 300;
#[cfg(target_os = "macos")]
/// How long after arming a launcher-held (Unknown/NotEditable) field keeps
/// waiting for a readable AX chain before the watcher fires anyway. Long
/// enough that a launcher popup that *will* expose its field does so; short
/// enough that the paste lands promptly inside the launcher.
const LAUNCHER_FIRE_GRACE_MS: u64 = 1500;
#[cfg(target_os = "macos")]
const EDITABLE_ROLES: [&str; 4] = ["AXTextArea", "AXTextField", "AXComboBox", "AXSearchField"];

/// Bundle IDs of apps whose main window is inherently a text box (launcher
/// windows, Spotlight). These apps often don't expose a pasteable AX role, so
/// we treat them as editable both at arm time and at fire time (after a short
/// grace, via the launcher-key-focus path). This set can become a user-facing
/// setting later.
#[cfg(target_os = "macos")]
const PASTE_ANYWHERE_BUNDLE_IDS: [&str; 4] = [
    "com.runningwithcrayons.Alfred",
    "com.runningwithcrayons.Alfred-Preferences",
    "com.raycast.macos",
    "com.apple.Spotlight",
];

/// Returns true for launcher-style apps whose purpose is a text field.
#[cfg(target_os = "macos")]
fn is_paste_anywhere_bundle(bundle_id: &str) -> bool {
    PASTE_ANYWHERE_BUNDLE_IDS.contains(&bundle_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Editability {
    Editable,
    NotEditable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArmDecision {
    Arm,
    PasteNow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickDecision {
    Fire,
    KeepPending,
    Disarm,
}

/// Resolve editability from the focused element's AXRole chain (app-level
/// focused element first, deepest reached element last) and how the walk
/// ended.
///
/// - Any role anywhere in the chain is an editable text role → Editable
///   (e.g. AXGroup → AXWebArea → AXTextArea in browsers/Electron).
/// - Empty chain (no role read at all) → Unknown.
/// - Chain ending in UnreadableRole or DepthCap → Unknown: the deepest
///   element's identity is unknown, so treat it like no role at all.
/// - Otherwise the deepest reachable element is a known non-editable role
///   with no distinct focused child → NotEditable (definitive: arm and wait).
#[cfg(target_os = "macos")]
fn resolve_editability(role_chain: &[&str], chain_end: FocusChainEnd) -> Editability {
    if role_chain.iter().any(|r| EDITABLE_ROLES.contains(r)) {
        return Editability::Editable;
    }
    if role_chain.is_empty() {
        return Editability::Unknown;
    }
    if matches!(
        chain_end,
        FocusChainEnd::UnreadableRole | FocusChainEnd::DepthCap
    ) {
        return Editability::Unknown;
    }
    Editability::NotEditable
}

/// Non-macOS mirror of `ax_focus::FocusChainEnd` (that module is
/// macOS-only) so `resolve_editability` keeps a signature parallel to the
/// macOS path. The variants are never constructed here because non-macOS
/// never reads an AX chain.
#[cfg(not(target_os = "macos"))]
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusChainEnd {
    NoDeeperFocus,
    UnreadableRole,
    DepthCap,
}

/// Legacy helper kept for non-macOS compile paths.
#[cfg(not(target_os = "macos"))]
fn resolve_editability(_role_chain: &[&str], _chain_end: FocusChainEnd) -> Editability {
    Editability::Unknown
}

/// Decide whether to arm the pending-paste watcher at transcription end.
fn decide_arm(enabled: bool, method: &PasteMethod, editability: Editability) -> ArmDecision {
    if !enabled {
        return ArmDecision::PasteNow;
    }
    if matches!(method, PasteMethod::None | PasteMethod::ExternalScript) {
        return ArmDecision::PasteNow;
    }
    match editability {
        Editability::Editable | Editability::Unknown => ArmDecision::PasteNow,
        Editability::NotEditable => ArmDecision::Arm,
    }
}

/// Decide what the watcher thread should do on each poll tick.
///
/// `focused_is_launcher` / `launcher_grace_elapsed` implement the
/// launcher-key-focus hatch: launchers (see `PASTE_ANYWHERE_BUNDLE_IDS`) are
/// non-activating panels whose whole purpose is their text field, but many do
/// not expose a verifiable AX chain. For `launcher_grace_elapsed` ms after
/// arming, an unverifiable (Unknown/NotEditable) launcher field counts as
/// editable; non-launchers must still never fire on an unverifiable field.
fn decide_tick(
    busy_coordinator: bool,
    frontmost_is_self: bool,
    focused_is_launcher: bool,
    launcher_grace_elapsed: bool,
    editability: Editability,
    text_already_present: bool,
    enabled_now: bool,
    method_pasteable_now: bool,
) -> TickDecision {
    if !enabled_now || !method_pasteable_now {
        return TickDecision::Disarm;
    }
    // The coordinator transitions Idle asynchronously after a session finishes.
    // A tick that sees Processing/Confirming should wait, not disarm: new-session
    // invalidation is handled by GENERATION/cancel_for_new_session.
    if busy_coordinator {
        return TickDecision::KeepPending;
    }
    if frontmost_is_self {
        return TickDecision::KeepPending;
    }
    // Fire on a verified editable field; a text change detected since arming
    // means the user (or the app) pasted manually — disarm instead.
    let fire = || {
        if text_already_present {
            TickDecision::Disarm
        } else {
            TickDecision::Fire
        }
    };
    match editability {
        Editability::Editable => fire(),
        // Launchers are trusted as paste targets only after the grace period:
        // their field often never exposes a readable role, and the paste goes
        // to whatever holds key focus inside them.
        Editability::Unknown | Editability::NotEditable => {
            if focused_is_launcher && launcher_grace_elapsed {
                fire()
            } else {
                TickDecision::KeepPending
            }
        }
    }
}

/// Slot that holds the text waiting to be pasted and the generation it belongs to.
struct PendingSlot {
    text: String,
    #[cfg(target_os = "macos")]
    armed_at: Instant,
    gen: u64,
}

/// Generation counter. Bumped whenever a new dictation session starts so any
/// still-armed watcher from the previous session exits before it can fire.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// The single pending-paste slot. Holding `None` means no watcher is armed.
static SLOT: Mutex<Option<PendingSlot>> = Mutex::new(None);

/// Allocate a fresh generation for a new watcher. `fetch_add` returns the
/// previous value, so the new generation is that value + 1.
fn arm_generation() -> u64 {
    GENERATION.fetch_add(1, Ordering::SeqCst) + 1
}

/// Choose the paste target identity at arm time, AX-first.
///
/// `ax` is the system-wide AX focused application `(pid, bundle)`; `saved` is
/// the frontmost app recorded when the overlay was shown, in
/// `focus.rs`'s `(bundle_id, pid)` tuple order (mapped back to `(pid, bundle)`
/// here); `ws_live` is a fresh `NSWorkspace::frontmostApplication` read.
///
/// Priority follows who most likely owns the field the user was facing: the AX
/// focused app (sees non-activating launcher panels), then the saved app, then
/// the live read. `None` (nothing resolvable) means the caller falls back to
/// the immediate paste path.
#[cfg(target_os = "macos")]
fn select_arm_target(
    ax: Option<(i32, String)>,
    saved: Option<(String, i32)>,
    ws_live: Option<(i32, String)>,
) -> Option<(i32, String)> {
    if ax.is_some() {
        return ax;
    }
    if let Some((bundle_id, pid)) = saved {
        return Some((pid, bundle_id));
    }
    ws_live
}

/// Check whether the global generation still matches the supplied one.
fn gen_is_current(gen: u64) -> bool {
    GENERATION.load(Ordering::SeqCst) == gen
}

/// Arm the delayed-paste watcher if appropriate.
///
/// Returns `true` if the watcher was armed (the caller should skip its normal
/// immediate paste). Returns `false` if the text should be pasted immediately
/// using the existing flow.
pub fn maybe_arm(app_handle: &AppHandle, text: &str) -> bool {
    let settings = get_settings(app_handle);

    if !settings.delayed_paste_enabled {
        return false;
    }

    if matches!(
        settings.paste_method,
        PasteMethod::None | PasteMethod::ExternalScript
    ) {
        return false;
    }

    // Duplicate the trailing-space logic from clipboard::paste() so the pending
    // text that lands on the clipboard matches what an immediate paste would
    // have inserted.
    let final_text = if settings.append_trailing_space {
        format!("{} ", text)
    } else {
        text.to_string()
    };

    #[cfg(not(target_os = "macos"))]
    {
        // Non-macOS platforms cannot inspect AX role; fall back to immediate paste.
        let _ = final_text;
        return false;
    }

    #[cfg(target_os = "macos")]
    {
        // Probe non-destructively: peek the saved frontmost app so the normal
        // PasteNow paths (Editable/Unknown) still leave it intact for the
        // desktop-like check and restore_frontmost_app in clipboard::paste().
        // Identity is resolved AX-first: launchers hold key focus without ever
        // being NSWorkspace-frontmost, so the AX focused application is read
        // before the saved/live NSWorkspace fallbacks. All three reads run so
        // `select_arm_target` sees the full ladder; only the winner is used.
        let ax_identity = ax_focused_app_info();
        let saved_identity = crate::focus::peek_saved_frontmost_app(app_handle);
        let ws_identity = frontmost_app_info();

        let (target_pid, target_bundle) =
            match select_arm_target(ax_identity.clone(), saved_identity.clone(), ws_identity) {
                Some((pid, bundle)) => {
                    // Priority order: log the highest-priority source that resolved.
                    if ax_identity.is_some() {
                        debug!(
                            "Arm identity from AX focused application: pid={} bundle={}",
                            pid, bundle
                        );
                    } else if saved_identity.is_some() {
                        debug!(
                            "Arm identity from saved frontmost app: pid={} bundle={}",
                            pid, bundle
                        );
                    } else {
                        debug!(
                            "Arm identity from live NSWorkspace frontmost app: pid={} bundle={}",
                            pid, bundle
                        );
                    }
                    (Some(pid), bundle)
                }
                None => (None::<i32>, String::new()),
            };

        let Some(target_pid) = target_pid else {
            return false;
        };

        let own_pid = std::process::id() as i32;
        if target_pid == own_pid {
            return false;
        }

        // Run the arm-time AX probe off the calling (often main) thread so a
        // hung target app cannot block transcription completion. Timeout treats
        // the element as Unknown, which falls back to immediate paste.
        let editability = probe_editability(target_pid, &target_bundle);

        match decide_arm(
            settings.delayed_paste_enabled,
            &settings.paste_method,
            editability,
        ) {
            ArmDecision::PasteNow => false,
            ArmDecision::Arm => {
                // Now consume the saved frontmost app so it is not restored by a
                // later unrelated paste while we hold the text pending.
                let _ = crate::focus::take_saved_frontmost_app(app_handle);

                // Publish the pending text to the clipboard. We intentionally do
                // NOT snapshot the user's current clipboard here: the pending text
                // must survive on the clipboard until fire, and the fire-time
                // verify-then-commit verifier will restore whatever the user
                // copied since arming.
                crate::clipboard::publish_for_pending(&final_text, app_handle);

                // Allocate a fresh generation for this watcher so any previous
                // pending watcher for this session auto-cancels.
                let gen = arm_generation();
                let mut slot = SLOT.lock();
                *slot = Some(PendingSlot {
                    text: final_text.clone(),
                    armed_at: Instant::now(),
                    gen,
                });
                drop(slot);

                info!(
                    "Delayed paste armed for pid={} bundle={} (timeout={}s)",
                    target_pid, target_bundle, PENDING_PASTE_TIMEOUT_SECS
                );

                let app_handle = app_handle.clone();
                let _ = std::thread::Builder::new()
                    .name("pending-paste-watch".into())
                    .spawn(move || watch(app_handle, gen));

                true
            }
        }
    }
}

/// Cancel any pending paste for the current session. Called when a new recording
/// starts so the previous session's watcher cannot fire into the new one.
pub fn cancel_for_new_session() {
    let new_gen = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    let mut slot = SLOT.lock();
    if slot.is_some() {
        warn!(
            "Cancelling pending paste because a new session started (gen={})",
            new_gen
        );
    }
    *slot = None;
}

/// Clear the slot only if it still belongs to the given generation.
fn clear_if_gen(gen: u64) {
    let mut slot = SLOT.lock();
    if let Some(ref current) = *slot {
        if current.gen == gen {
            *slot = None;
        }
    }
}

#[cfg(target_os = "macos")]
fn frontmost_app_info() -> Option<(i32, String)> {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSWorkspace;

    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        let app = workspace.frontmostApplication()?;
        let pid = app.processIdentifier();
        let bundle_id = app
            .bundleIdentifier()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "<unknown>".to_string());
        Some((pid, bundle_id))
    })
}

/// Resolve the app identity holding key focus via the system-wide AX focused
/// application, as `(pid, bundle_id)`.
///
/// Alfred/Raycast/Spotlight are LSUIElement apps: their popups take key focus
/// without activating the app, so `frontmost_app_info` never reports them.
/// This is the window-server-level signal that does.
///
/// The bundle id is resolved the same way `focus.rs::activate_app_by_pid`
/// finds its target: a lookup in NSWorkspace's runningApplications by pid.
/// A pid whose bundle cannot be resolved still yields `Some` — the pid alone
/// enables the AX chain probe; `"<unknown>"` is simply never whitelisted.
/// Missing AX identity (no focused app readable) is `None`.
#[cfg(target_os = "macos")]
pub(crate) fn ax_focused_app_info() -> Option<(i32, String)> {
    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSWorkspace;

    let pid = crate::ax_focus::read_focused_application_pid()?;

    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        let bundle = workspace
            .runningApplications()
            .iter()
            .find(|app| app.processIdentifier() == pid)
            .and_then(|app| app.bundleIdentifier())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "<unknown>".to_string());
        Some((pid, bundle))
    })
}

/// True when the app holding key focus (AX level) is a paste-anywhere
/// launcher. Cross-platform: non-macOS never has launcher key focus.
pub(crate) fn launcher_holds_key_focus() -> bool {
    #[cfg(target_os = "macos")]
    {
        ax_focused_app_info().is_some_and(|(_, bundle)| is_paste_anywhere_bundle(&bundle))
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Pure arm-time editability rule: a whitelisted launcher bundle is trusted as
/// an editable paste target regardless of the probe (its whole purpose is its
/// text field); any other app defers to the probed result.
#[cfg(target_os = "macos")]
fn arm_editability(target_bundle: &str, probed: Editability) -> Editability {
    if is_paste_anywhere_bundle(target_bundle) {
        return Editability::Editable;
    }
    probed
}

/// Probe the focused element's editability off the calling thread.
///
/// A timeout (or any AX failure) is treated as Unknown so the caller falls back
/// to immediate paste rather than waiting forever.
#[cfg(target_os = "macos")]
fn probe_editability(target_pid: i32, target_bundle: &str) -> Editability {
    use std::sync::mpsc;

    // Launchers are trusted without an AX probe: no probe thread, no wait.
    if is_paste_anywhere_bundle(target_bundle) {
        return arm_editability(target_bundle, Editability::Unknown);
    }

    let (tx, rx) = mpsc::channel();
    let spawn_result = std::thread::Builder::new()
        .name("pending-paste-probe".into())
        .spawn(move || {
            let info = crate::ax_focus::read_focused_element(target_pid, false);
            let editability = match info {
                Some(ref i) => {
                    let role_chain: Vec<&str> = i.role_chain.iter().map(String::as_str).collect();
                    resolve_editability(&role_chain, i.chain_end)
                }
                None => Editability::Unknown,
            };
            let _ = tx.send(editability);
        });

    if let Err(e) = spawn_result {
        warn!("Failed to spawn arm-time AX probe thread: {}", e);
        return Editability::Unknown;
    }

    let probed = match rx.recv_timeout(Duration::from_millis(300)) {
        Ok(editability) => editability,
        Err(_) => {
            warn!(
                "Arm-time AX probe timed out for pid={} — treating as Unknown",
                target_pid
            );
            Editability::Unknown
        }
    };

    arm_editability(target_bundle, probed)
}

/// Watcher thread entry point. Polls the focused element until the pending text
/// can be pasted, the user manually pastes, the setting is disabled, a new
/// session starts, or the timeout elapses.
#[cfg(target_os = "macos")]
fn watch(app_handle: AppHandle, gen: u64) {
    let own_pid = std::process::id() as i32;

    loop {
        if !gen_is_current(gen) {
            return;
        }

        let armed_at = {
            let slot = SLOT.lock();
            match &*slot {
                Some(current) if current.gen == gen => current.armed_at,
                _ => return,
            }
        };

        if armed_at.elapsed().as_secs() >= PENDING_PASTE_TIMEOUT_SECS {
            warn!(
                "Delayed paste timed out after {}s",
                PENDING_PASTE_TIMEOUT_SECS
            );
            clear_if_gen(gen);
            return;
        }

        let settings = get_settings(&app_handle);
        let method_pasteable_now = !matches!(
            settings.paste_method,
            PasteMethod::None | PasteMethod::ExternalScript
        );

        if !settings.delayed_paste_enabled || !method_pasteable_now {
            clear_if_gen(gen);
            return;
        }

        let busy = app_handle
            .try_state::<crate::TranscriptionCoordinator>()
            .map(|c| {
                !matches!(
                    c.get_state(),
                    crate::transcription_coordinator::AppState::Idle { .. }
                )
            })
            .unwrap_or(false);

        // Fire-time identity is AX-first too: the focused app may be a
        // non-activating launcher panel that NSWorkspace never reports.
        let Some((target_pid, target_bundle)) = ax_focused_app_info().or_else(frontmost_app_info)
        else {
            std::thread::sleep(Duration::from_millis(POLL_MS));
            continue;
        };

        let frontmost_is_self = target_pid == own_pid;

        let info = crate::ax_focus::read_focused_element(target_pid, true);
        let role_chain: Vec<&str> = info
            .as_ref()
            .map(|i| i.role_chain.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let chain_end = info
            .as_ref()
            .map(|i| i.chain_end)
            .unwrap_or(FocusChainEnd::NoDeeperFocus);
        // No whitelist override here: the raw chain result feeds decide_tick,
        // which applies the launcher-grace rule.
        let editability = resolve_editability(&role_chain, chain_end);
        let value = info.as_ref().and_then(|i| i.value.as_deref());

        let focused_is_launcher = is_paste_anywhere_bundle(&target_bundle);
        let launcher_grace_elapsed =
            armed_at.elapsed() >= Duration::from_millis(LAUNCHER_FIRE_GRACE_MS);

        // Read the pending text under the slot lock. If the slot is gone or the
        // generation has moved on, this watcher is done.
        let pending_text = {
            let slot = SLOT.lock();
            match &*slot {
                Some(current) if current.gen == gen => current.text.clone(),
                _ => return,
            }
        };

        let text_already_present = value.is_some_and(|v| {
            v.contains(&pending_text)
                || (pending_text.ends_with(char::is_whitespace)
                    && v.contains(pending_text.trim_end()))
        });

        // Full tick facts on every poll so a stuck (never-firing) watcher is
        // diagnoseable from the debug log alone — previously this only logged
        // on the NotEditable branch, the one state Alfred's empty chain
        // never reached.
        debug!(
            "Delayed paste tick: bundle={} launcher={} grace_elapsed={} editability={:?} text_already_present={} role_chain={:?} chain_end={:?}",
            target_bundle,
            focused_is_launcher,
            launcher_grace_elapsed,
            editability,
            text_already_present,
            role_chain,
            chain_end
        );

        // Mirror of decide_tick's grace branch, so the Fire log can say which
        // path authorized the paste.
        let fired_via_grace = !matches!(editability, Editability::Editable)
            && focused_is_launcher
            && launcher_grace_elapsed;

        match decide_tick(
            busy,
            frontmost_is_self,
            focused_is_launcher,
            launcher_grace_elapsed,
            editability,
            text_already_present,
            settings.delayed_paste_enabled,
            method_pasteable_now,
        ) {
            TickDecision::Fire => {
                // Re-check generation right before dispatching to shrink the
                // cancel-after-decide race window.
                if !gen_is_current(gen) {
                    return;
                }

                if fired_via_grace {
                    info!(
                        "Launcher target with unverifiable field — firing after {}ms grace",
                        LAUNCHER_FIRE_GRACE_MS
                    );
                } else {
                    info!("Focused element is editable — dispatching delayed paste to main thread");
                }

                // Enigo's macOS path calls TIS/TSM APIs that dispatch-assert the
                // main queue on modern macOS. The normal immediate paste() path
                // always runs on the main thread; delayed paste must hop there
                // too before sending keystrokes.
                let app = app_handle.clone();
                let text = pending_text.clone();
                let _ = app_handle.run_on_main_thread(move || {
                    if !gen_is_current(gen) {
                        return;
                    }
                    info!("Delayed paste firing on main thread");
                    if let Err(e) = crate::clipboard::paste_pending_now(&text, &app) {
                        warn!(
                            "Delayed paste fire failed ({}); keeping text on clipboard",
                            e
                        );
                        let _ = crate::clipboard::write_to_clipboard(&text, &app);
                    }
                    clear_if_gen(gen);
                });
                return;
            }
            TickDecision::Disarm => {
                info!("Delayed paste disarmed (manual paste or setting disabled)");
                clear_if_gen(gen);
                return;
            }
            TickDecision::KeepPending => {
                std::thread::sleep(Duration::from_millis(POLL_MS));
                continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editable_roles_are_recognized() {
        assert_eq!(
            resolve_editability(&["AXTextArea"], FocusChainEnd::NoDeeperFocus),
            Editability::Editable
        );
        assert_eq!(
            resolve_editability(&["AXTextField"], FocusChainEnd::NoDeeperFocus),
            Editability::Editable
        );
        assert_eq!(
            resolve_editability(&["AXComboBox"], FocusChainEnd::NoDeeperFocus),
            Editability::Editable
        );
        assert_eq!(
            resolve_editability(&["AXSearchField"], FocusChainEnd::NoDeeperFocus),
            Editability::Editable
        );
    }

    #[test]
    fn non_editable_and_unknown_roles() {
        assert_eq!(
            resolve_editability(&["AXGroup"], FocusChainEnd::NoDeeperFocus),
            Editability::NotEditable
        );
        assert_eq!(
            resolve_editability(&["AXButton"], FocusChainEnd::NoDeeperFocus),
            Editability::NotEditable
        );
        assert_eq!(
            resolve_editability(&[], FocusChainEnd::NoDeeperFocus),
            Editability::Unknown
        );
    }

    #[test]
    fn web_area_nested_roles() {
        // Web area with a focused text input inside → editable.
        assert_eq!(
            resolve_editability(&["AXWebArea", "AXTextArea"], FocusChainEnd::NoDeeperFocus),
            Editability::Editable
        );

        // Web area with a focused non-text node → not editable (arm and wait).
        assert_eq!(
            resolve_editability(&["AXWebArea", "AXGroup"], FocusChainEnd::NoDeeperFocus),
            Editability::NotEditable
        );
        assert_eq!(
            resolve_editability(&["AXWebArea", "AXButton"], FocusChainEnd::NoDeeperFocus),
            Editability::NotEditable
        );
    }

    #[test]
    fn browser_wrapper_chains_are_editable() {
        // Regression: browsers nest the real text field several wrapper levels
        // below the app-level focused element; the chain walk must find it.
        assert_eq!(
            resolve_editability(
                &["AXGroup", "AXWebArea", "AXTextArea"],
                FocusChainEnd::NoDeeperFocus
            ),
            Editability::Editable
        );
        assert_eq!(
            resolve_editability(
                &[
                    "AXGroup",
                    "AXScrollArea",
                    "AXWebArea",
                    "AXGroup",
                    "AXTextField"
                ],
                FocusChainEnd::NoDeeperFocus
            ),
            Editability::Editable
        );
    }

    #[test]
    fn electron_single_level_still_editable() {
        assert_eq!(
            resolve_editability(&["AXWebArea", "AXTextArea"], FocusChainEnd::NoDeeperFocus),
            Editability::Editable
        );
    }

    #[test]
    fn editable_anywhere_in_chain_wins() {
        // An editable role anywhere in the chain beats an inconclusive end.
        assert_eq!(
            resolve_editability(&["AXGroup", "AXTextArea"], FocusChainEnd::UnreadableRole),
            Editability::Editable
        );
    }

    #[test]
    fn unreadable_role_chain_is_unknown() {
        assert_eq!(
            resolve_editability(&["AXGroup"], FocusChainEnd::UnreadableRole),
            Editability::Unknown
        );
        assert_eq!(
            resolve_editability(&[], FocusChainEnd::DepthCap),
            Editability::Unknown
        );
    }

    #[test]
    fn depth_cap_is_unknown_not_not_editable() {
        // Cap hit with a distinct child pending: identity of the deepest
        // element is unknown, so keep pending rather than arming on a guess.
        assert_eq!(
            resolve_editability(
                &["AXGroup", "AXGroup", "AXGroup", "AXGroup", "AXGroup", "AXGroup"],
                FocusChainEnd::DepthCap
            ),
            Editability::Unknown
        );
    }

    #[test]
    fn non_editable_leaf_after_wrapper_is_definitive() {
        assert_eq!(
            resolve_editability(
                &["AXGroup", "AXScrollArea", "AXWebArea", "AXButton"],
                FocusChainEnd::NoDeeperFocus
            ),
            Editability::NotEditable
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn paste_anywhere_bundle_whitelist() {
        assert!(is_paste_anywhere_bundle("com.runningwithcrayons.Alfred"));
        assert!(is_paste_anywhere_bundle("com.raycast.macos"));
        assert!(!is_paste_anywhere_bundle("com.apple.Safari"));
        // Tripwire: Finder must NEVER be whitelisted. The desktop-like
        // clipboard-only fallback (Bug #14) depends on AX proving a launcher
        // holds key focus, and Finder itself is not a paste-anywhere bundle.
        assert!(!is_paste_anywhere_bundle("com.apple.finder"));
    }

    #[test]
    fn decide_arm_matrix() {
        for method in [
            PasteMethod::CtrlV,
            PasteMethod::CtrlShiftV,
            PasteMethod::ShiftInsert,
            PasteMethod::Direct,
        ] {
            assert_eq!(
                decide_arm(true, &method, Editability::Editable),
                ArmDecision::PasteNow
            );
            assert_eq!(
                decide_arm(true, &method, Editability::Unknown),
                ArmDecision::PasteNow
            );
            assert_eq!(
                decide_arm(true, &method, Editability::NotEditable),
                ArmDecision::Arm
            );
            assert_eq!(
                decide_arm(false, &method, Editability::NotEditable),
                ArmDecision::PasteNow
            );
        }

        assert_eq!(
            decide_arm(true, &PasteMethod::None, Editability::NotEditable),
            ArmDecision::PasteNow
        );
        assert_eq!(
            decide_arm(true, &PasteMethod::ExternalScript, Editability::NotEditable),
            ArmDecision::PasteNow
        );
    }

    #[test]
    fn decide_tick_matrix() {
        // Basic editable fire.
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                false,
                Editability::Editable,
                false,
                true,
                true
            ),
            TickDecision::Fire
        );

        // Manual paste disarms.
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                false,
                Editability::Editable,
                true,
                true,
                true
            ),
            TickDecision::Disarm
        );

        // Busy coordinator keeps pending until the async Idle transition.
        assert_eq!(
            decide_tick(
                true,
                false,
                false,
                false,
                Editability::Editable,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );

        // Self frontmost keeps pending.
        assert_eq!(
            decide_tick(
                false,
                true,
                false,
                false,
                Editability::NotEditable,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );

        // Unknown keeps pending.
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                false,
                Editability::Unknown,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );

        // Disabled or non-pasteable method disarms.
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                false,
                Editability::NotEditable,
                false,
                false,
                true
            ),
            TickDecision::Disarm
        );
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                false,
                Editability::NotEditable,
                false,
                true,
                false
            ),
            TickDecision::Disarm
        );

        // Not editable keeps pending.
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                false,
                Editability::NotEditable,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );
    }

    #[test]
    fn launcher_grace_unknown_fires_after_grace() {
        // Launcher holds key focus, grace elapsed, unverifiable field → fire.
        assert_eq!(
            decide_tick(
                false,
                false,
                true,
                true,
                Editability::Unknown,
                false,
                true,
                true
            ),
            TickDecision::Fire
        );
        // Same, but the grace has not elapsed yet → keep waiting for a
        // readable chain.
        assert_eq!(
            decide_tick(
                false,
                false,
                true,
                false,
                Editability::Unknown,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );
    }

    #[test]
    fn launcher_grace_respects_manual_paste() {
        // The grace hatch must not bypass manual-paste detection: if the
        // text is already in the (unverifiable) field, disarm instead of
        // double-pasting.
        assert_eq!(
            decide_tick(
                false,
                false,
                true,
                true,
                Editability::NotEditable,
                true,
                true,
                true
            ),
            TickDecision::Disarm
        );
    }

    #[test]
    fn unknown_non_launcher_keeps_pending_even_after_grace() {
        // The grace hatch is launcher-only: a non-launcher app with an
        // unverifiable field never fires, grace or not.
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                true,
                Editability::Unknown,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );
        assert_eq!(
            decide_tick(
                false,
                false,
                false,
                true,
                Editability::NotEditable,
                false,
                true,
                true
            ),
            TickDecision::KeepPending
        );
    }

    #[test]
    fn editable_launcher_fires_without_grace() {
        // A verified editable launcher field does not wait for the grace at
        // all — the normal editable rule applies.
        assert_eq!(
            decide_tick(
                false,
                false,
                true,
                false,
                Editability::Editable,
                false,
                true,
                true
            ),
            TickDecision::Fire
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn select_arm_target_prefers_ax_identity() {
        // AX identity wins over the saved and live NSWorkspace reads.
        assert_eq!(
            select_arm_target(
                Some((100, "com.runningwithcrayons.Alfred".to_string())),
                Some(("com.apple.TextEdit".to_string(), 200)),
                Some((300, "com.apple.Safari".to_string()))
            ),
            Some((100, "com.runningwithcrayons.Alfred".to_string()))
        );

        // With the AX-resolved launcher identity, the whitelist is reachable
        // at arm time: the bundle probes as a paste-anywhere target and
        // decide_arm pastes immediately instead of arming a dead watcher.
        assert!(is_paste_anywhere_bundle("com.runningwithcrayons.Alfred"));
        assert_eq!(
            decide_arm(true, &PasteMethod::CtrlV, Editability::Editable),
            ArmDecision::PasteNow
        );

        // ax=None → saved app wins, remapped from (bundle, pid) to (pid, bundle).
        assert_eq!(
            select_arm_target(
                None,
                Some(("com.apple.TextEdit".to_string(), 200)),
                Some((300, "com.apple.Safari".to_string()))
            ),
            Some((200, "com.apple.TextEdit".to_string()))
        );

        // ax and saved both None → live NSWorkspace read.
        assert_eq!(
            select_arm_target(None, None, Some((300, "com.apple.Safari".to_string()))),
            Some((300, "com.apple.Safari".to_string()))
        );

        // Nothing resolvable → no arm target.
        assert_eq!(select_arm_target(None, None, None), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn arm_editability_trusts_whitelisted_launcher() {
        // Launchers are trusted editable targets at arm time regardless of
        // the probe; other apps defer to the probe result.
        assert_eq!(
            arm_editability("com.runningwithcrayons.Alfred", Editability::Unknown),
            Editability::Editable
        );
        assert_eq!(
            arm_editability("com.apple.Safari", Editability::Unknown),
            Editability::Unknown
        );
        assert_eq!(
            arm_editability("com.apple.Safari", Editability::NotEditable),
            Editability::NotEditable
        );
    }

    #[test]
    fn default_settings_have_delayed_paste_enabled() {
        let settings = crate::settings::get_default_settings();
        assert!(settings.delayed_paste_enabled);
    }

    #[test]
    fn missing_field_defaults_to_delayed_paste_enabled() {
        let settings = serde_json::from_str::<crate::settings::AppSettings>("{}")
            .expect("empty JSON should deserialize with defaults");
        assert!(settings.delayed_paste_enabled);
    }

    #[test]
    fn generation_handoff_roundtrip() {
        let gen = arm_generation();
        assert!(gen_is_current(gen));

        cancel_for_new_session();
        assert!(!gen_is_current(gen));
    }
}

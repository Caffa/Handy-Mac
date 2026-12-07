# Fix plan — Alfred popup paste regression (2026-12-07)

Recon: `research/alfred-paste-regression-delayed-paste-gate-2026-12-07.md` (root cause: Alfred is `LSUIElement`; `NSWorkspace.frontmostApplication` never returns it, so `PASTE_ANYWHERE_BUNDLE_IDS` was dead code and every focus check evaluated the app underneath the popup; watcher fires never → 300 s timeout → silent clipboard-only).

Decision: include the verifier-pid step (Step 6). Grace constant fixed at 1500 ms.

## Ordered Steps For builder

**Step 1 — `src-tauri/src/ax_focus.rs`: system-wide focused-app FFI + helper**
1. Add attr creator `ax_focused_application_attribute() -> CFStringRef` (pattern-clone of `ax_role_attribute()`, string `"AXFocusedApplication"`).
2. Extend the existing `extern "C"` block (same ApplicationServices link): `pub fn AXUIElementCreateSystemWide() -> AXUIElementRef;` and `pub fn AXUIElementGetPid(element: AXUIElementRef, pid: *mut i32) -> AXError;`.
3. New const `FOCUSED_APP_TIMEOUT_SECS: f32 = 0.35` — shorter than `AX_MESSAGING_TIMEOUT_SECS` (1.0): this read runs on the main thread at arm time and must fast-fail to the saved-app fallback instead of wedging transcription finalize.
4. New `pub fn read_focused_application_pid() -> Option<i32>`: autoreleasepool; system-wide element; `AXUIElementSetMessagingTimeout` (0.35); copy `AXFocusedApplication` → element (error or null → None); set messaging timeout on the returned element; `AXUIElementGetPid` → `Some(pid)` on success; release every created object exactly once on all exit paths (system-wide element, focused-app element, attr CFString), mirroring `read_focused_element` discipline.

**Step 2 — `src-tauri/src/pending_paste.rs`: identity resolver + launcher-key helper**
1. New `#[cfg(target_os = "macos")] pub(crate) fn ax_focused_app_info() -> Option<(i32, String)>`: autoreleasepool; pid via `crate::ax_focus::read_focused_application_pid()`; bundle id by mirroring `focus.rs::activate_app_by_pid` — `NSWorkspace::sharedWorkspace().runningApplications()`, find by `processIdentifier() == pid`, `.bundleIdentifier()` → `String`, else `"<unknown>"`. Never return `None` when the bundle is unresolvable — pid alone still enables chain probing; `"<unknown>"` simply isn't whitelisted.
2. New cross-platform `pub(crate) fn launcher_holds_key_focus() -> bool` — macOS body: `ax_focused_app_info().is_some_and(|(_, bundle)| is_paste_anywhere_bundle(&bundle))`; non-macOS: `false` (same `#[cfg]` shape as `peek_saved_frontmost_app`).

**Step 3 — `maybe_arm` arm-time identity priority (AX first)**
Replace the `(target_pid, target_bundle)` selection block (~line 227): **1)** `ax_focused_app_info()`, **2)** `peek_saved_frontmost_app` (watch its `(bundle_id, pid)` tuple order — map back to `(pid, bundle)`), **3)** `frontmost_app_info()`. Extract the selection into a pure seam `#[cfg(macos)] fn select_arm_target(ax: Option<(i32, String)>, saved: Option<(String, i32)>, ws_live: Option<(i32, String)>) -> Option<(i32, String)>` for testability. Add `debug!` logs for the chosen source (e.g. `"Arm identity from AX focused application: pid={} bundle={}"`, one for saved/live fallback). Downstream untouched: own_pid bail, `probe_editability`, `decide_arm`, Arm path (`take_saved_frontmost_app`, `publish_for_pending`, generation, watch spawn). Update module doc-comment header to describe AX-first identity.

**Step 4 — watch loop + `decide_tick`: fire-time identity and launcher grace**
1. In `watch` (~line 430): replace `frontmost_app_info()` with `ax_focused_app_info().or_else(frontmost_app_info)`. Keep `frontmost_is_self ⇒ KeepPending` — fed by the AX-resolved pid.
2. New `#[cfg(target_os = "macos")] const LAUNCHER_FIRE_GRACE_MS: u64 = 1500;`
3. **Remove** the fire-time launcher override (~line 446, `is_paste_anywhere_bundle → Editability::Editable`); raw chain result feeds `decide_tick`; keep `read_focused_element(target_pid, true)` and `text_already_present` as-is.
4. In the watch loop compute `focused_is_launcher = is_paste_anywhere_bundle(&target_bundle)` and `launcher_grace_elapsed = armed_at.elapsed() >= Duration::from_millis(LAUNCHER_FIRE_GRACE_MS)`.
5. `decide_tick` gets two new params: `decide_tick(busy_coordinator, frontmost_is_self, focused_is_launcher, launcher_grace_elapsed, editability, text_already_present, enabled_now, method_pasteable_now) -> TickDecision`:
   - `!enabled_now || !method_pasteable_now` → `Disarm` (unchanged)
   - `busy_coordinator` → `KeepPending` (unchanged)
   - `frontmost_is_self` → `KeepPending` (unchanged)
   - `Editability::Editable` → `text_already_present ? Disarm : Fire` (unchanged)
   - `Unknown | NotEditable` → `focused_is_launcher && launcher_grace_elapsed` then `(text_already_present ? Disarm : Fire)` else `KeepPending`
6. Extend the pre-decision `debug!` (~line 469) to always include bundle, launcher, grace-elapsed, chain facts; add one `info!` in the Fire branch when it came from the grace path (`"Launcher target with unverifiable field — firing after {}ms grace"`).

**Step 5 — `clipboard.rs::paste()`: launcher-holds-key-focus guard**
Right after the `maybe_arm` early return, evaluate ONCE: `let launcher_is_key = crate::pending_paste::launcher_holds_key_focus();` (single evaluation, reuse — never two AX reads per paste).
- Finder guard: `if !launcher_is_key && crate::focus::is_saved_app_desktop_like(&app_handle) { …existing clipboard-only fallback + toast, unchanged… }` — Finder itself is not whitelisted, so pure-Finder Bug #14 behavior is untouched.
- Restore: `if launcher_is_key { info!("Launcher holds key focus (AX) — skipping focus restore so Cmd+V stays in the launcher panel"); } else { restore_frontmost_app(&app_handle) as today }`.
- Nothing else in `paste()` changes.

**Step 6 (include) — `clipboard.rs::verify_paste_landed_macos`: launcher-aware verification pid**
Replace the `NSWorkspace::frontmostApplication()` pid source with `ax_focused_app_info().map(|(pid, _)| pid)` first, falling back to the existing NSWorkspace read when AX yields nothing. Do NOT touch value-reading/verification logic — only the pid source.

**Step 7 — unit tests (`mod tests` in `pending_paste.rs`, all green)**
- (a) `select_arm_target_prefers_ax_identity`: ax wins; then `is_paste_anywhere_bundle` + `decide_arm(true, &PasteMethod::CtrlV, Editability::Editable) == PasteNow` (whitelist reachable). Also fallbacks: ax=None → saved mapped; ax+saved None → ws; all None → None.
- (b) `launcher_grace_unknown_fires_after_grace`: `decide_tick(false, false, true, true, Unknown, false, true, true) == Fire`; grace=false → `KeepPending`.
- (b2) `launcher_grace_respects_manual_paste`: launcher+grace+NotEditable+`text_already_present=true` → `Disarm`.
- (c) `unknown_non_launcher_keeps_pending_even_after_grace`: launcher=false, grace=true, Unknown and NotEditable → `KeepPending`.
- (a3) `editable_launcher_fires_without_grace`: `(false, false, true, false, Editable, false, true, true)` → Fire.
- (d) update existing `decide_tick_matrix` rows in place: insert `false, false` as the two new params; assertions unchanged.
- (e) extend whitelist test: `assert!(!is_paste_anywhere_bundle("com.apple.finder"))` — Finder-guard independence tripwire.
- Optional: extract `probe_editability`'s first branch into pure `fn arm_editability(target_bundle: &str, probed: Editability) -> Editability` and test directly.

**Step 8 — verification + docs + commits**
1. `cd src-tauri && cargo check && cargo clippy && cargo fmt`; targeted `cargo test pending_paste` all green. Do not chase the pre-existing unrelated `cargo test --doc` failure in noise_suppression.rs.
2. `bun run build` NOT needed (no TS/bindings/UI changes). Do not touch `src/`.
3. Tiny atomic commits, each ending with:
   `Discord: https://discord.com/channels/1486966847810043924/1579414152450150492`
   - commit 1 `FIX: resolve paste target via AX focused app so Alfred popup is reachable` (steps 1–5)
   - commit 2 `FIX: verify launcher pastes against AX-focused app pid so verified pastes restore clipboard` (step 6)
   - commit 3 `DOCS: learning-log + research plan for Alfred paste regression`
   Push after each commit. Use explicit `git add <paths>` — NEVER `git add -A`/`git add .`; the working tree contains unrelated uncommitted caption-seam files owned by another session (src/overlay/RecordingOverlay.tsx, src/overlay/hooks/useLiveCaptions.ts, src/overlay/lib/captionSegments*, .loki/). research/ files listed above ARE mine to add in commit 3.
4. `learning-log.md` entry (problem → root cause → fix, dated) appended, not rewriting existing content.

## Explicitly NOT changed
- Bug #14 Finder path (`is_saved_app_desktop_like` logic, clipboard-only + `paste-error-clipboard-fallback` toast) — only bypassed when AX proves a launcher is key.
- Non-launcher delayed behavior: probe-chain semantics, KeepPending rules, 300 s timeout, `POLL_MS`, `PENDING_PASTE_TIMEOUT_SECS`, generation/cancel machinery, `publish_for_pending` + concealment markers, verify-then-commit for normal apps.
- Settings (no new settings), `delayed_paste_enabled` default, whitelist membership (same 4 ids), UI/`bindings.ts`/i18n untouched.
- NSWorkspace uses outside paste-decision points: `save_frontmost_app`, `is_saved_app_desktop_like`, `restore_frontmost_app`/`activate_app_by_pid`.
- Immediate-path mechanics: `prepare_clipboard_for_paste`, `CLIPBOARD_EPOCH`, enigo main-thread hop, auto-submit, trailing-space logic, non-macOS fallback.

## Risks & traps (must observe)
- Wrong-app paste via restore: never blind-activate a stale saved app over launcher-held key focus (Step 5 guard, single AX evaluation).
- Don't rewire NSWorkspace globally — only the 3 paste-decision points (arm identity, watch identity, verifier pid).
- Never fire on Unknown for non-launchers (test c tripwire). Never whitelist `com.apple.finder` (test e tripwire).
- Main-thread AX read at arm time must carry the 0.35 s timeout; full Create-Rule release discipline in new FFI.
- Grace path must respect `text_already_present` (manual-paste detection / double-paste).
- Missing bundle ≠ missing identity → `"<unknown>"`, keep pid.
- `decide_tick` signature change: update every call site + tests; do not "fix" by re-adding the caller-side whitelist override.

## Runtime live-test (user, after install)
- Alfred popup over editable app → dictate → text inserted; logs: `Arm identity from AX focused application: pid=… bundle=com.runningwithcrayons.Alfred`, `Launcher holds key focus (AX) — skipping focus restore…`, `Paste verification: …`.
- Alfred popup over Finder desktop → same (no Finder toast).
- Finder desktop, no launcher → clipboard-only + toast (Bug #14 intact).
- TextEdit field → immediate paste; non-editable window → delayed fire when refocused within 300 s (unchanged).
- Alfred closed at dictation, opened after → waiter fires at first/grace tick.

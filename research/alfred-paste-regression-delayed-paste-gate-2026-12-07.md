# Alfred popup paste regression — delayed-paste gate + frontmost-app blindness

Date: 2026-12-07
Branch: `sync/upstream-2026-12`
Scope: read-only code recon (no builds, no runs of the app). Live probes limited to
`lsappinfo`, `PlistBuddy`, and reading the installed settings store.

## Bug report

User dictates while Alfred's popup is open; the transcript should be pasted into
Alfred's query field. It no longer is (regression). Manual Cmd+V in Alfred works.
Suspected cause: the "only paste into a detected editable text field" gate rejects
Alfred's field.

**Verdict: the suspicion is right in spirit but the mechanism is different and
worse.** Alfred is a `LSUIElement` (agent/accessibility) app, so
`NSWorkspace.frontmostApplication()` **never returns Alfred**. Every focus test in
the delayed-paste gate is built on that API, so:

* the `PASTE_ANYWHERE_BUNDLE_IDS` whitelist can never match, at arm time or at
  fire time;
* "is an editable field focused" is evaluated against the **app underneath**
  Alfred (whatever was focused before the popup opened), not against Alfred;
* when that underlying element is not an editable role, the transcript is armed
  into a 300 s watcher that can never fire, and the user gets **no toast at all** —
  exactly the reported symptom (nothing pasted, Cmd+V still works).

Verified on this machine: `/Applications/Alfred 5.app` →
`CFBundleIdentifier = com.runningwithcrayons.Alfred`, `LSUIElement = true`,
`lsappinfo` reports `"ApplicationType"="UIElement"`. Live probe: triggering
Alfred's search window left `lsappinfo front` on the app underneath (Obsidian) —
Alfred never became the frontmost application.

---

## 1. Where `PASTE_ANYWHERE_BUNDLE_IDS` lives and what it gates

File: `src-tauri/src/pending_paste.rs`

```rust
#[cfg(target_os = "macos")]
const PASTE_ANYWHERE_BUNDLE_IDS: [&str; 4] = [
    "com.runningwithcrayons.Alfred",
    "com.runningwithcrayons.Alfred-Preferences",
    "com.raycast.macos",
    "com.apple.Spotlight",
];

fn is_paste_anywhere_bundle(bundle_id: &str) -> bool {
    PASTE_ANYWHERE_BUNDLE_IDS.contains(&bundle_id)
}
```

Two consumers, both fed a bundle id obtained differently:

**(a) Arm time — `pending_paste::maybe_arm` → `probe_editability`**

`maybe_arm` resolves the *target* app from the saved frontmost app (recorded by
the overlay show path), falling back to a live frontmost read:

```rust
let (target_pid, target_bundle) =
    if let Some((bundle_id, pid)) = crate::focus::peek_saved_frontmost_app(app_handle) {
        (Some(pid), bundle_id)
    } else if let Some((pid, bundle_id)) = frontmost_app_info() {
        (Some(pid), bundle_id)
    } else {
        (None::<i32>, String::new())
    };
let Some(target_pid) = target_pid else { return false; };
let own_pid = std::process::id() as i32;
if target_pid == own_pid { return false; }
let editability = probe_editability(target_pid, &target_bundle);
```

```rust
fn probe_editability(target_pid: i32, target_bundle: &str) -> Editability {
    if is_paste_anywhere_bundle(target_bundle) {
        return Editability::Editable;      // ← whitelist bypass
    }
    // else: spawn "pending-paste-probe" thread, ax_focus::read_focused_element(pid, false),
    //       recv_timeout(300ms) → on timeout: Editability::Unknown
}
```

Decision at arm time (`decide_arm`), with `enabled = delayed_paste_enabled`:

```rust
match editability {
    Editability::Editable | Editability::Unknown => ArmDecision::PasteNow,
    Editability::NotEditable => ArmDecision::Arm,
}
```

So: whitelisted launcher ⇒ `PasteNow` ⇒ `maybe_arm` returns `false` ⇒ the normal
immediate paste in `clipboard::paste` runs. `Arm` ⇒ publish text to clipboard,
spawn watcher, return `true` ⇒ `clipboard::paste` returns `Ok(())` early.

**(b) Fire time — `pending_paste::watch`, every 250 ms**

```rust
let Some((target_pid, target_bundle)) = frontmost_app_info() else { … };
…
let editability = if is_paste_anywhere_bundle(&target_bundle) {
    Editability::Editable
} else {
    resolve_editability(&role_chain, chain_end)
};
```

with

```rust
fn frontmost_app_info() -> Option<(i32, String)> {
    let workspace = NSWorkspace::sharedWorkspace();
    let app = workspace.frontmostApplication()?;
    let pid = app.processIdentifier();
    let bundle_id = app.bundleIdentifier()…
}
```

**What counts as "an editable field is focused at fire time":**

`ax_focus::read_focused_element(pid, include_value)` walks `AXFocusedUIElement`
from the app element down, up to `MAX_AX_FOCUS_DEPTH = 5` descents, collecting
`AXRole` values (cycle-guarded with `CFEqual`), and stops early on an editable
role:

```rust
const EDITABLE_AX_ROLES: [&str; 4] = ["AXTextArea", "AXTextField", "AXComboBox", "AXSearchField"];
const AX_MESSAGING_TIMEOUT_SECS: f32 = 1.0;
```

`pending_paste::resolve_editability` then maps the chain (note it duplicates the
role list as `EDITABLE_ROLES`):

```rust
const EDITABLE_ROLES: [&str; 4] = ["AXTextArea", "AXTextField", "AXComboBox", "AXSearchField"];

if role_chain.iter().any(|r| EDITABLE_ROLES.contains(r)) { return Editability::Editable; }
if role_chain.is_empty() { return Editability::Unknown; }
if matches!(chain_end, FocusChainEnd::UnreadableRole | FocusChainEnd::DepthCap) {
    return Editability::Unknown;
}
Editability::NotEditable
```

Only `AXRole` is read for the decision; `AXValue` is read additionally (at fire
time only) to detect "the text is already there" (`text_already_present` ⇒
`Disarm`). No `AXEditable`/`AXEnabled`, no `AXRoleDescription`, no
"focused element belongs to another process" handling. An app that exposes no
`AXFocusedUIElement` at the app level (many agent/panel apps) yields an empty
chain ⇒ `Unknown` ⇒ **never fires** at fire time (`Unknown => KeepPending`).

## 2. Alfred's bundle id on this machine, and whitelist variants

Measured, not guessed:

```
$ PlistBuddy -c 'Print :CFBundleIdentifier' "/Applications/Alfred 5.app/Contents/Info.plist"
com.runningwithcrayons.Alfred
$ PlistBuddy -c 'Print :LSUIElement' …
true
$ lsappinfo info -only ApplicationType,bundleID ASN:<alfred>
"ApplicationType"="UIElement"
"CFBundleIdentifier"="com.runningwithcrayons.Alfred"
```

* Running process: `/Applications/Alfred 5.app/Contents/MacOS/Alfred` (pid 786).
* Alfred 5's normal bundle id **is** `com.runningwithcrayons.Alfred` — present in
  the whitelist. Alfred 4 used the same id (only the `.app` folder name changed
  from "Alfred 4.app" to "Alfred 5.app"). Alfred Preferences is
  `com.runningwithcrayons.Alfred-Preferences` — also present.
* `com.alfredapp.Alfred` (an id some blog posts/older forum threads quote) does
  **not** exist on this machine and is **not** in the whitelist. It is not the
  id of any installed Alfred. Harmless gap, not the cause.
* No other launcher bundle ids appear anywhere else in the codebase:
  `grep -rni "alfred|raycast|spotlight"` finds only `pending_paste.rs` and the
  shortcut-conflict table's "Spotlight Search" entry.

So the whitelist *content* is correct. The whitelist is simply never consulted
with `"com.runningwithcrayons.Alfred"`, because the bundle id fed to it comes from
`NSWorkspace.frontmostApplication()`, and Alfred is `UIElement`: with its popup
open, the frontmost app is still whatever was active before.

(Alfred's popup is a non-activating panel: it takes key focus **without**
activating the app. That is exactly why manual Cmd+V works — the keystroke goes
to Alfred's key window while `NSWorkspace` insists the previous app is frontmost.)

## 3. What happens when the editable check fails

File: `src-tauri/src/clipboard.rs`, `paste()` (called as `utils::paste`, since
`utils.rs` does `pub use crate::clipboard::*`). Order of operations:

1. `if crate::pending_paste::maybe_arm(&app_handle, &text) { return Ok(()); }`
2. `crate::focus::is_saved_app_desktop_like()` → Finder ⇒ clipboard-only + toast
   `paste-error-clipboard-fallback` ("paste failed, text is on your clipboard").
3. `crate::focus::restore_frontmost_app(&app_handle)` (activate saved app; 50 ms
   settle; no-op if the app `isActive()`).
4. Append trailing space; `prepare_clipboard_for_paste` (write clipboard, stamp
   `org.nspasteboard.*` concealment markers, sleep `paste_delay_ms`, record
   `changeCount`) for clipboard methods.
5. Send the key combo via enigo (`send_paste_keys_and_verify`) — Cmd+V for
   `PasteMethod::CtrlV`.
6. Detached `paste-verifier` thread: 150 ms settle → `verify_paste_landed_macos`
   reads the frontmost app's `AXFocusedUIElement` `AXValue` and checks it contains
   the text. Verified ⇒ restore clipboard (unless `CopyToClipboard`,
   `changeCount` moved, or `CLIPBOARD_EPOCH` moved). Not verified ⇒ **keep the
   transcript on the clipboard**.
7. Only on a hard `Err` from step 5/6 does `paste()` write to the clipboard and
   `emit("paste-error-clipboard-fallback", …)` → the frontend toast
   (`src/App.tsx`, `toast.warning(t("errors.pasteFailedClipboardTitle"))`).

The three outcomes the brief asks about:

* **(a) simulate Cmd+V after putting text on the clipboard** — the only real paste
  mechanism. Always via enigo in `send_paste_keys_and_verify` (or wtype/xdotool/…
  on Linux).
* **(b) AX-based paste** — **does not exist.** There is no
  `AXUIElementSetAttributeValue` / `kAXInsertText` / `AXSelectedText` write
  anywhere in `src-tauri/src` (grep is empty). AX is read-only: focus role
  detection + paste verification.
* **(c) clipboard-only** — three cases: Finder/desktop fallback (with toast),
  paste failure (with toast), and **the armed-but-never-fired pending paste,
  which emits nothing at all**.

That last one is the Alfred case: `maybe_arm` → `Arm` → `publish_for_pending()`
(clipboard + concealment markers) → `Ok(())`. No toast, no notification, no log
line the user sees; the only trace is `info!("Delayed paste armed for pid=… bundle=…")`.

## 4. Timing / "delayed paste" flow and the arm-vs-fire race

Constants in `pending_paste.rs`: `POLL_MS = 250`,
`PENDING_PASTE_TIMEOUT_SECS = 300`, arm-time AX probe timeout 300 ms.
`clipboard.rs`: `paste_delay_ms` (default 60, live setting 60), 50 ms activation
settle in `restore_frontmost_app`, 150 ms settle before AX verify.

Arm (`maybe_arm`, main thread, right before the immediate paste would run):
probe the **saved** app (recorded when the overlay was shown) → `PasteNow` /
`Arm`.

Fire (`watch` thread): every 250 ms re-evaluate the **live** `frontmostApplication`,
its AX role chain, coordinator state, and the setting. `decide_tick`:

```rust
if busy_coordinator { return TickDecision::KeepPending; }
if frontmost_is_self { return TickDecision::KeepPending; }
match editability {
    Editability::Unknown => TickDecision::KeepPending,
    Editability::Editable => if text_already_present { Disarm } else { Fire },
    Editability::NotEditable => TickDecision::KeepPending,
}
```

`Fire` hops to the main thread (`run_on_main_thread`) — the enigo 0.6.1
TIS/TSM dispatch-assert fix from 19f6668e — and calls
`clipboard::paste_pending_now`, which deliberately does **not** restore the
frontmost app and does **not** auto-submit.

Races that matter here:

* **arm app ≠ fire app is by design but is the bug.** The saved app is captured by
  `focus::save_frontmost_app` inside `overlay::show_overlay_state_main`, which
  runs on *every* overlay state change — `recording`, `transcribing`,
  `processing` (`actions/transcribe.rs` calls `show_recording_overlay` at start
  and `show_transcribing_overlay` at stop). Each call **overwrites** the saved
  app. So the app used for the arm-time decision is "whoever was frontmost at the
  last overlay state change", not reliably "who owned the text field the user was
  typing into". With a launcher (invisible to `frontmostApplication`) on top, this
  is guaranteed to be the wrong app.
* **Self-save race**: if showing the overlay does activate Handy, the
  `transcribing`/`processing` re-save records Handy's own pid; `maybe_arm` then
  bails at `if target_pid == own_pid { return false; }`, runs the immediate path,
  and `restore_frontmost_app` re-activates Handy ("already active") — the Cmd+V
  goes to a click-through, `can_become_key_window: false` panel and is swallowed.
  Text survives on the clipboard (verify fails), so Cmd+V works afterwards.
  Same user-visible symptom, different branch.
* `frontmost_is_self ⇒ KeepPending` means the watcher also refuses to fire while
  Handy's own overlay is still frontmost, so the fire moment always depends on
  the live frontmost read — which never becomes Alfred.

## 5. Recent-regression hunt

```
git log --oneline -30 -- src-tauri/src/{ax_focus,clipboard,pending_paste,focus}.rs
1e9ffb48 2026-11-20 FIX: cfg-gate FocusChainEnd import so non-macOS targets compile
4fb6fe09 2026-11-20 FIX: follow AX focus chain recursively so browser text fields are detected as editable (delayed paste)
19f6668e 2026-11-18 FIX: delayed paste — fire on main thread to stop TSM assert crash; web-area nested role check; paste-anywhere launchers
afc441ab 2026-11-17 FIX: delayed paste — correct generation handoff so armed pastes actually fire
250a2ec0 2026-11-17 FIX: delayed paste — preserve focus restore, keep pending across busy states, safer arm probe
75b1fa49 2026-11-17 FEAT: delayed paste — hold transcription until an editable field is focused
66989ba1 2026-11-17 REFACTOR: extract macos_ax FFI into ax_focus.rs (no behavior change)
```

Everything paste/AX/focus-shaped in the last six weeks is the delayed-paste
feature itself (2026-11-17 → 11-20). Nothing has touched these files since (the
whole Dec work on this branch is tinyasr / live-captions / model plumbing; the
only paste-adjacent December commit is d16a9a19, which just unblocked the *final*
paste from live-caption finalize). Overlay ordering (`save_frontmost_app` inside
`show_overlay_state_main`) is unchanged since c09987c8.

What each commit did that can break Alfred:

* **75b1fa49** — introduced the gate itself: paste is skipped whenever the focused
  element isn't an editable role. This is the regression. Before it, `paste()`
  always restored the app and sent Cmd+V, which is exactly the behaviour that
  worked in Alfred (the non-activating panel keeps key focus, the "restore" is a
  no-op because the underlying app `isActive()`).
* **250a2ec0** — made `maybe_arm` peek (not take) the saved app, kept pending
  across busy states, moved the probe to a helper thread with a **300 ms timeout
  ⇒ `Unknown` ⇒ paste immediately**.
* **afc441ab** — fixed an off-by-one that made armed pastes never fire; the
  generation handoff now works, so an armed watcher really does sit and wait.
* **19f6668e** — added the launcher whitelist. **Design flaw**: "the launcher was
  focused at arm time" is tested with `NSWorkspace.frontmostApplication()`, and
  launchers don't appear there. The whitelist is dead code for Alfred.
* **4fb6fe09 / 1e9ffb48** — recursive `AXFocusedUIElement` walk (broader
  editability, unrelated to Alfred's absence from `frontmostApplication`).

Note on the installed build: `/Applications/Handy.app` is dated 2026-12-07 14:53
(v0.13.3) and its binary contains the delayed-paste strings, so the whitelist-era
code is what's running. Live settings (`~/Library/Application Support/com.pais.handy/settings_store.json`):
`delayed_paste_enabled = True`, `paste_method = "ctrl_v"`, `paste_delay_ms = 60`,
`clipboard_handling = "dont_modify"` (so the verify-then-commit "keep text on
clipboard" path is active — consistent with Cmd+V working afterwards).

## 6. The gating setting

* Struct field: `src-tauri/src/settings/types.rs`, `AppSettings::delayed_paste_enabled`
  — `#[serde(default = "default_delayed_paste_enabled")] pub delayed_paste_enabled: bool`.
* Default: `settings/types.rs::default_delayed_paste_enabled()` → **`true`**
  (also set in `settings/defaults.rs`). Missing field in an old settings file
  deserializes to `true` (test `missing_field_defaults_to_delayed_paste_enabled`).
* Consulted only in `pending_paste.rs`: `maybe_arm` (early return `false` ⇒
  immediate paste) and every `watch` tick (`decide_tick`: `!enabled_now ⇒ Disarm`
  and the thread exits).
* UI: `src/components/settings/DelayedPaste.tsx`, mounted in
  `src/components/settings/advanced/AdvancedSettings.tsx` (Settings → Advanced),
  label `settings.advanced.delayedPaste.label` = "Delayed Paste", description
  "If the focused app is not a text field, keep the transcription on the
  clipboard and paste automatically once you focus an editable field (within
  5 minutes). Turn off to always paste immediately."
* Command: `change_delayed_paste_enabled_setting` (see `src/bindings.ts`,
  `settingsStore.ts`). No other toggle gates paste-anywhere behaviour — the
  launcher whitelist is hardcoded with the comment "This set can become a
  user-facing setting later."

Immediate practical workaround for the user: **turn Delayed Paste off**
(Settings → Advanced) — that restores the pre-11-17 behaviour (always paste
immediately), which is exactly what worked in Alfred.

## 7. Most likely root cause — ranking

**1. (Primary, ~85%) The gate's "which app is focused" primitive
(`NSWorkspace.frontmostApplication`) cannot see Alfred, so both the arm-time and
fire-time checks look at the app *underneath* Alfred.**
* Alfred 5 is `LSUIElement`/`UIElement` (verified live: `lsappinfo front` stays on
  the underlying app while Alfred's search window is up).
* `PASTE_ANYWHERE_BUNDLE_IDS` therefore never matches; the fire-time
  `is_paste_anywhere_bundle(&target_bundle)` is unreachable for Alfred.
* When the underlying app's focused element isn't one of the four editable AX
  roles, `decide_arm` returns `Arm`: transcript goes to the clipboard, a 250 ms
  watcher arms, never fires (300 s timeout), **and no toast/notification is
  emitted**. Matches the report exactly, including "manual Cmd+V works".
* Intermittency explained: if the app underneath Alfred *did* have an editable
  field focused (or the 300 ms probe timed out ⇒ `Unknown` ⇒ `PasteNow`), the
  immediate path runs and it appears to work.

**2. (Secondary, ~10%) `save_frontmost_app` being re-run on every overlay state
change can record Handy itself (or an unrelated app) as the target**, giving
`target_pid == own_pid ⇒ return false` and an immediate Cmd+V with
`restore_frontmost_app` activating Handy's non-key, click-through panel. Same
symptom (nothing pasted, text on clipboard), no toast.

**3. (Tertiary, ~5%) If the underlying app is editable, `PasteNow` runs
`restore_frontmost_app` first; for a launcher scenario that can activate/shuffle
windows and paste into the wrong app** rather than into Alfred. Not what the user
describes, but it is the adjacent failure mode of the same assumption.

### Fix directions (not implemented — read-only task)

* Replace the frontmost-app signal with the **AX focused application**
  (`AXUIElementCreateSystemWide` + `kAXFocusedApplicationAttribute`), which
  reports the app owning the key window — including non-activating panels like
  Alfred/Spotlight/Raycast. Use that for both the arm-time whitelist test and the
  fire-time check.
* Or resolve the **key window's owning app** from the AX focused element chain
  before consulting the whitelist.
* Add a "launcher is key" escape hatch that fires the pending paste immediately
  even when the AX chain is empty/`Unknown`, instead of `KeepPending`.
* Emit a UI signal when a paste is armed (currently silent), so
  "nothing happened" is diagnosable by the user.
* Verify the fix with Alfred open over (a) an editable field, (b) a Finder
  desktop, (c) a terminal — the three cases that currently diverge.

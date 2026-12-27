<!-- Status: Active — root-cause investigation, 2026-12-12. Read-only investigation; no code changed. -->

# Live captions at MAX height: newest words cut off, no auto-scroll

Investigation of the bug report: _"once the live-captions view reaches MAX height and stops
growing, the newest words at the bottom are cut off — the view does not auto-scroll.
Reproduced in BOTH the router-transcription preview and the normal (immediate transcribe)
live captions view."_ Branch `sync/upstream-2026-12` (HEAD `a57ae95e` at time of writing).

## TL;DR — root cause

There is **no scrolling mechanism anywhere in the fork's overlay** — by design. The intended
"keep the tail visible" mechanism at the screen clamp is the **height-derived word cap**
(`computeCaptionWordCap` → `sliceCaptionTail`): old words are _sliced off the DOM tail_ so the
rendered box always fits the grown panel. That mechanism breaks at the clamp because the cap
is a **pure estimate of the window height that never re-derives from measured reality**:

1. `computeCaptionWordCap(viewportHeightPx, s, reserve)` = `floor((innerHeight − reserve·s) / (18·s·1.4)) × 12`
   — it assumes **12 words per rendered line** and **does not reserve the box's vertical
   padding + border (16·s + 2px)**.
2. The real box renders at its 600·s min-width (`left: 50%` shrink-to-fit clamps available
   space to 400·s; `min-width: 600·s` wins), so real density is ≈ 11–13 words/line depending
   on the text — the ×12 assumption is right at the edge and frequently optimistic.
3. Once the NSPanel hits the Rust screen clamp (`overlay_window_height_for_state`:
   `monitor_height − OVERLAY_TOP_OFFSET`), `window.innerHeight` freezes → the cap freezes at a
   constant. Grow requests keep firing (the measured box is taller than the visible area) but
   recompute the _same_ constant — the loop has no term that observes "rendered lines exceed
   visible lines". The tail permanently renders N lines taller than the visible region.
4. `.live-captions-box` is `height: auto; overflow: hidden` (the `overflow: hidden` was added
   in `8edfa4fc` to clip the sheen; it never clips a child of an auto-height box — the
   **window** does the clipping). In the **top-anchored** layout the box hangs at `top: 80·s`
   and grows downward, so the window edge clips the **bottom = the newest words**. That is the
   reported bug. (In the macOS-default **bottom-anchored** layout the same overflow clips the
   _top_ = oldest words; newest stay visible — a milder variant of the same gap.)

The router's confirming preview is a **second, separate instance of the same class of bug**:
the full final transcript is emitted unbounded (`actions/router.rs` → `"transcription-preview"`
event) into `.transcription-preview`, which has `max-height: 80vh; overflow-y: auto` — but **no
code ever drives its scrollTop**, so a long transcript shows its top and the newest words sit
below the scroll fold while the 2s auto-send countdown runs.

**Regression verdict:** not caused by any upstream-sync commit. The 2026-12 sync's only
overlay-frontend change is `9126eb73` (aria role/label on the cancel button). The flawed cap
mechanism is a fork feature built during the same cycle window (Dec 7–10) on this branch:
`c8c29b7e` (content-height override) → `a0ee70de` (viewport-derived word cap) → `58130d2e`
(panel grow) → `5201c905` (80·s reserve) → `f21ab31a` (box-height trigger baseline). Those
fixes addressed **mid-growth staleness**; the **at-clamp equilibrium was never correct**.
Before Dec 7 there was no "max height" state at all (fixed 280·s canvas; batch-fallback
captions were a rolling ~15 s re-decode window, so the box rarely overflowed) — which is why
it "had been working some time before".

---

## 1. Mechanism map — every limiter of caption height

### 1.1 Rust window sizing (`src-tauri/src/overlay.rs`)

| Symbol                                                                                        | Role                                                                                                                                                                                                                                                                                                                                                                                             |
| --------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| `OVERLAY_LIVE_CAPTIONS_HEIGHT = 280`                                                          | Base live-captions window height (× `overlay_scale`).                                                                                                                                                                                                                                                                                                                                            |
| `OVERLAY_TOP_OFFSET = 46` (macOS)                                                             | Menu-bar clearance; also the screen-clamp margin.                                                                                                                                                                                                                                                                                                                                                |
| `OVERLAY_MAX_SCREEN_RATIO = 0.85`                                                             | Used only by `calculate_overlay_window_height` → window creation size and the **router preview** height. NOT the live-captions clamp.                                                                                                                                                                                                                                                            |
| `overlay_window_height_for_state(state, mode, s, monitor_h, caption_content_height)`          | Single height decision. Live captions: `base = 280·s`; `requested = caption_content_height`; **clamp `cap = max(monitor_height − OVERLAY_TOP_OFFSET, base)`**; result `base.max(requested.min(cap))`. Router confirming/processing: `calculate_overlay_window_height(monitor_h) * s` (fixed full-height canvas; override ignored — pinned by test `caption_height_override_ignored_for_router`). |
| `CAPTION_CONTENT_HEIGHT` / `CAPTION_HEIGHT_SESSION` atomics + `read_caption_content_height()` | Session-tagged measured box height written by the `set_overlay_caption_content_height` command; `0`/stale session ⇒ no override.                                                                                                                                                                                                                                                                 |
| `set_overlay_caption_content_height(app, height)`                                             | Command called by the frontend grow hook. Fuses `set_position` + `set_size` via `overlay_window_y`.                                                                                                                                                                                                                                                                                              |
| `overlay_window_y(...)` / `live_captions_window_y(...)`                                       | Top: y fixed at `monitor_y + 46` (growth extends downward). macOS Bottom/None live-captions: bottom edge pinned at `W_b = y0 + 280·s`, `y = W_b − actual_height` (growth extends upward). Router preview: legacy top-anchored `y0`.                                                                                                                                                              |
| `is_router_preview_state(state, mode)`                                                        | The one predicate deciding "router preview canvas" for both height and y.                                                                                                                                                                                                                                                                                                                        |

### 1.2 Frontend grow loop (`src/overlay/hooks/useCaptionPanelGrow.ts`)

- `LINE_STEP_UNIT = 18 × 1.4 = 25.2` (one caption line in CSS px · s), `DEBOUNCE_MS = 150`,
  `ATTACH_POLL_MS = 200`.
- A `ResizeObserver` on the caption box fires `shouldGrowCaptionPanel(measured, lastBoxMeasured, lineStep)`
  (growth-only, ≥ 1 line since the last request — `captionSegments.ts`) then debounces into
  `requestHeight`:
  - `computeCaptionGrowRequest(measured, s, boxReservePx)` = `measured + 32·s + reserve·s` →
    `commands.setOverlayCaptionContentHeight(requested)`.
  - `onCapChange(computeCaptionWordCap(window.innerHeight, s, boxReservePx))` — **the only
    place the word cap is ever updated**. `window.innerHeight` is read _before_ this request's
    resize applies, so the cap always lags one step behind the panel (safe direction while
    growing; frozen once clamped).
- Gate (`RecordingOverlay.tsx`): `active = isVisible && state === "Recording" && liveCaptionsEnabled && !routerResultActive`;
  `boxReservePx = bottomCaptions ? CAPTION_BOX_BOTTOM_OFFSET_PX (292) : CAPTION_BOX_TOP_OFFSET_PX (80)`.

### 1.3 Word cap + slice (`src/overlay/lib/captionSegments.ts`)

- `EMERGENCY_MAX_DISPLAY_WORDS = 500` — renderer/memory bound only.
- `computeCaptionWordCap(viewportHeightPx, overlayScale, reservedPx = 80)`:
  `min(500, max(12, floor((viewport − reserved·s) / (18·s·1.4)) × 12))`. **Assumes 12 words/line;
  reserves no box padding/border.** Its own doc: "exact fitting is the Rust-side screen
  clamp's job" — true while growing, false once the clamp binds.
- `sliceCaptionTail(segments, max)` — keeps the last `max` segments; applied in
  `useLiveCaptions.ts` on every `stream-text-event` with `captionWordLimitRef.current ?? 500`.

### 1.4 CSS (`src/overlay/RecordingOverlay.css`)

- `.live-captions-box` — `position: fixed; top: 80·s; left: 50%; min-width: 600·s;
max-width: 1500·s; width/height: auto; font-size: 18·s; line-height 1.4; padding 8·s/12·s;
**overflow: hidden**; pointer-events: none`. **No `max-height`, ever** (verified across all
  history: no commit ever set `max-height` on this selector). `overflow: hidden` +
  `height: auto` ⇒ the box itself never scrolls or clips; the **NSPanel viewport** clips it.
- `.live-captions-box.overlay-position-bottom` — `bottom: 292·s` (flips growth upward).
- `.transcription-preview` (router confirming/edit/result canvas) — `top: 75·s;
**max-height: 80vh; overflow-y: auto**; font 20·s; line-height 1.5; pointer-events: auto`.
- `.transcription-edit` (textarea) — `max-height: 50vh`; the edit path scrolls the caret into
  view via `setSelectionRange(len, len)` (`useRouterPreview.ts` focus effect) — the ONLY
  scroll-into-view behavior in the overlay, and it exists only in edit mode.

### 1.5 The two views the user tested

| View                             | Component path                                                                                                                                  | Height limiter chain                                                                                                                                                                                      |
| -------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Normal live captions (Recording) | `RecordingOverlay.tsx` → `LiveCaptionsBox` (`ref={captionBoxRef}`), fed by `useLiveCaptions` + `useCaptionPanelGrow`                            | Panel grows per caption line → Rust clamp `monitor_h − 46` → word cap frozen at `f(clamped innerHeight)` → tail sliced by estimate → **overflow clips box bottom (top-anchored) / top (bottom-anchored)** |
| Router recording captions        | Same `LiveCaptionsBox` with `routing-mode` class — **identical mechanism** (gate passes: Recording + liveCaptionsEnabled + !routerResultActive) | Same as above                                                                                                                                                                                             |
| Router confirming preview        | `useRouterPreview` (`transcription-preview` event → `setTranscriptionPreview`) → `RouterResultDisplay` → `.transcription-preview`               | Window fixed full-height (router arm); element capped `max-height: 80vh` + `overflow-y: auto`; **scrollTop never driven → newest words below the fold**                                                   |

---

## 2. Root cause chain, with numbers (top-anchored, scale 1, 1080 pt monitor)

1. Panel grows line-by-line until Rust clamps: `H_max = 1080 − 46 = 1034`; `innerHeight = 1034`.
2. Visible box region = `1034 − 80·s = 954 px` (box hangs at `top: 80·s`).
3. Cap freezes at `floor(954 / 25.2) × 12 = 37 × 12 = 444 words`.
4. Real rendering at the box's actual width (600 px): at ~11.5 words/line the sliced tail
   renders `ceil(444/11.5) = 39 lines` → box = `39×25.2 + 16 (padding) + 2 (border) ≈ 1002 px`
   → **overflow ≈ 48 px ≈ 2 hidden lines below the window edge**. Even a _perfect_ 12 wpl can
   overflow when the `floor()` residue is smaller than the 18 px padding (e.g. 1440 pt monitor:
   residue 3.5 px → last line partially clipped).
5. Equilibrium is never corrected: after the slice the box is still ≥ 1 line taller than
   `lastBoxMeasured`, so `shouldGrowCaptionPanel` keeps firing requests, but the Rust clamp
   absorbs them and `computeCaptionWordCap(window.innerHeight=1034, …)` recomputes the **same
   444** forever. No term in the loop measures "rendered lines vs visible lines".
6. The newest 1–4 lines sit below the window bottom edge. `overflow: hidden` + auto height ⇒
   no scrollbar; the window clips. **Currently-spoken words invisible until the next line
   re-wrap happens to pull the box back — it never does at equilibrium.**

Bottom-anchored (macOS default): identical frozen-cap overflow, but the box grows upward from
`bottom: 292·s`, so the _top_ (oldest words) is clipped and the newest stay visible — the same
defect, less harmful direction. The user's report (bottom clipped) indicates a **Top** overlay
position; the router preview is top-anchored in _every_ position (`shouldFlipPillForBottom`
returns false for confirming/processing; `.transcription-preview` is `top: 75·s`).

---

## 3. Regression hunt — what actually changed

- `git log main..HEAD -- src/overlay/` → all caption-mechanism commits are fork commits,
  Dec 5–11: `ccc75bc4` (committed-prefix seam + 60-word tail cap), `c8c29b7e`, `a0ee70de`,
  `58130d2e`, `74f7a726`/`8a754d1d`/`85a7f2bd` (bottom anchor), `b2341320`/`8edfa4fc`
  (glide/sheen + `overflow: hidden`), `5201c905` (80·s reserve), `f21ab31a` (box-height
  trigger baseline).
- `UPSTREAM_SYNC.md` cycle 2026-12 (`9e57a0d7..81acb85c`, 87 commits, 38 applied): the only
  applied commit touching the overlay frontend is upstream `48b327ab` → fork `9126eb73`
  (cancel button `role="button"` + localized aria-label). **Nothing in the sync changed
  caption height, overflow, scroll, or window sizing.** (`d2-research` confirms other overlay
  items were verified→SKIP.)
- At `main` (pre-cycle, v0.13.3): window fixed at `280·s` for all non-router states
  (`position_overlay_on_monitor` matched `OVERLAY_LIVE_CAPTIONS_HEIGHT`), no grow, no cap,
  `.live-captions-box` had no `overflow: hidden`. Long dictations already clipped at the
  window bottom there — but the Parakeet batch-fallback captions were a rolling ~15 s
  re-decode window (learning log 2026-12-07 entry), so the box rarely exceeded the canvas and
  "max height" as a state did not exist.
- An auto-scroll implementation **existed upstream but never in this fork**: upstream commit
  `d6c20be2` "scrolling preview thing" (branch `upstream/transcribe.cpp`, 2026-06-27) and
  today's `upstream/main` overlay both implement pinned-to-bottom streaming text —
  `.stext-cap { max-height; overflow-y: auto }` + `pinnedRef` +
  `useLayoutEffect(() => { if (pinnedRef.current) el.scrollTop = el.scrollHeight }, [streamText])`
  - a scroll listener that unpins when the user scrolls up (upstream/main
    `src/overlay/RecordingOverlay.tsx` ~lines 92–272; CSS ".ov-stage.top .stext-cap … on
    overflow the cap still pins to the bottom (newest visible) and older lines fade off the
    top"). The fork's overlay diverged before that redesign; `git log --all -S scrollTop --
src/overlay/` finds it **only on the unmerged upstream branch**. Nothing was removed — it
    was never ported.
- Learning-log entries 2026-12-07/08/10 (`74f7a726`, `5201c905`, `f21ab31a`) fixed
  _growth-phase_ clipping (window not covering the box while growing). The learning log has
  **no entry about the at-clamp equilibrium** — this investigation's finding is new.

## 4. What is intended today

Grow-while-under-limit: panel follows the box (ResizeObserver → `set_overlay_caption_content_height`,
Rust clamps to screen). At-limit: the word cap slices old words so the tail fits — "older
words scroll out of the box like Telegram/Apple live captions once this emergency bound (or
the viewport-derived cap) binds" (`captionSegments.ts` doc). There is deliberately **no CSS
scroll** on `.live-captions-box` (it is even `pointer-events: none` on a click-through
NSPanel). The break is that the cap's fit model (12 wpl, no padding reserve, frozen
`innerHeight`) does not match the real render at the clamp, and nothing observes the mismatch.

## 5. Fix directions

**A. Make the box scroll-capable and bottom-pinned (recommended; upstream's proven design).**
Give `LiveCaptionsBox` a measured `max-height` = `window.innerHeight − reserve·s` (both values
already known in `useCaptionPanelGrow`/`RecordingOverlay`) and an inner content wrapper that
bottom-anchors (`margin-top: auto` in a flex column, or `justify-content: flex-end`), OR
`overflow-y: hidden` + a `useLayoutEffect` that sets `el.scrollTop = el.scrollHeight` on
segment changes (pinned/unpinned ref like upstream `d6c20be2` if scroll-back is ever wanted —
with `overflow-y: auto` + `setOverlayMousePassthrough` flips on mouse enter/leave, the exact
pattern `RouterResultDisplay` already uses). Newest words always visible regardless of text
density; the wpl estimate disappears; `sliceCaptionTail` can relax to the 500-word emergency
bound. Tradeoffs: scrollable region inside a click-through panel needs passthrough flips if
user scroll-back is allowed (pure visual bottom-pin with `overflow-y: hidden` needs none);
bottom-anchored layout must keep growth upward (flip the anchor).

**B. Close the loop in the cap math (smaller diff, keeps slicing).**
Reserve the box chrome in `computeCaptionWordCap` (`visible − 18·s` before the line division)
and replace `× 12` with a conservative measured density — e.g. derive words/line from the
box's measured width and re-slice by _measured_ box height: after each render, if
`measured > window.innerHeight − reserve·s`, drop the oldest segments one line's worth until
it fits (a `fitTailToHeight` pure helper + one observer-driven correction). Tradeoffs: still
an iterative fitter; needs the "panel is at clamp" signal (frontend can infer it: requested
height stopped changing `innerHeight`), and the Rust command could return the applied height
instead of `()` to remove the one-step lag.

**C. Rust-side truth.** `set_overlay_caption_content_height` already computes the clamped
`actual_height`; returning it (or emitting an `overlay-panel-height` event) lets the frontend
cap from the true applied height. Fixes the lag, not the wpl estimate — combine with B.

**D. Router preview auto-scroll (independent, tiny).** In `RouterResultDisplay`, add a ref to
the `.transcription-preview` div and a `useLayoutEffect` keyed on
`[transcriptionPreview, isEditing, routerResult]` that sets `el.scrollTop = el.scrollHeight`
for the countdown view (non-editing). Mirrors `useRouterPreview`'s existing textarea
`setSelectionRange` caret-scroll. Optionally fade the top edge (upstream's mask-image) to
signal hidden history.

## 6. Verification plan (real commands in this repo)

- Unit tests (fork convention, pure helpers in `src/overlay/lib/captionSegments.test.ts`,
  run with bun's test runner): pin a padding-reserving `computeCaptionWordCap` signature or a
  new `fitTailToHeight(visiblePx, padPx, lineStepPx, segments)`; pin equilibrium behavior —
  cap constant at clamp, slice keeps keys (`sliceCaptionTail` already covered).
  Command: `bun test src/overlay/lib/` (as recorded in BLUEPRINT.md).
- Build/type-check: `bun run build` (runs `check:i18n-coverage` + `tsc` + `vite build`).
- Lint delta: `bun run lint` — 49 i18next literal-string errors are pre-existing; delta must
  stay 0.
- If `overlay.rs` changes: `cd src-tauri && cargo check && cargo test --lib` (tests 14–19
  cover `overlay_window_height_for_state` / session tagging).
- Manual: Top position, long dictation past max height → newest words visible; repeat in
  Bottom position; router dictation with transcript > 80vh → preview end visible during the
  countdown; confirm pill does not move and click-through is unaffected.

## 7. Files inspected (key symbols)

- `src/overlay/RecordingOverlay.tsx` — `captionBoxRef`, `captionWordLimitRef`,
  `handleCaptionCapChange`, `useCaptionPanelGrow` gate, `LiveCaptionsBox` /
  `RouterResultDisplay` render branches, `deriveOverlayView`, `bottomCaptions`/`flipPill`.
- `src/overlay/hooks/useCaptionPanelGrow.ts` — `LINE_STEP_UNIT`, `DEBOUNCE_MS`, `requestHeight`,
  `attach`, `shouldGrowCaptionPanel` call site, `onCapChange` (only cap update site).
- `src/overlay/hooks/useLiveCaptions.ts` — `stream-text-event` listener, skip-guard,
  `effectiveCap = captionWordLimitRef?.current ?? EMERGENCY_MAX_DISPLAY_WORDS`,
  `sliceCaptionTail`, `streamingText` tail re-join.
- `src/overlay/lib/captionSegments.ts` — `EMERGENCY_MAX_DISPLAY_WORDS`,
  `computeCaptionWordCap`, `computeCaptionGrowRequest`, `HEIGHT_SLACK_UNIT`,
  `shouldGrowCaptionPanel`, `sliceCaptionTail`.
- `src/overlay/lib/overlayView.ts` — `CAPTION_BOX_TOP_OFFSET_PX = 80`,
  `CAPTION_BOX_BOTTOM_OFFSET_PX = 292`, `isBottomCaptionPosition`,
  `shouldFlipPillForBottom`, `deriveOverlayView`.
- `src/overlay/components/LiveCaptionsBox.tsx` — presentational; forwards ref; renders
  `renderCaptionSegments`; no scroll logic.
- `src/overlay/components/RouterResultDisplay.tsx` — `.transcription-preview` root (no ref on
  the scrollable div), `.transcription-text-preview`, `.transcription-edit` textarea (only
  scroll-into-view via selection), `ROUTING_COUNTDOWN_MS = 2000`.
- `src/overlay/hooks/useRouterPreview.ts` — `transcription-preview` listener,
  `sendRoutingConfirmation` countdown auto-send, textarea focus/selection effect.
- `src/overlay/hooks/useOverlayState.ts` — `overlayPosition` default `"bottom"` (matches Rust
  `default_overlay_position` = `Bottom` on non-Linux), `overlayScale` fetch, shared
  `streamingText`/`captionSegments` state.
- `src/overlay/RecordingOverlay.css` — `.live-captions-box` (112), `.overlay-position-bottom`
  flips (171/180), `.transcription-preview` (557, max-height 80vh + overflow-y auto),
  `.transcription-edit` (614, max-height 50vh), `.countdown-progress` (681).
- `src/overlay/index.html` — `html/body/#root { overflow: hidden }` (window clips, no page
  scrollbar).
- `src-tauri/src/overlay.rs` — `CAPTION_CONTENT_HEIGHT`/`CAPTION_HEIGHT_SESSION`,
  `set_overlay_caption_content_height`, `overlay_window_height_for_state`,
  `is_router_preview_state`, `overlay_window_y`, `live_captions_window_y`,
  `read_caption_content_height`, `position_overlay_on_monitor`, `show_overlay_state_main`,
  constants block (612–633), tests 14–19 (2314–2442).
- `src-tauri/src/actions/router.rs` — `transcription-preview` emit with full
  `transcription_text` (~line 911), `update_overlay_position("confirming", Router)`.
- `src-tauri/src/settings/types.rs` — `default_overlay_position()` = `Bottom` (non-Linux).
- History/registry: `git log main..HEAD`, `UPSTREAM_SYNC.md` (cycle 2026-12 table),
  `learning-log.md` entries 2026-12-07/08/10/11, upstream `d6c20be2` +
  `upstream/main` `src/overlay/RecordingOverlay.tsx` pinned-scroll implementation,
  `live_captions_analysis.md` (stale; describes the removed `partial-transcription` flow).
- Handy-Mac checkout: empty shell (`Map-Of-Project.md` only) — not usable for diffing; the
  in-repo `main` branch served as the pre-sync baseline instead.

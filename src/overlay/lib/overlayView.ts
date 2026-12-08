import type { RouterResultEvent } from "../hooks/useOverlayState";

/** AppState.state values as emitted by the Rust backend. */
type BackendStateKind =
  | "Idle"
  | "Recording"
  | "Processing"
  | "UsbCycling"
  | "Confirming";

/** Bottom-anchored (flipped) overlay layout constants and arbitration.
 *
 * In OverlayPosition::Bottom|None the Rust side pins the overlay window's
 * BOTTOM edge at the constant `W_b = y0 + 280·s` (`overlay_window_y` in
 * src-tauri/src/overlay.rs, y0 = the legacy top-anchored y). The flipped
 * CSS (`.overlay-position-bottom` in RecordingOverlay.css) renders the pill
 * container at `bottom: 216px·s` — container rows [216·s, 276·s] from the
 * window bottom land at screen rows [y0 + 4·s, y0 + 64·s] for ANY window
 * height, exactly the rows the top-anchored layout renders at base
 * geometry, so the flip never moves the pill — and the caption box at
 * `bottom: 292px·s` (box bottom at screen row y0 − 12·s, the same 16·s gap
 * between pill and box the Top layout keeps), so panel growth extends
 * upward. Because the box hangs 292·s above the window's bottom edge, that
 * offset is also the reserve the caption grow hook must add to its height
 * request for the grown window to cover the box (useCaptionPanelGrow). */
export const CAPTION_BOX_BOTTOM_OFFSET_PX = 292;

/** Top-anchored caption box reserve in unscaled CSS px.
 *
 * In the top-anchored (default) overlay layout the live caption box hangs
 * `80·s` below the window's top edge — mirroring the CSS declaration
 * `.live-captions-box { top: calc(80px * var(--overlay-scale)); }`. The grow
 * hook adds this (scaled) to its height request, and `computeCaptionWordCap`
 * uses it as the viewport reservation. */
export const CAPTION_BOX_TOP_OFFSET_PX = 80;
/** True when the overlay window anchors to the screen's bottom edge and the
 * live-captions canvas must render flipped (pill at the window bottom,
 * captions above it). OverlayPosition "none" behaves like "bottom". */
export function isBottomCaptionPosition(position: string): boolean {
  return position === "bottom" || position === "none";
}

/** Whether the recording pill should render at the window's bottom (flipped)
 * instead of the window's top.
 *
 * True for Bottom|None EXCEPT the router's tall preview states
 * ("confirming"/"processing"): that canvas keeps the legacy top-anchored
 * window (`overlay_window_y`'s router arm), so its pill must stay at the
 * window top. `state` is the lowercase legacy OverlayState string
 * (the same strings getOverlayClassNames branches on). */
export function shouldFlipPillForBottom(
  position: string,
  state: string,
  isRouter: boolean,
): boolean {
  if (!isBottomCaptionPosition(position)) return false;
  if (isRouter && (state === "confirming" || state === "processing")) {
    return false;
  }
  return true;
}

export interface OverlayViewInputs {
  /** Backend AppState kind from useAppState. */
  backendStateKind: BackendStateKind;
  /** backendState.isVisible */
  backendIsVisible: boolean;
  /** backendState.isRouter */
  backendIsRouter: boolean;
  /** The router result payload, if one has arrived. */
  routerResult: RouterResultEvent | null;
}

export interface OverlayView {
  /** Whether the backend is actively recording. */
  isRecording: boolean;
  /** Whether a router result should be displayed (false while recording). */
  routerResultActive: boolean;
  /** Whether the overlay window should be visible. */
  isVisible: boolean;
  /** Whether router styling / icons should be used. */
  isRouter: boolean;
  /** Whether the recording pill (visualizer + cancel) should render. */
  showPill: boolean;
}

/**
 * Pure view-state arbitration for the recording overlay.
 *
 * Rule: an active recording's pill/visualizer/cancel button always wins over a
 * stale router result. When no recording is active, behavior is identical to
 * the pre-fix derivation (`routerResult !== null` drives visibility/router mode).
 */
export function deriveOverlayView(i: OverlayViewInputs): OverlayView {
  const isRecording = i.backendStateKind === "Recording";
  const routerResultActive = i.routerResult !== null && !isRecording;
  const isVisible = i.backendIsVisible || routerResultActive;
  const isRouter = i.backendIsRouter || routerResultActive;
  const showPill = isVisible && !routerResultActive;

  return { isRecording, routerResultActive, isVisible, isRouter, showPill };
}

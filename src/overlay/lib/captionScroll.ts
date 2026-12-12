/**
 * Caption scroll geometry for the live-captions overlay.
 *
 * Pure helpers behind the bottom-pinned scrollport in LiveCaptionsBox and
 * the manual-scroll-aware pin in RouterResultDisplay's confirming preview:
 *
 * - the max height the caption scroll layer may take at the screen clamp
 *   (window height minus the box's window reserve, the edge margin, and the
 *   border — the same math as .live-captions-scroll in RecordingOverlay.css,
 *   which carries the CSS-side fallbacks);
 * - the >1px overflow threshold (sub-pixel layout jitter must not flip the
 *   overflowing top-edge fade on);
 * - the "scrolled near bottom" pin test (threshold ≈ one caption line) that
 *   lets a user scroll up through the router preview without the next
 *   re-render yanking them back down.
 *
 * Scope: Pure geometry — no React, no DOM access.
 * Dependencies: ./overlayView (caption box reserve constants).
 */
import {
  CAPTION_BOX_BOTTOM_OFFSET_PX,
  CAPTION_BOX_TOP_OFFSET_PX,
} from "./overlayView";

/** Window-edge margin (unscaled CSS px) kept between the caption box and
 * the overlay window edge when the screen clamp binds. Mirrors the box's
 * historic 8px top padding (.live-captions-scroll max-height in
 * RecordingOverlay.css carries the matching CSS fallback). */
export const CAPTION_BOX_EDGE_MARGIN_PX = 8;

/** Total vertical border (CSS px) of the caption card: 1px top + 1px
 * bottom on the border-box outer layer, which the scrollport lives inside. */
export const CAPTION_BOX_BORDER_PX = 2;

/** Distance (CSS px) from the scrollport's bottom within which it counts as
 * pinned for the interactive router preview: scrolling further up than one
 * caption line means the user is reading older text — stop re-pinning. */
export const SCROLL_PIN_THRESHOLD_PX = 16;

/** Window reserve (unscaled CSS px) the caption box cannot use: the box's
 * top offset in the top-anchored layout, or the pill region + gap below the
 * box in the bottom-anchored layout (see overlayView.ts /
 * .overlay-position-bottom). */
export function resolveCaptionBoxReservePx(flipForBottom: boolean): number {
  return flipForBottom
    ? CAPTION_BOX_BOTTOM_OFFSET_PX
    : CAPTION_BOX_TOP_OFFSET_PX;
}

/**
 * Max CSS px height for the caption scrollport at the screen clamp:
 * `viewportHeightPx` (the overlay window height in logical px) minus the
 * reserve, the edge margin (both scaled), and the unscaled border — floor 0
 * because the bottom reserve can exceed the whole initial window.
 */
export function computeCaptionScrollMaxHeightPx(
  viewportHeightPx: number,
  overlayScale: number,
  reservePx: number,
): number {
  return Math.max(
    0,
    viewportHeightPx -
      reservePx * overlayScale -
      CAPTION_BOX_EDGE_MARGIN_PX * overlayScale -
      CAPTION_BOX_BORDER_PX,
  );
}

/** Whether content overflows the scrollport, with a 1px allowance so
 * sub-pixel layout jitter (fractional line heights, scaled borders) never
 * flips the overflowing fade on for text that actually fits. */
export function isScrollOverflowing(
  scrollHeight: number,
  clientHeight: number,
): boolean {
  return scrollHeight > clientHeight + 1;
}

/** Whether the scrollport sits at (within `thresholdPx` of) its bottom.
 * A non-overflowing port is always pinned — the distance goes negative. */
export function isScrolledNearBottom(
  scrollHeight: number,
  scrollTop: number,
  clientHeight: number,
  thresholdPx: number = SCROLL_PIN_THRESHOLD_PX,
): boolean {
  return scrollHeight - scrollTop - clientHeight <= thresholdPx;
}

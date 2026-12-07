/**
 * useCaptionPanelGrow — grows the overlay panel to fit the live caption box.
 *
 * While live captions render, a ResizeObserver watches the caption box and
 * reports its measured content height to the backend
 * (commands.setOverlayCaptionContentHeight). The Rust side stores it
 * session-tagged and grows the NSPanel to fit, clamped to the screen, so
 * older spoken words stay visible instead of scrolling out of a fixed
 * 280px canvas.
 *
 * Measurement contract: getBoundingClientRect().height is in CSS px which
 * ARE logical points on the Rust side — never multiply by overlayScale
 * here (the box's CSS already scales via --overlay-scale).
 *
 * Throttle contract: growth-only (a request fires only when the measured
 * height exceeds the last requested one by at least one caption line step,
 * 18·s·1.4 px — matching .live-captions-box font-size × line-height), with
 * a 150ms trailing debounce so rapid word bursts coalesce into one resize.
 * On deactivate/unmount one final invoke with 0 clears the override.
 *
 * Timing note: `active` flips true at recording start, but the ref'd box
 * mounts only when the first words arrive. A 200ms attach poll bridges
 * that gap; once attached it stops. The box never unmounts mid-recording
 * (streamingText is append-only within a session), so one attach per
 * active period suffices.
 *
 * Scope: Overlay panel resize during live captions.
 * Dependencies: React hooks, tauri commands binding, computeCaptionWordCap.
 * Side effects: ResizeObserver, debounced Tauri command invokes.
 */
import { commands } from "@/bindings";
import { useEffect, useRef } from "react";
import { computeCaptionWordCap } from "../lib/captionSegments";

interface UseCaptionPanelGrowOptions {
  /** The live caption box root div (LiveCaptionsBox forwards its ref). */
  boxRef: React.RefObject<HTMLDivElement | null>;
  /** True only while the box is actually rendered and captions are live. */
  active: boolean;
  /** Overlay scale setting (scales the line step and padding slack). */
  overlayScale: number;
  /** Window-bottom space (unscaled px) the box must clear in the
   *  bottom-anchored layout — CAPTION_BOX_BOTTOM_OFFSET_PX (292) when the
   *  pill is flipped (OverlayPosition Bottom|None). The growth request adds
   *  reserve·s so the grown window actually covers the box, and the word
   *  cap uses it as the viewport reservation. 0/undefined (top-anchored)
   *  keeps the legacy request shape: the base 280·s window already includes
   *  the box's 80·s top offset there. */
  bottomReservePx?: number;
  /** Receives the height-derived word cap after each resize request, and
   * null on deactivate so the next session starts unbounded (Recording-
   * Overlay funnels this into the ref useLiveCaptions reads). */
  onCapChange?: (cap: number | null) => void;
}

/** One caption line step in CSS px: font-size 18px × line-height 1.4, both
 * scaled — must match .live-captions-box in RecordingOverlay.css. */
const LINE_STEP_UNIT = 18 * 1.4;
/** CSS px of headroom requested above the measured box height so the next
 * word does not immediately re-trigger a resize. */
const HEIGHT_SLACK_UNIT = 32;
/** Trailing debounce: rapid ResizeObserver bursts coalesce into one invoke. */
const DEBOUNCE_MS = 150;
/** How often to retry attaching while the box has not mounted yet. */
const ATTACH_POLL_MS = 200;

export function useCaptionPanelGrow({
  boxRef,
  active,
  overlayScale,
  bottomReservePx = 0,
  onCapChange,
}: UseCaptionPanelGrowOptions): void {
  // Live refs so the (per-active-period) effect always reads current values.
  const overlayScaleRef = useRef(overlayScale);
  const bottomReservePxRef = useRef(bottomReservePx);
  const onCapChangeRef = useRef(onCapChange);
  useEffect(() => {
    overlayScaleRef.current = overlayScale;
  }, [overlayScale]);
  useEffect(() => {
    bottomReservePxRef.current = bottomReservePx;
  }, [bottomReservePx]);
  useEffect(() => {
    onCapChangeRef.current = onCapChange;
  }, [onCapChange]);

  useEffect(() => {
    if (!active) return;

    let observer: ResizeObserver | null = null;
    let attachTimer: ReturnType<typeof setInterval> | null = null;
    let debounceTimer: ReturnType<typeof setTimeout> | null = null;
    let lastRequested = 0;

    const requestHeight = (measured: number) => {
      const scale = overlayScaleRef.current;
      const reserve = bottomReservePxRef.current * scale;
      const requested = Math.ceil(measured + HEIGHT_SLACK_UNIT * scale + reserve);
      lastRequested = requested;
      commands.setOverlayCaptionContentHeight(requested).catch(() => {});
      // The word cap follows the overlay viewport (it grows with the
      // panel); the Rust screen clamp decides the true ceiling — this cap
      // only bounds the rendered slice. The reservation excludes the space
      // the box cannot use: its 80·s top offset (top-anchored) or its
      // 292·s bottom offset (bottom-anchored).
      onCapChangeRef.current?.(
        computeCaptionWordCap(
          window.innerHeight,
          scale,
          bottomReservePxRef.current > 0 ? bottomReservePxRef.current : undefined,
        ),
      );
    };

    const attach = () => {
      const box = boxRef.current;
      if (!box || observer) return;
      observer = new ResizeObserver(() => {
        if (!observer) return;
        const measured = box.getBoundingClientRect().height;
        const scale = overlayScaleRef.current;
        const lineStep = LINE_STEP_UNIT * scale;

        // Growth-only: ignore shrinkage and sub-line growth (anti-jitter).
        if (measured <= lastRequested) return;
        if (measured - lastRequested < lineStep) return;

        if (debounceTimer !== null) clearTimeout(debounceTimer);
        debounceTimer = setTimeout(() => {
          debounceTimer = null;
          requestHeight(box.getBoundingClientRect().height);
        }, DEBOUNCE_MS);
      });
      observer.observe(box);
      if (attachTimer !== null) {
        clearInterval(attachTimer);
        attachTimer = null;
      }
    };

    attach();
    attachTimer = setInterval(attach, ATTACH_POLL_MS);

    return () => {
      if (attachTimer !== null) clearInterval(attachTimer);
      observer?.disconnect();
      if (debounceTimer !== null) {
        clearTimeout(debounceTimer);
        debounceTimer = null;
      }
      // Deactivate/unmount: clear the backend override and reset the cap
      // tracking (null = unbounded next session) so the next recording
      // starts from the base canvas.
      commands.setOverlayCaptionContentHeight(0).catch(() => {});
      onCapChangeRef.current?.(null);
    };
  }, [active, boxRef]);
}

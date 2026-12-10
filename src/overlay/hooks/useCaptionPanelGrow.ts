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
 * Throttle contract: growth-only (a request fires when the measured BOX
 * height exceeds the box height at the previous request by at least one
 * caption line step, 18·s·1.4 px — matching .live-captions-box font-size ×
 * line-height — i.e. once per new caption line), with a 150ms trailing
 * debounce so rapid word bursts coalesce into one resize. The request adds
 * slack + reserve on top of the measured box, so the applied panel always
 * covers the box with at most one line of staleness. On deactivate/unmount
 * one final invoke with 0 clears the override.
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
import {
  computeCaptionGrowRequest,
  computeCaptionWordCap,
  shouldGrowCaptionPanel,
} from "../lib/captionSegments";
import { CAPTION_BOX_TOP_OFFSET_PX } from "../lib/overlayView";

interface UseCaptionPanelGrowOptions {
  /** The live caption box root div (LiveCaptionsBox forwards its ref). */
  boxRef: React.RefObject<HTMLDivElement | null>;
  /** True only while the box is actually rendered and captions are live. */
  active: boolean;
  /** Overlay scale setting (scales the line step and padding slack). */
  overlayScale: number;
  /** The box's window-edge reserve in unscaled px: 80 (top-anchored) or
   *  CAPTION_BOX_BOTTOM_OFFSET_PX (292, bottom-anchored). Added to the grow
   *  request and used as the word-cap viewport reservation. */
  boxReservePx?: number;
  /** Receives the height-derived word cap after each resize request, and
   * null on deactivate so the next session starts unbounded (Recording-
   * Overlay funnels this into the ref useLiveCaptions reads). */
  onCapChange?: (cap: number | null) => void;
}

/** One caption line step in CSS px: font-size 18px × line-height 1.4, both
 * scaled — must match .live-captions-box in RecordingOverlay.css. */
const LINE_STEP_UNIT = 18 * 1.4;
/** Trailing debounce: rapid ResizeObserver bursts coalesce into one invoke. */
const DEBOUNCE_MS = 150;
/** How often to retry attaching while the box has not mounted yet. */
const ATTACH_POLL_MS = 200;

export function useCaptionPanelGrow({
  boxRef,
  active,
  overlayScale,
  boxReservePx = CAPTION_BOX_TOP_OFFSET_PX,
  onCapChange,
}: UseCaptionPanelGrowOptions): void {
  // Live refs so the (per-active-period) effect always reads current values.
  const overlayScaleRef = useRef(overlayScale);
  const boxReservePxRef = useRef(boxReservePx);
  const onCapChangeRef = useRef(onCapChange);
  useEffect(() => {
    overlayScaleRef.current = overlayScale;
  }, [overlayScale]);
  useEffect(() => {
    boxReservePxRef.current = boxReservePx;
  }, [boxReservePx]);
  useEffect(() => {
    onCapChangeRef.current = onCapChange;
  }, [onCapChange]);

  useEffect(() => {
    if (!active) return;

    let observer: ResizeObserver | null = null;
    let attachTimer: ReturnType<typeof setInterval> | null = null;
    let debounceTimer: ReturnType<typeof setTimeout> | null = null;
    // Box height at the last grow request — the trigger baseline. Box-to-box
    // (not against the panel request, which carries slack+reserve) so one
    // caption line of growth always re-requests before clipping.
    let lastBoxMeasured = 0;

    const requestHeight = (measured: number) => {
      const scale = overlayScaleRef.current;
      const requested = computeCaptionGrowRequest(
        measured,
        scale,
        boxReservePxRef.current,
      );
      // Record the debounced re-measure, not the observer's first look: the
      // baseline must match what was actually requested.
      lastBoxMeasured = measured;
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
          boxReservePxRef.current,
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

        // Growth-only vs the last measured box height: ignore shrinkage
        // and sub-line growth (anti-jitter).
        if (!shouldGrowCaptionPanel(measured, lastBoxMeasured, lineStep)) {
          return;
        }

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

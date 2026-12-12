/**
 * LiveCaptionsBox — Presentational component for live transcription display.
 *
 * Renders streaming transcription text below the overlay pill.
 * Supports RTL direction and routing mode styling, and shows a "Live"
 * indicator while the backend is emitting stream-text events.
 *
 * Voice-insert tokens embedded as [[...]] wikilinks render as colored inline
 * spans (alias-resolved, brackets stripped); everything else renders exactly
 * as before.
 *
 * Scope: Presentational with a scroll layer — the only state is the
 * overflow flag driving the top-edge fade, and the only side effects are
 * the unconditional bottom-pin syncs (see ../lib/captionScroll).
 *
 * Glide applies to word-path tentative segments only. `captions-streaming`
 * enables the sweep.
 */
import React, {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { splitTokenSpans } from "../lib/tokenText";
import type { CaptionSegment } from "../lib/captionSegments";
import {
  CAPTION_BOX_BORDER_PX,
  CAPTION_BOX_EDGE_MARGIN_PX,
  isScrollOverflowing,
  resolveCaptionBoxReservePx,
} from "../lib/captionScroll";

interface LiveCaptionsBoxProps {
  /** Transcribed text; omitted when the box shows a loading notice. */
  text?: string;
  /** Per-word segments for word-cooling captions (tentative words render
   *  hot, committed words cool via a run-once CSS animation). When present
   *  they take precedence over the legacy string rendering. */
  segments?: CaptionSegment[];
  direction: "ltr" | "rtl";
  overlayScale: number;
  isRouter: boolean;
  streaming?: boolean;
  /** Optional notice (e.g. "Loading model...") rendered in place of text
   *  while the model is still loading and no transcription has arrived. */
  notice?: string;
  /** Appends the bottom-anchored layout class for OverlayPosition
   *  Bottom|None (pill at the window bottom, box above it — see
   *  shouldFlipPillForBottom / .overlay-position-bottom). */
  flipForBottom?: boolean;
}

/** Render caption text, coloring [[...]] voice-insert tokens. */
function renderCaptionText(text: string): React.ReactNode[] {
  return splitTokenSpans(text).map((part, index) =>
    part.isToken ? (
      <span key={index} className="voice-insert-token">
        {part.text}
      </span>
    ) : (
      part.text
    ),
  );
}

/**
 * Render per-word caption segments. Keys are content-based when precomputed
 * (assignCaptionKeys, the sherpa word path): `c|t:<normalized text>#<i>` —
 * a committed word the backend revised gets a new key, so React remounts
 * exactly that word and its run-once cooling animation plays once (the
 * Telegram effect); unchanged words keep their keys across events and never
 * re-animate. The tentative→committed prefix flip also changes the key
 * (t→c prefix), preserving the once-cool remount on commit. Segments
 * without precomputed keys (legacy string paths) fall back to positional
 * keys with a class prefix (c{i} committed / t{i} tentative), whose
 * behavior is unchanged. Tokens get only .voice-insert-token — cooling and
 * token styles never blend.
 */
function renderCaptionSegments(segments: CaptionSegment[]): React.ReactNode[] {
  return segments.map((seg, index) => (
    <span
      key={seg.key ?? (seg.isTentative ? `t${index}` : `c${index}`)}
      className={
        seg.isToken
          ? "voice-insert-token"
          : seg.isTentative
          ? seg.startMs !== undefined
            ? "caption-tentative caption-glide"
            : "caption-tentative"
          : "caption-final"
      }
    >
      {seg.text}
      {seg.spaceAfter}
    </span>
  ));
}

export const LiveCaptionsBox = React.memo(
  React.forwardRef<HTMLDivElement, LiveCaptionsBoxProps>(
    function LiveCaptionsBox(
      { text, segments, direction, overlayScale, isRouter, streaming = false, notice, flipForBottom = false },
      ref,
    ) {
      const { t } = useTranslation();

      const hasTentative = segments?.some((s) => s.isTentative) ?? false;

      const scrollRef = useRef<HTMLDivElement>(null);
      const [overflowing, setOverflowing] = useState(false);
      const reservePx = resolveCaptionBoxReservePx(flipForBottom);

      // Unconditional bottom pin: the box is pointer-events: none (the user
      // can never scroll it), so every sync re-anchors the scrollport to the
      // newest words and refreshes the overflow flag for the top-edge fade.
      const syncScroll = useCallback(() => {
        const el = scrollRef.current;
        if (!el) return;
        setOverflowing(isScrollOverflowing(el.scrollHeight, el.clientHeight));
        el.scrollTop = el.scrollHeight;
      }, []);

      useLayoutEffect(() => {
        syncScroll();
      }, [syncScroll, segments, text, notice, overlayScale, flipForBottom]);

      // Content-height changes without a prop change (font settling, window
      // resize reflow) re-pin via resize observations. The scrollport's box
      // freezes at the max-height clamp, so a content-only resize fires on
      // the inner wrapper — observe both targets (disconnect() clears both).
      useEffect(() => {
        const el = scrollRef.current;
        if (!el || typeof ResizeObserver === "undefined") return;
        const observer = new ResizeObserver(() => syncScroll());
        observer.observe(el);
        const content = el.firstElementChild;
        if (content) observer.observe(content);
        return () => observer.disconnect();
      }, [syncScroll]);

      return (
        <div
          dir={direction}
          className={`live-captions-box fade-in ${isRouter ? "routing-mode" : ""}${flipForBottom ? " overlay-position-bottom" : ""}${hasTentative || streaming ? " captions-streaming" : ""}`}
          style={
            {
              "--overlay-scale": overlayScale,
              "--caption-box-reserve-px": `${reservePx}px`,
              "--caption-box-edge-margin-px": `${CAPTION_BOX_EDGE_MARGIN_PX}px`,
              "--caption-box-border-px": `${CAPTION_BOX_BORDER_PX}px`,
            } as React.CSSProperties
          }
          role="status"
          aria-live="polite"
          aria-label="Live transcription"
        >
          <div
            ref={scrollRef}
            className={`live-captions-scroll${overflowing ? " overflowing" : ""}`}
          >
            {/* The forwarded ref must sit on this UNCONSTRAINED wrapper, not
                the capped scrollport above: useCaptionPanelGrow's
                ResizeObserver measures intrinsic content height — the
                bottom-anchored initial window (280·s px) is shorter than the
                292·s px reserve, so a scrollport measurement would read 0
                and starve panel growth. */}
            <div ref={ref} className="live-captions-content">
              {streaming && (
                <span
                  className="live-captions-indicator"
                  aria-label={t("overlay.liveIndicator")}
                >
                  <span className="live-captions-dot" aria-hidden="true" />
                  <span className="live-captions-label">
                    {t("overlay.live")}
                  </span>
                </span>
              )}
              {notice ? (
                <span className="live-captions-loading">{notice}</span>
              ) : segments?.length ? (
                renderCaptionSegments(segments)
              ) : text ? (
                renderCaptionText(text)
              ) : null}
            </div>
          </div>
        </div>
      );
    },
  ),
);

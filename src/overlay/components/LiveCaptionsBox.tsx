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
 * Scope: Pure presentational — no state or side effects beyond i18n.
 */
import React from "react";
import { useTranslation } from "react-i18next";
import { splitTokenSpans } from "../lib/tokenText";
import type { CaptionSegment } from "../lib/captionSegments";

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
 * Render per-word caption segments. Keys are positional with a class prefix
 * (c{i} committed / t{i} tentative): committed words keep their key across
 * events so their mount-time cooling animation never restarts, while a word
 * landing in the committed prefix remounts and cools exactly once. Tokens
 * get only .voice-insert-token — cooling and token styles never blend.
 */
function renderCaptionSegments(segments: CaptionSegment[]): React.ReactNode[] {
  return segments.map((seg, index) => (
    <span
      key={seg.isTentative ? `t${index}` : `c${index}`}
      className={
        seg.isToken
          ? "voice-insert-token"
          : seg.isTentative
            ? "caption-tentative"
            : "caption-final"
      }
    >
      {seg.text}
      {seg.spaceAfter}
    </span>
  ));
}

export const LiveCaptionsBox: React.FC<LiveCaptionsBoxProps> = React.memo(
  function LiveCaptionsBox({
    text,
    segments,
    direction,
    overlayScale,
    isRouter,
    streaming = false,
    notice,
  }: LiveCaptionsBoxProps) {
    const { t } = useTranslation();

    return (
      <div
        dir={direction}
        className={`live-captions-box fade-in ${isRouter ? "routing-mode" : ""}`}
        style={{ "--overlay-scale": overlayScale } as React.CSSProperties}
        role="status"
        aria-live="polite"
        aria-label="Live transcription"
      >
        {streaming && (
          <span
            className="live-captions-indicator"
            aria-label={t("overlay.liveIndicator")}
          >
            <span className="live-captions-dot" aria-hidden="true" />
            <span className="live-captions-label">{t("overlay.live")}</span>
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
    );
  },
);

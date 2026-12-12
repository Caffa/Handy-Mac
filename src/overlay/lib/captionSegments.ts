/**
 * Caption segment building for word-cooling live captions.
 *
 * Splits streaming transcription text (committed prefix + tentative suffix)
 * into per-word segments so LiveCaptionsBox can give each word a stable
 * React key: tentative words render "hot" (accent blue) and, when a word
 * lands in the committed prefix, its span carries .caption-final whose
 * run-once CSS animation cools it to the resting ink color.
 *
 * Also hosts the shared filler-word filter (moved verbatim from
 * useLiveCaptions) so the segment builder and the legacy string path stay in
 * lockstep: the joined segment text is byte-identical to
 * filterStreamingText's output by construction.
 *
 * Scope: Pure text processing — no React, no side effects.
 * Dependencies: ./tokenText (voice-insert token masking).
 */
import { maskTokenSpans, restoreTokenSpans } from "./tokenText";
import type { StreamWordTiming } from "@/lib/types/events";

/// Filter filler words from the start of streaming transcription text.
///
/// Voice-insert tokens ([[...]] wikilinks) are masked into sentinels first
/// and restored after, so the word-by-word filler stripping can never remove
/// or split token content (e.g. a token as the first word, or a multi-word
/// alias like [[Char - Alice|Alice]]).
export function filterStreamingText(text: string): string {
  const { masked, tokens } = maskTokenSpans(text);
  if (tokens.length === 0) return filterFillerWords(text);
  return restoreTokenSpans(filterFillerWords(masked), tokens);
}

export function filterFillerWords(text: string): string {
  const fillerWords = [
    "okay",
    "yeah",
    "um",
    "uh",
    "so",
    "like",
    "you know",
    "right",
    "well",
  ];
  const trimmed = text.trim();
  if (!trimmed) return "";

  const words = trimmed.split(/\s+/);
  if (words.length < 2) {
    const lowerText = trimmed.toLowerCase();
    const isFiller = fillerWords.some(
      (fw) =>
        lowerText === fw || lowerText === `${fw}.` || lowerText === `${fw},`,
    );
    if (isFiller) {
      console.log("[Live Captions] Filler filter removed ALL text:", {
        original: text.substring(0, 100),
        filtered: "",
        reason: "single-filler-word",
      });
      return "";
    }
    return trimmed;
  }

  const firstWord = words[0].toLowerCase().replace(/[.,!?]/, "");
  const isFillerStart = fillerWords.includes(firstWord);

  if (isFillerStart && words.length >= 2) {
    const secondWord = words[1].toLowerCase().replace(/[.,!?]/, "");
    const isContinuation =
      fillerWords.includes(secondWord) ||
      secondWord === "and" ||
      secondWord === "but";

    const filteredText = (() => {
      if (isContinuation && words.length === 2) return "";
      if (isContinuation) return words.slice(2).join(" ");
      return words.slice(1).join(" ");
    })();

    if (!filteredText) {
      console.log("[Live Captions] Filler filter removed ALL text:", {
        original: text.substring(0, 100),
        filtered: "",
        reason: "filler-continuation-pair",
      });
    } else {
      console.log("[Live Captions] Text after filter:", {
        originalText: text.substring(0, 100),
        filteredText: filteredText.substring(0, 100),
        wasFiltered: text !== filteredText,
      });
    }
    return filteredText;
  }

  return trimmed;
}

export interface CaptionSegment {
  /** Display text of the word (alias-resolved token text when isToken). */
  text: string;
  /** Whether this word came from a [[...]] voice-insert token. */
  isToken: boolean;
  /** Whether this word belongs to the volatile tentative suffix. */
  isTentative: boolean;
  /** Whitespace that followed this word in the source text. */
  spaceAfter: string;
  /** React key derived from the word's content (see assignCaptionKeys);
   * present only when precomputed for the sherpa word path, so a backend
   * revision re-mounts exactly the changed words; undefined keeps the
   * legacy positional keying in LiveCaptionsBox. */
  key?: string;
  /** Word timing from the sherpa streaming engine (ms on the recording
   * timeline); present only on the word-timing path, absent for the legacy
   * string paths. Consumed by the glide animation gate (caption-glide). */
  startMs?: number;
  /** Next word's start; undefined when unknown (last open word). */
  endMs?: number;
}

/** Key normalization: case-insensitive, trailing sentence punctuation
 * stripped — the same identity rule the Rust revision protocol uses, so a
 * re-decode's punctuation/case jitter never re-animates a word. */
function normalizeKey(text: string): string {
  const lowered = text.toLowerCase();
  return lowered.replace(/[.,!?:;]+$/, "");
}

/**
 * Assign content-based React keys to caption segments:
 * `${isTentative ? "t" : "c"}:${normalizeKey(text)}#${occurrence}` where
 * occurrence counts repeats of the same normalized text in sequence order.
 *
 * Consequences only revised captions need:
 * - a committed word rewritten by a re-decode changes its text → new key →
 *   React remounts that one word → the run-once cool animation plays for it
 *   alone (no whole-line flash);
 * - a deleted word simply disappears; later words with distinct texts keep
 *   their keys (repeats of the same text shift their occurrence index and
 *   remount — accepted, rare);
 * - spaceAfter is excluded from the key: trailing-space growth (a word
 *   gaining a suffix) does not re-animate.
 *
 * Pure: returns a new array, segments are copied with `key` set; the build
 * functions stay untouched.
 */
export function assignCaptionKeys(
  segments: CaptionSegment[],
): CaptionSegment[] {
  const occurrences = new Map<string, number>();
  const key = (segment: CaptionSegment): string => {
    const normalized = normalizeKey(segment.text);
    const occurrence = occurrences.get(normalized) ?? 0;
    occurrences.set(normalized, occurrence + 1);
    return `${segment.isTentative ? "t" : "c"}:${normalized}#${occurrence}`;
  };
  return segments.map((segment) => ({ ...segment, key: key(segment) }));
}

/**
 * Build caption segments directly from the backend's word timings
 * (StreamTextEvent.words, sherpa engine only). One word per segment:
 * `isTentative` comes from the word's own flag, every word carries a
 * single trailing space except the last, and startMs/endMs pass through.
 *
 * Join invariant: `segments.map(s => s.text + s.spaceAfter).join("")`
 * reproduces the backend's `committed + " " + tentative` (single-spaced,
 * no trailing whitespace) — the same readable string the legacy
 * `buildCaptionSegments` path derives by diffing.
 *
 * Voice-insert tokens cannot appear on this path: the Rust emit site
 * (emit_stream_text) omits `words` whenever voice-insert tokens are
 * active, so there are no [[...]] spans to mask and no sentinels —
 * `isToken` is always false here by construction.
 */
export function buildCaptionSegmentsFromWords(
  words: StreamWordTiming[],
): CaptionSegment[] {
  return words.map((word, index) => ({
    text: word.text,
    isToken: false,
    isTentative: word.tentative,
    spaceAfter: index === words.length - 1 ? "" : " ",
    startMs: word.start_ms,
    endMs: word.end_ms ?? undefined,
  }));
}

/** CJK ranges split per character: Han + kana. Hangul is deliberately
 * excluded — Korean uses spaces between word units. */
const CJK_RANGES = "\u3400-\u4dbf\u4e00-\u9fff\u3040-\u30ff\uff66-\uff9f";

/** One alternation, tried in order: whitespace run | token sentinel |
 * single CJK character | run of everything else. */
const WORD_PATTERN = new RegExp(
  `(\\s+)|(\\u0000\\d+\\u0000)|([${CJK_RANGES}])|([^\\s\\u0000${CJK_RANGES}]+)`,
  "g",
);

/** A masked word that is exactly one token sentinel. */
const SENTINEL_WORD_PATTERN = /^\u0000(\d+)\u0000$/;

interface MaskedWord {
  text: string;
  spaceAfter: string;
}

/**
 * Split masked text into words. Whitespace never becomes a word of its own —
 * it attaches to the previous word's spaceAfter (a leading run, impossible
 * for pre-trimmed caption text, has no word to attach to and is dropped).
 * Token sentinels always end up standalone words; CJK text splits per
 * character; everything else splits on whitespace.
 */
function splitMaskedWords(masked: string): MaskedWord[] {
  const words: MaskedWord[] = [];
  for (const match of masked.matchAll(WORD_PATTERN)) {
    const whitespace = match[1];
    if (whitespace) {
      if (words.length > 0) {
        words[words.length - 1].spaceAfter += whitespace;
      }
      continue;
    }
    const sentinel = match[2];
    const cjk = match[3];
    const plain = match[4];
    words.push({ text: sentinel ?? cjk ?? plain ?? "", spaceAfter: "" });
  }
  return words;
}

/** Restore sentinels to token display text and assign tentative flags by
 * index against the committed word count. */
function segmentsFromWords(
  words: MaskedWord[],
  tokens: string[],
  committedCount: number,
): CaptionSegment[] {
  return words.map((word, index) => {
    const isTentative = index >= committedCount;
    const sentinel = SENTINEL_WORD_PATTERN.exec(word.text);
    if (sentinel) {
      return {
        text: tokens[Number(sentinel[1])] ?? "",
        isToken: true,
        isTentative,
        spaceAfter: word.spaceAfter,
      };
    }
    return {
      text: word.text,
      isToken: false,
      isTentative,
      spaceAfter: word.spaceAfter,
    };
  });
}

/**
 * Build caption segments from the backend's committed prefix and tentative
 * suffix. Filler words can only be dropped at the head (filterFillerWords
 * strips leading words), so the committed word count is decremented by the
 * number of dropped words and every word after it stays tentative-aligned.
 * The joined segment text equals filterStreamingText's output exactly.
 */
export function buildCaptionSegments(
  committed: string,
  tentative: string,
): CaptionSegment[] {
  const trimmedCommitted = committed.trim();
  const trimmedTentative = tentative.trim();
  if (!trimmedCommitted && !trimmedTentative) return [];

  const combined = [trimmedCommitted, trimmedTentative]
    .filter(Boolean)
    .join(" ");
  // Single sentinel namespace: mask once for the filter, then mask each part
  // again for word counting (sentinel numbers are namespace-independent).
  const { masked, tokens } = maskTokenSpans(combined);
  const filtered = filterFillerWords(masked);

  const nc = splitMaskedWords(maskTokenSpans(trimmedCommitted).masked).length;
  const nt = splitMaskedWords(maskTokenSpans(trimmedTentative).masked).length;
  const words = splitMaskedWords(filtered);
  const dropped = Math.max(0, Math.min(nc + nt - words.length, nc + nt));
  const committedCount = Math.max(0, nc - dropped);

  return segmentsFromWords(words, tokens, committedCount);
}

/** Emergency renderer/memory bound for the rendered caption tail: 500
 * words ≈ 40+ lines. This exists only so a pathological stream (or a
 * missing height signal) can never grow the DOM unboundedly — the
 * practical bound is the height-derived word cap ([computeCaptionWordCap])
 * fed from the live panel's measured height via the Rust-side content
 * height override. The backend `committed` prefix keeps accumulating
 * invisibly; older words scroll out of the box like Telegram/Apple live
 * captions only once this emergency bound (or the viewport-derived cap)
 * binds. */
export const EMERGENCY_MAX_DISPLAY_WORDS = 500;

/** Back-compat alias for the emergency bound. Prefer passing an explicit
 * height-derived cap ([computeCaptionWordCap]) to [sliceCaptionTail]. */
export const MAX_DISPLAY_WORDS = EMERGENCY_MAX_DISPLAY_WORDS;

/**
 * Pure estimate of how many caption words fit the current panel viewport.
 *
 * `viewportHeightPx` is the available panel height in CSS px (logical
 * points — for the overlay this is the window height; do NOT scale it by
 * overlayScale here, the caller passes a scale-aware viewport). The math
 * mirrors .live-captions-box: 18·s px font with 1.4 line-height per row,
 * and ≈12 words per rendered line (an average at the box's min width —
 * exact fitting is the Rust-side screen clamp's job, this cap only keeps
 * the slice honest).
 *
 * `reservedPx` (unscaled) is the vertical space inside the viewport the box
 * cannot use, scaled internally: `80` — the box's window-relative top
 * offset — in the top-anchored layout (default), or
 * `CAPTION_BOX_BOTTOM_OFFSET_PX` (292) — the pill region + gap below the
 * box — in the bottom-anchored layout (see overlayView.ts /
 * .overlay-position-bottom).
 */
export function computeCaptionWordCap(
  viewportHeightPx: number,
  overlayScale: number,
  reservedPx: number = 80,
): number {
  const lineStep = 18 * overlayScale * 1.4;
  const lines = Math.floor(
    (viewportHeightPx - reservedPx * overlayScale) / lineStep,
  );
  return Math.min(EMERGENCY_MAX_DISPLAY_WORDS, Math.max(12, lines * 12));
}

/**
 * Slice the rendered segments to the last `max` segments. Applied AFTER
 * assignCaptionKeys so the kept words' keys are untouched: the cap only
 * scrolls old text out of view, it never re-keys or re-animates a visible
 * word. Pure: returns the same array when nothing needs slicing.
 */
export function sliceCaptionTail(
  segments: CaptionSegment[],
  max: number = EMERGENCY_MAX_DISPLAY_WORDS,
): CaptionSegment[] {
  if (segments.length <= max) return segments;
  return segments.slice(segments.length - max);
}

/** CSS px of headroom requested above the measured box height so the next
 * word does not immediately re-trigger a resize, sized to leave the
 * scrollport more than one caption line of headroom after each grow lands:
 * post-grow scrollport headroom is 40·s − 8·s (edge margin) − 2 (border) =
 * 32·s − 2 px, which exceeds the 18·1.4·s = 25.2·s line step for all
 * supported scales (s ≥ 0.75), so an intermediate line wrap during growth
 * never overflows the clamp (no .overflowing fade flash, no pin jitter).
 * Moved from useCaptionPanelGrow so the grow request math lives in one
 * testable place. */
const HEIGHT_SLACK_UNIT = 40;

/**
 * Height request (CSS px) for the grown overlay panel: measured box height +
 * headroom slack + the box's window-edge reserve (top offset in top-anchored
 * layout, bottom offset in bottom-anchored). Matches what the backend's
 * `setOverlayCaptionContentHeight` resize expects.
 */
export function computeCaptionGrowRequest(
  measuredPx: number,
  overlayScale: number,
  reservePx: number,
): number {
  return Math.ceil(
    measuredPx + HEIGHT_SLACK_UNIT * overlayScale + reservePx * overlayScale,
  );
}

/**
 * Whether the caption box's growth justifies another panel resize request:
 * true only when the measured box height grew by at least one caption line
 * step over the box height at the previous request. Growth-only anti-jitter:
 * shrinkage and sub-line growth are ignored. The baseline is the last
 * measured BOX height, not the panel height requested — the request includes
 * slack + reserve (~112·s px beyond the box), so comparing against it would
 * fire only every ~4 lines while the panel covers the box with ~1.3 lines of
 * headroom, clipping the newest caption lines in between.
 */
export function shouldGrowCaptionPanel(
  measuredPx: number,
  lastMeasuredPx: number,
  lineStepPx: number,
): boolean {
  return (
    measuredPx > lastMeasuredPx && measuredPx - lastMeasuredPx >= lineStepPx
  );
}

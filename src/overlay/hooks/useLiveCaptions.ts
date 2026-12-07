/**
 * useLiveCaptions — Streaming transcription display logic.
 *
 * Listens for the backend's stream-text-event (append-only committed
 * prefix + volatile tentative suffix) and derives the caption display
 * state: streamingText, captionSegments and the streaming indicator.
 * The streamingText and captionSegments state are owned by the parent
 * (useOverlaySharedState) and updated via setters — this ensures that
 * resets propagate correctly.
 *
 * Scope: Live caption display during recording.
 * Dependencies: React hooks, StreamTextEvent type.
 * Side effects: stream-text-event event listener, debug logging.
 */
import { listen } from "@tauri-apps/api/event";
import { useEffect, useRef, useState } from "react";
import { StreamTextEvent } from "@/lib/types/events";
import {
  assignCaptionKeys,
  buildCaptionSegments,
  buildCaptionSegmentsFromWords,
  EMERGENCY_MAX_DISPLAY_WORDS,
  filterStreamingText,
  sliceCaptionTail,
  type CaptionSegment,
} from "../lib/captionSegments";
import type { OverlayState } from "./useOverlayState";

interface UseLiveCaptionsOptions {
  state: OverlayState;
  isVisible: boolean;
  /** During migration: backend-derived isRecording overrides state === "recording" */
  isRecording?: boolean;
  liveCaptionsEnabled: boolean;
  micDeadWarning: boolean;
  lowAudioWarning: boolean;
  /** Optional live word cap, read at event time from the ref's `.current`
   * (stable ref object owned by RecordingOverlay, updated by
   * useCaptionPanelGrow from the panel's measured height). `null` or a
   * missing ref falls back to EMERGENCY_MAX_DISPLAY_WORDS. */
  captionWordLimitRef?: { current: number | null };
  streamingText: string;
  setStreamingText: React.Dispatch<React.SetStateAction<string>>;
  setCaptionSegments: React.Dispatch<React.SetStateAction<CaptionSegment[]>>;
}

interface UseLiveCaptionsReturn {
  streamingText: string;
  liveCaptionsEnabled: boolean;
  streaming: boolean;
}

export function useLiveCaptions(
  options: UseLiveCaptionsOptions,
): UseLiveCaptionsReturn {
  const {
    state,
    isVisible,
    isRecording,
    liveCaptionsEnabled,
    micDeadWarning,
    lowAudioWarning,
    captionWordLimitRef,
    streamingText,
    setStreamingText,
    setCaptionSegments,
  } = options;

  // During migration: prefer backend-derived isRecording when provided,
  // otherwise fall back to state === "recording"
  const effectivelyRecording = isRecording ?? state === "recording";

  // Last raw stream-text payload seen, for a skip-guard: identical payloads
  // arrive at the parent's re-render cadence and rebuilding state for them
  // is useless churn.
  const prevRawRef = useRef<{
    committed: string;
    tentative: string;
    wordsCount: number;
  }>({ committed: "", tentative: "", wordsCount: 0 });

  // True while we are receiving stream-text events from the backend. Resets
  // when recording stops or the overlay is hidden so the next recording
  // starts with the "Live" indicator off.
  const [streaming, setStreaming] = useState(false);

  // ─── Stale-closure refs ──────────────────────────────────────────────
  // The event listener effects have [] deps (register once), so any closure
  // variables they read are frozen at mount time. Use refs to hold the latest
  // values so listeners always read current state.
  const liveCaptionsEnabledRef = useRef(liveCaptionsEnabled);
  const stateRef = useRef(state);
  const isVisibleRef = useRef(isVisible);

  useEffect(() => {
    liveCaptionsEnabledRef.current = liveCaptionsEnabled;
  }, [liveCaptionsEnabled]);
  useEffect(() => {
    stateRef.current = state;
  }, [state]);
  useEffect(() => {
    isVisibleRef.current = isVisible;
  }, [isVisible]);

  // Clear the streaming indicator and the skip-guard when recording stops
  // or the overlay hides so the next recording starts fresh.
  useEffect(() => {
    if (!effectivelyRecording || !isVisible) {
      prevRawRef.current = { committed: "", tentative: "", wordsCount: 0 };
      setStreaming(false);
    }
  }, [effectivelyRecording, isVisible]);

  // Debug effect for live captions visibility
  useEffect(() => {
    if (effectivelyRecording && isVisible) {
      const reasons: string[] = [];
      if (!liveCaptionsEnabled) reasons.push("liveCaptionsEnabled=false");
      if (micDeadWarning) reasons.push("micDeadWarning=true");
      if (lowAudioWarning) reasons.push("lowAudioWarning=true");
      if (!streamingText.trim())
        reasons.push(`streamingText="${streamingText.substring(0, 50)}..."`);

      if (reasons.length > 0) {
        console.log("[Live Captions] Not showing:", reasons.join(", "));
      } else {
        console.log(
          "[Live Captions] ✓ Showing:",
          streamingText.substring(0, 50),
        );
      }
    }
  }, [
    effectivelyRecording,
    isVisible,
    liveCaptionsEnabled,
    micDeadWarning,
    lowAudioWarning,
    streamingText,
  ]);

  // Detect if backend didn't set up streaming
  useEffect(() => {
    if (effectivelyRecording && liveCaptionsEnabled) {
      const timeout = setTimeout(() => {
        if (!streamingText) {
          console.warn(
            "[Live Captions] No transcription received after 3 seconds — check backend logs for initialization issues",
          );
        }
      }, 3000);
      return () => clearTimeout(timeout);
    }
  }, [effectivelyRecording, liveCaptionsEnabled]);

  // Listen for stream-text-event events from the backend's streaming
  // pipeline. This is the ONLY live-caption event: both the sherpa streaming
  // engine and the batch fallback (via the fallback_captions seam) emit the
  // same append-only committed prefix + volatile tentative suffix payload.
  //
  // IMPORTANT: The event name MUST match the tauri-specta kebab-case derivation
  // of the Rust StreamTextEvent struct (StreamTextEvent → "stream-text-event").
  // A mismatch will silently break live caption display.
  useEffect(() => {
    let unlisten: (() => void) | null = null;

    console.log("[Live Captions] Registering stream-text-event event listener");

    const setup = async () => {
      unlisten = await listen<StreamTextEvent>("stream-text-event", (event) => {
        const { committed, tentative, words } = event.payload;

        // Skip-guard: identical payloads (e.g. re-delivered at the parent's
        // ~30 Hz re-render cadence) need no state churn. The word-count
        // comparison guards the word-timing path: committed/tentative are
        // derived from the same snapshot, so equal strings + equal word
        // count means an identical payload.
        if (
          prevRawRef.current.committed === committed &&
          prevRawRef.current.tentative === tentative &&
          prevRawRef.current.wordsCount === (words?.length ?? 0)
        ) {
          return;
        }
        prevRawRef.current = {
          committed,
          tentative,
          wordsCount: words?.length ?? 0,
        };

        // Read current values from refs to avoid stale closure
        const currentLiveCaptionsEnabled = liveCaptionsEnabledRef.current;
        const currentIsVisible = isVisibleRef.current;

        console.log("[Live Captions] stream-text event received:", {
          committedLength: committed.length,
          tentativeLength: tentative.length,
          liveCaptionsEnabled: currentLiveCaptionsEnabled,
          isVisible: currentIsVisible,
        });

        if (!currentLiveCaptionsEnabled || !currentIsVisible) {
          console.log(
            "[Live Captions] Ignoring stream-text event — captions disabled or hidden",
          );
          return;
        }

        // Combine committed and tentative with a single space. Both fields
        // may be empty, so trim the result before filtering.
        const combined = `${committed.trim()} ${tentative.trim()}`.trim();
        const filtered = filterStreamingText(combined);

        console.log(
          "[Live Captions] streamingText set from stream-text:",
          JSON.stringify(filtered),
        );

        // Word timings from the sherpa engine (present only when
        // voice-insert tokens are inactive — the Rust emit site omits
        // `words` in that case) are the authoritative segmentation;
        // otherwise diff-segment the strings as before.
        const segments =
          words && words.length > 0
            ? // Content keys: a backend revision of committed words re-cools
              // exactly the changed words (per-word remount), unchanged words
              // keep their keys.
              assignCaptionKeys(buildCaptionSegmentsFromWords(words))
            : assignCaptionKeys(buildCaptionSegments(committed, tentative));

        // Display tail cap: once the caption grows past the effective word
        // cap, old words scroll out of the box while `committed` keeps
        // accumulating invisibly on the backend. The cap is height-derived
        // (useCaptionPanelGrow → captionWordLimitRef) so words only scroll
        // away once the grown panel hits its screen clamp; without a ref
        // (or while it reads null) the emergency bound applies. Sliced
        // after key assignment, so kept words' keys (and their cool state)
        // are untouched.
        const effectiveCap = captionWordLimitRef?.current ?? EMERGENCY_MAX_DISPLAY_WORDS;
        const tailSegments = sliceCaptionTail(segments, effectiveCap);
        setCaptionSegments(tailSegments);

        if (tailSegments !== segments) {
          // Cap bound: keep streamingText consistent with the rendered
          // tail — the joined segment text is the word-aligned tail of the
          // same content (byte-identical to `filtered` when no cap binds).
          const tailText = tailSegments
            .map((s) => s.text + s.spaceAfter)
            .join("")
            .trimEnd();
          console.log(
            "[Live Captions] caption tail capped:",
            JSON.stringify(tailText),
          );
          setStreamingText(tailText);
        } else {
          setStreamingText(filtered);
        }
        setStreaming(true);
      });
    };

    setup();

    return () => {
      unlisten?.();
    };
  }, []);

  return {
    streamingText,
    liveCaptionsEnabled,
    streaming,
  };
}

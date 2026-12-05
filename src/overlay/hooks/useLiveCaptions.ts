/**
 * useLiveCaptions — Streaming transcription display logic.
 *
 * Manages the partial-transcription event listener and segment merging.
 * The streamingText, captionSegments and streamingSegments state are owned
 * by the parent (useOverlaySharedState) and updated via setters — this
 * ensures that resets propagate correctly.
 *
 * Scope: Live caption display during recording.
 * Dependencies: React hooks, PartialTranscriptionEvent and StreamTextEvent types.
 * Side effects: partial-transcription and stream-text-event event listeners, debug logging.
 */
import { listen } from "@tauri-apps/api/event";
import { useEffect, useRef, useState } from "react";
import {
  PartialTranscriptionEvent,
  StreamTextEvent,
  TranscriptionSegment,
} from "@/lib/types/events";
import {
  assignCaptionKeys,
  buildCaptionSegments,
  buildCaptionSegmentsFromWords,
  captionSegmentsFromText,
  filterStreamingText,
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
  streamingText: string;
  setStreamingText: React.Dispatch<React.SetStateAction<string>>;
  setStreamingSegments: React.Dispatch<
    React.SetStateAction<TranscriptionSegment[]>
  >;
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
    streamingText,
    setStreamingText,
    setStreamingSegments,
    setCaptionSegments,
  } = options;

  // During migration: prefer backend-derived isRecording when provided,
  // otherwise fall back to state === "recording"
  const effectivelyRecording = isRecording ?? state === "recording";

  // Use ref for segments since we need the accumulated value in the event handler
  const segmentsRef = useRef<TranscriptionSegment[]>([]);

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

  // Clear accumulated segments and the streaming indicator when recording
  // stops or overlay hides to prevent state from a previous recording bleeding
  // into the next.
  useEffect(() => {
    if (!effectivelyRecording || !isVisible) {
      segmentsRef.current = [];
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

  // Listen for partial transcription events
  useEffect(() => {
    let unlisten: (() => void) | null = null;

    console.log(
      "[Live Captions] Registering partial-transcription event listener",
    );

    const setup = async () => {
      unlisten = await listen<PartialTranscriptionEvent>(
        "partial-transcription",
        (event) => {
          const { text, segments } = event.payload;
          // Read current values from refs to avoid stale closure
          const currentLiveCaptionsEnabled = liveCaptionsEnabledRef.current;
          const currentState = stateRef.current;
          const currentIsVisible = isVisibleRef.current;

          console.log("[Live Captions] Event received:", {
            hasText: !!text,
            textLength: text?.length || 0,
            hasSegments: !!segments,
            segmentCount: segments?.length || 0,
            liveCaptionsEnabled: currentLiveCaptionsEnabled,
            currentState,
            isVisible: currentIsVisible,
          });

          // Ignore late events that arrive after captions are disabled or the
          // overlay is hidden. The refs are kept in sync by parent effects.
          if (!currentLiveCaptionsEnabled || !currentIsVisible) {
            console.log(
              `[Live Captions] Ignoring stale event — captions disabled or hidden (currentLiveCaptionsEnabled=${currentLiveCaptionsEnabled}, currentIsVisible=${currentIsVisible})`,
            );
            return;
          }

          if (segments && segments.length > 0) {
            // Merge segments
            const merged = [...segmentsRef.current];
            for (const ns of segments) {
              const kept = merged.filter(
                (es) => !(es.start < ns.end && es.end > ns.start),
              );
              kept.push(ns);
              merged.splice(0, merged.length, ...kept);
            }
            merged.sort((a, b) => a.start - b.start);

            const displayText = merged.map((s) => s.text).join(" ");
            const filtered = filterStreamingText(displayText);

            // Always update streamingText with the filtered display text.
            // Single filler words ARE dropped at the head by the filter,
            // and multi-word filler continuations keep the remainder, so
            // the box should not blank mid-stream unless the backend
            // genuinely returns empty.
            console.log(
              "[Live Captions] streamingText set to:",
              JSON.stringify(filtered),
            );
            setStreamingText(filtered);
            setCaptionSegments(assignCaptionKeys(captionSegmentsFromText(displayText)));

            segmentsRef.current = merged;
            setStreamingSegments([...merged]);
          } else {
            // Fallback for models without timestamps
            if (text) {
              // Compute the filtered display here (the state updater below
              // must stay pure); captionSegmentsFromText filters internally
              // from the raw event text.
              const filtered = filterStreamingText(text);
              setStreamingText((prev) => {
                if (prev === text) {
                  console.log(
                    "[Live Captions] Text unchanged from previous — skipping update",
                  );
                  return prev;
                }
                console.log(
                  "[Live Captions] streamingText set to (fallback):",
                  JSON.stringify(filtered),
                );
                return filtered;
              });
              // Rebuilding segments for unchanged text is content-identical
              // (new array identity only), so this is safe on the skip path.
              setCaptionSegments(captionSegmentsFromText(text));
            }
          }
        },
      );
    };

    setup();

    return () => {
      unlisten?.();
    };
  }, []);

  // Listen for stream-text-event events from the backend's streaming pipeline.
  // These provide low-latency live captions with an append-only committed
  // prefix plus a volatile tentative suffix. The partial-transcription
  // listener above continues to serve as the 2.5s batch fallback.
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

        setStreamingText(filtered);
        // Word timings from the sherpa engine (present only when
        // voice-insert tokens are inactive — the Rust emit site omits
        // `words` in that case) are the authoritative segmentation;
        // otherwise diff-segment the strings as before.
        if (words && words.length > 0) {
          // Content keys: a backend revision of committed words re-cools
          // exactly the changed words (per-word remount), unchanged words
          // keep their keys.
          setCaptionSegments(assignCaptionKeys(buildCaptionSegmentsFromWords(words)));
        } else {
          setCaptionSegments(
            assignCaptionKeys(buildCaptionSegments(committed, tentative)),
          );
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

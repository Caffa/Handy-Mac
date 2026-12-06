// Pure decision helpers for how the live-captions model dropdown should
// represent the stored `live_captions_model` value relative to the
// streaming-capable option list. Kept framework-free so they can be tested
// with plain assertions (see liveCaptionsModelDisplay.test.ts).

export type StoredModelDisplay =
  | { kind: "main-model" } // stored "" → "Same as main transcription model"
  | { kind: "known-streaming"; modelId: string } // stored id is in the streaming list
  // Stored id not in the list, but the list is not authoritative yet
  // (still loading or failed to load) — keep the legacy placeholder.
  | { kind: "unresolved" }
  // Stored id absent from a fully-loaded streaming list: the saved model is
  // not streaming-capable (e.g. a batch-only Parakeet). Render it honestly.
  | { kind: "non-streaming"; modelId: string };

export function storedModelDisplay(
  currentModelId: string | undefined,
  streamingModelIds: readonly string[],
  listResolved: boolean,
): StoredModelDisplay {
  if (!currentModelId || currentModelId.length === 0) {
    return { kind: "main-model" };
  }
  if (streamingModelIds.includes(currentModelId)) {
    return { kind: "known-streaming", modelId: currentModelId };
  }
  if (!listResolved) {
    return { kind: "unresolved" };
  }
  return { kind: "non-streaming", modelId: currentModelId };
}

// Label for a stored model id that is not streaming-capable: show the id
// itself, explicitly marked, instead of silently swapping in a default
// streaming model (which made the dropdown misreport the active model).
export function nonStreamingModelLabel(
  modelId: string,
  translate: (key: string) => string,
): string {
  return `${modelId} (${translate("settings.advanced.liveCaptions.nonStreamingModel")})`;
}

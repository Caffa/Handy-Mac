import assert from "node:assert/strict";
import {
  nonStreamingModelLabel,
  storedModelDisplay,
} from "./liveCaptionsModelDisplay";

// Empty stored value is the "Same as main transcription model" option.
{
  const display = storedModelDisplay("", ["moonshine-a"], true);
  assert.equal(display.kind, "main-model");
}

// Undefined (settings not loaded yet) behaves like the main-model selection.
{
  const display = storedModelDisplay(undefined, ["moonshine-a"], true);
  assert.equal(display.kind, "main-model");
}

// Stored id present in the streaming list is a known streaming model.
{
  const display = storedModelDisplay("moonshine-a", ["moonshine-a"], true);
  assert.deepEqual(display, {
    kind: "known-streaming",
    modelId: "moonshine-a",
  });
}

// Stored id missing while the list is still loading / failed: unresolved
// (the caller keeps its legacy placeholder instead of claiming non-streaming).
{
  const display = storedModelDisplay("parakeet-v3", [], false);
  assert.equal(display.kind, "unresolved");
}

// Stored id missing from a fully-loaded streaming list: it is not a
// streaming model and must be shown as such.
{
  const display = storedModelDisplay("parakeet-v3", ["moonshine-a"], true);
  assert.deepEqual(display, { kind: "non-streaming", modelId: "parakeet-v3" });
}

// The honest label names the stored id and carries the translated marker.
{
  const label = nonStreamingModelLabel("parakeet-v3", (key) =>
    key === "settings.advanced.liveCaptions.nonStreamingModel"
      ? "NOT STREAMING"
      : key,
  );
  assert.equal(label, "parakeet-v3 (NOT STREAMING)");
}

console.log("liveCaptionsModelDisplay: all assertions passed");

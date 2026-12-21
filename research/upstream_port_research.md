# Upstream Port Research Memo

## 1. Upstream Commits 9052b74c and f33718be (GGUF Compatibility)

### Commit 9052b74c: fix: treat cohere_v2 GGUFs as compatible
- **File touched:** `src-tauri/src/managers/model_capabilities.rs`
- **Patch:**
```diff
diff --git a/src-tauri/src/managers/model_capabilities.rs b/src-tauri/src/managers/model_capabilities.rs
index 84302964..81889b2c 100644
--- a/src-tauri/src/managers/model_capabilities.rs
+++ b/src-tauri/src/managers/model_capabilities.rs
@@ -34,6 +34,7 @@ pub const KNOWN_ARCHES: &[&str] = &[
     "voxtral_realtime",
     "cohere",
     "cohere_asr",
+    "cohere_v2",
     "canary",
     "canary_qwen",
     "moonshine",
```

### Commit f33718be: fix: treat granite_speech5_ctc GGUFs as compatible
- **File touched:** `src-tauri/src/managers/model_capabilities.rs`
- **Patch:**
```diff
diff --git a/src-tauri/src/managers/model_capabilities.rs b/src-tauri/src/managers/model_capabilities.rs
index a559a5ea..84302964 100644
--- a/src-tauri/src/managers/model_capabilities.rs
+++ b/src-tauri/src/managers/model_capabilities.rs
@@ -46,6 +46,7 @@ pub const KNOWN_ARCHES: &[&str] = &[
     "granite_speech_nar",
     "funasr_nano",
     "granite5_ctc",
+    "granite_speech5_ctc",
     "medasr",
     "moss",
     "sortformer",
@@ -257,6 +258,20 @@ mod tests {
         assert_eq!(probe.supports_translation, None);
     }
 
+    #[test]
+    fn granite_speech5_ctc_is_compatible() {
+        // The catalog calls this family `granite5_ctc`, but transcribe.cpp writes
+        // `granite_speech5_ctc` into the GGUF.
+        let meta = meta_with(vec![(
+            "general.architecture",
+            GgufValue::String("granite_speech5_ctc".into()),
+        )]);
+        assert_eq!(
+            CapabilityProbe::from_metadata(&meta).verdict,
+            Compatibility::Compatible
+        );
+    }
+
     #[test]
     fn unknown_arch_is_maybe_incompatible() {
         let meta = meta_with(vec![(
 ```

## 2. Upstream Commit fd913672 (Dependency Bump)

- **Commit:** fd9136726a43335ddb85d4536212df582c2a6f4a
- **Stat:**
```
 .nix/bun-lock-hash                 |    2 +-
 .nix/bun.nix                       |    6 +-
 bun.lock                           |    4 +-
 package.json                       |    2 +-
 src-tauri/Cargo.lock               |   12 +-
 src-tauri/Cargo.toml               |   12 +-
 src-tauri/src/catalog/catalog.json | 1642 +++++++++++++++++++++++++++++++-----
 src/lib/models/catalog.ts          |   11 +-
 8 files changed, 1460 insertions(+), 231 deletions(-)
```
- **Summary of changes:**
  - Bumped `transcribe-cpp` from 0.5.2 to 0.6.0 in:
    - `src-tauri/Cargo.toml` (all target-specific dependencies)
    - `src-tauri/Cargo.lock`
  - Bumped `@handy-computer/models` from 0.2.3 to 0.5.0 in:
    - `.nix/bun.nix`
    - `.nix/bun-lock-hash`
    - `bun.lock`
    - `package.json`
  - Updated `src-tauri/src/catalog/catalog.json`:
    - Set `transcribeCpp` version to "0.6.0"
    - Updated methodology fields (added `speedTradeErrorShare`, `errorOffsetPercent`, `instantWaitSeconds`, `worstLanguageWeight`, `streamingErrorDiscount`)
    - Added `englishPicks` section
    - Added two new Cohere Transcribe 2 models (full entries with files, revisions, etc.)
    - Updated numerous existing model entries to add `diarize: false` to capabilities and add `streaming`, `translation`, `timestampGranularities`, `maxAudioSeconds`, `longFormStrategy` fields
    - Added results for the new Cohere models
  - Updated `src/lib/models/catalog.ts`:
    - Imported `bestScore`
    - Modified `rankFor` function to use `bestScore` and track `worst` error separately

## 3. Fork's Current Pins

### transcribe-cpp
- **Location:** `src-tauri/Cargo.toml`
- **Version:** `0.5.2` (appears in multiple target sections and the default)
- **Confirmation:** `src-tauri/Cargo.lock` shows `transcribe-cpp = { version = "0.5.2", ... }` and corresponding `transcribe-cpp-sys` and `transcribe-cpp-types` at 0.5.2

### @handy-computer/models
- **Search results:** No references found in:
  - `package.json`
  - `bun.lock`
  - `.nix/bun.nix`
  - `.nix/bun-lock-hash`
- **Conclusion:** The fork does **not** have the `@handy-computer/models` dependency at all.

### Version Comparison
- **transcribe-cpp:** Fork is at 0.5.2, upstream bumped to 0.6.0 → **0.0.4 versions behind**
- **@handy-computer/models:** Fork lacks the package entirely; upstream uses 0.5.0

## 4. Fork Equivalents of GGUF-Compat Code

The GGUF commits patch `src-tauri/src/managers/model_capabilities.rs`. The fork has the same file at the same path.

### Current KNOWN_ARCHES in fork:
```rust
pub const KNOWN_ARCHES: &[&str] = &[
    "whisper",
    "parakeet",
    "qwen3_asr",
    "voxtral",
    "voxtral_realtime",
    "cohere",
    "cohere_asr",
    "canary",
    "canary_qwen",
    "moonshine",
    "moonshine_streaming",
    "sensevoice",
    "gigaam",
    "granite",
    "granite_speech",
    "granite_nar",
    "granite_speech_nar",
    "funasr_nano",
    "medasr",
    "moss",
    "sortformer",
];
```
- **Missing:** `"cohere_v2"` and `"granite_speech5_ctc"`

### Current test module in fork:
```rust
#[cfg(test)]
mod tests {
    use super::super::gguf_meta::{GgufMetadata, GgufValue};
    use super::*;
    use std::collections::HashMap;

    fn meta_with(kvs: Vec<(&str, GgufValue)>) -> GgufMetadata {
        let mut kv = HashMap::new();
        for (k, v) in kvs {
            kv.insert(k.to_string(), v);
        }
        GgufMetadata { kv }
    }

    #[test]
    fn known_arch_is_compatible_and_reads_caps() {
        // ... (same as upstream)
    }

    #[test]
    fn unknown_arch_is_maybe_incompatible() {
        // ... (same as upstream)
    }
}
```
- **Missing:** The `granite_speech5_ctc_is_compatible` test

**Verdict:** The fork has the same file structure and surrounding code. The patch would **apply cleanly** to the `KNOWN_ARCHES` array (just insert the two missing strings in alphabetical order). The test block would need to be added, but the test harness is present.

## 5. Overlap Check with Untouchable Dirty Files

Untouchable files:
- `src-tauri/src/overlay.rs`
- `src-tauri/src/transcription_coordinator.rs`
- `src-tauri/src/actions/router.rs`
- `.loki/hig-review.json`

### Files to be patched:
- **GGUF commits (9052b74c, f33718be):** `src-tauri/src/managers/model_capabilities.rs`
- **Dependency bump (fd913672):** 
  - `.nix/bun-lock-hash`
  - `.nix/bun.nix`
  - `bun.lock`
  - `package.json`
  - `src-tauri/Cargo.lock`
  - `src-tauri/Cargo.toml`
  - `src-tauri/src/catalog/catalog.json`
  - `src/lib/models/catalog.ts`

**Conclusion:** None of the target files overlap with the untouchable dirty files. There is **no risk of entangling** with uncommitted changes in those specific files.

## 6. Prior Decisions

Search of:
- `/Users/caffae/Local-Projects-2026/Handy-Fork/UPSTREAM_SYNC.md`
- `/Users/caffae/Local-Projects-2026/Handy-Fork/RECURRING_BUGS_CHECKLIST.md`
- `/Users/caffae/Local-Projects-2026/Handy-Fork/research/README.md`

Keywords searched: `cohere`, `granite`, `GGUF`, `transcribe-cpp`, `models`

**Findings:**
- **UPSTREAM_SYNC.md** contains extensive history of transcribe-cpp bumps and GGUF-related work (e.g., VAD GGUF, ONNX-to-GGUF migration), but **no mention** of the specific commits `9052b74c` or `f33718be`.
- The file notes that `src-tauri/src/managers/model_capabilities.rs` (GGUF capability probing) and `src-tauri/src/managers/gguf_meta.rs` are already synced (marked ✅), but this refers to earlier syncs, not these two commits.
- No mentions of `cohere` or `granite` in the context of these specific GGUF compatibility fixes.
- No relevant entries in `RECURRING_BUGS_CHECKLIST.md` or `research/README.md`.

**Conclusion:** There is **no evidence** these commits/features were previously applied, deliberately skipped, or discussed in the tracked documents.

## 7. Model-Whitelist Regression Risk

Examined upstream history of `src-tauri/src/managers/model_capabilities.rs` in range `81acb85c..da0efb5e` (current upstream HEAD):

```
git log upstream/main --oneline -10 -- src-tauri/src/managers/model_capabilities.rs
9052b74c fix: treat cohere_v2 GGUFs as compatible
f33718be fix: treat granite_speech5_ctc GGUFs as compatible (#2633)
93c9ee05 catalog from @handy-computer/models package (#2299)
afbf44cd transcribe.cpp 0.2.0 (#1924)
31d8fc24 introduce transcribe.cpp (#1529)
```

**Conclusion:** The two commits we are porting are the **most recent changes** to this file in the specified range. There are **no intermediate commits** touching the same file that would create regression risk or additional context to consider.

---
**Summary:** The fork lacks the GGUF compatibility additions for `cohere_v2` and `granite_speech5_ctc` and is behind on transcribe-cpp (0.5.2 vs 0.6.0) and missing the `@handy-computer.models` package entirely. The required changes are isolated to non-overlapping files and appear to be clean ports.
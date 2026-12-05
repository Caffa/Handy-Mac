#!/usr/bin/env bash
# Fetch sherpa-onnx streaming test assets (Kroko EN Zipformer + English test WAV)
# for the env-gated integration spike: src-tauri/tests/sherpa_spike.rs
#
# Usage: ./scripts/fetch-sherpa-test-assets.sh   (from the repo root or anywhere)
#
# Downloads into tmp/sherpa-kroko/ and verifies every file's sha256 against the
# values pinned below (computed from the HuggingFace files on 2026-12-05 when
# this script was authored; sizes cross-checked against
# research/sherpa-onnx-api-and-models.md §3.1).
#
# Model: csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06 (HF).
#   encoder.onnx 70,092,599 B · decoder.onnx 617,488 B · joiner.onnx 336,817 B
#   tokens.txt 6,310 B — all fp32 (no int8 variant exists in this repackage).
#
# Test WAV choice: test_wavs/0.wav from the SAME Kroko repo (184,608 B,
# 24 kHz mono 16-bit PCM). It is short public English speech ("Ask not what
# your country can do for you — ask what you can do for your country") hosted
# by the k2-fsa maintainer account, and it is the exact file the research doc's
# CLI spot-check transcribed, so the expected transcript is known.
#
# Set and exported by callers of the spike:
#   HANDY_SHERPA_MODEL_DIR=tmp/sherpa-kroko HANDY_SHERPA_TEST_WAV=tmp/sherpa-kroko/test_wavs/0.wav \
#   cargo test --test sherpa_spike   (from src-tauri/)

set -euo pipefail

DEST="${1:-tmp/sherpa-kroko}"
BASE="https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-kroko-2025-08-06/resolve/main"

# sha256 pins (see comment above).
ENCODER_SHA256="d4881c57449d581e0770fd53fa66c2fdc6cd167d92ece7c715e603defc96d9d4"
DECODER_SHA256="455ba38466fce8d5a57e7db68a323b684079ca4d9e1dd93a740d9b2429aae3b1"
JOINER_SHA256="d406f616736350e2a7df3e39398b78eb2fc1a2ca6973a19d3853fa3227e25b52"
TOKENS_SHA256="396dbeb5f4858875690716084f54e90d339679d0ba3e6b5b584f3d7589254d2d"
WAV_SHA256="148b936b43ce7c546a866e64da059f0458aee2d65e617f16e9d94f06e8d99ed6"

fetch_and_verify() {
  local url="$1" out="$2" expected="$3"
  local dir
  dir="$(dirname "$out")"
  mkdir -p "$dir"
  if [[ -f "$out" ]] && echo "$expected  $out" | shasum -a 256 -c - >/dev/null 2>&1; then
    echo "OK (cached)  $out"
    return
  fi
  echo "Fetching $url"
  curl -sL --fail -o "$out" "$url"
  if ! echo "$expected  $out" | shasum -a 256 -c -; then
    echo "FATAL: sha256 mismatch for $out" >&2
    rm -f "$out"
    exit 1
  fi
  echo "OK           $out"
}

fetch_and_verify "$BASE/encoder.onnx" "$DEST/encoder.onnx" "$ENCODER_SHA256"
fetch_and_verify "$BASE/decoder.onnx" "$DEST/decoder.onnx" "$DECODER_SHA256"
fetch_and_verify "$BASE/joiner.onnx" "$DEST/joiner.onnx" "$JOINER_SHA256"
fetch_and_verify "$BASE/tokens.txt" "$DEST/tokens.txt" "$TOKENS_SHA256"
fetch_and_verify "$BASE/test_wavs/0.wav" "$DEST/test_wavs/0.wav" "$WAV_SHA256"

echo
echo "Assets ready. Run the spike from src-tauri/:"
echo "  HANDY_SHERPA_MODEL_DIR=../$DEST HANDY_SHERPA_TEST_WAV=../$DEST/test_wavs/0.wav \\"
echo "    cargo test --test sherpa_spike -- --nocapture"

// Unit tests for `resolve_model_file` — pure path logic, no ONNX model
// needed. Included from engine.rs (repo precedent: `include!`-style test
// modules). Covers the canonical fast path, the unique-prefix fallback for
// epoch-named HF files (the Zipformer EN 320 ms model landmine), the
// no-fallback rule for tokens.txt, and the ambiguity guard.

use super::resolve_model_file;

use std::fs;

/// A scratch bundle dir that is deleted when the guard drops.
struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "handy-resolve-test-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

use std::path::PathBuf;

#[test]
fn canonical_name_wins_when_present() {
    let dir = TempDir::new("canonical");
    fs::write(dir.0.join("encoder.onnx"), b"x").unwrap();
    let resolved = resolve_model_file(&dir.0, "encoder.onnx").unwrap();
    assert_eq!(resolved, dir.0.join("encoder.onnx"));
}

#[test]
fn epoch_named_fallback_resolves_unique_prefix_match() {
    // The 2023-06-26 zipformer layout: long epoch-named files, no
    // canonical names. The registry downloads exactly these, so the match
    // is unique.
    let dir = TempDir::new("epoch");
    fs::write(
        dir.0
            .join("encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx"),
        b"e",
    )
    .unwrap();
    fs::write(
        dir.0.join("decoder-epoch-99-avg-1-chunk-16-left-128.onnx"),
        b"d",
    )
    .unwrap();
    fs::write(
        dir.0.join("joiner-epoch-99-avg-1-chunk-16-left-128.onnx"),
        b"j",
    )
    .unwrap();
    fs::write(dir.0.join("tokens.txt"), b"t").unwrap();

    assert_eq!(
        resolve_model_file(&dir.0, "encoder.onnx").unwrap(),
        dir.0.join("encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx")
    );
    assert_eq!(
        resolve_model_file(&dir.0, "decoder.onnx").unwrap(),
        dir.0.join("decoder-epoch-99-avg-1-chunk-16-left-128.onnx")
    );
    assert_eq!(
        resolve_model_file(&dir.0, "joiner.onnx").unwrap(),
        dir.0.join("joiner-epoch-99-avg-1-chunk-16-left-128.onnx")
    );
    assert_eq!(
        resolve_model_file(&dir.0, "tokens.txt").unwrap(),
        dir.0.join("tokens.txt")
    );
}

#[test]
fn tokens_txt_has_no_prefix_fallback() {
    // tokens.txt is exact in every supported repo; a prefix fallback could
    // grab a tokenizer variant, so a missing exact file stays an error.
    let dir = TempDir::new("tokens");
    fs::write(dir.0.join("tokens.backup.txt"), b"x").unwrap();
    assert!(resolve_model_file(&dir.0, "tokens.txt").is_err());
}

#[test]
fn ambiguous_prefix_match_is_an_error() {
    // Two encoders in the dir (e.g. int8 + fp32 variants downloaded by
    // another tool): never guess.
    let dir = TempDir::new("ambiguous");
    fs::write(dir.0.join("encoder-a.onnx"), b"1").unwrap();
    fs::write(dir.0.join("encoder-b.onnx"), b"2").unwrap();
    let err = resolve_model_file(&dir.0, "encoder.onnx").unwrap_err();
    assert!(
        err.to_string().contains("no unique"),
        "error should name the ambiguity: {err}"
    );
}

#[test]
fn missing_file_is_an_error_naming_the_canonical() {
    let dir = TempDir::new("missing");
    let err = resolve_model_file(&dir.0, "encoder.onnx").unwrap_err();
    assert!(
        err.to_string().contains("encoder.onnx"),
        "error should name the canonical file: {err}"
    );
    // The fallback only applies to .onnx files.
    fs::write(dir.0.join("encoder-epoch-99.int8.onnx"), b"x").unwrap();
    assert!(resolve_model_file(&dir.0, "encoder.bin").is_err());
}

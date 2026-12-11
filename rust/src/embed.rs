//! Embed nepenthe metadata in a lockfile's leading comments.
//!
//! A `rattler_lock` lockfile is a typed document: parsing it into rattler's
//! structs and re-rendering **discards comments and unknown keys**, so metadata
//! cannot live *inside* the lock structure and survive a round-trip. Instead,
//! nepenthe bands its metadata **around** the lock — as leading YAML comment
//! lines that nepenthe writes after rendering and reads before handing the bytes
//! to a foreign parser. Leading comments are valid YAML, so the banded file is
//! still a valid `pixi.lock` that pixi/rattler read (they ignore the comment).
//!
//! The band is the **portable** half of manifest embedding: it travels with a
//! bare lock *file*, with no registry. The registry sidecar
//! ([`Registry::pull_manifest`](crate::registry::Registry::pull_manifest)) is
//! the other half — deduped and pristine, but registry-only.
//!
//! The one caveat: a foreign tool that *re-renders* the lock (e.g. pixi
//! rewriting it) strips the band, since it isn't part of the lock structure.
//! For an immutable, nepenthe-published lock this is fine.
//!
//! The manifest is encoded as one line: gzip → base64 → a `nepenthe:manifest`
//! comment, keeping the band compact even for large manifests.

use std::fmt;
use std::io::{Read, Write};

use base64::prelude::{Engine, BASE64_STANDARD};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;

/// The full comment prefix for an embedded, gzip+base64-encoded manifest.
pub const MANIFEST_BAND_PREFIX: &str = "# nepenthe:manifest+gzip+b64://";

/// The full comment prefix for an embedded, gzip+base64-encoded patches record.
pub const PATCHES_BAND_PREFIX: &str = "# nepenthe:patches+gzip+b64://";

/// The common prefix of every nepenthe comment band line, used when stripping.
const BAND_LINE_PREFIX: &str = "# nepenthe:";

/// Errors raised while encoding or decoding an embedded band.
#[derive(Debug)]
pub enum EmbedError {
    /// gzip compression or decompression failed.
    Compression(std::io::Error),
    /// The base64 payload could not be decoded.
    Base64(base64::DecodeError),
    /// The decoded bytes were not valid UTF-8.
    Utf8(std::str::Utf8Error),
}

impl fmt::Display for EmbedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmbedError::Compression(e) => {
                write!(f, "embedded manifest (de)compression failed: {e}")
            }
            EmbedError::Base64(e) => write!(f, "embedded manifest is not valid base64: {e}"),
            EmbedError::Utf8(e) => write!(f, "embedded manifest is not valid UTF-8: {e}"),
        }
    }
}

impl std::error::Error for EmbedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            EmbedError::Compression(e) => Some(e),
            EmbedError::Base64(e) => Some(e),
            EmbedError::Utf8(e) => Some(e),
        }
    }
}

/// Encode `text` into a single comment-band line starting with `prefix`
/// (without a trailing newline): gzip, then base64.
fn encode_band(prefix: &str, text: &str) -> Result<String, EmbedError> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(text.as_bytes())
        .map_err(EmbedError::Compression)?;
    let compressed = encoder.finish().map_err(EmbedError::Compression)?;
    Ok(format!("{prefix}{}", BASE64_STANDARD.encode(compressed)))
}

/// Decode the payload of a comment-band line (the line should start with
/// `prefix`).
fn decode_band(prefix: &str, line: &str) -> Result<String, EmbedError> {
    let payload = line.trim_end();
    let payload = payload.strip_prefix(prefix).unwrap_or(payload).trim();
    let compressed = BASE64_STANDARD
        .decode(payload)
        .map_err(EmbedError::Base64)?;
    let mut decoder = GzDecoder::new(&compressed[..]);
    let mut bytes = Vec::new();
    decoder
        .read_to_end(&mut bytes)
        .map_err(EmbedError::Compression)?;
    std::str::from_utf8(&bytes)
        .map(str::to_string)
        .map_err(EmbedError::Utf8)
}

/// Encode a manifest YAML string into a single lockfile comment-band line
/// (without a trailing newline).
pub fn encode_manifest_band(manifest_yaml: &str) -> Result<String, EmbedError> {
    encode_band(MANIFEST_BAND_PREFIX, manifest_yaml)
}

/// Decode a manifest from a single comment-band line (the line must start with
/// [`MANIFEST_BAND_PREFIX`]).
#[cfg(test)]
fn decode_manifest_band(line: &str) -> Result<String, EmbedError> {
    decode_band(MANIFEST_BAND_PREFIX, line)
}

/// Find the first line starting with `prefix` and return it with leading
/// whitespace trimmed.
fn find_band_line<'a>(lock_text: &'a str, prefix: &str) -> Option<&'a str> {
    lock_text
        .lines()
        .map(str::trim_start)
        .find(|line| line.starts_with(prefix))
}

/// Remove every line starting with `prefix`, leaving other lines untouched.
fn remove_band_lines(lock_text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(lock_text.len());
    for line in lock_text.lines() {
        if line.trim_start().starts_with(prefix) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Place `manifest_line` then `patches_line` ahead of `rest`, replacing any
/// existing line for either prefix.
fn assemble(manifest_line: Option<&str>, patches_line: Option<&str>, rest: &str) -> String {
    let mut out = String::with_capacity(rest.len() + 256);
    for line in [manifest_line, patches_line].into_iter().flatten() {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(rest);
    out
}

fn extract_band(lock_bytes: &[u8], prefix: &str) -> Result<Option<String>, EmbedError> {
    let text = match std::str::from_utf8(lock_bytes) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    match find_band_line(text, prefix) {
        Some(line) => decode_band(prefix, line).map(Some),
        None => Ok(None),
    }
}

/// Band `manifest_yaml` onto rendered `lock_text`: prepend the manifest comment
/// line. An existing manifest band is replaced, so re-banding is idempotent;
/// other nepenthe bands (such as patches) are kept.
pub fn embed_manifest(lock_text: &str, manifest_yaml: &str) -> Result<String, EmbedError> {
    let band = encode_manifest_band(manifest_yaml)?;
    let patches = find_band_line(lock_text, PATCHES_BAND_PREFIX);
    let rest = remove_band_lines(
        &remove_band_lines(lock_text, MANIFEST_BAND_PREFIX),
        PATCHES_BAND_PREFIX,
    );
    Ok(assemble(Some(&band), patches, &rest))
}

/// Band `patches_yaml` onto `lock_text`: the patches comment line goes after
/// the manifest line, if any. An existing patches band is replaced; other
/// nepenthe bands are kept.
pub fn embed_patches(lock_text: &str, patches_yaml: &str) -> Result<String, EmbedError> {
    let band = encode_band(PATCHES_BAND_PREFIX, patches_yaml)?;
    let manifest = find_band_line(lock_text, MANIFEST_BAND_PREFIX);
    let rest = remove_band_lines(
        &remove_band_lines(lock_text, MANIFEST_BAND_PREFIX),
        PATCHES_BAND_PREFIX,
    );
    Ok(assemble(manifest, Some(&band), &rest))
}

/// Extract and decode the manifest embedded in `lock_bytes`, if any. Returns
/// `Ok(None)` when no nepenthe manifest band is present.
pub fn extract_manifest(lock_bytes: &[u8]) -> Result<Option<String>, EmbedError> {
    extract_band(lock_bytes, MANIFEST_BAND_PREFIX)
}

/// The raw manifest band line of `lock_bytes`, if any, without decoding it.
pub(crate) fn manifest_band_line(lock_bytes: &[u8]) -> Option<&str> {
    find_band_line(std::str::from_utf8(lock_bytes).ok()?, MANIFEST_BAND_PREFIX)
}

/// Extract and decode the patches record embedded in `lock_bytes`, if any.
/// Returns `Ok(None)` when no patches band is present.
pub fn extract_patches(lock_bytes: &[u8]) -> Result<Option<String>, EmbedError> {
    extract_band(lock_bytes, PATCHES_BAND_PREFIX)
}

/// Remove any nepenthe comment-band lines from `lock_bytes`, returning clean
/// lock bytes that contain only the `rattler_lock` document.
pub fn strip_band(lock_bytes: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(lock_bytes) {
        Ok(text) => strip_band_str(text).into_bytes(),
        Err(_) => lock_bytes.to_vec(),
    }
}

fn strip_band_str(lock_text: &str) -> String {
    let mut out = String::with_capacity(lock_text.len());
    for line in lock_text.lines() {
        if line.trim_start().starts_with(BAND_LINE_PREFIX) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str =
        "project:\n  name: demo\n  channels: [conda-forge]\ndependencies:\n  - numpy >=2\n";
    const LOCK: &str = "version: 7\nplatforms:\n- name: linux-64\nenvironments:\n  app: {}\n";

    #[test]
    fn band_round_trips_a_manifest() {
        let band = encode_manifest_band(MANIFEST).unwrap();
        assert!(band.starts_with(MANIFEST_BAND_PREFIX));
        assert_eq!(decode_manifest_band(&band).unwrap(), MANIFEST);
    }

    #[test]
    fn embed_then_extract_recovers_manifest() {
        let banded = embed_manifest(LOCK, MANIFEST).unwrap();
        // The band is the first line; the lock body follows unchanged.
        assert!(banded.starts_with(MANIFEST_BAND_PREFIX));
        assert!(banded.contains("version: 7"));
        assert_eq!(
            extract_manifest(banded.as_bytes()).unwrap().as_deref(),
            Some(MANIFEST)
        );
    }

    #[test]
    fn strip_band_yields_clean_lock() {
        let banded = embed_manifest(LOCK, MANIFEST).unwrap();
        let clean = strip_band(banded.as_bytes());
        let clean_str = std::str::from_utf8(&clean).unwrap();
        assert!(!clean_str.contains("nepenthe:manifest"));
        assert!(clean_str.contains("version: 7"));
        // Stripping a banded lock leaves the original document.
        assert_eq!(extract_manifest(&clean).unwrap(), None);
    }

    #[test]
    fn re_embedding_replaces_the_existing_band() {
        let once = embed_manifest(LOCK, MANIFEST).unwrap();
        let twice = embed_manifest(&once, "project:\n  name: other\n").unwrap();
        // Exactly one band line remains.
        let bands = twice
            .lines()
            .filter(|l| l.starts_with(MANIFEST_BAND_PREFIX))
            .count();
        assert_eq!(bands, 1);
        assert_eq!(
            extract_manifest(twice.as_bytes()).unwrap().as_deref(),
            Some("project:\n  name: other\n")
        );
    }

    #[test]
    fn extract_returns_none_without_a_band() {
        assert_eq!(extract_manifest(LOCK.as_bytes()).unwrap(), None);
        // Non-UTF8 input is tolerated (no band, no error).
        assert_eq!(extract_manifest(&[0xff, 0xfe, 0x00]).unwrap(), None);
    }

    const PATCHES: &str = "applied:\n- id: fix-a\n";

    #[test]
    fn embed_patches_keeps_manifest_band() {
        let with_manifest = embed_manifest(LOCK, MANIFEST).unwrap();
        let both = embed_patches(&with_manifest, PATCHES).unwrap();
        assert_eq!(
            extract_manifest(both.as_bytes()).unwrap().as_deref(),
            Some(MANIFEST)
        );
        assert_eq!(
            extract_patches(both.as_bytes()).unwrap().as_deref(),
            Some(PATCHES)
        );
        let lines: Vec<&str> = both.lines().collect();
        assert!(lines[0].starts_with(MANIFEST_BAND_PREFIX));
        assert!(lines[1].starts_with(PATCHES_BAND_PREFIX));
        assert!(both.contains("version: 7"));
    }

    #[test]
    fn embed_manifest_keeps_patches_band() {
        let with_patches = embed_patches(LOCK, PATCHES).unwrap();
        let both = embed_manifest(&with_patches, MANIFEST).unwrap();
        assert_eq!(
            extract_manifest(both.as_bytes()).unwrap().as_deref(),
            Some(MANIFEST)
        );
        assert_eq!(
            extract_patches(both.as_bytes()).unwrap().as_deref(),
            Some(PATCHES)
        );
        let lines: Vec<&str> = both.lines().collect();
        assert!(lines[0].starts_with(MANIFEST_BAND_PREFIX));
        assert!(lines[1].starts_with(PATCHES_BAND_PREFIX));
    }

    #[test]
    fn re_embedding_patches_replaces_only_patches_band() {
        let once = embed_manifest(LOCK, MANIFEST).unwrap();
        let once = embed_patches(&once, PATCHES).unwrap();
        let twice = embed_patches(&once, "applied: []\n").unwrap();
        let count = |prefix: &str| twice.lines().filter(|l| l.starts_with(prefix)).count();
        assert_eq!(count(PATCHES_BAND_PREFIX), 1);
        assert_eq!(count(MANIFEST_BAND_PREFIX), 1);
        assert_eq!(
            extract_patches(twice.as_bytes()).unwrap().as_deref(),
            Some("applied: []\n")
        );
        assert_eq!(
            extract_manifest(twice.as_bytes()).unwrap().as_deref(),
            Some(MANIFEST)
        );
    }

    #[test]
    fn strip_band_removes_both() {
        let banded = embed_manifest(LOCK, MANIFEST).unwrap();
        let banded = embed_patches(&banded, PATCHES).unwrap();
        let clean = strip_band(banded.as_bytes());
        assert_eq!(std::str::from_utf8(&clean).unwrap(), LOCK);
        assert_eq!(extract_manifest(&clean).unwrap(), None);
        assert_eq!(extract_patches(&clean).unwrap(), None);
    }

    #[test]
    fn extract_patches_returns_none_without_a_band() {
        assert_eq!(extract_patches(LOCK.as_bytes()).unwrap(), None);
        assert_eq!(extract_patches(&[0xff, 0xfe, 0x00]).unwrap(), None);
    }
}

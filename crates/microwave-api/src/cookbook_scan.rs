//! Credential scanning of cookbook uploads with the embedded `trufflepig` rule
//! set.
//!
//! The scan runs when a cookbook version manifest is uploaded (HTTP and MCP
//! share [`crate::cookbooks::put_cookbook_version_object`]), after the manifest
//! checksums were validated and before the version is stored. On rejection,
//! checksums from the rejected manifest that no stored cookbook version or
//! cookbook artifact version references are released: their checksum row is
//! removed and the blob is deleted from the object store. Referenced checksums
//! stay. A versioned S3 bucket can still keep the deleted object as an old
//! version; object-lifecycle rules are outside this hook.
//!
//! Snapshot imports (`microwave-migrate`, `microwave-ctl import`, `knife ec
//! backup`) write rows directly into the metadata store and never reach this
//! hook, so `strict` cannot block a migration.

use crate::cookbooks::SEGMENTS;
use crate::error::object_store_failure;
use crate::{ApiError, AppState};
use microwave_config::CookbookScanMode;
use microwave_objectstore::{ObjectStore, ObjectStoreError};
use microwave_store::Org;
use serde_json::Value;
use std::io::Read;
use std::sync::Arc;

/// Label reported for findings inside the cookbook manifest JSON.
const MANIFEST_PATH: &str = "<manifest>";
/// Per-upload cap on individual warning log lines.
const MAX_LOGGED_HITS: usize = 10;
/// Per-rejection cap on findings listed in the error message.
const MAX_REPORTED_HITS: usize = 10;
/// Upper bound for the decompressed view of a gzip blob.
const MAX_GZIP_BYTES: u64 = 16 * 1024 * 1024;

/// One credential finding, without the matched secret bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScanHit {
    /// Manifest path of the scanned file, or `<manifest>`.
    pub(crate) path: String,
    /// Detector id from the rule set.
    pub(crate) detector: &'static str,
    /// Human-readable detector name.
    pub(crate) detector_name: &'static str,
    /// One-based line number inside the scanned bytes.
    pub(crate) line: usize,
}

/// Scan a cookbook version upload and apply the configured mode.
///
/// `off` returns immediately without reading any blob. `warning` logs findings
/// and accepts the upload. `strict` rejects it with `400`.
///
/// # Errors
///
/// Returns `500` when a blob cannot be read from the object store or the
/// manifest cannot be serialized, and `400` when `strict` mode finds at least
/// one credential.
pub(crate) async fn scan_cookbook_upload(
    state: &AppState,
    org: &Org,
    name: &str,
    version: &str,
    manifest: &Value,
) -> Result<(), ApiError> {
    let mode = state.config.cookbook_scan.mode;
    if mode == CookbookScanMode::Off {
        return Ok(());
    }

    let files = cookbook_files(manifest);
    let manifest_bytes = serde_json::to_vec(manifest).map_err(|_| ApiError::internal())?;
    let object_store = Arc::clone(&state.object_store);
    let org_id = org.id.clone();
    let hits = tokio::task::spawn_blocking(move || {
        scan_upload(object_store.as_ref(), &org_id, &manifest_bytes, &files)
    })
    .await
    .map_err(|_| ApiError::internal())?
    .map_err(|error| {
        object_store_failure(
            &org.id,
            "cookbook_scan",
            error,
            "cookbook credential scan failed to read a blob",
        )
    })?;

    if hits.is_empty() {
        return Ok(());
    }

    match mode {
        CookbookScanMode::Off => Ok(()),
        CookbookScanMode::Warning => {
            log_warning(org, name, version, &hits);
            Ok(())
        }
        CookbookScanMode::Strict => {
            release_rejected_upload(state, org, manifest).await;
            Err(rejection(name, version, &hits))
        }
    }
}

/// Delete the checksum rows and blobs of a rejected upload that no stored
/// cookbook version or cookbook artifact version still references.
///
/// Cleanup is best-effort: the upload stays rejected with `400` even when the
/// store or object store fails to delete, and the failure is logged.
async fn release_rejected_upload(state: &AppState, org: &Org, manifest: &Value) {
    let checksums = crate::cookbooks::manifest_checksums(manifest);
    if checksums.is_empty() {
        return;
    }
    match state
        .store
        .release_unreferenced_checksums(&org.id, &checksums)
        .await
    {
        Ok(removed) => {
            if !removed.is_empty() {
                crate::cookbooks::delete_blobs(state, &org.id, &removed);
            }
        }
        Err(error) => {
            tracing::warn!(
                organization = %org.name,
                %error,
                "failed to release checksums of a rejected cookbook upload"
            );
        }
    }
}

/// Unique `(path, checksum)` pairs referenced by the manifest.
fn cookbook_files(manifest: &Value) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for segment in std::iter::once("all_files").chain(SEGMENTS) {
        let Some(entries) = manifest.get(segment).and_then(Value::as_array) else {
            continue;
        };
        for entry in entries {
            let Some(checksum) = entry.get("checksum").and_then(Value::as_str) else {
                continue;
            };
            let path = entry
                .get("path")
                .and_then(Value::as_str)
                .or_else(|| entry.get("name").and_then(Value::as_str))
                .unwrap_or(checksum);
            files.push((path.to_string(), checksum.to_string()));
        }
    }
    files.sort();
    files.dedup();
    files
}

fn scan_upload(
    object_store: &(dyn ObjectStore + Send + Sync),
    org_id: &str,
    manifest_bytes: &[u8],
    files: &[(String, String)],
) -> Result<Vec<ScanHit>, ObjectStoreError> {
    let mut hits = Vec::new();
    scan_bytes(&mut hits, MANIFEST_PATH, manifest_bytes);
    for (path, checksum) in files {
        let bytes = object_store.get(org_id, checksum)?;
        scan_blob(&mut hits, path, &bytes);
    }
    Ok(hits)
}

fn scan_blob(hits: &mut Vec<ScanHit>, path: &str, bytes: &[u8]) {
    scan_bytes(hits, path, bytes);
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut decompressed = Vec::new();
        let read = flate2::read::GzDecoder::new(bytes)
            .take(MAX_GZIP_BYTES)
            .read_to_end(&mut decompressed);
        if read.is_ok() && !decompressed.is_empty() {
            scan_bytes(hits, path, &decompressed);
        }
    }
}

fn scan_bytes(hits: &mut Vec<ScanHit>, path: &str, bytes: &[u8]) {
    for finding in trufflepig::scan(bytes) {
        let detector_name =
            trufflepig::detector(finding.detector).map_or(finding.detector, |info| info.name);
        hits.push(ScanHit {
            path: path.to_string(),
            detector: finding.detector,
            detector_name,
            line: line_number(bytes, finding.span().start),
        });
    }
}

#[expect(
    clippy::naive_bytecount,
    reason = "a one-line newline count is not worth another dependency"
)]
fn line_number(bytes: &[u8], offset: usize) -> usize {
    let end = offset.min(bytes.len());
    bytes[..end].iter().filter(|byte| **byte == b'\n').count() + 1
}

fn log_warning(org: &Org, name: &str, version: &str, hits: &[ScanHit]) {
    tracing::warn!(
        organization = %org.name,
        cookbook = %name,
        version = %version,
        findings = hits.len(),
        "cookbook upload contains potential credentials"
    );
    for hit in hits.iter().take(MAX_LOGGED_HITS) {
        tracing::warn!(
            organization = %org.name,
            cookbook = %name,
            version = %version,
            path = %hit.path,
            detector = %hit.detector,
            detector_name = %hit.detector_name,
            line = hit.line,
            "potential credential detected in cookbook upload"
        );
    }
    if hits.len() > MAX_LOGGED_HITS {
        tracing::warn!(
            organization = %org.name,
            cookbook = %name,
            version = %version,
            omitted = hits.len() - MAX_LOGGED_HITS,
            "additional credential findings omitted from the log"
        );
    }
}

fn rejection(name: &str, version: &str, hits: &[ScanHit]) -> ApiError {
    let mut listed: Vec<String> = hits
        .iter()
        .take(MAX_REPORTED_HITS)
        .map(|hit| format!("{} line {} ({})", hit.path, hit.line, hit.detector))
        .collect();
    let remaining = hits.len().saturating_sub(MAX_REPORTED_HITS);
    if remaining > 0 {
        listed.push(format!("{remaining} more"));
    }
    ApiError::bad_request(format!(
        "Cookbook {name} {version} rejected: potential credentials detected in {}",
        listed.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::{cookbook_files, line_number, rejection, ScanHit};
    use serde_json::json;

    #[test]
    fn cookbook_files_collects_paths_and_checksums_from_segments_and_all_files() {
        let manifest = json!({
            "metadata": { "version": "1.0.0" },
            "recipes": [{
                "name": "default.rb",
                "path": "recipes/default.rb",
                "checksum": "aaa",
                "specificity": "default"
            }],
            "all_files": [
                {
                    "name": "recipes/default.rb",
                    "path": "recipes/default.rb",
                    "checksum": "aaa",
                    "specificity": "default"
                },
                {
                    "name": "metadata.rb",
                    "path": "metadata.rb",
                    "checksum": "bbb",
                    "specificity": "default"
                }
            ]
        });
        assert_eq!(
            cookbook_files(&manifest),
            vec![
                ("metadata.rb".to_string(), "bbb".to_string()),
                ("recipes/default.rb".to_string(), "aaa".to_string()),
            ]
        );
    }

    #[test]
    fn line_number_is_one_based_and_counts_newlines() {
        let bytes = b"one\ntwo\nthree";
        assert_eq!(line_number(bytes, 0), 1);
        assert_eq!(line_number(bytes, 4), 2);
        assert_eq!(line_number(bytes, 8), 3);
        assert_eq!(line_number(bytes, bytes.len()), 3);
    }

    #[test]
    fn rejection_lists_path_line_and_detector_without_secret_bytes() {
        let hits = vec![ScanHit {
            path: "recipes/default.rb".to_string(),
            detector: "stripe",
            detector_name: "Stripe",
            line: 2,
        }];
        let error = rejection("apache", "1.0.0", &hits);
        assert_eq!(error.status, axum::http::StatusCode::BAD_REQUEST);
        assert!(error.message.contains("apache 1.0.0"), "{}", error.message);
        assert!(
            error.message.contains("recipes/default.rb line 2 (stripe)"),
            "{}",
            error.message
        );
    }
}

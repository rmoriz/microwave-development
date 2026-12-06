//! Tar/gzip migration archives: a snapshot plus local bookshelf blobs.
//!
//! The JSON snapshot remains the metadata contract. An archive is a transport
//! envelope with these members:
//!
//! * `snapshot.json` — the same versioned document written by the JSON export.
//! * `bookshelf/` — the local object-store tree (`organization-*/checksum-*`).
//! * `secrets/manifest.json` + `secrets/files/*` — optional, explicit
//!   private-key and certificate material collected only when the caller
//!   supplies [`PrivateKeyExportOptions`].
//!
//! Import extracts into a private staging directory before touching the live
//! database, bookshelf, or private files. Entry names are restricted to that
//! allowlist, and absolute paths, `..`, symlinks, hard links, and special
//! files are rejected. Archives are capped at one million entries.
//! Private destinations, parent directories, existing-file conflicts, and
//! empty-over-populated bookshelf replacements are checked, and private files
//! are staged, before the database transaction starts. Extracted private files
//! are always written mode `0600`; parent directories created by the importer
//! are mode `0700`.
//!
//! A live bookshelf path that is a symlink is moved aside as a symlink entry;
//! its target is never followed or modified.
//!
//! Archives only carry a *local* bookshelf directory. Microwave does not fetch
//! S3/Garage objects here: use bucket replication or `rclone`/`aws s3 sync`
//! for a non-local object store.

use crate::{
    export_postgres_with_options, export_with_options, import_database_with_compression,
    import_postgres_with_compression, read_snapshot, Compression, MigrateError, SecretExport,
    Snapshot, DATABASE_FILE,
};
use flate2::write::GzEncoder;
use flate2::Compression as GzipLevel;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tar::{Builder, Header};

/// Snapshot member name inside an archive.
pub const ARCHIVE_SNAPSHOT_ENTRY: &str = "snapshot.json";
/// Bookshelf member prefix inside an archive.
pub const ARCHIVE_BOOKSHELF_PREFIX: &str = "bookshelf";
/// Private material directory inside an archive.
pub const ARCHIVE_SECRETS_PREFIX: &str = "secrets";
/// Private material manifest inside an archive.
pub const ARCHIVE_SECRETS_MANIFEST: &str = "secrets/manifest.json";
/// Prefix for private material payload files.
pub const ARCHIVE_SECRETS_FILES_PREFIX: &str = "secrets/files";

const SECRETS_MANIFEST_FORMAT: &str = "microwave-migrate-private-files";
const SECRETS_MANIFEST_VERSION: u32 = 1;
const MAX_ARCHIVE_ENTRY_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 1_000_000;

/// Explicit data-directory filenames that may contain private material.
///
/// This is deliberately a fixed manifest, not a glob. Unknown files are never
/// read or archived.
const DATA_DIR_PRIVATE_FILES: &[&str] = &[
    "pivotal.pem",
    "pivotal.password",
    "objectstore.secret",
    "private-chef-secrets.json",
    "private_chef_secrets.json",
    "webui_priv.pem",
    "webui_pub.pem",
    "oc_id_priv.pem",
    "oc_id_pub.pem",
    "ocid_priv.pem",
    "ocid_pub.pem",
    "oc-id.pem",
    "oc_id.pem",
];

/// Export options for private key and certificate material.
///
/// The fields are explicit paths supplied by the caller. No directory glob is
/// performed, and an absent path is simply skipped.
#[derive(Debug, Clone, Default)]
pub struct PrivateKeyExportOptions {
    /// Data directory that contains the well-known `pivotal.*`,
    /// `objectstore.secret`, WebUI/oc-id, and `private-chef-secrets.json`
    /// files. Defaults to the archive's `data_dir` argument.
    pub data_dir: Option<PathBuf>,
    /// Configured `server.tls.cert_path` (may be a PEM chain bundle).
    pub tls_cert_path: Option<PathBuf>,
    /// Configured `server.tls.key_path`.
    pub tls_key_path: Option<PathBuf>,
}

/// Import options for private key and certificate material.
#[derive(Debug, Clone, Default)]
pub struct PrivateKeyImportOptions {
    /// Overwrite existing destination files. Without this, any existing key
    /// file aborts the import before the database is touched.
    pub force: bool,
    /// Restore every private file under this directory instead of resolving
    /// the configured data-dir/TLS destinations.
    pub secrets_dir: Option<PathBuf>,
    /// Target data directory for data-dir-relative files.
    pub data_dir: Option<PathBuf>,
    /// Target `server.tls.cert_path`.
    pub tls_cert_path: Option<PathBuf>,
    /// Target `server.tls.key_path`.
    pub tls_key_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SecretsManifest {
    format: String,
    version: u32,
    entries: Vec<SecretsManifestEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SecretsManifestEntry {
    kind: PrivateFileKind,
    archive_path: String,
    /// Source path as configured or as constructed under the source data dir.
    original_path: String,
    /// Safe path relative to the source data dir, for data-dir files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relative_path: Option<String>,
    /// Basename used for `--secrets-dir` restores.
    suggested_name: String,
    /// Source Unix mode. Extraction always writes private files as 0600.
    mode: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum PrivateFileKind {
    DataDir,
    TlsCertificate,
    TlsPrivateKey,
}

struct PrivateFile {
    kind: PrivateFileKind,
    original_path: String,
    relative_path: Option<String>,
    suggested_name: String,
    mode: u32,
    data: Vec<u8>,
}

struct ExtractedPrivateFile {
    entry: SecretsManifestEntry,
    staging_path: PathBuf,
}

struct PlannedPrivateFile {
    source: PathBuf,
    destination: PathBuf,
}

#[derive(Clone)]
struct StagedPrivateFile {
    temporary: PathBuf,
    destination: PathBuf,
    backup: Option<PathBuf>,
}

struct BookshelfSwap {
    target: PathBuf,
    backup: Option<PathBuf>,
}

/// Export a local SQLite data directory and its `bookshelf/` tree with
/// secrets redacted.
///
/// # Errors
///
/// Returns the [`crate::export_with_options`] failures, plus
/// [`MigrateError::Archive`] when the staging directory cannot be created or a
/// bookshelf entry is not a regular file or directory, and
/// [`MigrateError::Write`] when the archive cannot be written.
pub fn export_archive(data_dir: &Path, output: &Path) -> Result<(), MigrateError> {
    export_archive_with_options(data_dir, output, SecretExport::Omit)
}

/// Export a local SQLite data directory and its `bookshelf/` tree.
///
/// # Errors
///
/// Returns the [`crate::export_with_options`] failures, plus
/// [`MigrateError::Archive`] for an unusable staging directory or a bookshelf
/// entry that is not a regular file, and [`MigrateError::Write`] when the
/// archive cannot be written.
pub fn export_archive_with_options(
    data_dir: &Path,
    output: &Path,
    secrets: SecretExport,
) -> Result<(), MigrateError> {
    export_archive_with_private_keys(data_dir, output, secrets, None)
}

/// Export a local SQLite data directory with an explicit private-key manifest.
///
/// Passing `None` is identical to [`export_archive_with_options`] and never
/// reads private material.
///
/// # Errors
///
/// Returns the [`crate::export_with_options`] failures, plus
/// [`MigrateError::Archive`] for an unusable staging directory or a bookshelf
/// entry that is not a regular file, [`MigrateError::Read`] when a manifest
/// file cannot be read, and [`MigrateError::Write`] when the archive cannot be
/// written.
pub fn export_archive_with_private_keys(
    data_dir: &Path,
    output: &Path,
    secrets: SecretExport,
    private_keys: Option<&PrivateKeyExportOptions>,
) -> Result<(), MigrateError> {
    let scratch = tempfile::tempdir().map_err(|error| {
        MigrateError::Archive(format!(
            "failed to create snapshot staging directory: {error}"
        ))
    })?;
    let snapshot = scratch.path().join(ARCHIVE_SNAPSHOT_ENTRY);
    export_with_options(data_dir, &snapshot, secrets)?;
    let private_files = match private_keys {
        Some(options) => collect_private_files(data_dir, options)?,
        None => Vec::new(),
    };
    write_archive(
        output,
        &snapshot,
        Some(&data_dir.join(ARCHIVE_BOOKSHELF_PREFIX)),
        &private_files,
    )
}

/// Export a PostgreSQL metadata store plus a local bookshelf directory with
/// secrets redacted.
///
/// # Errors
///
/// Returns [`MigrateError::Archive`] when `bookshelf_dir` is not a directory,
/// the PostgreSQL export failures of
/// [`crate::export_postgres_with_options`], and [`MigrateError::Write`] when
/// the archive cannot be written.
pub fn export_archive_postgres(
    database_url: &str,
    bookshelf_dir: &Path,
    output: &Path,
) -> Result<(), MigrateError> {
    export_archive_postgres_with_options(database_url, bookshelf_dir, output, SecretExport::Omit)
}

/// Export a PostgreSQL metadata store plus a local bookshelf directory.
///
/// `bookshelf_dir` must point at the local object-store root (normally
/// `<data_dir>/bookshelf`). For S3- or Garage-backed deployments there is no
/// local tree to copy; replicate the bucket instead.
///
/// # Errors
///
/// Returns [`MigrateError::Archive`] when `bookshelf_dir` is not a directory,
/// the PostgreSQL export failures of
/// [`crate::export_postgres_with_options`], and [`MigrateError::Write`] when
/// the archive cannot be written.
pub fn export_archive_postgres_with_options(
    database_url: &str,
    bookshelf_dir: &Path,
    output: &Path,
    secrets: SecretExport,
) -> Result<(), MigrateError> {
    export_archive_postgres_with_private_keys(database_url, bookshelf_dir, output, secrets, None)
}

/// Export a PostgreSQL metadata store with an explicit private-key manifest.
///
/// # Errors
///
/// Returns [`MigrateError::Archive`] when `bookshelf_dir` is not a directory,
/// the PostgreSQL export failures of
/// [`crate::export_postgres_with_options`], [`MigrateError::Read`] when a
/// manifest file cannot be read, and [`MigrateError::Write`] when the archive
/// cannot be written.
pub fn export_archive_postgres_with_private_keys(
    database_url: &str,
    bookshelf_dir: &Path,
    output: &Path,
    secrets: SecretExport,
    private_keys: Option<&PrivateKeyExportOptions>,
) -> Result<(), MigrateError> {
    if !bookshelf_dir.is_dir() {
        return Err(MigrateError::Archive(format!(
            "bookshelf directory {} does not exist; archive export only copies a local bookshelf. \
             For S3/Garage, replicate the bucket with your object-store tooling instead",
            bookshelf_dir.display()
        )));
    }
    let default_data_dir = bookshelf_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let private_files = match private_keys {
        Some(options) => collect_private_files(default_data_dir, options)?,
        None => Vec::new(),
    };
    let scratch = tempfile::tempdir().map_err(|error| {
        MigrateError::Archive(format!(
            "failed to create snapshot staging directory: {error}"
        ))
    })?;
    let snapshot = scratch.path().join(ARCHIVE_SNAPSHOT_ENTRY);
    export_postgres_with_options(database_url, &snapshot, secrets)?;
    write_archive(output, &snapshot, Some(bookshelf_dir), &private_files)
}

fn collect_private_files(
    default_data_dir: &Path,
    options: &PrivateKeyExportOptions,
) -> Result<Vec<PrivateFile>, MigrateError> {
    let data_dir = options.data_dir.as_deref().unwrap_or(default_data_dir);
    let mut files = Vec::new();
    let mut seen: HashSet<(PrivateFileKind, PathBuf)> = HashSet::new();

    for name in DATA_DIR_PRIVATE_FILES {
        let path = data_dir.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(MigrateError::Read {
                    path: path.clone(),
                    source: error,
                })
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(MigrateError::Archive(format!(
                "refusing to archive symlinked private file {}; use an explicit regular file",
                path.display()
            )));
        }
        if !metadata.is_file() {
            return Err(MigrateError::Archive(format!(
                "private file {} is not a regular file",
                path.display()
            )));
        }
        add_private_file(
            &mut files,
            &mut seen,
            PrivateFileKind::DataDir,
            &path,
            Some(name.to_string()),
            &metadata,
        )?;
    }

    for (kind, path) in [
        (
            PrivateFileKind::TlsCertificate,
            options.tls_cert_path.as_ref(),
        ),
        (
            PrivateFileKind::TlsPrivateKey,
            options.tls_key_path.as_ref(),
        ),
    ] {
        let Some(path) = path else { continue };
        // TLS paths are explicit operator configuration, and deployments
        // commonly point them at managed symlinks (for example Let's Encrypt's
        // `live/current`). Follow those explicitly configured paths.
        let metadata = fs::metadata(path).map_err(|source| MigrateError::Read {
            path: path.clone(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(MigrateError::Archive(format!(
                "TLS material {} is not a regular file",
                path.display()
            )));
        }
        add_private_file(&mut files, &mut seen, kind, path, None, &metadata)?;
    }

    // `--secrets-dir` restores by suggested basename, so keep those unique
    // even when two source directories use the same file name.
    let mut used_names = HashSet::new();
    for private in &mut files {
        let original = private.suggested_name.clone();
        if used_names.insert(original.clone()) {
            continue;
        }
        let mut suffix = 2;
        loop {
            let candidate = format!("{suffix}-{original}");
            if used_names.insert(candidate.clone()) {
                private.suggested_name = candidate;
                break;
            }
            suffix += 1;
        }
    }

    Ok(files)
}

fn add_private_file(
    files: &mut Vec<PrivateFile>,
    seen: &mut HashSet<(PrivateFileKind, PathBuf)>,
    kind: PrivateFileKind,
    path: &Path,
    relative_path: Option<String>,
    metadata: &fs::Metadata,
) -> Result<(), MigrateError> {
    let canonical = fs::canonicalize(path).map_err(|source| MigrateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    // Key by kind, not only by source: --tls-cert and --tls-key may point at
    // the same combined PEM, and dropping the second entry would leave the
    // configured key path un-restored.
    if !seen.insert((kind, canonical)) {
        return Ok(());
    }
    let data = fs::read(path).map_err(|source| MigrateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o777
    };
    #[cfg(not(unix))]
    let mode = 0o600;
    let suggested_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(sanitize_private_name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "private-file".to_string());
    files.push(PrivateFile {
        kind,
        original_path: path.display().to_string(),
        relative_path,
        suggested_name,
        mode,
        data,
    });
    Ok(())
}

fn sanitize_private_name(name: &str) -> String {
    name.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Read only the snapshot envelope from an archive and report whether it
/// contains database secret values.
///
/// The CLI uses this to warn before a partial (`secrets_included: false`)
/// restore. It does not extract bookshelf or private material.
///
/// # Errors
///
/// Returns [`MigrateError::Read`] when the archive cannot be opened,
/// [`MigrateError::Archive`] when it is a truncated or oversized tar stream or
/// lacks `snapshot.json`, and [`MigrateError::InvalidJson`] when that member is
/// not a snapshot envelope.
pub fn archive_secrets_included(input: &Path) -> Result<bool, MigrateError> {
    let file = File::open(input).map_err(|source| MigrateError::Read {
        path: input.to_path_buf(),
        source,
    })?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let mut entry_count = 0_usize;
    for entry in archive.entries().map_err(archive_error)? {
        entry_count += 1;
        check_entry_count(entry_count)?;
        let mut entry = entry.map_err(archive_error)?;
        let path = entry.path().map_err(archive_error)?;
        if path == Path::new(ARCHIVE_SNAPSHOT_ENTRY) {
            let size = entry.header().size().map_err(archive_error)?;
            if size > MAX_ARCHIVE_ENTRY_BYTES {
                return Err(MigrateError::Archive(
                    "snapshot.json exceeds the archive entry size limit".into(),
                ));
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).map_err(archive_error)?;
            let snapshot: Snapshot = serde_json::from_slice(&bytes)?;
            return Ok(snapshot.secrets_included);
        }
    }
    Err(MigrateError::Archive(format!(
        "archive does not contain a {ARCHIVE_SNAPSHOT_ENTRY} file"
    )))
}

/// Import an archive into a local SQLite data directory using the default
/// serialized-object compression.
///
/// The archive is fully validated and extracted to staging first. The database
/// import then runs in one transaction, and the staged bookshelf replaces the
/// target `bookshelf/` only after that succeeds.
///
/// # Errors
///
/// Returns [`MigrateError::Write`] when the data directory or staging area
/// cannot be created, [`MigrateError::Archive`] for an unreadable, oversized,
/// unsafe, or incomplete archive, the
/// [`crate::import_database_with_compression`] failures, and
/// [`MigrateError::Read`] / [`MigrateError::Write`] from the bookshelf swap.
pub fn import_archive(data_dir: &Path, input: &Path) -> Result<(), MigrateError> {
    import_archive_with_compression(data_dir, input, Compression::default())
}

/// Import an archive into a local SQLite data directory.
///
/// # Errors
///
/// Returns the same variants as [`import_archive`].
pub fn import_archive_with_compression(
    data_dir: &Path,
    input: &Path,
    compression: Compression,
) -> Result<(), MigrateError> {
    import_archive_with_private_keys(
        data_dir,
        input,
        compression,
        &PrivateKeyImportOptions::default(),
    )
}

/// Import an archive into SQLite and restore any private key/certificate
/// material under the configured target paths or `secrets_dir`.
///
/// # Errors
///
/// Returns the [`import_archive`] failures, plus [`MigrateError::Archive`] when
/// a private destination is unsafe or conflicts with an existing file without
/// `force`, and [`MigrateError::Read`] / [`MigrateError::Write`] while staging
/// or committing private files.
pub fn import_archive_with_private_keys(
    data_dir: &Path,
    input: &Path,
    compression: Compression,
    private_keys: &PrivateKeyImportOptions,
) -> Result<(), MigrateError> {
    fs::create_dir_all(data_dir).map_err(|source| MigrateError::Write {
        path: data_dir.to_path_buf(),
        source,
    })?;
    let staging = tempfile::Builder::new()
        .prefix(".microwave-archive-import-")
        .tempdir_in(data_dir)
        .map_err(|error| {
            MigrateError::Archive(format!(
                "failed to create archive staging directory: {error}"
            ))
        })?;
    let extracted = extract_archive(input, staging.path())?;
    let bookshelf_target = data_dir.join(ARCHIVE_BOOKSHELF_PREFIX);
    // Resolve and check every private destination and the bookshelf
    // replacement before the database or live bookshelf is touched.
    let private_plan = plan_private_files(&extracted.secrets, data_dir, private_keys)?;
    preflight_bookshelf(
        extracted.bookshelf.as_deref(),
        &bookshelf_target,
        private_keys,
    )?;
    let staged_private = stage_private_files(&private_plan)?;

    if let Err(error) = import_database_with_compression(
        &data_dir.join(DATABASE_FILE),
        &extracted.snapshot_path,
        compression,
    ) {
        cleanup_staged_private_files(&staged_private);
        return Err(error);
    }

    let mut bookshelf_swap = None;
    if let Some(bookshelf) = extracted.bookshelf {
        match swap_bookshelf(&bookshelf, &bookshelf_target) {
            Ok(swap) => bookshelf_swap = Some(swap),
            Err(error) => {
                cleanup_staged_private_files(&staged_private);
                return Err(error);
            }
        }
    }

    if let Err(error) = commit_staged_private_files(staged_private, private_keys) {
        if let Some(swap) = bookshelf_swap {
            rollback_bookshelf_swap(swap);
        }
        return Err(error);
    }
    if let Some(swap) = bookshelf_swap {
        finalize_bookshelf_swap(swap);
    }
    Ok(())
}

/// Import an archive into PostgreSQL and restore its bookshelf tree using the
/// default serialized-object compression.
///
/// `bookshelf_dir` is the local object-store root to replace. A PostgreSQL
/// metadata export created from an S3/Garage deployment has no local blobs;
/// use bucket replication for those deployments.
///
/// # Errors
///
/// Returns [`MigrateError::Write`] when the parent directory or staging area
/// cannot be created, [`MigrateError::Archive`] for an unreadable, oversized,
/// unsafe, or incomplete archive, the
/// [`crate::import_postgres_with_compression`] failures, and
/// [`MigrateError::Read`] / [`MigrateError::Write`] from the bookshelf swap.
pub fn import_archive_postgres(
    database_url: &str,
    bookshelf_dir: &Path,
    input: &Path,
) -> Result<(), MigrateError> {
    import_archive_postgres_with_compression(
        database_url,
        bookshelf_dir,
        input,
        Compression::default(),
    )
}

/// Import an archive into PostgreSQL and restore its bookshelf tree.
///
/// # Errors
///
/// Returns the same variants as [`import_archive_postgres`].
pub fn import_archive_postgres_with_compression(
    database_url: &str,
    bookshelf_dir: &Path,
    input: &Path,
    compression: Compression,
) -> Result<(), MigrateError> {
    import_archive_postgres_with_private_keys(
        database_url,
        bookshelf_dir,
        input,
        compression,
        &PrivateKeyImportOptions::default(),
    )
}

/// Import an archive into PostgreSQL and restore private key/certificate
/// material under the configured target paths or `secrets_dir`.
///
/// # Errors
///
/// Returns the [`import_archive_postgres`] failures, plus
/// [`MigrateError::Archive`] when a private destination is unsafe or conflicts
/// with an existing file without `force`, and [`MigrateError::Read`] /
/// [`MigrateError::Write`] while staging or committing private files.
pub fn import_archive_postgres_with_private_keys(
    database_url: &str,
    bookshelf_dir: &Path,
    input: &Path,
    compression: Compression,
    private_keys: &PrivateKeyImportOptions,
) -> Result<(), MigrateError> {
    let parent = bookshelf_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let staging_root = parent.unwrap_or_else(|| Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix(".microwave-archive-import-")
        .tempdir_in(staging_root)
        .map_err(|error| {
            MigrateError::Archive(format!(
                "failed to create archive staging directory: {error}"
            ))
        })?;
    let default_data_dir = bookshelf_dir
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let extracted = extract_archive(input, staging.path())?;
    let private_plan = plan_private_files(&extracted.secrets, default_data_dir, private_keys)?;
    preflight_bookshelf(extracted.bookshelf.as_deref(), bookshelf_dir, private_keys)?;
    let staged_private = stage_private_files(&private_plan)?;

    if let Err(error) =
        import_postgres_with_compression(database_url, &extracted.snapshot_path, compression)
    {
        cleanup_staged_private_files(&staged_private);
        return Err(error);
    }

    let mut bookshelf_swap = None;
    if let Some(bookshelf) = extracted.bookshelf {
        match swap_bookshelf(&bookshelf, bookshelf_dir) {
            Ok(swap) => bookshelf_swap = Some(swap),
            Err(error) => {
                cleanup_staged_private_files(&staged_private);
                return Err(error);
            }
        }
    }

    if let Err(error) = commit_staged_private_files(staged_private, private_keys) {
        if let Some(swap) = bookshelf_swap {
            rollback_bookshelf_swap(swap);
        }
        return Err(error);
    }
    if let Some(swap) = bookshelf_swap {
        finalize_bookshelf_swap(swap);
    }
    Ok(())
}

struct ExtractedArchive {
    snapshot_path: PathBuf,
    bookshelf: Option<PathBuf>,
    secrets: Vec<ExtractedPrivateFile>,
}

/// Staging destinations for the members an archive may carry.
struct ArchiveStagingPaths {
    snapshot: PathBuf,
    bookshelf: PathBuf,
    secrets: PathBuf,
    secrets_manifest: PathBuf,
}

/// An archive member group the extractor tracks for its completeness checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ArchiveMember {
    Snapshot,
    Bookshelf,
    Secrets,
    Manifest,
}

/// What the extractor has seen so far while walking the archive.
#[derive(Default)]
struct ExtractionProgress {
    seen: HashSet<ArchiveMember>,
    total_bytes: u64,
    secret_staging_paths: Vec<PathBuf>,
}

fn extract_archive(input: &Path, staging: &Path) -> Result<ExtractedArchive, MigrateError> {
    let file = File::open(input).map_err(|source| MigrateError::Read {
        path: input.to_path_buf(),
        source,
    })?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);
    let paths = ArchiveStagingPaths {
        snapshot: staging.join(ARCHIVE_SNAPSHOT_ENTRY),
        bookshelf: staging.join(ARCHIVE_BOOKSHELF_PREFIX),
        secrets: staging.join(ARCHIVE_SECRETS_PREFIX),
        secrets_manifest: staging.join(ARCHIVE_SECRETS_MANIFEST),
    };
    let mut progress = ExtractionProgress::default();
    let mut entry_count = 0_usize;

    let entries = archive.entries().map_err(archive_error)?;
    for entry in entries {
        entry_count += 1;
        check_entry_count(entry_count)?;
        let mut entry = entry.map_err(archive_error)?;
        let path = allowed_entry_path(&entry)?;
        extract_entry(&mut entry, &path, staging, &paths, &mut progress)?;
    }

    finish_extraction(staging, &paths, &progress)
}

/// Reject an entry whose name or type is outside the archive allowlist.
fn allowed_entry_path<R: Read>(entry: &tar::Entry<'_, R>) -> Result<PathBuf, MigrateError> {
    let raw_path = entry.path().map_err(archive_error)?.into_owned();
    let path = safe_archive_path(&raw_path).ok_or_else(|| {
        MigrateError::Archive(format!(
            "rejected archive entry {:?}: absolute paths, '..', and empty names are not allowed",
            raw_path.display()
        ))
    })?;
    let entry_type = entry.header().entry_type();
    if !(entry_type.is_file() || entry_type.is_dir()) {
        return Err(MigrateError::Archive(format!(
            "rejected archive entry {:?}: only regular files and directories are allowed \
             (symlinks, hard links, and special files are not)",
            path.display()
        )));
    }

    let is_snapshot = path == Path::new(ARCHIVE_SNAPSHOT_ENTRY);
    let is_bookshelf_root = path == Path::new(ARCHIVE_BOOKSHELF_PREFIX);
    let is_bookshelf_member = path.starts_with(ARCHIVE_BOOKSHELF_PREFIX) && !is_bookshelf_root;
    let is_secrets_root = path == Path::new(ARCHIVE_SECRETS_PREFIX);
    let is_secrets_files_root = path == Path::new(ARCHIVE_SECRETS_FILES_PREFIX);
    let is_manifest = path == Path::new(ARCHIVE_SECRETS_MANIFEST);
    let is_secret_member = path.starts_with(ARCHIVE_SECRETS_FILES_PREFIX) && !is_secrets_files_root;
    let allowed = is_snapshot
        || is_bookshelf_root
        || is_bookshelf_member
        || is_secrets_root
        || is_secrets_files_root
        || is_manifest
        || is_secret_member;
    if !allowed {
        return Err(MigrateError::Archive(format!(
            "rejected archive entry {:?}: only {ARCHIVE_SNAPSHOT_ENTRY}, \
             {ARCHIVE_BOOKSHELF_PREFIX}/, and {ARCHIVE_SECRETS_PREFIX}/ are allowed",
            path.display()
        )));
    }
    Ok(path)
}

/// Extract one allowlisted archive entry into `staging`.
fn extract_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &Path,
    staging: &Path,
    paths: &ArchiveStagingPaths,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    if path == Path::new(ARCHIVE_SNAPSHOT_ENTRY) {
        return extract_snapshot_entry(entry, path, &paths.snapshot, progress);
    }
    if path == Path::new(ARCHIVE_BOOKSHELF_PREFIX) {
        return extract_bookshelf_root_entry(entry, &paths.bookshelf, progress);
    }
    if path.starts_with(ARCHIVE_BOOKSHELF_PREFIX) {
        return extract_bookshelf_member(entry, path, &paths.bookshelf, progress);
    }
    if path == Path::new(ARCHIVE_SECRETS_PREFIX) || path == Path::new(ARCHIVE_SECRETS_FILES_PREFIX)
    {
        return extract_secrets_dir_entry(entry, path, staging, &paths.secrets, progress);
    }
    if path == Path::new(ARCHIVE_SECRETS_MANIFEST) {
        return extract_manifest_entry(entry, path, &paths.secrets_manifest, progress);
    }
    extract_secret_payload(entry, path, staging, progress)
}

/// Write one entry to a new file, mapping I/O failures to [`MigrateError::Write`].
fn write_entry<R: Read>(entry: &mut R, destination: &Path) -> Result<(), MigrateError> {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source| MigrateError::Write {
            path: destination.to_path_buf(),
            source,
        })?;
    std::io::copy(entry, &mut output).map_err(|source| MigrateError::Write {
        path: destination.to_path_buf(),
        source,
    })?;
    output.flush().map_err(|source| MigrateError::Write {
        path: destination.to_path_buf(),
        source,
    })
}

fn extract_snapshot_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &Path,
    destination: &Path,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    if progress.seen.contains(&ArchiveMember::Snapshot) || entry.header().entry_type().is_dir() {
        return Err(MigrateError::Archive(
            "archive contains more than one snapshot.json or a directory named snapshot.json"
                .into(),
        ));
    }
    progress.seen.insert(ArchiveMember::Snapshot);
    let size = entry.header().size().map_err(archive_error)?;
    check_entry_size(size, &mut progress.total_bytes, path)?;
    write_entry(entry, destination)
}

fn extract_bookshelf_root_entry<R: Read>(
    entry: &tar::Entry<'_, R>,
    destination: &Path,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    if !entry.header().entry_type().is_dir() {
        return Err(MigrateError::Archive(
            "archive entry bookshelf must be a directory".into(),
        ));
    }
    progress.seen.insert(ArchiveMember::Bookshelf);
    fs::create_dir_all(destination).map_err(|source| MigrateError::Write {
        path: destination.to_path_buf(),
        source,
    })
}

fn extract_bookshelf_member<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &Path,
    bookshelf_path: &Path,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    let relative = path
        .strip_prefix(ARCHIVE_BOOKSHELF_PREFIX)
        .expect("bookshelf member was checked above");
    let destination = bookshelf_path.join(relative);
    progress.seen.insert(ArchiveMember::Bookshelf);
    if entry.header().entry_type().is_dir() {
        fs::create_dir_all(&destination).map_err(|source| MigrateError::Write {
            path: destination,
            source,
        })
    } else {
        let size = entry.header().size().map_err(archive_error)?;
        check_entry_size(size, &mut progress.total_bytes, path)?;
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        write_entry(entry, &destination)
    }
}

fn extract_secrets_dir_entry<R: Read>(
    entry: &tar::Entry<'_, R>,
    path: &Path,
    staging: &Path,
    secrets_path: &Path,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    if !entry.header().entry_type().is_dir() {
        return Err(MigrateError::Archive(format!(
            "archive entry {} must be a directory",
            path.display()
        )));
    }
    progress.seen.insert(ArchiveMember::Secrets);
    fs::create_dir_all(secrets_path).map_err(|source| MigrateError::Write {
        path: secrets_path.to_path_buf(),
        source,
    })?;
    if path == Path::new(ARCHIVE_SECRETS_FILES_PREFIX) {
        let files_root = staging.join(ARCHIVE_SECRETS_FILES_PREFIX);
        fs::create_dir_all(&files_root).map_err(|source| MigrateError::Write {
            path: files_root,
            source,
        })?;
    }
    Ok(())
}

fn extract_manifest_entry<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &Path,
    destination: &Path,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    if progress.seen.contains(&ArchiveMember::Manifest) || entry.header().entry_type().is_dir() {
        return Err(MigrateError::Archive(
            "archive contains more than one secrets/manifest.json or a directory with that name"
                .into(),
        ));
    }
    progress.seen.insert(ArchiveMember::Manifest);
    progress.seen.insert(ArchiveMember::Secrets);
    let size = entry.header().size().map_err(archive_error)?;
    check_entry_size(size, &mut progress.total_bytes, path)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    write_entry(entry, destination)
}

fn extract_secret_payload<R: Read>(
    entry: &mut tar::Entry<'_, R>,
    path: &Path,
    staging: &Path,
    progress: &mut ExtractionProgress,
) -> Result<(), MigrateError> {
    // A private material payload must be a regular file directly under
    // secrets/files/. Nested directories are not part of the format.
    if entry.header().entry_type().is_dir() {
        return Err(MigrateError::Archive(format!(
            "archive entry {} must not be a directory",
            path.display()
        )));
    }
    let relative = path
        .strip_prefix(ARCHIVE_SECRETS_FILES_PREFIX)
        .expect("secrets member was checked above");
    if relative.components().count() != 1 {
        return Err(MigrateError::Archive(format!(
            "archive entry {} must be directly under {ARCHIVE_SECRETS_FILES_PREFIX}/",
            path.display()
        )));
    }
    progress.seen.insert(ArchiveMember::Secrets);
    let size = entry.header().size().map_err(archive_error)?;
    check_entry_size(size, &mut progress.total_bytes, path)?;
    let destination = staging.join(path);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    write_entry(entry, &destination)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o600)).map_err(|source| {
            MigrateError::Write {
                path: destination.clone(),
                source,
            }
        })?;
    }
    progress.secret_staging_paths.push(destination);
    Ok(())
}

/// Validate the extracted members and return the staging summary.
fn finish_extraction(
    staging: &Path,
    paths: &ArchiveStagingPaths,
    progress: &ExtractionProgress,
) -> Result<ExtractedArchive, MigrateError> {
    if !progress.seen.contains(&ArchiveMember::Snapshot) || !paths.snapshot.is_file() {
        return Err(MigrateError::Archive(format!(
            "archive does not contain a {ARCHIVE_SNAPSHOT_ENTRY} file"
        )));
    }

    // Parse and validate before the caller touches the database.
    read_snapshot(&paths.snapshot)?;

    if progress.seen.contains(&ArchiveMember::Bookshelf) {
        verify_bookshelf_checksums(&paths.bookshelf)?;
    }

    let secrets = if progress.seen.contains(&ArchiveMember::Secrets) {
        if !progress.seen.contains(&ArchiveMember::Manifest) || !paths.secrets_manifest.is_file() {
            return Err(MigrateError::Archive(
                "archive contains private material without secrets/manifest.json".into(),
            ));
        }
        read_private_manifest(
            &paths.secrets_manifest,
            staging,
            &progress.secret_staging_paths,
        )?
    } else {
        Vec::new()
    };

    Ok(ExtractedArchive {
        snapshot_path: paths.snapshot.clone(),
        bookshelf: progress
            .seen
            .contains(&ArchiveMember::Bookshelf)
            .then(|| paths.bookshelf.clone()),
        secrets,
    })
}

fn read_private_manifest(
    manifest_path: &Path,
    staging: &Path,
    extracted_paths: &[PathBuf],
) -> Result<Vec<ExtractedPrivateFile>, MigrateError> {
    let bytes = fs::read(manifest_path).map_err(|source| MigrateError::Read {
        path: manifest_path.to_path_buf(),
        source,
    })?;
    let manifest: SecretsManifest = serde_json::from_slice(&bytes).map_err(|error| {
        MigrateError::Archive(format!("invalid secrets/manifest.json: {error}"))
    })?;
    if manifest.format != SECRETS_MANIFEST_FORMAT {
        return Err(MigrateError::Archive(format!(
            "unsupported secrets manifest format {:?}; expected {SECRETS_MANIFEST_FORMAT:?}",
            manifest.format
        )));
    }
    if manifest.version != SECRETS_MANIFEST_VERSION {
        return Err(MigrateError::Archive(format!(
            "unsupported secrets manifest version {}; this build supports {}",
            manifest.version, SECRETS_MANIFEST_VERSION
        )));
    }

    let mut seen_archive_paths = HashSet::new();
    let mut entries = Vec::new();
    for entry in manifest.entries {
        entries.push(validate_manifest_entry(
            entry,
            staging,
            &mut seen_archive_paths,
        )?);
    }

    let expected: HashSet<PathBuf> = entries
        .iter()
        .map(|entry| entry.staging_path.clone())
        .collect();
    for extracted in extracted_paths {
        if !expected.contains(extracted) {
            return Err(MigrateError::Archive(format!(
                "archive contains unreferenced private file {:?}",
                extracted
                    .strip_prefix(staging)
                    .unwrap_or(extracted)
                    .display()
            )));
        }
    }
    Ok(entries)
}

/// Check one manifest entry against the allowlist and return its staging path.
fn validate_manifest_entry(
    entry: SecretsManifestEntry,
    staging: &Path,
    seen_archive_paths: &mut HashSet<PathBuf>,
) -> Result<ExtractedPrivateFile, MigrateError> {
    let archive_path = safe_archive_path(Path::new(&entry.archive_path)).ok_or_else(|| {
        MigrateError::Archive(format!(
            "secrets manifest path {:?} is not a safe relative path",
            entry.archive_path
        ))
    })?;
    let Some(relative) = archive_path.strip_prefix(ARCHIVE_SECRETS_FILES_PREFIX).ok() else {
        return Err(MigrateError::Archive(format!(
            "secrets manifest path {:?} is outside {ARCHIVE_SECRETS_FILES_PREFIX}/",
            entry.archive_path
        )));
    };
    if relative.components().count() != 1 {
        return Err(MigrateError::Archive(format!(
            "secrets manifest path {:?} must be directly under {ARCHIVE_SECRETS_FILES_PREFIX}/",
            entry.archive_path
        )));
    }
    if !seen_archive_paths.insert(archive_path.clone()) {
        return Err(MigrateError::Archive(format!(
            "secrets manifest repeats archive path {:?}",
            entry.archive_path
        )));
    }
    safe_single_name(&entry.suggested_name).ok_or_else(|| {
        MigrateError::Archive(format!(
            "secrets manifest suggested_name {:?} is not a safe file name",
            entry.suggested_name
        ))
    })?;
    if entry.mode > 0o777 {
        return Err(MigrateError::Archive(format!(
            "secrets manifest entry {:?} has invalid mode {:o}",
            entry.archive_path, entry.mode
        )));
    }
    match entry.kind {
        PrivateFileKind::DataDir => {
            let Some(relative_path) = &entry.relative_path else {
                return Err(MigrateError::Archive(format!(
                    "secrets manifest data-dir entry {:?} has no relative_path",
                    entry.archive_path
                )));
            };
            let Some(fixed_name) = data_dir_private_relative_path(relative_path) else {
                return Err(MigrateError::Archive(format!(
                    "secrets manifest data-dir path {relative_path:?} is not an allowed \
                     private filename"
                )));
            };
            if entry.suggested_name != fixed_name {
                return Err(MigrateError::Archive(format!(
                    "secrets manifest data-dir entry {:?} has suggested_name {:?}; expected {:?}",
                    entry.archive_path, entry.suggested_name, fixed_name
                )));
            }
        }
        PrivateFileKind::TlsCertificate | PrivateFileKind::TlsPrivateKey => {
            if entry.relative_path.is_some() {
                return Err(MigrateError::Archive(format!(
                    "secrets manifest TLS entry {:?} must not carry a data-dir relative_path",
                    entry.archive_path
                )));
            }
        }
    }
    let staging_path = staging.join(&archive_path);
    if !staging_path.is_file() {
        return Err(MigrateError::Archive(format!(
            "secrets manifest references missing file {:?}",
            entry.archive_path
        )));
    }
    Ok(ExtractedPrivateFile {
        entry,
        staging_path,
    })
}

/// Return the fixed data-dir filename for an allowed private file.
///
/// Data-dir private files are restricted to the same explicit manifest used
/// by export. This deliberately rejects nested paths such as
/// `nested/evil.conf`, database files such as `microwave.db`, and any other
/// file that would otherwise land inside the data directory.
fn data_dir_private_relative_path(value: &str) -> Option<&'static str> {
    DATA_DIR_PRIVATE_FILES
        .iter()
        .copied()
        .find(|name| *name == value)
}

fn safe_single_name(name: &str) -> Option<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        None
    } else {
        Some(name)
    }
}

fn plan_private_files(
    extracted: &[ExtractedPrivateFile],
    fallback_data_dir: &Path,
    options: &PrivateKeyImportOptions,
) -> Result<Vec<PlannedPrivateFile>, MigrateError> {
    let data_dir = options.data_dir.as_deref().unwrap_or(fallback_data_dir);
    let mut destinations: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut plan = Vec::new();

    for private in extracted {
        let destination = private_destination(private, data_dir, options)?;
        if !claim_private_destination(private, &destination, options, &mut destinations)? {
            continue;
        }
        plan.push(PlannedPrivateFile {
            source: private.staging_path.clone(),
            destination,
        });
    }
    Ok(plan)
}

/// Resolve where one archived private file has to be restored.
fn private_destination(
    private: &ExtractedPrivateFile,
    data_dir: &Path,
    options: &PrivateKeyImportOptions,
) -> Result<PathBuf, MigrateError> {
    let Some(secrets_dir) = &options.secrets_dir else {
        return configured_private_destination(private, data_dir, options);
    };
    if let Ok(metadata) = fs::symlink_metadata(secrets_dir) {
        if metadata.file_type().is_symlink() {
            return Err(MigrateError::Archive(format!(
                "--secrets-dir {} must not be a symlink",
                secrets_dir.display()
            )));
        }
        if !metadata.is_dir() {
            return Err(MigrateError::Archive(format!(
                "--secrets-dir {} is not a directory",
                secrets_dir.display()
            )));
        }
    }
    let name = safe_single_name(&private.entry.suggested_name).ok_or_else(|| {
        MigrateError::Archive("secrets manifest has an unsafe suggested name".into())
    })?;
    Ok(secrets_dir.join(name))
}

/// Resolve a private file's configured data-dir or TLS destination.
fn configured_private_destination(
    private: &ExtractedPrivateFile,
    data_dir: &Path,
    options: &PrivateKeyImportOptions,
) -> Result<PathBuf, MigrateError> {
    match private.entry.kind {
        PrivateFileKind::DataDir => {
            let relative = private.entry.relative_path.as_deref().ok_or_else(|| {
                MigrateError::Archive(format!(
                    "private data-dir entry {:?} has no relative_path",
                    private.entry.archive_path
                ))
            })?;
            let fixed_name = data_dir_private_relative_path(relative).ok_or_else(|| {
                MigrateError::Archive(format!(
                    "private data-dir path {relative:?} is not an allowed private filename"
                ))
            })?;
            if private.entry.suggested_name != fixed_name {
                return Err(MigrateError::Archive(format!(
                    "private data-dir entry {:?} has an inconsistent suggested_name",
                    private.entry.archive_path
                )));
            }
            Ok(data_dir.join(fixed_name))
        }
        PrivateFileKind::TlsCertificate => options.tls_cert_path.clone().ok_or_else(|| {
            MigrateError::Archive(
                "archive contains a TLS certificate but no target server.tls.cert_path \
                 was configured; pass --config or use --secrets-dir"
                    .into(),
            )
        }),
        PrivateFileKind::TlsPrivateKey => options.tls_key_path.clone().ok_or_else(|| {
            MigrateError::Archive(
                "archive contains a TLS private key but no target server.tls.key_path \
                 was configured; pass --config or use --secrets-dir"
                    .into(),
            )
        }),
    }
}

/// Reserve a destination, rejecting conflicting or existing private files.
///
/// Returns `false` when an identical file is already planned for the same
/// destination, so the caller skips the duplicate.
fn claim_private_destination(
    private: &ExtractedPrivateFile,
    destination: &Path,
    options: &PrivateKeyImportOptions,
    destinations: &mut HashMap<PathBuf, PathBuf>,
) -> Result<bool, MigrateError> {
    if let Some(existing) = destinations.get(destination) {
        // A combined cert+key PEM is archived once per kind and both map to
        // the same configured path. Identical bytes are one restore; two
        // different files for one destination stay an error.
        let existing = fs::read(existing).map_err(|source| MigrateError::Read {
            path: existing.clone(),
            source,
        })?;
        let incoming = fs::read(&private.staging_path).map_err(|source| MigrateError::Read {
            path: private.staging_path.clone(),
            source,
        })?;
        if existing == incoming {
            return Ok(false);
        }
        return Err(MigrateError::Archive(format!(
            "archive maps more than one private file to {}",
            destination.display()
        )));
    }
    destinations.insert(destination.to_path_buf(), private.staging_path.clone());
    validate_private_destination_parent(destination)?;
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.is_dir() {
                return Err(MigrateError::Archive(format!(
                    "refusing to replace directory {} with a private file",
                    destination.display()
                )));
            }
            if !options.force {
                return Err(MigrateError::Archive(format!(
                    "refusing to overwrite existing private file {}; pass --force to replace \
                     it (this can invalidate existing clients)",
                    destination.display()
                )));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(MigrateError::Read {
                path: destination.to_path_buf(),
                source: error,
            })
        }
    }
    Ok(true)
}

fn validate_private_destination_parent(destination: &Path) -> Result<(), MigrateError> {
    let Some(parent) = destination.parent() else {
        return Ok(());
    };
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        match fs::metadata(&current) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(MigrateError::Archive(format!(
                    "private key parent {} is not a directory",
                    current.display()
                )))
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(MigrateError::Read {
                    path: current,
                    source: error,
                })
            }
        }
    }
    Ok(())
}

fn stage_private_files(
    plan: &[PlannedPrivateFile],
) -> Result<Vec<StagedPrivateFile>, MigrateError> {
    let mut staged = Vec::with_capacity(plan.len());
    for private in plan {
        let result = (|| -> Result<StagedPrivateFile, MigrateError> {
            if let Some(parent) = private.destination.parent() {
                if !parent.as_os_str().is_empty() {
                    create_private_parents(parent)?;
                }
            }
            let data = fs::read(&private.source).map_err(|source| MigrateError::Read {
                path: private.source.clone(),
                source,
            })?;
            let temporary = private.destination.with_file_name(format!(
                ".{}.tmp-{}-{}",
                private
                    .destination
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("private"),
                std::process::id(),
                now_nanos()
            ));
            write_private_file(&temporary, &data)?;
            Ok(StagedPrivateFile {
                temporary,
                destination: private.destination.clone(),
                backup: None,
            })
        })();
        match result {
            Ok(file) => staged.push(file),
            Err(error) => {
                cleanup_staged_private_files(&staged);
                return Err(error);
            }
        }
    }
    Ok(staged)
}

fn cleanup_staged_private_files(staged: &[StagedPrivateFile]) {
    for private in staged {
        let _ = fs::remove_file(&private.temporary);
    }
}

fn commit_staged_private_files(
    staged: Vec<StagedPrivateFile>,
    options: &PrivateKeyImportOptions,
) -> Result<(), MigrateError> {
    let mut committed: Vec<StagedPrivateFile> = Vec::new();
    let mut pending = staged.into_iter();
    while let Some(mut private) = pending.next() {
        match fs::symlink_metadata(&private.destination) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    cleanup_staged_private_files(&[private.clone()]);
                    cleanup_staged_private_files(&committed);
                    cleanup_staged_private_files(&pending.collect::<Vec<_>>());
                    rollback_committed_private_files(&mut committed);
                    return Err(MigrateError::Archive(format!(
                        "refusing to replace directory {} with a private file",
                        private.destination.display()
                    )));
                }
                if !options.force {
                    cleanup_staged_private_files(&[private.clone()]);
                    cleanup_staged_private_files(&committed);
                    cleanup_staged_private_files(&pending.collect::<Vec<_>>());
                    rollback_committed_private_files(&mut committed);
                    return Err(MigrateError::Archive(format!(
                        "refusing to overwrite existing private file {}; pass --force to replace \
                         it (this can invalidate existing clients)",
                        private.destination.display()
                    )));
                }
                let backup = private.destination.with_file_name(format!(
                    ".{}.backup-{}-{}",
                    private
                        .destination
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("private"),
                    std::process::id(),
                    now_nanos()
                ));
                if let Err(source) = fs::rename(&private.destination, &backup) {
                    cleanup_staged_private_files(&[private.clone()]);
                    cleanup_staged_private_files(&pending.collect::<Vec<_>>());
                    rollback_committed_private_files(&mut committed);
                    return Err(MigrateError::Write {
                        path: private.destination,
                        source,
                    });
                }
                private.backup = Some(backup);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                cleanup_staged_private_files(&[private.clone()]);
                cleanup_staged_private_files(&pending.collect::<Vec<_>>());
                rollback_committed_private_files(&mut committed);
                return Err(MigrateError::Read {
                    path: private.destination,
                    source,
                });
            }
        }

        if let Err(source) = fs::rename(&private.temporary, &private.destination) {
            if let Some(backup) = &private.backup {
                let _ = fs::rename(backup, &private.destination);
            }
            cleanup_staged_private_files(&[private.clone()]);
            cleanup_staged_private_files(&pending.collect::<Vec<_>>());
            rollback_committed_private_files(&mut committed);
            return Err(MigrateError::Write {
                path: private.destination,
                source,
            });
        }
        committed.push(private);
    }
    for private in &committed {
        if let Some(backup) = &private.backup {
            remove_path_if_exists(backup);
        }
    }
    Ok(())
}

fn rollback_committed_private_files(committed: &mut Vec<StagedPrivateFile>) {
    for private in committed.drain(..).rev() {
        remove_path_if_exists(&private.destination);
        if let Some(backup) = &private.backup {
            let _ = fs::rename(backup, &private.destination);
        }
    }
}

fn remove_path_if_exists(path: &Path) {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            let _ = fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = fs::remove_file(path);
        }
        Err(_) => {}
    }
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<(), MigrateError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|source| MigrateError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    file.write_all(data).map_err(|source| MigrateError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    file.flush().map_err(|source| MigrateError::Write {
        path: path.to_path_buf(),
        source,
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
            MigrateError::Write {
                path: path.to_path_buf(),
                source,
            }
        })?;
    }
    Ok(())
}

fn create_private_parents(parent: &Path) -> Result<(), MigrateError> {
    let mut current = PathBuf::new();
    for component in parent.components() {
        current.push(component.as_os_str());
        match fs::metadata(&current) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(MigrateError::Archive(format!(
                        "private key parent {} is not a directory",
                        current.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| MigrateError::Write {
                    path: current.clone(),
                    source,
                })?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o700)).map_err(
                        |source| MigrateError::Write {
                            path: current.clone(),
                            source,
                        },
                    )?;
                }
            }
            Err(error) => {
                return Err(MigrateError::Read {
                    path: current,
                    source: error,
                })
            }
        }
    }
    Ok(())
}

fn check_entry_count(count: usize) -> Result<(), MigrateError> {
    if count > MAX_ARCHIVE_ENTRIES {
        return Err(MigrateError::Archive(format!(
            "archive contains more than {MAX_ARCHIVE_ENTRIES} entries"
        )));
    }
    Ok(())
}

fn check_entry_size(size: u64, total: &mut u64, path: &Path) -> Result<(), MigrateError> {
    if size > MAX_ARCHIVE_ENTRY_BYTES {
        return Err(MigrateError::Archive(format!(
            "archive entry {:?} is too large ({size} bytes)",
            path.display()
        )));
    }
    *total = total.saturating_add(size);
    if *total > MAX_ARCHIVE_ENTRY_BYTES {
        return Err(MigrateError::Archive(format!(
            "archive expands beyond the {MAX_ARCHIVE_ENTRY_BYTES}-byte safety limit"
        )));
    }
    Ok(())
}

/// Normalize an archive entry path and reject anything that could escape the
/// staging directory or rely on platform-specific separators.
fn safe_archive_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => {
                let value = value.to_str()?;
                if value.contains('\\') || value.contains('\0') {
                    return None;
                }
                normalized.push(value);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn write_archive(
    output: &Path,
    snapshot: &Path,
    bookshelf: Option<&Path>,
    private_files: &[PrivateFile],
) -> Result<(), MigrateError> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let temporary = crate::temporary_path(output);
    let result = (|| -> Result<(), MigrateError> {
        let file = File::create(&temporary).map_err(|source| MigrateError::Write {
            path: temporary.clone(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).map_err(
                |source| MigrateError::Write {
                    path: temporary.clone(),
                    source,
                },
            )?;
        }
        let encoder = GzEncoder::new(BufWriter::new(file), GzipLevel::default());
        let mut builder = Builder::new(encoder);
        builder.follow_symlinks(false);

        append_store_members(&mut builder, snapshot, bookshelf)?;
        append_private_members(&mut builder, private_files)?;

        let encoder = builder.into_inner().map_err(archive_error)?;
        let mut writer = encoder.finish().map_err(archive_error)?;
        writer.flush().map_err(|source| MigrateError::Write {
            path: temporary.clone(),
            source,
        })?;
        fs::rename(&temporary, output).map_err(|source| MigrateError::Write {
            path: output.to_path_buf(),
            source,
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn append_store_members<W: Write>(
    builder: &mut Builder<W>,
    snapshot: &Path,
    bookshelf: Option<&Path>,
) -> Result<(), MigrateError> {
    let snapshot_bytes = fs::read(snapshot).map_err(|source| MigrateError::Read {
        path: snapshot.to_path_buf(),
        source,
    })?;
    append_bytes(
        builder,
        Path::new(ARCHIVE_SNAPSHOT_ENTRY),
        &snapshot_bytes,
        0o600,
    )?;

    if let Some(root) = bookshelf {
        append_bookshelf(builder, root)
    } else {
        append_directory(builder, Path::new(ARCHIVE_BOOKSHELF_PREFIX))
    }
}

/// Append `secrets/files/*` and the manifest that describes them.
fn append_private_members<W: Write>(
    builder: &mut Builder<W>,
    private_files: &[PrivateFile],
) -> Result<(), MigrateError> {
    if private_files.is_empty() {
        return Ok(());
    }
    append_directory(builder, Path::new(ARCHIVE_SECRETS_PREFIX))?;
    append_directory(builder, Path::new(ARCHIVE_SECRETS_FILES_PREFIX))?;
    let mut entries = Vec::with_capacity(private_files.len());
    for (index, private) in private_files.iter().enumerate() {
        let archive_path = format!(
            "{ARCHIVE_SECRETS_FILES_PREFIX}/{:04}-{}",
            index + 1,
            private.suggested_name
        );
        append_bytes(builder, Path::new(&archive_path), &private.data, 0o600)?;
        entries.push(SecretsManifestEntry {
            kind: private.kind,
            archive_path,
            original_path: private.original_path.clone(),
            relative_path: private.relative_path.clone(),
            suggested_name: private.suggested_name.clone(),
            mode: private.mode,
        });
    }
    let manifest = SecretsManifest {
        format: SECRETS_MANIFEST_FORMAT.to_string(),
        version: SECRETS_MANIFEST_VERSION,
        entries,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| {
        MigrateError::Archive(format!("failed to serialize secrets manifest: {error}"))
    })?;
    append_bytes(
        builder,
        Path::new(ARCHIVE_SECRETS_MANIFEST),
        &manifest_bytes,
        0o600,
    )
}

fn append_bookshelf<W: Write>(builder: &mut Builder<W>, root: &Path) -> Result<(), MigrateError> {
    // The root may be a symlink to the real bookshelf directory (that is how an
    // operator swaps a bookshelf aside), so follow it here. Nested symlinks are
    // still rejected by `append_directory`.
    match fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(MigrateError::Archive(format!(
                "bookshelf source {} is not a directory",
                root.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            append_directory(builder, Path::new(ARCHIVE_BOOKSHELF_PREFIX))?;
            return Ok(());
        }
        Err(error) => {
            return Err(MigrateError::Read {
                path: root.to_path_buf(),
                source: error,
            })
        }
    }
    append_directory(builder, Path::new(ARCHIVE_BOOKSHELF_PREFIX))?;
    append_directory_contents(builder, root, Path::new(ARCHIVE_BOOKSHELF_PREFIX))
}

fn append_directory_contents<W: Write>(
    builder: &mut Builder<W>,
    root: &Path,
    prefix: &Path,
) -> Result<(), MigrateError> {
    let mut entries = fs::read_dir(root)
        .map_err(|source| MigrateError::Read {
            path: root.to_path_buf(),
            source,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| MigrateError::Read {
            path: root.to_path_buf(),
            source,
        })?;
    entries.sort_by_key(std::fs::DirEntry::file_name);

    for entry in entries {
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            MigrateError::Archive(format!(
                "bookshelf path {} is not valid UTF-8; archive entries must be UTF-8",
                entry.path().display()
            ))
        })?;
        if name.contains('\\') {
            return Err(MigrateError::Archive(format!(
                "bookshelf entry {name:?} contains a backslash; archive paths must use '/'"
            )));
        }
        let path = entry.path();
        let relative = prefix.join(name);
        let metadata = fs::symlink_metadata(&path).map_err(|source| MigrateError::Read {
            path: path.clone(),
            source,
        })?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(MigrateError::Archive(format!(
                "refusing to archive symlink {}; bookshelf trees must contain only regular \
                 files and directories",
                path.display()
            )));
        }
        if file_type.is_dir() {
            append_directory(builder, &relative)?;
            append_directory_contents(builder, &path, &relative)?;
        } else if file_type.is_file() {
            let data = fs::read(&path).map_err(|source| MigrateError::Read {
                path: path.clone(),
                source,
            })?;
            append_bytes(builder, &relative, &data, 0o644)?;
        } else {
            return Err(MigrateError::Archive(format!(
                "refusing to archive non-regular file {}; bookshelf trees must contain only \
                 regular files and directories",
                path.display()
            )));
        }
    }
    Ok(())
}

fn append_directory<W: Write>(builder: &mut Builder<W>, path: &Path) -> Result<(), MigrateError> {
    let mut header = Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o755);
    header.set_mtime(now_seconds());
    header.set_cksum();
    builder
        .append_data(&mut header, path, std::io::empty())
        .map_err(archive_error)
}

fn append_bytes<W: Write>(
    builder: &mut Builder<W>,
    path: &Path,
    data: &[u8],
    mode: u32,
) -> Result<(), MigrateError> {
    let mut header = Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(u64::try_from(data.len()).expect("a byte length always fits in u64"));
    header.set_mode(mode);
    header.set_mtime(now_seconds());
    header.set_cksum();
    builder
        .append_data(&mut header, path, data)
        .map_err(archive_error)
}

fn preflight_bookshelf(
    staged: Option<&Path>,
    target: &Path,
    options: &PrivateKeyImportOptions,
) -> Result<(), MigrateError> {
    let Some(staged) = staged else {
        return Ok(());
    };
    if !directory_is_empty(staged)? {
        return Ok(());
    }
    let target_has_content = match fs::read_dir(target) {
        Ok(mut entries) => entries.next().is_some(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => true,
        Err(error) => {
            return Err(MigrateError::Read {
                path: target.to_path_buf(),
                source: error,
            })
        }
    };
    if target_has_content && !options.force {
        return Err(MigrateError::Archive(format!(
            "archive bookshelf is empty but target {} is not; pass --force to replace a populated \
             bookshelf with an empty archive",
            target.display()
        )));
    }
    Ok(())
}

fn directory_is_empty(path: &Path) -> Result<bool, MigrateError> {
    let mut entries = fs::read_dir(path).map_err(|source| MigrateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(entries.next().is_none())
}

fn swap_bookshelf(staged: &Path, target: &Path) -> Result<BookshelfSwap, MigrateError> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let backup = target.with_file_name(format!(
        ".bookshelf.replaced-{}-{}",
        std::process::id(),
        now_nanos()
    ));
    let had_target = fs::symlink_metadata(target).is_ok();
    if had_target {
        fs::rename(target, &backup).map_err(|source| MigrateError::Write {
            path: target.to_path_buf(),
            source,
        })?;
    }
    if let Err(source) = fs::rename(staged, target) {
        if had_target {
            let _ = fs::rename(&backup, target);
        }
        return Err(MigrateError::Write {
            path: target.to_path_buf(),
            source,
        });
    }
    Ok(BookshelfSwap {
        target: target.to_path_buf(),
        backup: had_target.then_some(backup),
    })
}

fn finalize_bookshelf_swap(swap: BookshelfSwap) {
    if let Some(backup) = swap.backup {
        remove_path_if_exists(&backup);
    }
}

fn rollback_bookshelf_swap(swap: BookshelfSwap) {
    // Never follow a symlink at the target: remove the restored directory and
    // put the previous entry (which may itself be a symlink) back.
    remove_path_if_exists(&swap.target);
    if let Some(backup) = swap.backup {
        let _ = fs::rename(backup, &swap.target);
    }
}

fn archive_error(error: impl std::fmt::Display) -> MigrateError {
    MigrateError::Archive(error.to_string())
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

/// Verify every `organization-<id>/checksum-<md5>` blob extracted from the
/// archive. The layout is the object-store key, so the file name is the
/// expected content hash; a mismatch or unreadable file fails the import
/// before the live bookshelf is replaced.
///
/// Non-blob entries under `bookshelf/` are ignored so an archive from a
/// deployment with extra local files still imports.
fn verify_bookshelf_checksums(root: &Path) -> Result<(), MigrateError> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = fs::read_dir(&directory).map_err(|source| MigrateError::Read {
            path: directory.clone(),
            source,
        })?;
        for entry in entries {
            let entry = entry.map_err(|source| MigrateError::Read {
                path: directory.clone(),
                source,
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|source| MigrateError::Read {
                path: path.clone(),
                source,
            })?;
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(expected) = checksum_from_bookshelf_path(root, &path) else {
                continue;
            };
            verify_blob_checksum(&path, &expected)?;
        }
    }
    Ok(())
}

/// The checksum encoded in `organization-<id>/checksum-<md5>`.
fn checksum_from_bookshelf_path(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut components = relative.components();
    let organization = components.next()?.as_os_str().to_str()?;
    let file = components.next()?.as_os_str().to_str()?;
    if components.next().is_some() {
        return None;
    }
    let organization = organization.strip_prefix("organization-")?;
    let checksum = file.strip_prefix("checksum-")?;
    if organization.is_empty()
        || checksum.len() != 32
        || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    Some(checksum.to_ascii_lowercase())
}

fn verify_blob_checksum(path: &Path, expected: &str) -> Result<(), MigrateError> {
    use md5::{Digest, Md5};

    let mut file = File::open(path).map_err(|source| MigrateError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let mut digest = Md5::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|source| MigrateError::Read {
                path: path.to_path_buf(),
                source,
            })?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    let actual = hex::encode(digest.finalize());
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(MigrateError::Archive(format!(
            "bookshelf blob {} has checksum {actual}, expected {expected}",
            path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{check_entry_count, verify_bookshelf_checksums, MAX_ARCHIVE_ENTRIES};
    use microwave_objectstore::md5_hex;
    use std::fs;

    #[test]
    fn archive_entry_cap_is_enforced() {
        assert!(check_entry_count(MAX_ARCHIVE_ENTRIES).is_ok());
        assert!(check_entry_count(MAX_ARCHIVE_ENTRIES + 1).is_err());
    }

    #[test]
    fn bookshelf_blob_checksums_are_verified() {
        let root = tempfile::tempdir().unwrap();
        let organization = root.path().join("organization-acme");
        fs::create_dir(&organization).unwrap();
        let bytes = b"cookbook content";
        let path = organization.join(format!("checksum-{}", md5_hex(bytes)));
        fs::write(&path, bytes).unwrap();

        verify_bookshelf_checksums(root.path()).unwrap();

        fs::write(&path, b"tampered").unwrap();
        let error = verify_bookshelf_checksums(root.path()).unwrap_err();
        assert!(error.to_string().contains("checksum"));
    }

    #[test]
    fn non_blob_bookshelf_files_are_ignored() {
        let root = tempfile::tempdir().unwrap();
        let organization = root.path().join("organization-acme");
        fs::create_dir(&organization).unwrap();
        fs::write(organization.join("README"), b"not a blob").unwrap();

        verify_bookshelf_checksums(root.path()).unwrap();
    }
}

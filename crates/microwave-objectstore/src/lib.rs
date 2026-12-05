//! Content-addressed object storage for cookbook files.
//!
//! Two backends implement [`ObjectStore`]:
//!
//! * [`LocalObjectStore`] stores blobs on the local filesystem and serves them
//!   through the in-process `/bookshelf` routes using HMAC-signed tokens.
//! * [`S3ObjectStore`] talks to any S3-compatible service (AWS S3, Garage,
//!   `MinIO`) using `SigV4` request signing and presigned URLs.
//!
//! [`RoutingObjectStore`] wraps an installed snapshot of stores and picks one
//! per organization, so the server can keep a bucket per tenant.
//!
//! [`verify_buckets`] probes every bucket of a snapshot with one `HEAD`
//! request before the snapshot goes live.

use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use thiserror::Error;

mod probe;
mod routing;
mod s3;
mod timed;

pub use probe::{probe_endpoint, verify_buckets};
pub use routing::{RoutingObjectStore, TenantSnapshot};
pub use s3::{ObjectEntry, S3Config, S3ObjectStore};
pub use timed::TimedObjectStore;

type HmacSha256 = Hmac<Sha256>;

/// Prefix for local-storage health probe files.
const HEALTH_PROBE_PREFIX: &str = ".microwave-health-";
/// Monotonic suffix that keeps concurrent health probes from sharing a path.
static HEALTH_PROBE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static PART_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A temp path no other writer picks. Process id, a per-process counter and a
/// nanosecond timestamp keep concurrent uploads of the same checksum apart.
fn unique_part_path(path: &Path) -> PathBuf {
    let sequence = PART_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    path.with_extension(format!(
        "part-{}-{sequence}-{timestamp}",
        std::process::id()
    ))
}
/// Probe files older than this are leftovers from a crashed process.
const HEALTH_PROBE_SWEEP_AGE: Duration = Duration::from_secs(3_600);
/// Minimum interval between orphan sweeps, even on repeated health checks.
const HEALTH_PROBE_SWEEP_INTERVAL: Duration = Duration::from_secs(3_600);

/// Default lifetime for presigned URLs, matching the upstream bookshelf default.
pub const DEFAULT_PRESIGN_EXPIRY_SECONDS: u64 = 900;

/// Upper bound on the lifetime encoded in a local `/bookshelf` token.
///
/// Expiry values further in the future are rejected rather than honoured, so a
/// leaked token cannot be replayed indefinitely. The bound matches the maximum
/// `SigV4` presign lifetime (seven days).
pub const MAX_BOOKSHELF_TOKEN_LIFETIME_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Current Unix time in whole seconds.
pub fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// Every failure an [`ObjectStore`] backend can report.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ObjectStoreError {
    /// The local filesystem backend failed to read, write or delete a blob.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// The uploaded bytes do not hash to the checksum they claim.
    #[error("checksum mismatch")]
    ChecksumMismatch,
    /// A `/bookshelf` token is malformed or was signed with another secret.
    #[error("invalid token")]
    InvalidToken,
    /// No blob exists under the requested key.
    #[error("object not found")]
    NotFound,
    /// The routing snapshot has no store for this organization and no default.
    #[error("organization has no object store bucket")]
    NoOrgBucket,
    /// The backend settings are incomplete or contradictory.
    #[error("invalid object store configuration: {0}")]
    InvalidConfig(String),
    /// The request never reached the backend, for example a transport error.
    #[error("object store request failed: {0}")]
    Http(String),
    /// The backend answered with a non-success HTTP status.
    #[error("object store returned status {0}")]
    HttpStatus(u16),
    /// A pre-flight probe of one bucket failed; the source carries the cause.
    #[error("bucket {bucket} failed the probe: {source}")]
    BucketProbe {
        /// Bucket whose probe failed.
        bucket: String,
        /// Cause reported by the failing probe.
        #[source]
        source: Box<ObjectStoreError>,
    },
}

/// Metadata about a stored blob, served by the `/bookshelf` HTTP routes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ObjectMetadata {
    /// Blob size in bytes.
    pub len: u64,
    /// Last modification time, when the backend can report it.
    pub modified: Option<SystemTime>,
}

/// Content-addressed blob store keyed by `(organization_id, checksum)`.
///
/// Implementations must be safe to share across request handlers.
pub trait ObjectStore: Send + Sync {
    /// Store `data` under the key for `checksum`, verifying the MD5 first.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectStoreError::ChecksumMismatch`] when `data` does not hash
    /// to `checksum`, and a backend error ([`ObjectStoreError::Io`],
    /// [`ObjectStoreError::Http`] or [`ObjectStoreError::HttpStatus`]) when the
    /// write does not land.
    fn put(
        &self,
        organization_id: &str,
        checksum: &str,
        data: &[u8],
    ) -> Result<(), ObjectStoreError>;

    /// Read the blob for `checksum`.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectStoreError::NotFound`] when no blob exists, otherwise the
    /// backend's read error.
    fn get(&self, organization_id: &str, checksum: &str) -> Result<Vec<u8>, ObjectStoreError>;

    /// Return whether a blob exists. Backend errors are reported as `false`.
    fn exists(&self, organization_id: &str, checksum: &str) -> bool;

    /// Delete the blob, returning whether it existed.
    ///
    /// # Errors
    ///
    /// Returns the backend's delete error; a missing blob is not an error and
    /// answers `Ok(false)`.
    fn delete(&self, organization_id: &str, checksum: &str) -> Result<bool, ObjectStoreError>;

    /// Return metadata for an existing blob.
    ///
    /// `Ok(None)` means the backend cannot report metadata; callers should
    /// fall back to [`ObjectStore::exists`] for existence checks. Backends that
    /// can report metadata return `Err(NotFound)` for a missing blob.
    ///
    /// # Errors
    ///
    /// Returns [`ObjectStoreError::NotFound`] for a missing blob and the
    /// backend's own error when the stat request fails.
    fn metadata(
        &self,
        _organization_id: &str,
        _checksum: &str,
    ) -> Result<Option<ObjectMetadata>, ObjectStoreError> {
        Ok(None)
    }

    /// Build a URL a client can use to `method` the blob directly.
    ///
    /// # Errors
    ///
    /// Returns the backend's signing or configuration error; no request is made.
    fn presigned_url(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
    ) -> Result<String, ObjectStoreError>;

    /// Cheap liveness probe used by `GET /_status`.
    ///
    /// Local storage checks that the data directory is readable and writable;
    /// S3-compatible storage performs a bounded bucket request. The default is
    /// a successful no-op so test doubles need only implement blob operations.
    ///
    /// # Errors
    ///
    /// Returns the backend's probe error, for example an unreadable data
    /// directory or an unreachable bucket.
    fn health_check(&self) -> Result<(), ObjectStoreError> {
        Ok(())
    }

    /// Name of the backing bucket, when the backend has one.
    ///
    /// Local storage has no bucket and returns `None`; the name is only used
    /// for log lines and never to build keys.
    fn bucket(&self) -> Option<&str> {
        None
    }
}

/// Key layout shared by both backends: `organization-{org}/checksum-{checksum}`.
pub fn object_key(organization_id: &str, checksum: &str) -> String {
    format!("organization-{organization_id}/checksum-{checksum}")
}

/// Filesystem path for the local backend.
pub fn object_path(root: &Path, organization_id: &str, checksum: &str) -> PathBuf {
    let key = object_key(organization_id, checksum);
    key.split('/')
        .fold(root.to_path_buf(), |path, segment| path.join(segment))
}

/// Local filesystem backend used by the default single-binary deployment.
#[derive(Debug, Clone)]
pub struct LocalObjectStore {
    root: PathBuf,
    secret: String,
    base_url: String,
    presign_expiry_seconds: u64,
    last_probe_sweep: Arc<AtomicU64>,
}

impl LocalObjectStore {
    /// Build a store rooted at `root`, signing `/bookshelf` tokens with `secret`
    /// and prefixing generated URLs with `base_url`.
    ///
    /// The directory is created on first use, not here, so construction never
    /// fails on a read-only or not-yet-mounted filesystem.
    pub fn new(root: impl Into<PathBuf>, secret: &str, base_url: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            secret: secret.to_string(),
            base_url: base_url.into(),
            presign_expiry_seconds: DEFAULT_PRESIGN_EXPIRY_SECONDS,
            last_probe_sweep: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Override the lifetime of tokens embedded in local presigned URLs.
    ///
    /// Values above [`MAX_BOOKSHELF_TOKEN_LIFETIME_SECONDS`] are clamped so a
    /// generated URL is always accepted by the verifier.
    #[must_use]
    pub fn with_presign_expiry_seconds(mut self, seconds: u64) -> Self {
        self.presign_expiry_seconds = seconds.min(MAX_BOOKSHELF_TOKEN_LIFETIME_SECONDS);
        self
    }

    /// Lifetime in seconds of the tokens embedded in generated URLs.
    pub fn presign_expiry_seconds(&self) -> u64 {
        self.presign_expiry_seconds
    }

    /// Directory the blobs are stored below.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Generate a token that expires at the configured lifetime from now.
    pub fn token(&self, method: &str, organization_id: &str, checksum: &str) -> String {
        let expires_at = unix_timestamp().saturating_add(self.presign_expiry_seconds);
        self.token_with_expiry(method, organization_id, checksum, expires_at)
    }

    /// Generate a token bound to an explicit expiry time (Unix seconds).
    pub fn token_with_expiry(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
        expires_at: u64,
    ) -> String {
        bookshelf_token(&self.secret, method, organization_id, checksum, expires_at)
    }

    /// Verify a token against the current time.
    pub fn verify(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
        expires_at: u64,
        token: &str,
    ) -> bool {
        self.verify_at(
            method,
            organization_id,
            checksum,
            expires_at,
            token,
            unix_timestamp(),
        )
    }

    /// Verify a token against a caller-supplied clock. Exposed for tests.
    pub fn verify_at(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
        expires_at: u64,
        token: &str,
        now: u64,
    ) -> bool {
        bookshelf_token_matches_at(
            &self.secret,
            method,
            organization_id,
            checksum,
            expires_at,
            token,
            now,
        )
    }

    fn path(&self, organization_id: &str, checksum: &str) -> PathBuf {
        object_path(&self.root, organization_id, checksum)
    }
}

impl ObjectStore for LocalObjectStore {
    fn put(
        &self,
        organization_id: &str,
        checksum: &str,
        data: &[u8],
    ) -> Result<(), ObjectStoreError> {
        if md5_hex(data) != checksum {
            return Err(ObjectStoreError::ChecksumMismatch);
        }

        let path = self.path(organization_id, checksum);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // The blob is content-addressed, so concurrent writers of the same
        // checksum hold identical bytes. They must still not share one temp
        // file: writer B truncating the inode writer A is about to publish can
        // expose a partial blob, and the loser's rename would fail with ENOENT.
        let (temporary, mut file) = {
            let mut attempt = 0u32;
            loop {
                let temporary = unique_part_path(&path);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)
                {
                    Ok(file) => break (temporary, file),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 8 =>
                    {
                        attempt += 1;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        };
        {
            use std::io::Write;
            let written = file.write_all(data).and_then(|()| file.sync_all());
            if let Err(error) = written {
                drop(file);
                let _ = std::fs::remove_file(&temporary);
                return Err(error.into());
            }
        }
        drop(file);
        if let Err(error) = std::fs::rename(&temporary, &path) {
            let _ = std::fs::remove_file(&temporary);
            // Another writer published the same checksum first. The bytes are
            // identical, so the object is present and the upload succeeded.
            if path.is_file() {
                return Ok(());
            }
            return Err(error.into());
        }
        Ok(())
    }

    fn get(&self, organization_id: &str, checksum: &str) -> Result<Vec<u8>, ObjectStoreError> {
        let path = self.path(organization_id, checksum);
        if !path.is_file() {
            return Err(ObjectStoreError::NotFound);
        }
        Ok(std::fs::read(path)?)
    }

    fn exists(&self, organization_id: &str, checksum: &str) -> bool {
        self.path(organization_id, checksum).is_file()
    }

    fn delete(&self, organization_id: &str, checksum: &str) -> Result<bool, ObjectStoreError> {
        let path = self.path(organization_id, checksum);
        if path.is_file() {
            std::fs::remove_file(path)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn metadata(
        &self,
        organization_id: &str,
        checksum: &str,
    ) -> Result<Option<ObjectMetadata>, ObjectStoreError> {
        match std::fs::metadata(self.path(organization_id, checksum)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(ObjectMetadata {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            })),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Err(ObjectStoreError::NotFound)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn presigned_url(
        &self,
        method: &str,
        organization_id: &str,
        checksum: &str,
    ) -> Result<String, ObjectStoreError> {
        let expires_at = unix_timestamp().saturating_add(self.presign_expiry_seconds);
        let token = self.token_with_expiry(method, organization_id, checksum, expires_at);
        Ok(format!(
            "{}/bookshelf/organizations/{organization_id}/checksums/{checksum}?token={token}&exp={expires_at}",
            self.base_url
        ))
    }

    fn health_check(&self) -> Result<(), ObjectStoreError> {
        // Create the root if a fresh deployment has not written a blob yet, then
        // verify both read and write access. Each call uses a unique probe path
        // so concurrent health checks cannot delete each other's file.
        std::fs::create_dir_all(&self.root)?;
        // Opening the directory is also the read-access check. The iterator is
        // only consumed when the rate-limited orphan sweep runs.
        let entries = std::fs::read_dir(&self.root)?;

        // Best-effort cleanup of probe files left behind by a crash. Only
        // files older than an hour are removed, so an in-flight probe from
        // another process is never touched. Sweep at most once per hour; the
        // CAS keeps concurrent health checks from all scanning the root.
        let now = SystemTime::now();
        let now_secs = now
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        let previous = self.last_probe_sweep.load(Ordering::Relaxed);
        let due = now_secs.saturating_sub(previous) >= HEALTH_PROBE_SWEEP_INTERVAL.as_secs();
        if due
            && self
                .last_probe_sweep
                .compare_exchange(previous, now_secs, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with(HEALTH_PROBE_PREFIX) {
                    continue;
                }
                let Ok(metadata) = entry.metadata() else {
                    continue;
                };
                if !metadata.is_file() {
                    continue;
                }
                let Ok(modified) = metadata.modified() else {
                    continue;
                };
                let Ok(age) = now.duration_since(modified) else {
                    continue;
                };
                if age >= HEALTH_PROBE_SWEEP_AGE {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }

        let nonce = HEALTH_PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let timestamp = now
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let probe = self.root.join(format!(
            "{HEALTH_PROBE_PREFIX}{}-{nonce}-{timestamp}",
            std::process::id()
        ));
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&probe)?;
            file.write_all(b"ok")?;
        }
        match std::fs::remove_file(&probe) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// HMAC token used by the local `/bookshelf` routes.
///
/// The expiry is part of the signed payload, so clients cannot extend a token
/// by editing the `exp` query parameter.
pub fn bookshelf_token(
    secret: &str,
    method: &str,
    organization_id: &str,
    checksum: &str,
    expires_at: u64,
) -> String {
    let mut mac = bookshelf_mac(secret.as_bytes());
    mac.update(format!("{method}:{organization_id}:{checksum}:{expires_at}").as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Start an HMAC-SHA256 over `key`. HMAC accepts keys of any length, so the
/// constructor cannot fail here.
fn bookshelf_mac(key: &[u8]) -> HmacSha256 {
    HmacSha256::new_from_slice(key).expect("HMAC accepts any key")
}

/// Return whether an expiry is plausible at `now`.
///
/// Expiries in the past and expiries more than
/// [`MAX_BOOKSHELF_TOKEN_LIFETIME_SECONDS`] in the future are rejected.
pub fn bookshelf_token_expiry_valid(expires_at: u64, now: u64) -> bool {
    expires_at > now && expires_at <= now.saturating_add(MAX_BOOKSHELF_TOKEN_LIFETIME_SECONDS)
}

/// Constant-time verification of a local `/bookshelf` token at the current time.
///
/// An empty secret always fails so a missing configuration cannot become an
/// authentication bypass.
pub fn bookshelf_token_matches(
    secret: &str,
    method: &str,
    organization_id: &str,
    checksum: &str,
    expires_at: u64,
    token: &str,
) -> bool {
    bookshelf_token_matches_at(
        secret,
        method,
        organization_id,
        checksum,
        expires_at,
        token,
        unix_timestamp(),
    )
}

/// Constant-time verification against a caller-supplied clock.
pub fn bookshelf_token_matches_at(
    secret: &str,
    method: &str,
    organization_id: &str,
    checksum: &str,
    expires_at: u64,
    token: &str,
    now: u64,
) -> bool {
    if secret.is_empty() || !bookshelf_token_expiry_valid(expires_at, now) {
        return false;
    }
    let expected = bookshelf_token(secret, method, organization_id, checksum, expires_at);
    expected.as_bytes().ct_eq(token.as_bytes()).into()
}

/// Lowercase hex MD5 of `data`, the checksum form used in object keys.
pub fn md5_hex(data: &[u8]) -> String {
    hex::encode(Md5::digest(data))
}

/// Base64 of the raw MD5 digest of `data`, the form S3's `content-md5` wants.
pub fn md5_base64(data: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    STANDARD.encode(Md5::digest(data))
}

/// Base64-encode the raw MD5 digest represented by a hex checksum.
///
/// S3's `content-md5` header is the base64 form of the digest bytes, not of
/// the hex string. Returns `None` when the checksum is not valid hex.
pub fn checksum_md5_base64(checksum: &str) -> Option<String> {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let digest = hex::decode(checksum).ok()?;
    Some(STANDARD.encode(digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_use_the_upstream_layout() {
        assert_eq!(
            object_key("acme", "abc123"),
            "organization-acme/checksum-abc123"
        );
        assert_eq!(
            object_path(Path::new("/data"), "acme", "abc123"),
            PathBuf::from("/data/organization-acme/checksum-abc123")
        );
    }

    #[test]
    fn no_bucket_error_names_the_missing_bucket() {
        assert_eq!(
            ObjectStoreError::NoOrgBucket.to_string(),
            "organization has no object store bucket"
        );
    }

    #[test]
    fn empty_secret_never_authenticates() {
        let now = 1_700_000_000;
        assert!(!bookshelf_token_matches_at(
            "",
            "GET",
            "acme",
            "abc",
            now + 900,
            "anything",
            now
        ));
    }

    #[test]
    fn expiry_bounds_are_enforced() {
        let now = 1_700_000_000;
        assert!(bookshelf_token_expiry_valid(now + 1, now));
        assert!(!bookshelf_token_expiry_valid(now, now), "already expired");
        assert!(!bookshelf_token_expiry_valid(now - 1, now), "expired");
        assert!(
            !bookshelf_token_expiry_valid(now + MAX_BOOKSHELF_TOKEN_LIFETIME_SECONDS + 1, now),
            "future-distant expiry must be rejected"
        );
    }

    #[test]
    fn local_health_check_verifies_read_and_write_access() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("bookshelf");
        let store = LocalObjectStore::new(&root, "secret", "http://localhost");

        store.health_check().unwrap();
        assert!(root.is_dir());
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn local_health_check_fails_when_the_root_is_not_a_directory() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let store = LocalObjectStore::new(file.path(), "secret", "http://localhost");
        assert!(store.health_check().is_err());
    }

    #[test]
    fn concurrent_local_health_checks_use_distinct_probe_files() {
        use std::sync::{Arc, Barrier};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("bookshelf");
        let store = LocalObjectStore::new(&root, "secret", "http://localhost");
        let barrier = Arc::new(Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = store.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..10 {
                        store.health_check().unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn health_check_sweeps_only_old_orphan_probe_files() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("bookshelf");
        let store = LocalObjectStore::new(&root, "secret", "http://localhost");
        std::fs::create_dir_all(&root).unwrap();

        let stale = root.join(format!("{HEALTH_PROBE_PREFIX}stale"));
        let fresh = root.join(format!("{HEALTH_PROBE_PREFIX}fresh"));
        std::fs::write(&stale, b"stale").unwrap();
        std::fs::write(&fresh, b"fresh").unwrap();
        let stale_file = std::fs::OpenOptions::new()
            .write(true)
            .open(&stale)
            .unwrap();
        let old = SystemTime::now() - Duration::from_secs(7_200);
        stale_file
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();

        store.health_check().unwrap();
        assert!(!stale.exists(), "stale probe file was not swept");
        assert!(fresh.exists(), "a recent probe file must not be removed");
    }

    #[test]
    fn health_check_rate_limits_orphan_sweeps() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("bookshelf");
        let store = LocalObjectStore::new(&root, "secret", "http://localhost");
        std::fs::create_dir_all(&root).unwrap();

        let old = SystemTime::now() - Duration::from_secs(7_200);
        let write_stale = |path: &Path| {
            std::fs::write(path, b"stale").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(old))
                .unwrap();
        };

        let first = root.join(format!("{HEALTH_PROBE_PREFIX}first"));
        write_stale(&first);
        store.health_check().unwrap();
        assert!(!first.exists(), "the first probe should sweep stale files");

        let second = root.join(format!("{HEALTH_PROBE_PREFIX}second"));
        write_stale(&second);
        store.health_check().unwrap();
        assert!(
            second.exists(),
            "a second probe within the interval must not rescan"
        );

        store.last_probe_sweep.store(0, Ordering::Relaxed);
        store.health_check().unwrap();
        assert!(!second.exists(), "the next due probe should sweep");
    }
}

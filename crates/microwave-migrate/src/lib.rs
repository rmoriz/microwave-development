//! Offline migration/export-import support for Microwave Server.
//!
//! Migration moves data between local `microwave-store` SQLite databases or
//! PostgreSQL metadata stores and a live legacy Chef Infra Server through a
//! versioned JSON snapshot:
//!
//! ```text
//! microwave-migrate export --data-dir ./data --output snapshot.json
//! microwave-migrate export --data-dir ./data --archive snapshot.tar.gz
//! microwave-migrate export --database-url postgres://db/microwave --output snapshot.json
//! microwave-migrate import --data-dir ./new-data --input snapshot.json
//! microwave-migrate import --data-dir ./new-data --archive snapshot.tar.gz
//! microwave-migrate import --database-url postgres://db/microwave --input snapshot.json
//! microwave-migrate from-api --url https://chef.example.com \
//!     --client-name migrator --key migrator.pem --output snapshot.json
//! ```
//!
//! Default exports omit secret values (`kvpair`, OAuth grants/tokens, and OAuth
//! application secrets); pass `--include-secrets` to include them. Archives
//! add a local `bookshelf/` tree to the snapshot. Pass
//! `--include-private-keys` with `--archive` to add an explicit manifest of
//! on-disk private key and TLS certificate files under `secrets/`; the two
//! flags are independent. The live crawler signs every request with
//! `microwave_crypto::sign_request` and writes the same snapshot envelope as
//! a local export.
//!
//! The migrator does not take `database.pool_size`; its PostgreSQL connections
//! keep the store's default pool size because snapshot traffic is a single
//! sequential stream.
//!
//! Quota checks are not installed on the import store, so imports bypass them.

use chrono::{SecondsFormat, Utc};
pub use microwave_store::Compression;
use microwave_store::{
    search_job::{SearchReindexRequest, SEARCH_REINDEX_PENDING_KEY},
    AuthzRepository, IdentityRepository, ImportTargetCounts, KvRepository, SqliteStore, StoreError,
    StoreSnapshot,
};
use microwave_store_postgres::PostgresStore;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use url::Url;

mod archive;
mod crawl;
mod from_api;
mod goiardi;
mod knife_backup;
mod merge;
mod server_secrets;

pub use merge::{merge_snapshot_into, MergeSummary};

pub use archive::{
    archive_secrets_included, export_archive, export_archive_postgres,
    export_archive_postgres_with_options, export_archive_postgres_with_private_keys,
    export_archive_with_options, export_archive_with_private_keys, import_archive,
    import_archive_postgres, import_archive_postgres_with_compression,
    import_archive_postgres_with_private_keys, import_archive_with_compression,
    import_archive_with_private_keys, PrivateKeyExportOptions, PrivateKeyImportOptions,
    ARCHIVE_BOOKSHELF_PREFIX, ARCHIVE_SECRETS_FILES_PREFIX, ARCHIVE_SECRETS_MANIFEST,
    ARCHIVE_SECRETS_PREFIX, ARCHIVE_SNAPSHOT_ENTRY,
};
pub use from_api::{
    crawl_from_api, crawl_from_api_with_summary, from_api_with_options,
    from_api_with_options_with_summary, read_private_key, BlobDownloadSummary, FromApiOptions,
};
pub use goiardi::{
    apply_default_policy, crawl_from_goiardi, from_goiardi_with_options, validate_snapshot,
    ClientDataBagWrites, Crawler, GoiardiOptions, GoiardiSummary,
};
pub use knife_backup::{
    apply_knife_backup_plan_postgres, apply_knife_backup_plan_postgres_with_options,
    apply_knife_backup_plan_sqlite, apply_knife_backup_plan_sqlite_with_options,
    import_knife_backup, import_knife_backup_postgres,
    import_knife_backup_postgres_with_compression, import_knife_backup_to, prepare_knife_backup,
    KnifeBackupApplyOptions, KnifeBackupPlan, KnifeBackupSummary,
};
pub use server_secrets::{
    apply_server_secrets, prepare_server_secrets, ServerSecretWrite, ServerSecretsOptions,
    ServerSecretsPlan,
};

/// Value of the snapshot envelope's `format` field.
pub const SNAPSHOT_FORMAT: &str = "microwave-server-snapshot";
/// Snapshot schema version supported by this build.
pub const SNAPSHOT_VERSION: u32 = 1;
/// Database file name used inside a data directory.
pub const DATABASE_FILE: &str = "microwave.db";

/// A versioned, full-fidelity migration snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Envelope marker; must equal [`SNAPSHOT_FORMAT`].
    pub format: String,
    /// Envelope schema version; must equal [`SNAPSHOT_VERSION`].
    pub version: u32,
    /// RFC 3339 UTC timestamp of when the snapshot was written.
    pub generated_at: String,
    /// Where the snapshot came from.
    pub source: SnapshotSource,
    /// Whether this document includes `kvpair`, OAuth grants/tokens, and OAuth
    /// application secrets. Default exports set this to `false` and redact the
    /// values. Old snapshots omit the field and are treated as `false`; their
    /// data still imports unchanged.
    #[serde(default)]
    pub secrets_included: bool,
    /// The store tables carried by this snapshot.
    pub data: StoreSnapshot,
}

/// Where a snapshot came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnapshotSource {
    /// Which kind of source produced the snapshot.
    pub kind: SnapshotSourceKind,
    /// Legacy API base URL, for crawls. `None` for local exports.
    pub url: Option<String>,
    /// Data directory the export read, for local exports.
    pub data_dir: Option<String>,
    /// Layout of the source data, e.g. `goiardi`. Snapshots written before the
    /// field existed omit it and are imported with merge semantics.
    #[serde(default)]
    pub layout: Option<String>,
}

impl Default for SnapshotSource {
    fn default() -> Self {
        Self {
            kind: SnapshotSourceKind::LocalStore,
            url: None,
            data_dir: None,
            layout: None,
        }
    }
}

/// Whether an export carries secret material.
///
/// Secrets are private keys, password hashes and OAuth tokens. An export that
/// omits them can still be imported, but every credential must be reissued
/// afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecretExport {
    /// Include private keys, password hashes and tokens.
    Include,
    /// Redact every secret-bearing column.
    Omit,
}

impl From<bool> for SecretExport {
    fn from(include: bool) -> Self {
        if include {
            Self::Include
        } else {
            Self::Omit
        }
    }
}

impl SecretExport {
    /// Whether secrets are part of this export.
    pub fn includes(self) -> bool {
        matches!(self, Self::Include)
    }
}

/// Which kind of source produced a snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "the snapshot sources are a closed set parsed from the manifest"
)]
pub enum SnapshotSourceKind {
    /// A local `microwave-store` database.
    #[default]
    LocalStore,
    /// A live legacy Chef Infra Server or goiardi API.
    LegacyApi,
}

/// Every way a migration step can fail.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// An input file could not be opened or read.
    #[error("failed to read {path}: {source}")]
    Read {
        /// File that could not be read.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// An output file could not be created or written.
    #[error("failed to write {path}: {source}")]
    Write {
        /// File that could not be written.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// The SQLite database to export does not exist.
    #[error("database {} does not exist", .0.display())]
    MissingDatabase(PathBuf),
    /// The snapshot file is not valid JSON for the envelope.
    #[error("invalid snapshot JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// The envelope's `format` field is not [`SNAPSHOT_FORMAT`].
    #[error("unsupported snapshot format {0:?}; expected {SNAPSHOT_FORMAT:?}")]
    UnsupportedFormat(String),
    /// The envelope's `version` field is not [`SNAPSHOT_VERSION`].
    #[error("unsupported snapshot version {found}; this build supports {supported}")]
    UnsupportedVersion {
        /// Version found in the snapshot.
        found: u32,
        /// Version this build writes and reads.
        supported: u32,
    },
    /// A store backend call failed.
    #[error("storage error: {0}")]
    Store(#[from] StoreError),
    /// The server configuration could not be loaded.
    #[error("configuration error: {0}")]
    Config(String),
    /// A legacy API URL is not an absolute `http`/`https` URL.
    #[error("invalid legacy API URL {0:?}; expected an http:// or https:// URL")]
    InvalidUrl(String),
    /// The legacy API answered with a non-success status.
    #[error("legacy API request to {url} failed with HTTP {status}: {message}")]
    Api {
        /// Requested URL.
        url: String,
        /// HTTP status code returned.
        status: u16,
        /// Server-supplied error message, when any.
        message: String,
    },
    /// The legacy API request never produced a response.
    #[error("legacy API request to {url} failed: {message}")]
    Transport {
        /// Requested URL.
        url: String,
        /// Transport-level failure description.
        message: String,
    },
    /// The legacy API returned a body that could not be interpreted.
    #[error("invalid response from {url}: {message}")]
    InvalidApiResponse {
        /// Requested URL.
        url: String,
        /// What was wrong with the body.
        message: String,
    },
    /// A knife-ec-backup directory is missing files or has an unexpected layout.
    #[error("invalid knife-ec-backup directory {path}: {message}")]
    InvalidBackup {
        /// Directory that was inspected.
        path: PathBuf,
        /// What is missing or malformed.
        message: String,
    },
    /// An object store (bookshelf) call failed.
    #[error("object store error: {0}")]
    ObjectStore(#[from] microwave_objectstore::ObjectStoreError),
    /// Server secret or certificate import failed.
    #[error("server secrets import: {0}")]
    ServerSecrets(String),
    /// ACL grants were written but the compensating rollback also failed.
    #[error("ACL rollback failed: {0}")]
    AclRollback(String),
    /// `server-admins` membership was written but the compensating rollback also failed.
    #[error("server-admins membership rollback failed: {0}")]
    AdminRollback(String),
    /// The target already has the snapshot user under a different id.
    #[error(
        "target store already has user {username:?} with a different id; re-run with --merge-users to reuse it"
    )]
    ExistingUser {
        /// Conflicting username.
        username: String,
    },
    /// A goiardi snapshot was imported into a target that is not empty.
    #[error(
        "target already contains data (orgs: {orgs}, users: {users}); goiardi imports do not merge, use a fresh data directory or database"
    )]
    TargetNotEmpty {
        /// Organizations already in the target.
        orgs: i64,
        /// Users already in the target.
        users: i64,
    },
    /// The target's bootstrap superuser is also a user in the snapshot.
    #[error("target superuser {user:?} is also a user in the snapshot; import with the default superuser name and set auth.superuser_name afterwards")]
    SuperuserCollision {
        /// Username shared by the superuser and the snapshot.
        user: String,
    },
    /// Signing, key parsing, or symmetric crypto failed.
    #[error("crypto error: {0}")]
    Crypto(#[from] microwave_crypto::CryptoError),
    /// The current-thread Tokio runtime could not be built.
    #[error("failed to build tokio runtime: {0}")]
    Runtime(String),
    /// A destructive operation did not receive the confirmation it requires.
    #[error("{0}")]
    Confirmation(String),
    /// The database URL is not a parseable PostgreSQL URL.
    #[error("invalid PostgreSQL database URL")]
    InvalidDatabaseUrl,
    /// The archive is unreadable, lacks a required entry, or has an unsafe path.
    #[error("invalid migration archive: {0}")]
    Archive(String),
    /// The snapshot's data failed semantic validation.
    #[error("snapshot validation failed: {0}")]
    Validation(String),
}

/// Export the store under `data_dir` to a JSON snapshot at `output`.
///
/// This default form omits secret-bearing values. Use
/// [`export_with_options`] with [`SecretExport::Include`] only when the output
/// will be handled as a credential.
///
/// # Errors
///
/// Returns [`MigrateError::MissingDatabase`] when the database file is absent,
/// [`MigrateError::Store`] on a store read failure, and
/// [`MigrateError::Write`] when the snapshot cannot be written.
pub fn export(data_dir: &Path, output: &Path) -> Result<(), MigrateError> {
    export_with_options(data_dir, output, SecretExport::Omit)
}

/// Export the store under `data_dir`, optionally including secrets.
///
/// # Errors
///
/// Returns [`MigrateError::MissingDatabase`] when the database file is absent,
/// [`MigrateError::Store`] on a store read failure, and
/// [`MigrateError::Write`] when the snapshot cannot be written.
pub fn export_with_options(
    data_dir: &Path,
    output: &Path,
    secrets: SecretExport,
) -> Result<(), MigrateError> {
    export_database_with_options(&data_dir.join(DATABASE_FILE), output, secrets)
}

/// Export a specific SQLite database to a JSON snapshot.
///
/// This default form omits secret-bearing values.
///
/// # Errors
///
/// Returns [`MigrateError::MissingDatabase`] when the database file is absent,
/// [`MigrateError::Store`] on a store read failure, and
/// [`MigrateError::Write`] when the snapshot cannot be written.
pub fn export_database(database: &Path, output: &Path) -> Result<(), MigrateError> {
    export_database_with_options(database, output, SecretExport::Omit)
}

/// Export a specific SQLite database, optionally including secrets.
///
/// # Errors
///
/// Returns [`MigrateError::MissingDatabase`] when the database file is absent,
/// [`MigrateError::Store`] on a store read failure, and
/// [`MigrateError::Write`] when the snapshot cannot be written.
pub fn export_database_with_options(
    database: &Path,
    output: &Path,
    secrets: SecretExport,
) -> Result<(), MigrateError> {
    if !database.is_file() {
        return Err(MigrateError::MissingDatabase(database.to_path_buf()));
    }

    let store = SqliteStore::open_read_only(database)?;
    let data = store.export_snapshot_with_options(secrets.includes())?;
    let snapshot = Snapshot {
        format: SNAPSHOT_FORMAT.to_string(),
        version: SNAPSHOT_VERSION,
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        source: SnapshotSource {
            kind: SnapshotSourceKind::LocalStore,
            url: None,
            data_dir: Some(data_dir_of(database)),
            layout: None,
        },
        secrets_included: secrets.includes(),
        data,
    };
    write_snapshot(&snapshot, output)
}

/// Import a JSON snapshot into the store under `data_dir`, creating the
/// database when needed.
///
/// # Errors
///
/// Returns [`MigrateError::Read`] when the snapshot cannot be opened,
/// [`MigrateError::InvalidJson`] or [`MigrateError::Validation`] for a
/// malformed envelope, [`MigrateError::TargetNotEmpty`] when a goiardi
/// snapshot meets a populated target, and [`MigrateError::Store`] on a write
/// failure.
pub fn import(data_dir: &Path, input: &Path) -> Result<(), MigrateError> {
    import_with_compression(data_dir, input, Compression::default())
}

/// Import a JSON snapshot into the store under `data_dir` with an explicit
/// serialized-object compression mode.
///
/// # Errors
///
/// Returns the same variants as [`import`], plus [`MigrateError::Write`] when
/// the data directory cannot be created.
pub fn import_with_compression(
    data_dir: &Path,
    input: &Path,
    compression: Compression,
) -> Result<(), MigrateError> {
    import_database_with_compression(&data_dir.join(DATABASE_FILE), input, compression)
}

/// Import a JSON snapshot into a specific SQLite database.
///
/// # Errors
///
/// Returns [`MigrateError::Read`] when the snapshot cannot be opened,
/// [`MigrateError::InvalidJson`] or [`MigrateError::Validation`] for a
/// malformed envelope, [`MigrateError::TargetNotEmpty`] when a goiardi
/// snapshot meets a populated target, and [`MigrateError::Store`] on a write
/// failure.
pub fn import_database(database: &Path, input: &Path) -> Result<(), MigrateError> {
    import_database_with_compression(database, input, Compression::default())
}

/// Import a JSON snapshot into a specific SQLite database, writing
/// serialized objects with the configured compression mode.
///
/// Global groups whose name already exists in the target are reused, with the
/// snapshot's authz references rewritten to the existing ids. This keeps the
/// bootstrap `server-admins` row from colliding on its unique name.
///
/// # Errors
///
/// Returns [`MigrateError::Read`] when the snapshot cannot be opened,
/// [`MigrateError::InvalidJson`] or [`MigrateError::Validation`] for a
/// malformed envelope, [`MigrateError::Write`] when the database directory
/// cannot be created, [`MigrateError::TargetNotEmpty`] and
/// [`MigrateError::SuperuserCollision`] for a goiardi snapshot that does not
/// fit the target, and [`MigrateError::Store`] on a write failure.
pub fn import_database_with_compression(
    database: &Path,
    input: &Path,
    compression: Compression,
) -> Result<(), MigrateError> {
    let mut snapshot = read_snapshot(input)?;
    if let Some(parent) = database.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let store = SqliteStore::open_with_compression(database, compression)?;
    let counts = store.import_target_counts()?;
    let target_users = if goiardi_preflight_allows_users(&counts, snapshot.source.layout.as_deref())
    {
        store
            .list_users()?
            .into_iter()
            .map(|user| user.username)
            .collect()
    } else {
        Vec::new()
    };
    let snapshot_users: Vec<String> = snapshot
        .data
        .users
        .iter()
        .map(|user| user.username.clone())
        .collect();
    ensure_empty_goiardi_target(
        &counts,
        &target_users,
        &snapshot_users,
        snapshot.source.layout.as_deref(),
    )?;
    if !snapshot.data.global_groups.is_empty() {
        reconcile_global_groups(
            &mut snapshot.data,
            &existing_global_groups(store.list_global_groups()?),
        );
    }
    if !snapshot.data.global_containers.is_empty() {
        reconcile_global_containers(
            &mut snapshot.data,
            &existing_global_containers(store.list_global_containers()?),
        );
    }
    if counts.orgs > 0 || counts.users > 0 {
        let existing = store.export_snapshot_with_options(false)?;
        merge_snapshot_into(&existing, &mut snapshot.data);
    }
    mark_search_reindex_pending(&store)?;
    if let Err(error) = store.import_snapshot(&snapshot.data) {
        let _ = store.remove_kv(SEARCH_REINDEX_PENDING_KEY);
        return Err(error.into());
    }
    Ok(())
}

/// Export a PostgreSQL metadata store to a JSON snapshot.
///
/// This connects without applying the embedded schema, so it works with a
/// read-only database role. The schema must already exist (the server creates
/// it on startup). The connection URL is never written to the snapshot.
///
/// The function is synchronous and owns a current-thread Tokio runtime. Do not
/// call it from inside an existing Tokio runtime; use the async
/// [`PostgresStore`] methods directly in that case.
///
/// # Errors
///
/// Returns [`MigrateError::InvalidDatabaseUrl`] for a non-PostgreSQL URL,
/// [`MigrateError::Runtime`] when the Tokio runtime cannot be built, and
/// [`MigrateError::Store`], [`MigrateError::Crypto`] or
/// [`MigrateError::Write`] when the export or the file write fails.
pub fn export_postgres(database_url: &str, output: &Path) -> Result<(), MigrateError> {
    export_postgres_with_options(database_url, output, SecretExport::Omit)
}

/// Export a PostgreSQL metadata store, optionally including secrets.
///
/// # Errors
///
/// Returns [`MigrateError::InvalidDatabaseUrl`] for a non-PostgreSQL URL,
/// [`MigrateError::Runtime`] when the Tokio runtime cannot be built, and
/// [`MigrateError::Store`], [`MigrateError::Crypto`] or
/// [`MigrateError::Write`] when the export or the file write fails.
pub fn export_postgres_with_options(
    database_url: &str,
    output: &Path,
    secrets: SecretExport,
) -> Result<(), MigrateError> {
    validate_postgres_url(database_url)?;
    let runtime = runtime()?;
    let store = runtime.block_on(PostgresStore::connect_existing(database_url))?;
    let data = runtime.block_on(store.export_snapshot_with_options(secrets.includes()))?;
    let snapshot = Snapshot {
        format: SNAPSHOT_FORMAT.to_string(),
        version: SNAPSHOT_VERSION,
        generated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        source: SnapshotSource {
            kind: SnapshotSourceKind::LocalStore,
            url: None,
            data_dir: None,
            layout: None,
        },
        secrets_included: secrets.includes(),
        data,
    };
    write_snapshot(&snapshot, output)
}

/// Import a JSON snapshot into a PostgreSQL metadata store.
///
/// The import runs in one database transaction and preserves source ids,
/// authz ids, timestamps, hashes, and keys. Importing the same snapshot twice
/// is idempotent, unless the snapshot is a goiardi snapshot: that layout does
/// not merge and is refused when the target already holds data.
///
/// Global groups whose name already exists in the target are reused first, with
/// the snapshot's authz references rewritten to the existing ids, so the
/// bootstrap `server-admins` row does not collide on its unique name.
///
/// The function is synchronous and owns a current-thread Tokio runtime. Do not
/// call it from inside an existing Tokio runtime; use the async
/// [`PostgresStore`] methods directly in that case.
///
/// # Errors
///
/// Returns [`MigrateError::InvalidDatabaseUrl`] for a non-PostgreSQL URL,
/// [`MigrateError::Read`], [`MigrateError::InvalidJson`] or
/// [`MigrateError::Validation`] for an unreadable or malformed snapshot,
/// [`MigrateError::Runtime`] when the Tokio runtime cannot be built, and
/// [`MigrateError::Store`] or [`MigrateError::TargetNotEmpty`] when the import
/// is refused or fails.
pub fn import_postgres(database_url: &str, input: &Path) -> Result<(), MigrateError> {
    import_postgres_with_compression(database_url, input, Compression::default())
}

/// Import a JSON snapshot into PostgreSQL, writing serialized objects with the
/// configured compression mode.
///
/// # Errors
///
/// Returns [`MigrateError::InvalidDatabaseUrl`] for a non-PostgreSQL URL,
/// [`MigrateError::Read`], [`MigrateError::InvalidJson`] or
/// [`MigrateError::Validation`] for an unreadable or malformed snapshot,
/// [`MigrateError::Runtime`] when the Tokio runtime cannot be built, and
/// [`MigrateError::Store`] or [`MigrateError::TargetNotEmpty`] when the import
/// is refused or fails.
pub fn import_postgres_with_compression(
    database_url: &str,
    input: &Path,
    compression: Compression,
) -> Result<(), MigrateError> {
    validate_postgres_url(database_url)?;
    let mut snapshot = read_snapshot(input)?;
    let runtime = runtime()?;
    let store = runtime.block_on(PostgresStore::connect_with_compression(
        database_url,
        compression,
    ))?;
    let counts = runtime.block_on(store.import_target_counts())?;
    let target_users = if goiardi_preflight_allows_users(&counts, snapshot.source.layout.as_deref())
    {
        runtime
            .block_on(store.list_users())?
            .into_iter()
            .map(|user| user.username)
            .collect()
    } else {
        Vec::new()
    };
    let snapshot_users: Vec<String> = snapshot
        .data
        .users
        .iter()
        .map(|user| user.username.clone())
        .collect();
    ensure_empty_goiardi_target(
        &counts,
        &target_users,
        &snapshot_users,
        snapshot.source.layout.as_deref(),
    )?;
    if !snapshot.data.global_groups.is_empty() {
        let existing = existing_global_groups(runtime.block_on(store.list_global_groups())?);
        reconcile_global_groups(&mut snapshot.data, &existing);
    }
    if !snapshot.data.global_containers.is_empty() {
        let existing =
            existing_global_containers(runtime.block_on(store.list_global_containers())?);
        reconcile_global_containers(&mut snapshot.data, &existing);
    }
    if counts.orgs > 0 || counts.users > 0 {
        let existing = runtime.block_on(store.export_snapshot_with_options(false))?;
        merge_snapshot_into(&existing, &mut snapshot.data);
    }
    mark_search_reindex_pending_postgres(&store, &runtime)?;
    if let Err(error) = runtime.block_on(store.import_snapshot(&snapshot.data)) {
        let _ = runtime.block_on(store.remove_kv(SEARCH_REINDEX_PENDING_KEY));
        return Err(error.into());
    }
    Ok(())
}

/// Whether the goiardi preflight has to look at the target user names at all.
fn goiardi_preflight_allows_users(counts: &ImportTargetCounts, layout: Option<&str>) -> bool {
    layout == Some("goiardi") && counts.orgs == 0 && counts.users <= 1
}

/// Goiardi snapshots carry a fresh-install layout and are imported without
/// merging, so the target may hold at most the bootstrap superuser.
///
/// A bootstrap superuser named like a snapshot user collides on the unique
/// username. Only a name the snapshot does not carry is safe — normally the
/// default `pivotal` — so the import refuses and points at renaming
/// `auth.superuser_name` afterwards.
fn ensure_empty_goiardi_target(
    target: &ImportTargetCounts,
    target_users: &[String],
    snapshot_users: &[String],
    layout: Option<&str>,
) -> Result<(), MigrateError> {
    if layout != Some("goiardi") {
        return Ok(());
    }
    if target.orgs > 0 || target.users > 1 {
        return Err(MigrateError::TargetNotEmpty {
            orgs: target.orgs,
            users: target.users,
        });
    }
    if target.users == 1 {
        if let Some(user) = target_users
            .first()
            .filter(|user| snapshot_users.contains(user))
        {
            return Err(MigrateError::SuperuserCollision { user: user.clone() });
        }
    }
    Ok(())
}

/// Flatten a store's global groups into `(name, authz_id)` pairs.
fn existing_global_groups(groups: Vec<microwave_store::Group>) -> Vec<(String, String)> {
    groups
        .into_iter()
        .map(|group| (group.name, group.authz_id))
        .collect()
}

/// Reuse global groups that the target already has under the same name.
///
/// Snapshot rows are keyed by authz id but `global_groups.name` is unique, and
/// every snapshot that carries global groups (`from-api`, goiardi, and local
/// exports) repeats the target's bootstrap `server-admins` group with a
/// different authz id. Inserting it unchanged fails on the unique name after the
/// empty-target preflight has already passed. Rewriting the snapshot's authz ids
/// to the existing ones keeps every layout importable; the matching
/// `global_groups` row and its authz entity are dropped because the target
/// already holds them.
fn reconcile_global_groups(data: &mut StoreSnapshot, existing: &[(String, String)]) {
    let mut replacements: HashMap<String, String> = HashMap::new();
    for planned in &data.global_groups {
        if let Some((_, existing_authz)) = existing.iter().find(|(name, _)| name == &planned.name) {
            if existing_authz != &planned.authz_id {
                replacements.insert(planned.authz_id.clone(), existing_authz.clone());
            }
        }
    }
    let existing_names: HashSet<&str> = existing.iter().map(|(name, _)| name.as_str()).collect();
    data.global_groups
        .retain(|group| !existing_names.contains(group.name.as_str()));
    if replacements.is_empty() {
        return;
    }

    let rewrite = |value: &mut String| {
        if let Some(replacement) = replacements.get(value) {
            *value = replacement.clone();
        }
    };
    data.authz_entities
        .retain(|entity| !replacements.contains_key(&entity.authz_id));
    for row in &mut data.authz_acl_actor {
        rewrite(&mut row.target_authz_id);
        rewrite(&mut row.actor_authz_id);
    }
    for row in &mut data.authz_acl_group {
        rewrite(&mut row.target_authz_id);
        rewrite(&mut row.group_authz_id);
    }
    for row in &mut data.authz_group_actors {
        rewrite(&mut row.group_authz_id);
        rewrite(&mut row.actor_authz_id);
    }
    for row in &mut data.authz_group_groups {
        rewrite(&mut row.parent_group_authz_id);
        rewrite(&mut row.child_group_authz_id);
    }
}

/// Flatten a store's global containers into `(name, authz_id)` pairs.
pub(crate) fn existing_global_containers(
    containers: Vec<microwave_store::GlobalContainer>,
) -> Vec<(String, String)> {
    containers
        .into_iter()
        .map(|container| (container.name, container.authz_id))
        .collect()
}

/// Reuse global containers that the target already has under the same name.
///
/// A bootstrapped target always has `users` and `organizations`, while every
/// snapshot repeats them with a different authz id. Dropping the snapshot row
/// and rewriting the ACL targets keeps the import from failing on the unique
/// name while preserving any ACEs the snapshot carried.
fn reconcile_global_containers(data: &mut StoreSnapshot, existing: &[(String, String)]) {
    reconcile_global_containers_in_snapshot(data, existing);
}

/// Rewrite a snapshot's global containers so a target that already bootstrapped
/// keeps its own rows. Returns the authz-id replacements so callers with extra
/// references (the knife plan's ACL targets) can rewrite them too.
pub(crate) fn reconcile_global_containers_in_snapshot(
    data: &mut StoreSnapshot,
    existing: &[(String, String)],
) -> HashMap<String, String> {
    let mut replacements: HashMap<String, String> = HashMap::new();
    for planned in &data.global_containers {
        if let Some((_, existing_authz)) = existing.iter().find(|(name, _)| name == &planned.name) {
            if existing_authz != &planned.authz_id {
                replacements.insert(planned.authz_id.clone(), existing_authz.clone());
            }
        }
    }
    let existing_names: HashSet<&str> = existing.iter().map(|(name, _)| name.as_str()).collect();
    data.global_containers
        .retain(|container| !existing_names.contains(container.name.as_str()));
    if replacements.is_empty() {
        return replacements;
    }
    data.authz_entities
        .retain(|entity| !replacements.contains_key(&entity.authz_id));
    for row in &mut data.authz_acl_actor {
        if let Some(replacement) = replacements.get(&row.target_authz_id) {
            row.target_authz_id = replacement.clone();
        }
    }
    for row in &mut data.authz_acl_group {
        if let Some(replacement) = replacements.get(&row.target_authz_id) {
            row.target_authz_id = replacement.clone();
        }
    }
    replacements
}

/// Reject a malformed or non-PostgreSQL database URL without echoing it.
///
/// # Errors
///
/// Returns [`MigrateError::InvalidDatabaseUrl`] when the URL has neither the
/// `postgres`/`postgresql` scheme nor a parseable authority; the error never
/// repeats the URL.
pub fn validate_postgres_url(database_url: &str) -> Result<(), MigrateError> {
    if !(database_url.starts_with("postgres://") || database_url.starts_with("postgresql://")) {
        return Err(MigrateError::InvalidDatabaseUrl);
    }
    let parsed = Url::parse(database_url).map_err(|_| MigrateError::InvalidDatabaseUrl)?;
    if parsed.scheme() != "postgres" && parsed.scheme() != "postgresql" {
        return Err(MigrateError::InvalidDatabaseUrl);
    }
    Ok(())
}

/// Return a connection URL with authority and query-string passwords removed.
///
/// Used by command-line confirmation output so a `password`/`sslpassword`
/// query parameter is never echoed. Unparseable input is never echoed.
pub fn redacted_database_url(database_url: &str) -> String {
    redacted_url_with_label(database_url, "<invalid database URL>")
}

/// Return a credential-free PostgreSQL URL, or a fixed placeholder.
///
/// Use this before printing a `--database-url` target: anything that is not a
/// `postgres://`/`postgresql://` URL becomes `<invalid PostgreSQL URL>` rather
/// than being echoed.
pub fn redacted_postgres_url(database_url: &str) -> String {
    if !(database_url.starts_with("postgres://") || database_url.starts_with("postgresql://")) {
        return "<invalid PostgreSQL URL>".to_string();
    }
    redacted_url_with_label(database_url, "<invalid PostgreSQL URL>")
}

fn redacted_url_with_label(database_url: &str, invalid: &str) -> String {
    let Ok(mut parsed) = Url::parse(database_url) else {
        return invalid.to_string();
    };
    let _ = parsed.set_password(None);
    if let Some(raw_query) = parsed.query() {
        let kept_query = strip_query_secrets(raw_query);
        if kept_query.is_empty() {
            parsed.set_query(None);
        } else {
            parsed.set_query(Some(&kept_query));
        }
    }
    parsed.to_string()
}

fn strip_query_secrets(raw_query: &str) -> String {
    raw_query
        .split('&')
        .filter(|pair| {
            // Decode the whole pair: `password%3Dsecret` and
            // `options=-c%20password%3Dsecret` hide the key behind the
            // encoding, so inspecting only the raw or decoded key is not enough.
            let decoded = percent_decode_query(pair);
            let key = decoded
                .split_once('=')
                .map_or(decoded.as_str(), |(key, _)| key)
                .trim()
                .to_ascii_lowercase();
            if matches!(key.as_str(), "password" | "sslpassword" | "passwd" | "pwd") {
                return false;
            }
            !(key == "options" && decoded.to_ascii_lowercase().contains("password"))
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_decode_query(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                decoded.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Run a PostgreSQL snapshot operation on a current-thread Tokio runtime.
///
/// The migration binary and the operational CLI stay synchronous; only these
/// backend calls cross into async.
fn runtime() -> Result<tokio::runtime::Runtime, MigrateError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| MigrateError::Runtime(error.to_string()))
}

/// Record that a migration changed the metadata and the remote search index
/// needs a rebuild. The server consumes this marker on its next start.
fn mark_search_reindex_pending(store: &SqliteStore) -> Result<(), MigrateError> {
    let request = SearchReindexRequest::new("import");
    store
        .set_kv(SEARCH_REINDEX_PENDING_KEY, &request.encode())
        .map_err(MigrateError::from)
}

fn mark_search_reindex_pending_postgres(
    store: &PostgresStore,
    runtime: &tokio::runtime::Runtime,
) -> Result<(), MigrateError> {
    let request = SearchReindexRequest::new("import");
    runtime
        .block_on(store.set_kv(SEARCH_REINDEX_PENDING_KEY, &request.encode()))
        .map_err(MigrateError::from)
}

/// Crawl a live legacy Chef Infra Server into the snapshot format.
///
/// This is the compatibility entry point for callers that do not need an
/// organization filter or a non-default API version. Use
/// [`from_api_with_options`] for `--org` and `--api-version`.
///
/// # Errors
///
/// Returns [`MigrateError::Read`] when the signing key cannot be read,
/// [`MigrateError::InvalidUrl`] for a non-HTTP URL, the API/transport variants
/// when a request fails, and [`MigrateError::Write`] when the snapshot cannot
/// be written.
pub fn from_api(
    url: &str,
    client_name: &str,
    key_path: &Path,
    output: &Path,
) -> Result<(), MigrateError> {
    from_api_with_options(&FromApiOptions::new(url, client_name, key_path, output))
}

/// Read and validate a snapshot file.
///
/// # Errors
///
/// Returns [`MigrateError::Read`] when the file cannot be opened,
/// [`MigrateError::InvalidJson`] when it is not a snapshot envelope, and
/// [`MigrateError::UnsupportedFormat`] / [`MigrateError::UnsupportedVersion`]
/// when the envelope marker or version does not match this build.
pub fn read_snapshot(input: &Path) -> Result<Snapshot, MigrateError> {
    let file = std::fs::File::open(input).map_err(|source| MigrateError::Read {
        path: input.to_path_buf(),
        source,
    })?;
    let snapshot: Snapshot =
        serde_json::from_reader(BufReader::new(file)).map_err(MigrateError::InvalidJson)?;
    validate(&snapshot)?;
    Ok(snapshot)
}

/// Validate the envelope format and version.
///
/// # Errors
///
/// Returns [`MigrateError::UnsupportedFormat`] when `format` is not
/// [`SNAPSHOT_FORMAT`], and [`MigrateError::UnsupportedVersion`] when `version`
/// is not [`SNAPSHOT_VERSION`].
pub fn validate(snapshot: &Snapshot) -> Result<(), MigrateError> {
    if snapshot.format != SNAPSHOT_FORMAT {
        return Err(MigrateError::UnsupportedFormat(snapshot.format.clone()));
    }
    if snapshot.version != SNAPSHOT_VERSION {
        return Err(MigrateError::UnsupportedVersion {
            found: snapshot.version,
            supported: SNAPSHOT_VERSION,
        });
    }
    Ok(())
}

/// Write a snapshot atomically with owner-only permissions.
///
/// # Errors
///
/// Returns [`MigrateError::Write`] when the parent directory, the temporary
/// file, the serialization, or the final rename fails, and
/// [`MigrateError::InvalidJson`] when the snapshot cannot be serialized.
pub fn write_snapshot(snapshot: &Snapshot, output: &Path) -> Result<(), MigrateError> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|source| MigrateError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }

    let temporary = temporary_path(output);
    let result = (|| -> Result<(), MigrateError> {
        // The temp name is predictable (pid + timestamp), so create it
        // exclusively: two concurrent exports must not write into one file.
        // The mode is applied at creation and again after, because creation is
        // still masked by the process umask.
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(&temporary)
            .map_err(|source| MigrateError::Write {
                path: temporary.clone(),
                source,
            })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600)).map_err(
                |source| MigrateError::Write {
                    path: temporary.clone(),
                    source,
                },
            )?;
        }
        let mut writer = BufWriter::new(file);
        serde_json::to_writer_pretty(&mut writer, snapshot)?;
        writer
            .write_all(b"\n")
            .map_err(|source| MigrateError::Write {
                path: temporary.clone(),
                source,
            })?;
        writer.flush().map_err(|source| MigrateError::Write {
            path: temporary.clone(),
            source,
        })?;
        std::fs::rename(&temporary, output).map_err(|source| MigrateError::Write {
            path: output.to_path_buf(),
            source,
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn temporary_path(output: &Path) -> PathBuf {
    let name = output.file_name().map_or_else(
        || "snapshot.json".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    output.with_file_name(format!(".{name}.tmp-{}-{suffix}", std::process::id()))
}

fn data_dir_of(database: &Path) -> String {
    database
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::{redacted_database_url, redacted_postgres_url, validate_postgres_url};

    #[test]
    fn removes_authority_and_query_passwords() {
        let redacted = redacted_database_url(
            "postgres://user:authority-secret@db/microwave?password=query-secret&sslmode=require",
        );
        assert!(!redacted.contains("authority-secret"));
        assert!(!redacted.contains("query-secret"));
        assert!(!redacted.contains("password="));
        assert!(redacted.contains("sslmode=require"));
        assert!(redacted.contains("db/microwave"));
    }

    #[test]
    fn removes_sslpassword_from_the_query() {
        let redacted = redacted_database_url(
            "postgres://host/microwave?sslpassword=ssl-secret&sslmode=verify-full",
        );
        assert!(!redacted.contains("ssl-secret"));
        assert!(!redacted.contains("sslpassword"));
        assert!(redacted.contains("sslmode=verify-full"));
    }

    #[test]
    fn preserves_raw_query_encoding() {
        let redacted = redacted_database_url(
            "postgres://host/db?options=-c%20statement_timeout%3D5s&password=secret&sslmode=require",
        );
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("password="));
        assert!(redacted.contains("options=-c%20statement_timeout%3D5s"));
        assert!(!redacted.contains('+'));
    }

    #[test]
    fn validates_postgres_urls_without_echoing_them() {
        assert!(validate_postgres_url("postgres://user:secret@db/microwave").is_ok());
        assert!(validate_postgres_url("postgresql://db/microwave").is_ok());
        assert!(validate_postgres_url("mysql://user:secret@db/microwave").is_err());
        let error = validate_postgres_url("postgres://user:secret@[::bad")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secret"));
        assert!(error.contains("invalid PostgreSQL database URL"));
    }

    #[test]
    fn never_echoes_unparseable_or_non_postgres_urls() {
        let malformed = redacted_postgres_url("postgres://user:secret@[::bad");
        assert_eq!(malformed, "<invalid PostgreSQL URL>");
        assert!(!malformed.contains("secret"));

        let wrong_scheme = redacted_postgres_url("mysql://user:secret@db/microwave");
        assert_eq!(wrong_scheme, "<invalid PostgreSQL URL>");
        assert!(!wrong_scheme.contains("secret"));
    }

    #[test]
    fn strips_encoded_and_option_embedded_passwords() {
        for url in [
            "postgres://db/microwave?password%3Dsecret",
            "postgres://db/microwave?options=-c%20password%3Dsecret",
            "postgres://db/microwave?options=-c+password%3Dsecret",
        ] {
            let redacted = redacted_postgres_url(url);
            assert!(!redacted.contains("secret"), "{url} -> {redacted}");
        }
        assert_eq!(
            redacted_postgres_url("postgres://db/microwave?sslmode=require"),
            "postgres://db/microwave?sslmode=require"
        );
    }
}

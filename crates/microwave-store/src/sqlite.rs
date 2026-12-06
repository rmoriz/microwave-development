use crate::compression::Compression;
use crate::quotas::{count_quota, reject_if_full, QuotaKind, QuotaPolicy, QuotaTarget};
use crate::timing::{DbSystem, StoreTimer};
use microwave_metrics::Metrics;
use rusqlite::{Connection, OpenFlags, Transaction};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;
use thiserror::Error;

/// Every failure the metadata store can report to its callers.
///
/// The API layer maps these onto HTTP status codes: [`Self::Conflict`] is a
/// `409`, [`Self::NotFound`] a `404`, [`Self::Invalid`] a `400`,
/// [`Self::Forbidden`] a `403` and [`Self::Quota`] a `403` naming the ceiling.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StoreError {
    /// The embedded `SQLite` backend failed.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The external `PostgreSQL` backend failed; the text is the driver error.
    #[error("postgres error: {0}")]
    Postgres(String),
    /// The row already exists and the request was not an update.
    #[error("conflict: {0}")]
    Conflict(String),
    /// The requested row does not exist in this organization.
    #[error("not found: {0}")]
    NotFound(String),
    /// The request carried a value the store cannot accept, such as a
    /// malformed version or an unknown configuration spelling.
    #[error("invalid value: {0}")]
    Invalid(String),
    /// A serialized object could not be compressed or decompressed.
    #[error("serialized object compression error: {0}")]
    Compression(String),
    /// The principal is not allowed to perform this operation.
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Creating the row would exceed the organization's quota for `kind`.
    #[error("{kind} limit of {limit} reached")]
    Quota {
        /// The quota kind that is full.
        kind: QuotaKind,
        /// The configured ceiling in rows.
        limit: u64,
    },
    /// Local file I/O failed while opening, backing up or verifying a database.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// A SQLite-backed metadata store.
///
/// One connection guarded by a mutex serves every request, so writes are
/// serialized: a caller that counts rows and then inserts inside one
/// transaction sees a stable count. Cloning the store is not supported; share
/// it behind an `Arc`.
pub struct SqliteStore {
    connection: Arc<Mutex<Connection>>,
    compression: Compression,
    metrics: Arc<RwLock<Option<Arc<Metrics>>>>,
    pub(crate) quotas: RwLock<QuotaPolicy>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore")
            .field("compression", &self.compression)
            .field(
                "metrics_attached",
                &self
                    .metrics
                    .try_read()
                    .is_ok_and(|attached| attached.is_some()),
            )
            .finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// Open a database on disk, creating parent directories if needed.
    ///
    /// Runs the migration and configures WAL, foreign keys and a five second
    /// busy timeout.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Io`] when the parent directory cannot be created,
    /// and [`StoreError::Sqlite`] when the database cannot be opened, the
    /// pragmas fail or the migration fails.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with_compression(path, Compression::default())
    }

    /// Open a database on disk with an explicit serialized-object compression
    /// mode. Reads always accept both compressed and legacy plain values.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::open`]; the mode only decides how new values
    /// are written and cannot fail startup.
    pub fn open_with_compression(
        path: &Path,
        compression: Compression,
    ) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let connection = Connection::open(path)?;
        configure(&connection, StorageKind::OnDisk)?;
        migrate(&connection)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            compression,
            metrics: Arc::new(RwLock::new(None)),
            quotas: RwLock::new(QuotaPolicy::default()),
        })
    }

    /// Open a private in-memory database. Intended for tests.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the in-memory database cannot be
    /// opened, configured or migrated.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::open_in_memory_with_compression(Compression::default())
    }

    /// Open a private in-memory database with an explicit compression mode.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Self::open_in_memory`].
    pub fn open_in_memory_with_compression(compression: Compression) -> Result<Self, StoreError> {
        let connection = Connection::open_in_memory()?;
        configure(&connection, StorageKind::InMemory)?;
        migrate(&connection)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            compression,
            metrics: Arc::new(RwLock::new(None)),
            quotas: RwLock::new(QuotaPolicy::default()),
        })
    }

    /// Open an existing database without running migrations or acquiring a
    /// write lock. Used by read-only export commands.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when `path` is not a regular file, and
    /// [`StoreError::Sqlite`] when the read-only connection cannot be opened
    /// or configured.
    pub fn open_read_only(path: &Path) -> Result<Self, StoreError> {
        if !path.is_file() {
            return Err(StoreError::NotFound(format!("database {}", path.display())));
        }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            compression: Compression::default(),
            metrics: Arc::new(RwLock::new(None)),
            quotas: RwLock::new(QuotaPolicy::default()),
        })
    }

    /// Compression mode used for newly written serialized objects.
    pub fn compression(&self) -> Compression {
        self.compression
    }

    /// Attach the process metrics registry used to time store operations.
    ///
    /// The store is built before the registry exists, so this is the only
    /// attach point. A poisoned lock is treated as "no metrics attached".
    pub fn set_metrics(&self, metrics: Arc<Metrics>) {
        let mut slot = self
            .metrics
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(metrics);
    }

    pub(crate) fn quota_metrics(&self) -> Option<Arc<Metrics>> {
        self.metrics
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn quota_limit(&self, org_id: &str, kind: QuotaKind) -> Option<u64> {
        self.quotas
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .limit(org_id, kind)
    }

    /// Reject a creation that would exceed the organization's ceiling.
    ///
    /// SQLite has a single write connection, so the count inside this
    /// transaction is already serialized against other creators.
    pub(crate) fn enforce_quota(
        &self,
        tx: &Transaction<'_>,
        org_id: &str,
        target: QuotaTarget<'_>,
    ) -> Result<(), StoreError> {
        if target.is_exempt() {
            return Ok(());
        }
        let kind = target.kind();
        let Some(limit) = self.quota_limit(org_id, kind) else {
            return Ok(());
        };
        if target.exists_sqlite(tx, org_id)? {
            return Ok(());
        }
        let count = count_quota(tx, org_id, kind)?;
        reject_if_full(self.quota_metrics().as_deref(), org_id, kind, limit, count)
    }

    /// Start timing one store operation, or a no-op guard when no registry is
    /// attached.
    pub(crate) fn timer(&self, operation: &'static str) -> StoreTimer {
        let metrics = self
            .metrics
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        StoreTimer::start(metrics, DbSystem::Sqlite, operation)
    }

    pub(crate) fn connection(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Clone the shared connection handle so a blocking health probe can move
    /// its lock acquisition and query off the async runtime.
    pub(crate) fn connection_handle(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.connection)
    }

    /// Hold the shared connection lock to simulate a long-running store call.
    ///
    /// This deliberately exposes the connection guard so end-to-end health
    /// probe tests can verify that a held lock cannot stall `/_status`.
    #[doc(hidden)]
    pub fn lock_connection_for_test(&self) -> MutexGuard<'_, Connection> {
        self.connection()
    }

    /// Write a consistent snapshot of this database to `destination`.
    ///
    /// SQLite's `VACUUM INTO` includes committed WAL contents, so the copy is
    /// safe to take while the store is open. The destination must not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `destination` is not valid UTF-8,
    /// and [`StoreError::Sqlite`] when the destination already exists or the
    /// vacuum fails.
    pub fn backup_to(&self, destination: &Path) -> Result<(), StoreError> {
        let destination = destination
            .to_str()
            .ok_or_else(|| StoreError::Invalid("backup path is not valid UTF-8".into()))?;
        let connection = self.connection();
        connection.execute("VACUUM INTO ?1", [destination])?;
        Ok(())
    }

    /// Check that `path` is an intact Microwave SQLite database without
    /// modifying it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the file cannot be opened as a
    /// database, and [`StoreError::Invalid`] when the integrity check reports
    /// a problem or the file has no `users` table, which means it is not a
    /// Microwave database.
    pub fn verify_database(path: &Path) -> Result<(), StoreError> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;

        let integrity: String =
            connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(StoreError::Invalid(format!(
                "database integrity check failed: {integrity}"
            )));
        }

        let has_users: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'users'",
            [],
            |row| row.get(0),
        )?;
        if has_users == 0 {
            return Err(StoreError::Invalid(
                "file is not a Microwave database".into(),
            ));
        }
        Ok(())
    }

    /// Names of every table in the database, sorted, for schema checks and
    /// migration tooling.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the catalog query fails.
    pub fn table_names(&self) -> Result<Vec<String>, StoreError> {
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut names = Vec::new();
        for row in rows {
            names.push(row?);
        }
        Ok(names)
    }

    /// The active journal mode, for example `wal` for an on-disk database and
    /// `memory` for an in-memory one.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the pragma query fails.
    pub fn journal_mode(&self) -> Result<String, StoreError> {
        let connection = self.connection();
        Ok(connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?)
    }

    /// Whether foreign key enforcement is on, which is the store's normal
    /// state and asserted by the schema tests.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the pragma query fails.
    pub fn foreign_keys_enabled(&self) -> Result<bool, StoreError> {
        let connection = self.connection();
        let enabled: i64 = connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        Ok(enabled != 0)
    }
}

/// Where a connection's database lives, which decides whether WAL is enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageKind {
    /// A file-backed database: WAL keeps readers from blocking the writer.
    OnDisk,
    /// A private in-memory database: the default journal is enough.
    InMemory,
}

fn configure(connection: &Connection, kind: StorageKind) -> Result<(), StoreError> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
    if kind == StorageKind::OnDisk {
        let _: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    }
    Ok(())
}

fn migrate(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(include_str!("../migrations/0001_initial.sql"))?;

    // `0001_initial.sql` uses `CREATE TABLE IF NOT EXISTS`, so databases
    // created before the user profile columns existed keep their old shape.
    // Add each column only when it is missing to keep startup idempotent.
    for column in ["display_name", "first_name", "middle_name", "last_name"] {
        add_column_if_missing(connection, "users", column, "TEXT")?;
    }
    // Environment `cookbook_versions` constraints are derived on write; older
    // rows stay NULL and the solver parses the body for those.
    add_column_if_missing(connection, "environments", "cookbook_constraints", "TEXT")?;

    // SQLite used to keep pending sandbox checksums in a second table,
    // `sandbox_checksums`, alongside `sandboxed_checksums`. Copy any rows a
    // pre-removal database still has and drop the legacy table. New databases
    // never create it.
    if crate::migration::table_exists(connection, "sandbox_checksums")? {
        connection.execute_batch(
            "INSERT OR IGNORE INTO sandboxed_checksums
                 (org_id, sandbox_id, checksum, created_at)
             SELECT org_id, sandbox_id, checksum, created_at
             FROM sandbox_checksums;
             DROP TABLE sandbox_checksums;",
        )?;
    }
    Ok(())
}

/// SQL `?` placeholders for a dynamically sized `IN (...)` list.
pub(crate) fn in_placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn add_column_if_missing(
    connection: &Connection,
    table: &str,
    column: &str,
    declaration: &str,
) -> Result<(), StoreError> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(());
        }
    }
    connection.execute_batch(&format!(
        "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
    ))?;
    Ok(())
}

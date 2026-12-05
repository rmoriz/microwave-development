use chrono::{SecondsFormat, Utc};
use microwave_metrics::Metrics;
use microwave_store::{Compression, DbSystem, QuotaPolicy, StoreError, StoreTimer};
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::Row;
use std::sync::{Arc, RwLock};
use uuid::Uuid;

/// Advisory lock key used while applying the embedded schema. It serializes
/// concurrent `PostgresStore::connect` calls from multiple replicas so the
/// idempotent DDL cannot race on PostgreSQL's catalog.
const MIGRATION_ADVISORY_LOCK: i64 = 0x6d69_6372_6f77_6176;

/// Pool size used by the compatibility constructors that do not take one.
const DEFAULT_POOL_SIZE: usize = 10;

/// A PostgreSQL-backed metadata store.
///
/// The store owns a `sqlx::PgPool`; cloning is cheap and every repository
/// method is safe to call concurrently.
#[derive(Clone)]
pub struct PostgresStore {
    pool: PgPool,
    compression: Compression,
    pub(crate) metrics: Arc<RwLock<Option<Arc<Metrics>>>>,
    pub(crate) quotas: Arc<RwLock<QuotaPolicy>>,
}

impl std::fmt::Debug for PostgresStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let metrics = self
            .metrics
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        f.debug_struct("PostgresStore")
            .field("pool", &self.pool)
            .field("compression", &self.compression)
            .field("metrics_attached", &metrics)
            .finish_non_exhaustive()
    }
}

impl PostgresStore {
    /// Connect to PostgreSQL and apply the unified schema.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the pool cannot be opened or the
    /// schema migration fails.
    pub async fn connect(database_url: &str) -> Result<Self, StoreError> {
        Self::connect_with_compression(database_url, Compression::default()).await
    }

    /// Connect to PostgreSQL, apply the unified schema, and use an explicit
    /// serialized-object compression mode for new writes.
    ///
    /// Opens the pool with the default size; use
    /// [`PostgresStore::connect_with_compression_and_pool`] to size it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the pool cannot be opened or the
    /// schema migration fails.
    pub async fn connect_with_compression(
        database_url: &str,
        compression: Compression,
    ) -> Result<Self, StoreError> {
        Self::connect_with_compression_and_pool(database_url, compression, DEFAULT_POOL_SIZE).await
    }

    /// Connect to PostgreSQL, apply the unified schema, and use an explicit
    /// compression mode and connection-pool size.
    ///
    /// `pool_size` is clamped to at least one connection and saturates at
    /// `u32::MAX`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the pool cannot be opened or the
    /// schema migration fails.
    pub async fn connect_with_compression_and_pool(
        database_url: &str,
        compression: Compression,
        pool_size: usize,
    ) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(pool_cap(pool_size))
            .connect(database_url)
            .await
            .map_err(db)?;
        let store = Self {
            pool,
            compression,
            metrics: Arc::new(RwLock::new(None)),
            quotas: Arc::new(RwLock::new(QuotaPolicy::default())),
        };
        store.migrate().await?;
        Ok(store)
    }

    /// Connect to PostgreSQL without applying the embedded schema.
    ///
    /// Intended for read-only diagnostics and snapshot export against a
    /// database whose schema is already managed by a server. Unlike
    /// [`PostgresStore::connect`], this performs no DDL, so it works with a
    /// read-only database role.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the pool cannot be opened.
    pub async fn connect_existing(database_url: &str) -> Result<Self, StoreError> {
        Self::connect_existing_with_compression(database_url, Compression::default()).await
    }

    /// Connect without applying the schema and use an explicit compression
    /// mode for any subsequent writes.
    ///
    /// Opens the pool with the default size; use
    /// [`PostgresStore::connect_existing_with_compression_and_pool`] to size it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the pool cannot be opened.
    pub async fn connect_existing_with_compression(
        database_url: &str,
        compression: Compression,
    ) -> Result<Self, StoreError> {
        Self::connect_existing_with_compression_and_pool(
            database_url,
            compression,
            DEFAULT_POOL_SIZE,
        )
        .await
    }

    /// Connect without applying the schema and use an explicit compression
    /// mode and connection-pool size.
    ///
    /// `pool_size` is clamped to at least one connection and saturates at
    /// `u32::MAX`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the pool cannot be opened.
    pub async fn connect_existing_with_compression_and_pool(
        database_url: &str,
        compression: Compression,
        pool_size: usize,
    ) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(pool_cap(pool_size))
            .connect(database_url)
            .await
            .map_err(db)?;
        Ok(Self {
            pool,
            compression,
            metrics: Arc::new(RwLock::new(None)),
            quotas: Arc::new(RwLock::new(QuotaPolicy::default())),
        })
    }

    /// Wrap an existing pool. The caller is responsible for calling
    /// [`PostgresStore::migrate`].
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            pool,
            compression: Compression::default(),
            metrics: Arc::new(RwLock::new(None)),
            quotas: Arc::new(RwLock::new(QuotaPolicy::default())),
        }
    }

    /// Wrap an existing pool with an explicit compression mode.
    pub fn from_pool_with_compression(pool: PgPool, compression: Compression) -> Self {
        Self {
            pool,
            compression,
            metrics: Arc::new(RwLock::new(None)),
            quotas: Arc::new(RwLock::new(QuotaPolicy::default())),
        }
    }

    /// The underlying connection pool, for diagnostics and tests that need a
    /// raw connection.
    pub fn pool(&self) -> &PgPool {
        &self.pool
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

    /// Start timing one store operation, or a no-op guard when no registry is
    /// attached.
    pub(crate) fn timer(&self, operation: &'static str) -> StoreTimer {
        let metrics = self
            .metrics
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        StoreTimer::start(metrics, DbSystem::Postgres, operation)
    }

    /// Apply the embedded unified schema. Safe to run repeatedly and from
    /// several processes at once thanks to the advisory transaction lock.
    ///
    /// A deadlock with a concurrently serving process is retried up to three
    /// times before the error is returned.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the migration transaction cannot
    /// be started, the schema statement fails, or the transaction cannot be
    /// committed.
    pub async fn migrate(&self) -> Result<(), StoreError> {
        // Re-running the schema against a server that is already serving can
        // deadlock with its DML. The migration is idempotent, so retry.
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            match self.migrate_once().await {
                Err(error) if attempt < 3 && is_transient(&error) => {
                    tracing::warn!(attempt, %error, "schema migration deadlocked, retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(100 * u64::from(attempt)))
                        .await;
                }
                result => return result,
            }
        }
    }

    async fn migrate_once(&self) -> Result<(), StoreError> {
        let mut transaction = self.pool.begin().await.map_err(db)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_ADVISORY_LOCK)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        sqlx::raw_sql(include_str!("../migrations/0001_initial.sql"))
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    /// List user tables in the current schema. Used by schema tests and
    /// operational diagnostics. The names are sorted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Postgres`] when the catalog query fails or a row
    /// does not contain a `table_name` string.
    pub async fn table_names(&self) -> Result<Vec<String>, StoreError> {
        let rows = sqlx::query(
            "SELECT table_name
             FROM information_schema.tables
             WHERE table_schema = current_schema() AND table_type = 'BASE TABLE'
             ORDER BY table_name",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|row| row.try_get::<String, _>(0).map_err(db))
            .collect()
    }
}

/// Clamp a configured pool size into `u32` and away from `0`.
///
/// Absurd sizes saturate instead of panicking at startup. The configuration
/// rejects `0`, but the compatibility constructors can receive it directly, so
/// it becomes one connection here.
fn pool_cap(pool_size: usize) -> u32 {
    u32::try_from(pool_size).unwrap_or(u32::MAX).max(1)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used as a plain function value at every `map_err(db)` call site, so the owned sqlx error must be accepted by value; taking a reference would force a closure at each caller"
)]
pub(crate) fn db(error: sqlx::Error) -> StoreError {
    StoreError::Postgres(error.to_string())
}

/// Map a database error to a conflict when it is a unique/primary-key
/// violation, otherwise preserve it as a backend error.
pub(crate) fn unique(error: sqlx::Error, message: impl Into<String>) -> StoreError {
    if let sqlx::Error::Database(database) = &error {
        if database.is_unique_violation() {
            return StoreError::Conflict(message.into());
        }
    }
    db(error)
}

pub(crate) fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}

pub(crate) fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Decode the canonical org column order used by every org query.
pub(crate) fn org_from_row(row: &PgRow) -> Result<microwave_store::Org, sqlx::Error> {
    Ok(microwave_store::Org {
        id: row.try_get(0)?,
        authz_id: row.try_get(1)?,
        name: row.try_get(2)?,
        full_name: row.try_get(3)?,
        created_at: row.try_get(4)?,
        updated_at: row.try_get(5)?,
    })
}

/// Whether a store error is worth retrying: a concurrent writer interrupted it.
///
/// `StoreError` keeps PostgreSQL's message text only, so this matches the
/// server's wording for a deadlock, a serialization failure, a lock timeout or a
/// foreign key that a concurrently deleted row just invalidated.
pub(crate) fn is_transient(error: &StoreError) -> bool {
    let (StoreError::Postgres(message) | StoreError::Invalid(message)) = error else {
        return false;
    };
    [
        "deadlock detected",
        "could not serialize access",
        "foreign key constraint",
        "lock timeout",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::pool_cap;

    #[test]
    fn pool_cap_never_returns_zero() {
        assert_eq!(pool_cap(0), 1);
        assert_eq!(pool_cap(1), 1);
        assert_eq!(pool_cap(10), 10);
        assert_eq!(pool_cap(usize::MAX), u32::MAX);
    }
}

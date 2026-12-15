use crate::identity::{new_id, now};
use crate::sqlite::{in_placeholders, SqliteStore, StoreError};
use rusqlite::{params, params_from_iter, OptionalExtension};
use std::collections::HashSet;

/// Upload status for one checksum that a sandbox was created for.
///
/// The client uploads only the checksums with [`Self::needs_upload`] set; the
/// rest are already in the organization's committed checksum set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCheck {
    /// The cookbook file checksum (MD5, lowercase hex) this entry describes.
    pub checksum: String,
    /// `true` when the checksum is not yet committed for the organization and
    /// the corresponding file still has to be uploaded.
    pub needs_upload: bool,
}

impl SqliteStore {
    /// Open a sandbox for `checksums` and report which of them still need to be
    /// uploaded.
    ///
    /// The sandbox is stored before any upload happens; it stays pending and
    /// keeps its checksum rows until [`Self::commit_sandbox`] promotes it, so
    /// the caller decides when an abandoned sandbox is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction cannot be opened or
    /// the sandbox rows cannot be written, and [`StoreError`] from the checksum
    /// lookup when the existing-checksum query fails.
    pub fn create_sandbox(
        &self,
        org_id: &str,
        checksums: &[String],
    ) -> Result<(String, Vec<SandboxCheck>), StoreError> {
        let sandbox_id = new_id();
        let timestamp = now();
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        tx.execute(
            "INSERT INTO sandboxes (org_id, sandbox_id, created_at) VALUES (?1, ?2, ?3)",
            params![org_id, sandbox_id, timestamp],
        )?;

        // One query for all checksums instead of one `EXISTS` per checksum.
        let existing: HashSet<String> = if checksums.is_empty() {
            HashSet::new()
        } else {
            let sql = format!(
                "SELECT checksum FROM checksums WHERE org_id = ? AND checksum IN ({})",
                in_placeholders(checksums.len())
            );
            let mut statement = tx.prepare(&sql)?;
            let mut values: Vec<&str> = Vec::with_capacity(checksums.len() + 1);
            values.push(org_id);
            values.extend(checksums.iter().map(String::as_str));
            let rows =
                statement.query_map(params_from_iter(values), |row| row.get::<_, String>(0))?;
            let mut found = HashSet::new();
            for row in rows {
                found.insert(row?);
            }
            found
        };

        // Both tables previously received the whole sandbox; only the
        // upstream-compatible table remains.
        if !checksums.is_empty() {
            let placeholders = ["(?, ?, ?, ?)"].repeat(checksums.len()).join(", ");
            let mut bindings: Vec<&str> = Vec::with_capacity(checksums.len() * 4);
            for checksum in checksums {
                bindings.push(org_id);
                bindings.push(sandbox_id.as_str());
                bindings.push(checksum.as_str());
                bindings.push(timestamp.as_str());
            }
            let sql = format!(
                "INSERT OR IGNORE INTO sandboxed_checksums
                 (org_id, sandbox_id, checksum, created_at) VALUES {placeholders}"
            );
            tx.execute(&sql, params_from_iter(bindings.iter().copied()))?;
        }

        let checks = checksums
            .iter()
            .map(|checksum| SandboxCheck {
                checksum: checksum.clone(),
                needs_upload: !existing.contains(checksum),
            })
            .collect();
        tx.commit()?;
        Ok((sandbox_id, checks))
    }

    /// List the checksums declared when the sandbox was created, ordered by
    /// checksum.
    ///
    /// An unknown sandbox yields an empty list rather than an error; callers
    /// that need to distinguish "empty" from "gone" use [`Self::sandbox_exists`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query cannot be prepared or a
    /// row cannot be read.
    pub fn sandbox_checksums(
        &self,
        org_id: &str,
        sandbox_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT checksum FROM sandboxed_checksums
             WHERE org_id = ?1 AND sandbox_id = ?2 ORDER BY checksum",
        )?;
        let rows = statement.query_map(params![org_id, sandbox_id], |row| row.get(0))?;
        let mut checksums = Vec::new();
        for row in rows {
            checksums.push(row?);
        }
        Ok(checksums)
    }

    /// Report whether the organization has a sandbox with this ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn sandbox_exists(&self, org_id: &str, sandbox_id: &str) -> Result<bool, StoreError> {
        let connection = self.connection();
        let exists: i64 = connection.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM sandboxes WHERE org_id = ?1 AND sandbox_id = ?2
             )",
            params![org_id, sandbox_id],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    /// Creation timestamp of the sandbox, or `None` when it does not exist.
    ///
    /// The value is the store's RFC 3339 UTC wall clock at the time the sandbox
    /// was opened; the API returns it as the sandbox's `create_time`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn sandbox_created_at(
        &self,
        org_id: &str,
        sandbox_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT created_at FROM sandboxes
                 WHERE org_id = ?1 AND sandbox_id = ?2",
                params![org_id, sandbox_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Promote a sandbox: move its checksums into the organization's committed
    /// checksum set and delete the sandbox, its declared checksums and its
    /// uploaded-checksum rows.
    ///
    /// The whole move is one transaction, so a failure leaves the sandbox
    /// pending and nothing committed. Committing an unknown sandbox is a no-op
    /// that succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction cannot be opened,
    /// one of the statements fails, or the commit fails.
    pub fn commit_sandbox(&self, org_id: &str, sandbox_id: &str) -> Result<(), StoreError> {
        let timestamp = now();
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO checksums (org_id, checksum, created_at)
             SELECT org_id, checksum, ?3 FROM sandboxed_checksums
             WHERE org_id = ?1 AND sandbox_id = ?2",
            params![org_id, sandbox_id, timestamp],
        )?;
        tx.execute(
            "DELETE FROM sandboxed_checksums WHERE org_id = ?1 AND sandbox_id = ?2",
            params![org_id, sandbox_id],
        )?;
        tx.execute(
            "DELETE FROM sandboxes WHERE org_id = ?1 AND sandbox_id = ?2",
            params![org_id, sandbox_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Report whether `checksum` is committed for the organization.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn checksum_exists(&self, org_id: &str, checksum: &str) -> Result<bool, StoreError> {
        let connection = self.connection();
        let exists: i64 = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM checksums WHERE org_id = ?1 AND checksum = ?2)",
            params![org_id, checksum],
            |row| row.get(0),
        )?;
        Ok(exists != 0)
    }

    /// Every committed checksum for an organization, ordered by checksum.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_checksums(&self, org_id: &str) -> Result<Vec<String>, StoreError> {
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT checksum FROM checksums WHERE org_id = ?1 ORDER BY checksum")?;
        let rows = statement.query_map([org_id], |row| row.get::<_, String>(0))?;
        let mut checksums = Vec::new();
        for row in rows {
            checksums.push(row?);
        }
        Ok(checksums)
    }

    /// Returns the subset of `checksums` that has already been committed for
    /// the organization, using one query instead of one per checksum.
    ///
    /// The result is ordered by checksum and keeps no duplicates. An empty
    /// input returns an empty list without querying.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query cannot be prepared or a
    /// row cannot be read.
    pub fn existing_checksums(
        &self,
        org_id: &str,
        checksums: &[String],
    ) -> Result<Vec<String>, StoreError> {
        if checksums.is_empty() {
            return Ok(Vec::new());
        }
        let connection = self.connection();
        let sql = format!(
            "SELECT checksum FROM checksums
             WHERE org_id = ? AND checksum IN ({}) ORDER BY checksum",
            in_placeholders(checksums.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let mut values: Vec<&str> = Vec::with_capacity(checksums.len() + 1);
        values.push(org_id);
        values.extend(checksums.iter().map(String::as_str));
        let rows = statement.query_map(params_from_iter(values), |row| row.get::<_, String>(0))?;
        let mut found = Vec::new();
        for row in rows {
            found.push(row?);
        }
        Ok(found)
    }

    /// Commit `checksums` for the organization, ignoring the ones already
    /// present.
    ///
    /// This is the direct path used when the caller already knows the files
    /// are in the bookshelf, without a sandbox round trip. An empty input is a
    /// no-op that succeeds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction cannot be opened,
    /// an insert fails, or the commit fails.
    pub fn ensure_checksums(&self, org_id: &str, checksums: &[String]) -> Result<(), StoreError> {
        if checksums.is_empty() {
            return Ok(());
        }
        let timestamp = now();
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        for checksum in checksums {
            tx.execute(
                "INSERT OR IGNORE INTO checksums (org_id, checksum, created_at)
                 VALUES (?1, ?2, ?3)",
                params![org_id, checksum, timestamp],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete checksum rows for `checksums` that no stored cookbook version
    /// and no stored cookbook artifact version references, returning the
    /// removed checksums.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the transaction fails.
    pub fn release_unreferenced_checksums(
        &self,
        org_id: &str,
        checksums: &[String],
    ) -> Result<Vec<String>, StoreError> {
        if checksums.is_empty() {
            return Ok(Vec::new());
        }
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        let deleted = crate::cookbooks::cleanup_unreferenced_checksums(
            &tx,
            org_id,
            checksums.iter().cloned(),
        )?;
        tx.commit()?;
        Ok(deleted)
    }

    /// Look up a committed checksum, returning it unchanged or `None` when the
    /// organization has not committed it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_checksum(
        &self,
        org_id: &str,
        checksum: &str,
    ) -> Result<Option<String>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT checksum FROM checksums WHERE org_id = ?1 AND checksum = ?2",
                params![org_id, checksum],
                |row| row.get(0),
            )
            .optional()?)
    }
}

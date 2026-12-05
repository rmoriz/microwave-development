use crate::compression::{decode_serialized, encode_serialized};
use crate::identity::{conflict, new_id, now};
use crate::quotas::QuotaTarget;
use crate::sqlite::{SqliteStore, StoreError};
use rusqlite::{params, OptionalExtension, Transaction};
use std::collections::{BTreeSet, HashMap};

/// One cookbook version as stored, with its manifest already decompressed.
///
/// Checksums are the files the version references, sorted, so a client can
/// compare them against what the bookshelf currently holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCookbookVersion {
    /// Version row identifier.
    pub id: String,
    /// Cookbook name; the version is identified by name plus [`Self::version`].
    pub name: String,
    /// Normalized `major.minor.patch` version, whatever form the client sent.
    pub version: String,
    /// The cookbook's `metadata.json` as plain JSON text.
    pub manifest: String,
    /// Cached dependency list derived from the manifest, as serialized JSON.
    /// `None` for rows written before the column was populated; the solver then
    /// parses [`Self::manifest`] instead.
    pub meta_deps: Option<String>,
    /// Checksums of the files in this version, sorted ascending.
    pub checksums: Vec<String>,
    /// Whether the version was frozen, which makes later updates reject unless
    /// the flag is cleared first.
    pub frozen: bool,
    /// Authorization entity that carries this cookbook's ACL.
    pub authz_id: String,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 timestamp of the last update.
    pub updated_at: String,
}

/// Whether a cookbook version is frozen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "a cookbook version is either frozen or not; the store switches on it exhaustively"
)]
pub enum Frozen {
    /// The version is frozen; later updates reject unless it is cleared first.
    Yes,
    /// The version accepts updates.
    No,
}

impl Frozen {
    /// The flag as the `bool` the stored row and the Chef JSON document use.
    pub fn as_bool(self) -> bool {
        matches!(self, Self::Yes)
    }
}

impl From<bool> for Frozen {
    fn from(value: bool) -> Self {
        if value {
            Self::Yes
        } else {
            Self::No
        }
    }
}

impl SqliteStore {
    /// Upload a cookbook version, creating the cookbook and its ACL entry when
    /// this is the cookbook's first version.
    ///
    /// Checks `frozen` is stored as given; a later update keeps it monotonic.
    /// Everything happens in one transaction, including the quota check.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `version` is not a valid version,
    /// [`StoreError::Quota`] when the organization's cookbook-version ceiling is
    /// reached, [`StoreError::Conflict`] when the cookbook or the version
    /// already exists, [`StoreError::NotFound`] when the organization has no
    /// `cookbooks` container, and [`StoreError::Sqlite`] when the transaction
    /// fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "one call writes the whole cookbook version row; a parameter struct would only move the same seven values elsewhere"
    )]
    pub fn create_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
        manifest: &str,
        checksums: &[String],
        frozen: Frozen,
        creator_authz_id: &str,
    ) -> Result<StoredCookbookVersion, StoreError> {
        let (major, minor, patch) = parse_version(version)?;
        let timestamp = now();
        let version_id = new_id();
        let serialized_object = encode_serialized(manifest, self.compression())?;
        let meta_deps = crate::cookbook_dependencies(manifest);
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        self.enforce_quota(&tx, org_id, QuotaTarget::CookbookVersion { name, version })?;

        let existing: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, authz_id FROM cookbooks WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;

        let (cookbook_id, authz_id) = if let Some((id, authz_id)) = existing {
            (id, authz_id)
        } else {
            let authz_id = create_cookbook_authz(&tx, org_id, creator_authz_id)?;
            tx.execute(
                "INSERT INTO cookbooks (org_id, name, authz_id) VALUES (?1, ?2, ?3)",
                params![org_id, name, authz_id],
            )
            .map_err(|error| conflict(error, format!("cookbook {name} already exists")))?;
            (tx.last_insert_rowid(), authz_id)
        };

        tx.execute(
            "INSERT INTO cookbook_versions
             (id, cookbook_id, org_id, name, major, minor, patch, frozen,
              meta_attributes, meta_deps, meta_long_desc, metadata, serialized_object,
              last_updated_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, NULL, NULL, ?10, ?11, ?12, ?12)",
            params![
                version_id,
                cookbook_id,
                org_id,
                name,
                major,
                minor,
                patch,
                i64::from(frozen.as_bool()),
                meta_deps,
                serialized_object,
                creator_authz_id,
                timestamp
            ],
        )
        .map_err(|error| {
            conflict(
                error,
                format!("cookbook version {name} {version} already exists"),
            )
        })?;

        insert_version_checksums(&tx, org_id, &version_id, checksums)?;

        tx.commit()?;
        Ok(StoredCookbookVersion {
            id: version_id,
            name: name.into(),
            version: format_version(major, minor, patch),
            manifest: manifest.into(),
            meta_deps,
            checksums: checksums.to_vec(),
            frozen: frozen.as_bool(),
            authz_id,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        })
    }

    /// Replace an existing cookbook version's manifest and checksums.
    ///
    /// Returns the updated record plus every checksum that is no longer
    /// referenced by any cookbook or cookbook artifact and should therefore be
    /// removed from object storage.
    ///
    /// The frozen flag is monotonic here: a version that is already frozen stays
    /// frozen even when the caller passes `false`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `version` is not a valid version,
    /// [`StoreError::NotFound`] when the version does not exist,
    /// [`StoreError::Compression`] when the new manifest cannot be compressed,
    /// and [`StoreError::Sqlite`] when the transaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "matches the create path: the caller hands over the complete replacement row in one call"
    )]
    pub fn update_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
        manifest: &str,
        checksums: &[String],
        frozen: Frozen,
        updater_authz_id: &str,
    ) -> Result<(StoredCookbookVersion, Vec<String>), StoreError> {
        let (major, minor, patch) = parse_version(version)?;
        let timestamp = now();
        let serialized_object = encode_serialized(manifest, self.compression())?;
        let meta_deps = crate::cookbook_dependencies(manifest);
        let mut connection = self.connection();
        let tx = connection.transaction()?;

        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT cv.id, cv.created_at, c.authz_id
                 FROM cookbook_versions cv
                 JOIN cookbooks c ON c.id = cv.cookbook_id
                 WHERE cv.org_id = ?1 AND cv.name = ?2
                   AND cv.major = ?3 AND cv.minor = ?4 AND cv.patch = ?5",
                params![org_id, name, major, minor, patch],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((version_id, created_at, authz_id)) = row else {
            return Err(StoreError::NotFound(format!(
                "cookbook version {name} {version}"
            )));
        };

        let old_checksums = version_checksums(&tx, &version_id)?;
        tx.execute(
            // The flag is monotonic on this path: a concurrent PUT that
            // already froze the version must not be undone by a writer that
            // read `frozen = false` before it committed.
            "UPDATE cookbook_versions
             SET serialized_object = ?2,
                 frozen = CASE WHEN frozen <> 0 THEN 1 ELSE ?3 END,
                 updated_at = ?4, last_updated_by = ?5, meta_deps = ?6
             WHERE id = ?1",
            params![
                version_id,
                serialized_object,
                i64::from(frozen.as_bool()),
                timestamp,
                updater_authz_id,
                meta_deps
            ],
        )?;
        tx.execute(
            "DELETE FROM cookbook_version_checksums WHERE cookbook_version_id = ?1",
            [&version_id],
        )?;
        insert_version_checksums(&tx, org_id, &version_id, checksums)?;

        let new_checksums: BTreeSet<&String> = checksums.iter().collect();
        let removed_candidates = old_checksums
            .into_iter()
            .filter(|checksum| !new_checksums.contains(checksum));
        let deleted_checksums = cleanup_unreferenced_checksums(&tx, org_id, removed_candidates)?;

        tx.commit()?;
        Ok((
            StoredCookbookVersion {
                id: version_id,
                name: name.into(),
                version: format_version(major, minor, patch),
                manifest: manifest.into(),
                meta_deps,
                checksums: checksums.to_vec(),
                frozen: frozen.as_bool(),
                authz_id,
                created_at,
                updated_at: timestamp,
            },
            deleted_checksums,
        ))
    }

    /// Load one cookbook version with its decompressed manifest and checksums.
    ///
    /// Returns `Ok(None)` when the version does not exist in the organization.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `version` is not a valid version,
    /// [`StoreError::Compression`] when the stored manifest cannot be decoded,
    /// and [`StoreError::Sqlite`] when the query fails.
    pub fn find_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<StoredCookbookVersion>, StoreError> {
        let (major, minor, patch) = parse_version(version)?;
        let connection = self.connection();
        let row = connection
            .query_row(
                "SELECT cv.id, cv.name, cv.serialized_object, cv.created_at, cv.updated_at,
                        c.authz_id, cv.major, cv.minor, cv.patch, cv.frozen, cv.meta_deps
                 FROM cookbook_versions cv
                 JOIN cookbooks c ON c.id = cv.cookbook_id
                 WHERE cv.org_id = ?1 AND cv.name = ?2
                   AND cv.major = ?3 AND cv.minor = ?4 AND cv.patch = ?5",
                params![org_id, name, major, minor, patch],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, i64>(8)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, Option<String>>(10)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            id,
            name,
            manifest,
            created_at,
            updated_at,
            authz_id,
            major,
            minor,
            patch,
            frozen,
            meta_deps,
        )) = row
        else {
            return Ok(None);
        };
        let manifest = decode_serialized(&manifest)?;
        let checksums = version_checksums(&connection, &id)?;
        Ok(Some(StoredCookbookVersion {
            id,
            name,
            version: format_version(major, minor, patch),
            manifest,
            meta_deps,
            checksums,
            frozen: frozen != 0,
            authz_id,
            created_at,
            updated_at,
        }))
    }

    /// Every cookbook version of an organization, ordered by name and then by
    /// version.
    ///
    /// Checksums for all versions are loaded in one extra query rather than one
    /// per version.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when a stored manifest cannot be
    /// decoded, and [`StoreError::Sqlite`] when a query fails.
    pub fn list_cookbook_versions(
        &self,
        org_id: &str,
    ) -> Result<Vec<StoredCookbookVersion>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT cv.id, cv.name, cv.serialized_object, cv.created_at, cv.updated_at,
                    c.authz_id, cv.major, cv.minor, cv.patch, cv.frozen, cv.meta_deps
             FROM cookbook_versions cv
             JOIN cookbooks c ON c.id = cv.cookbook_id
             WHERE cv.org_id = ?1
             ORDER BY cv.name, cv.major, cv.minor, cv.patch",
        )?;
        let rows = statement.query_map([org_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })?;

        let mut versions = Vec::new();
        let checksums_by_version = all_version_checksums(&connection, org_id)?;
        for row in rows {
            let (
                id,
                name,
                manifest,
                created_at,
                updated_at,
                authz_id,
                major,
                minor,
                patch,
                frozen,
                meta_deps,
            ) = row?;
            let manifest = decode_serialized(&manifest)?;
            let checksums = checksums_by_version.get(&id).cloned().unwrap_or_default();
            versions.push(StoredCookbookVersion {
                id,
                name,
                version: format_version(major, minor, patch),
                manifest,
                meta_deps,
                checksums,
                frozen: frozen != 0,
                authz_id,
                created_at,
                updated_at,
            });
        }
        Ok(versions)
    }

    /// Delete a cookbook version.
    ///
    /// Returns the deleted document along with the checksums that are no longer
    /// referenced and should be removed from object storage.
    ///
    /// The last version of a cookbook also deletes the cookbook row and its ACL
    /// entity.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when `version` is not a valid version,
    /// [`StoreError::NotFound`] when the version does not exist,
    /// [`StoreError::Compression`] when the stored manifest cannot be decoded,
    /// and [`StoreError::Sqlite`] when the transaction fails.
    pub fn delete_cookbook_version(
        &self,
        org_id: &str,
        name: &str,
        version: &str,
    ) -> Result<(StoredCookbookVersion, Vec<String>), StoreError> {
        struct DeletedVersion {
            id: String,
            cookbook_id: i64,
            authz_id: String,
            manifest: String,
            created_at: String,
            frozen: bool,
            meta_deps: Option<String>,
        }

        let (major, minor, patch) = parse_version(version)?;
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        let row: Option<DeletedVersion> = tx
            .query_row(
                "SELECT cv.id, cv.cookbook_id, c.authz_id, cv.serialized_object,
                        cv.created_at, cv.frozen, cv.meta_deps
                 FROM cookbook_versions cv
                 JOIN cookbooks c ON c.id = cv.cookbook_id
                 WHERE cv.org_id = ?1 AND cv.name = ?2
                   AND cv.major = ?3 AND cv.minor = ?4 AND cv.patch = ?5",
                params![org_id, name, major, minor, patch],
                |row| {
                    Ok(DeletedVersion {
                        id: row.get(0)?,
                        cookbook_id: row.get(1)?,
                        authz_id: row.get(2)?,
                        manifest: row.get(3)?,
                        created_at: row.get(4)?,
                        frozen: row.get::<_, i64>(5)? != 0,
                        meta_deps: row.get(6)?,
                    })
                },
            )
            .optional()?;
        let Some(DeletedVersion {
            id: version_id,
            cookbook_id,
            authz_id,
            manifest,
            created_at,
            frozen,
            meta_deps,
        }) = row
        else {
            return Err(StoreError::NotFound(format!(
                "cookbook version {name} {version}"
            )));
        };
        let manifest = decode_serialized(&manifest)?;
        let checksums = version_checksums(&tx, &version_id)?;

        tx.execute("DELETE FROM cookbook_versions WHERE id = ?1", [&version_id])?;
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*) FROM cookbook_versions WHERE cookbook_id = ?1",
            [cookbook_id],
            |row| row.get(0),
        )?;
        if remaining == 0 {
            tx.execute("DELETE FROM cookbooks WHERE id = ?1", [cookbook_id])?;
            tx.execute(
                "DELETE FROM authz_entities WHERE authz_id = ?1",
                [authz_id.clone()],
            )?;
        }
        let deleted_checksums = cleanup_unreferenced_checksums(&tx, org_id, checksums.clone())?;
        tx.commit()?;

        Ok((
            StoredCookbookVersion {
                id: version_id,
                name: name.into(),
                version: format_version(major, minor, patch),
                manifest,
                meta_deps,
                checksums,
                frozen,
                authz_id,
                created_at: created_at.clone(),
                updated_at: created_at,
            },
            deleted_checksums,
        ))
    }
}

fn insert_version_checksums(
    tx: &Transaction<'_>,
    org_id: &str,
    version_id: &str,
    checksums: &[String],
) -> Result<(), StoreError> {
    for checksum in checksums {
        tx.execute(
            "INSERT INTO cookbook_version_checksums
             (cookbook_version_id, org_id, checksum)
             VALUES (?1, ?2, ?3)",
            params![version_id, org_id, checksum],
        )?;
    }
    Ok(())
}

fn version_checksums(
    connection: &rusqlite::Connection,
    version_id: &str,
) -> Result<Vec<String>, StoreError> {
    Ok(connection
        .prepare(
            "SELECT checksum FROM cookbook_version_checksums
             WHERE cookbook_version_id = ?1 ORDER BY checksum",
        )?
        .query_map([version_id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Loads the checksums of every cookbook version in an organization in one
/// query, grouped by version id. `list_cookbook_versions` uses this to avoid
/// one additional statement per version.
fn all_version_checksums(
    connection: &rusqlite::Connection,
    org_id: &str,
) -> Result<HashMap<String, Vec<String>>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT cvc.cookbook_version_id, cvc.checksum
         FROM cookbook_version_checksums cvc
         JOIN cookbook_versions cv ON cv.id = cvc.cookbook_version_id
         WHERE cv.org_id = ?1
         ORDER BY cvc.cookbook_version_id, cvc.checksum",
    )?;
    let rows = statement.query_map([org_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut by_version: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let (version_id, checksum) = row?;
        by_version.entry(version_id).or_default().push(checksum);
    }
    Ok(by_version)
}

/// Delete checksum rows that are no longer referenced by either a cookbook
/// version or a cookbook artifact version, returning those that were removed.
pub(crate) fn cleanup_unreferenced_checksums(
    tx: &Transaction<'_>,
    org_id: &str,
    candidates: impl IntoIterator<Item = String>,
) -> Result<Vec<String>, StoreError> {
    let mut deleted = Vec::new();
    let mut seen = BTreeSet::new();
    for checksum in candidates {
        if !seen.insert(checksum.clone()) {
            continue;
        }
        let referenced: i64 = tx.query_row(
            "SELECT (
                 EXISTS(SELECT 1 FROM cookbook_version_checksums
                        WHERE org_id = ?1 AND checksum = ?2)
                 OR EXISTS(SELECT 1 FROM cookbook_artifact_version_checksums
                           WHERE org_id = ?1 AND checksum = ?2)
             )",
            params![org_id, checksum],
            |row| row.get(0),
        )?;
        if referenced == 0 {
            let changed = tx.execute(
                "DELETE FROM checksums WHERE org_id = ?1 AND checksum = ?2",
                params![org_id, checksum],
            )?;
            if changed > 0 {
                deleted.push(checksum);
            }
        }
    }
    Ok(deleted)
}

fn create_cookbook_authz(
    tx: &Transaction<'_>,
    org_id: &str,
    creator_authz_id: &str,
) -> Result<String, StoreError> {
    let container_authz_id: String = tx
        .query_row(
            "SELECT authz_id FROM containers WHERE org_id = ?1 AND name = 'cookbooks'",
            [org_id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound("container cookbooks".into()))?;
    let authz_id = new_id();
    tx.execute(
        "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
         VALUES (?1, 'object', ?2, ?3)",
        params![authz_id, org_id, now()],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
         SELECT ?1, permission, actor_authz_id FROM authz_acl_actor WHERE target_authz_id = ?2",
        params![authz_id, container_authz_id],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO authz_acl_group (target_authz_id, permission, group_authz_id)
         SELECT ?1, permission, group_authz_id FROM authz_acl_group WHERE target_authz_id = ?2",
        params![authz_id, container_authz_id],
    )?;
    for permission in crate::authz::Permission::ALL {
        tx.execute(
            "INSERT OR IGNORE INTO authz_acl_actor
             (target_authz_id, permission, actor_authz_id)
             VALUES (?1, ?2, ?3)",
            params![authz_id, permission.as_str(), creator_authz_id],
        )?;
    }
    Ok(authz_id)
}

/// Parse a cookbook version into `(major, minor, patch)`.
///
/// Accepts one to three dot-separated decimal numbers, so `1` becomes `1.0.0`
/// and `1.2` becomes `1.2.0`. Missing segments default to zero; leading zeros
/// and a leading `+` are accepted because Rust's integer parser accepts them.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] when the text has more than three segments,
/// has an empty segment, or a segment does not parse as a non-negative `i64`.
pub fn parse_version(version: &str) -> Result<(i64, i64, i64), StoreError> {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(StoreError::Invalid(format!("invalid version {version}")));
    }
    let parse = |index: usize| -> Result<i64, StoreError> {
        parts.get(index).map_or(Ok(0), |part| {
            if part.is_empty() {
                return Err(StoreError::Invalid(format!("invalid version {version}")));
            }
            let value: i64 = part
                .parse()
                .map_err(|_| StoreError::Invalid(format!("invalid version {version}")))?;
            if value < 0 {
                return Err(StoreError::Invalid(format!("invalid version {version}")));
            }
            Ok(value)
        })
    };
    Ok((parse(0)?, parse(1)?, parse(2)?))
}

fn format_version(major: i64, minor: i64, patch: i64) -> String {
    format!("{major}.{minor}.{patch}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows written before `meta_deps` carried dependencies keep their `'{}'`
    /// placeholder; the solver falls back to the manifest for those.
    #[test]
    fn legacy_rows_keep_placeholder_dependencies() {
        let store = SqliteStore::open_in_memory().expect("open store");
        let org = store
            .create_org("deps-org", "Deps Org")
            .expect("create org");
        let creator = store.create_actor().expect("create actor");
        store
            .create_container_for_org_with_acl(&org.id, "cookbooks", &creator)
            .expect("create container");
        let manifest =
            r#"{"name":"app","version":"1.0.0","metadata":{"dependencies":{"nginx":">= 0.0.0"}}}"#;
        store
            .create_cookbook_version(&org.id, "app", "1.0.0", manifest, &[], Frozen::No, &creator)
            .expect("create version");
        store
            .connection()
            .execute("UPDATE cookbook_versions SET meta_deps = '{}'", [])
            .expect("age row");

        let found = store
            .find_cookbook_version(&org.id, "app", "1.0.0")
            .expect("find version")
            .expect("version exists");
        assert_eq!(found.meta_deps.as_deref(), Some("{}"));
        assert_eq!(found.manifest, manifest);
    }
}

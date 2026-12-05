use crate::compression::{decode_serialized, encode_serialized, Compression};
use crate::identity::{conflict, new_id, now};
use crate::objects::create_object_authz;
use crate::quotas::QuotaTarget;
use crate::sqlite::{SqliteStore, StoreError};
use rusqlite::{params, OptionalExtension, Transaction};
use serde_json::Value;

/// A policy object: the named container that revisions belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPolicy {
    /// Policy row identifier, distinct from the name the client uses.
    pub id: String,
    /// Authorization entity that carries the policy's ACL.
    pub authz_id: String,
    /// Policy name within the organization.
    pub name: String,
}

/// One revision of a policy, as Chef clients upload it.
///
/// `revision_id` is the Chef revision identifier chosen by the client, so the
/// pair `(name, revision_id)` identifies a revision here and in every API path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPolicyRevision {
    /// Revision row identifier.
    pub id: String,
    /// Row identifier of the containing policy.
    pub policy_id: String,
    /// Authorization entity of the containing policy, used for ACL checks.
    pub policy_authz_id: String,
    /// Policy name, repeated from the containing policy.
    pub name: String,
    /// Client-chosen revision identifier, for example
    /// `37f7e1b0b6ac9bd1e2b6e3a7c7d1c2b3`.
    pub revision_id: String,
    /// Revision body as plain JSON text; compressed in the database.
    pub serialized_object: String,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 timestamp of the last change to the revision.
    pub updated_at: String,
}

/// A policy group: the named set of `(policy, revision)` pairs a node runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPolicyGroup {
    /// Policy group row identifier.
    pub id: String,
    /// Authorization entity that carries the group's ACL.
    pub authz_id: String,
    /// Group name within the organization.
    pub name: String,
    /// Group body as plain JSON text; compressed in the database.
    pub serialized_object: String,
}

/// One `policy_group -> policy revision` entry, with the revision body joined
/// in so callers do not need a second lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPolicyGroupAssociation {
    /// Association row identifier.
    pub id: String,
    /// Name of the policy group this entry belongs to.
    pub policy_group_name: String,
    /// Authorization entity of that policy group.
    pub policy_group_authz_id: String,
    /// Name of the associated policy.
    pub policy_name: String,
    /// Revision identifier of the associated policy revision.
    pub revision_id: String,
    /// The revision body as plain JSON text.
    pub serialized_object: String,
}

impl SqliteStore {
    /// Create a revision, creating the policy object on first use.
    ///
    /// Name, revision id and body are validated before anything is written, so
    /// an invalid request leaves no policy behind.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when the name or revision id is empty,
    /// longer than 255 characters or has characters outside
    /// `[A-Za-z0-9_\-:.]`, when the body is not a JSON object, or when the body
    /// cannot be compressed. Returns [`StoreError::Quota`] when the
    /// organization's policy-revision ceiling is reached,
    /// [`StoreError::Conflict`] when the revision already exists,
    /// [`StoreError::NotFound`] when the organization has no `policies`
    /// container, and [`StoreError::Sqlite`] when the transaction fails.
    pub fn create_policy_revision(
        &self,
        org_id: &str,
        name: &str,
        revision_id: &str,
        body: &str,
        creator_authz_id: &str,
    ) -> Result<StoredPolicyRevision, StoreError> {
        validate_policy_name(name)?;
        validate_revision_id(revision_id)?;
        validate_revision_body(body)?;

        let now = now();
        let revision_row_id = new_id();
        let serialized_object = encode_serialized(body, self.compression())?;
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        self.enforce_quota(
            &tx,
            org_id,
            QuotaTarget::PolicyRevision { name, revision_id },
        )?;
        let (policy_id, policy_authz_id) = ensure_policy(&tx, org_id, name, creator_authz_id)?;
        insert_revision(
            &tx,
            &revision_row_id,
            org_id,
            &policy_id,
            name,
            revision_id,
            &serialized_object,
            creator_authz_id,
            &now,
        )?;
        tx.commit()?;

        Ok(StoredPolicyRevision {
            id: revision_row_id,
            policy_id,
            policy_authz_id,
            name: name.into(),
            revision_id: revision_id.into(),
            serialized_object: body.into(),
            created_at: now.clone(),
            updated_at: now,
        })
    }

    /// Load a policy by name, or `None` when the organization has none.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn find_policy(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredPolicy>, StoreError> {
        let connection = self.connection();
        Ok(connection
            .query_row(
                "SELECT id, authz_id, name FROM policies WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                |row| {
                    Ok(StoredPolicy {
                        id: row.get(0)?,
                        authz_id: row.get(1)?,
                        name: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Every policy of an organization, ordered by name. Revisions are not
    /// included.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_policies(&self, org_id: &str) -> Result<Vec<StoredPolicy>, StoreError> {
        let connection = self.connection();
        let mut statement = connection
            .prepare("SELECT id, authz_id, name FROM policies WHERE org_id = ?1 ORDER BY name")?;
        let rows = statement.query_map([org_id], |row| {
            Ok(StoredPolicy {
                id: row.get(0)?,
                authz_id: row.get(1)?,
                name: row.get(2)?,
            })
        })?;
        let mut policies = Vec::new();
        for row in rows {
            policies.push(row?);
        }
        Ok(policies)
    }

    /// Load one revision with its body decoded, or `None` when it does not
    /// exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when the stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn find_policy_revision(
        &self,
        org_id: &str,
        name: &str,
        revision_id: &str,
    ) -> Result<Option<StoredPolicyRevision>, StoreError> {
        let connection = self.connection();
        let revision = connection
            .query_row(
                "SELECT pr.id, pr.policy_id, p.authz_id, pr.name, pr.revision_id,
                        pr.serialized_object, pr.created_at, pr.updated_at
                 FROM policy_revisions pr
                 JOIN policies p ON p.id = pr.policy_id
                 WHERE pr.org_id = ?1 AND pr.name = ?2 AND pr.revision_id = ?3",
                params![org_id, name, revision_id],
                policy_revision_from_row,
            )
            .optional()?;
        decode_policy_revision_option(revision)
    }

    /// All revisions of one policy, ordered by revision id.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when a stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn list_policy_revisions(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Vec<StoredPolicyRevision>, StoreError> {
        self.list_revisions(org_id, Some(name))
    }

    /// Every revision of the organization, ordered by policy name and revision
    /// id. Used by the dependency solver, which needs the whole set at once.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when a stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn list_all_policy_revisions(
        &self,
        org_id: &str,
    ) -> Result<Vec<StoredPolicyRevision>, StoreError> {
        self.list_revisions(org_id, None)
    }

    /// Lists policy name and revision id pairs without decoding the revision
    /// documents.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_policy_revision_refs(
        &self,
        org_id: &str,
    ) -> Result<Vec<(String, String)>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT name, revision_id FROM policy_revisions
             WHERE org_id = ?1 ORDER BY name, revision_id",
        )?;
        let rows = statement.query_map([org_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut refs = Vec::new();
        for row in rows {
            refs.push(row?);
        }
        Ok(refs)
    }

    fn list_revisions(
        &self,
        org_id: &str,
        name: Option<&str>,
    ) -> Result<Vec<StoredPolicyRevision>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT pr.id, pr.policy_id, p.authz_id, pr.name, pr.revision_id,
                    pr.serialized_object, pr.created_at, pr.updated_at
             FROM policy_revisions pr
             JOIN policies p ON p.id = pr.policy_id
             WHERE pr.org_id = ?1 AND (?2 IS NULL OR pr.name = ?2)
             ORDER BY pr.name, pr.revision_id",
        )?;
        let rows = statement.query_map(params![org_id, name], policy_revision_from_row)?;
        let mut revisions = Vec::new();
        for row in rows {
            revisions.push(decode_policy_revision(row?)?);
        }
        Ok(revisions)
    }

    /// Delete a policy and (by cascade) all its revisions and group associations.
    ///
    /// The deletion goes through the policy's authorization entity, so the ACL
    /// rows are removed with it.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the policy does not exist, and
    /// [`StoreError::Sqlite`] when the delete or the commit fails.
    pub fn delete_policy(&self, org_id: &str, name: &str) -> Result<(), StoreError> {
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        let authz_id: String = tx
            .query_row(
                "SELECT authz_id FROM policies WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("policy {name}")))?;
        tx.execute("DELETE FROM authz_entities WHERE authz_id = ?1", [authz_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Delete a single revision. The containing policy (and its authz object)
    /// survives so that a new revision can be created under the same name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the revision does not exist, and
    /// [`StoreError::Sqlite`] when the delete fails.
    pub fn delete_policy_revision(
        &self,
        org_id: &str,
        name: &str,
        revision_id: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection();
        let changed = connection.execute(
            "DELETE FROM policy_revisions
             WHERE org_id = ?1 AND name = ?2 AND revision_id = ?3",
            params![org_id, name, revision_id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "policy {name} revision {revision_id}"
            )));
        }
        Ok(())
    }

    /// Create a policy group with an ACL entry copied from the
    /// `policy_groups` container.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when the name or body is invalid,
    /// [`StoreError::Conflict`] when the group already exists,
    /// [`StoreError::NotFound`] when the organization has no `policy_groups`
    /// container, and [`StoreError::Sqlite`] when the transaction fails.
    pub fn create_policy_group(
        &self,
        org_id: &str,
        name: &str,
        body: &str,
        creator_authz_id: &str,
    ) -> Result<StoredPolicyGroup, StoreError> {
        validate_policy_name(name)?;
        validate_revision_body(body)?;

        let now = now();
        let id = new_id();
        let serialized_object = encode_serialized(body, self.compression())?;
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        let authz_id = create_object_authz(&tx, org_id, "policy_groups", creator_authz_id)?;
        tx.execute(
            "INSERT INTO policy_groups
             (id, org_id, name, authz_id, serialized_object, last_updated_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![id, org_id, name, authz_id, serialized_object, creator_authz_id, now],
        )
        .map_err(|error| conflict(error, format!("policy group {name} already exists")))?;
        tx.commit()?;

        Ok(StoredPolicyGroup {
            id,
            authz_id,
            name: name.into(),
            serialized_object: body.into(),
        })
    }

    /// Load a policy group by name with its body decoded, or `None` when it does
    /// not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when the stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn find_policy_group(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<StoredPolicyGroup>, StoreError> {
        let connection = self.connection();
        let group = connection
            .query_row(
                "SELECT id, authz_id, name, serialized_object
                 FROM policy_groups WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                policy_group_from_row,
            )
            .optional()?;
        decode_policy_group_option(group)
    }

    /// Every policy group of an organization, ordered by name, with bodies
    /// decoded.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when a stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn list_policy_groups(&self, org_id: &str) -> Result<Vec<StoredPolicyGroup>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT id, authz_id, name, serialized_object
             FROM policy_groups WHERE org_id = ?1 ORDER BY name",
        )?;
        let rows = statement.query_map([org_id], policy_group_from_row)?;
        let mut groups = Vec::new();
        for row in rows {
            groups.push(decode_policy_group(row?)?);
        }
        Ok(groups)
    }

    /// Delete a policy group and its associations. Policy revisions are left
    /// untouched, matching the upstream CASCADE behavior.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the group does not exist, and
    /// [`StoreError::Sqlite`] when a statement or the commit fails.
    pub fn delete_policy_group(&self, org_id: &str, name: &str) -> Result<(), StoreError> {
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        let authz_id: String = tx
            .query_row(
                "SELECT authz_id FROM policy_groups WHERE org_id = ?1 AND name = ?2",
                params![org_id, name],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound(format!("policy group {name}")))?;
        tx.execute(
            "DELETE FROM policy_group_revision_associations
             WHERE org_id = ?1 AND policy_group_authz_id = ?2",
            params![org_id, authz_id],
        )?;
        tx.execute("DELETE FROM authz_entities WHERE authz_id = ?1", [authz_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Associate a policy revision with a policy group. The policy, policy
    /// group and revision are created on demand. Returns the association and
    /// whether it was newly created.
    ///
    /// Re-associating an existing `(group, policy)` pair moves it to the given
    /// revision instead of failing, and reports `created = false`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] when a name, revision id or body is
    /// invalid, [`StoreError::Quota`] when the organization's policy-revision
    /// ceiling is reached, [`StoreError::NotFound`] when a container is
    /// missing, and [`StoreError::Sqlite`] when the transaction fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "the upstream call names the group, the policy, the revision and both bodies in one request"
    )]
    pub fn associate_policy_revision(
        &self,
        org_id: &str,
        group_name: &str,
        policy_name: &str,
        revision_id: &str,
        body: &str,
        group_body: &str,
        creator_authz_id: &str,
    ) -> Result<(StoredPolicyGroupAssociation, bool), StoreError> {
        validate_policy_name(group_name)?;
        validate_policy_name(policy_name)?;
        validate_revision_id(revision_id)?;
        validate_revision_body(body)?;
        validate_revision_body(group_body)?;

        let now = now();
        let mut connection = self.connection();
        let tx = connection.transaction()?;
        self.enforce_quota(
            &tx,
            org_id,
            QuotaTarget::PolicyRevision {
                name: policy_name,
                revision_id,
            },
        )?;
        let (policy_id, _) = ensure_policy(&tx, org_id, policy_name, creator_authz_id)?;
        let (_, group_authz_id) = ensure_policy_group(
            &tx,
            org_id,
            group_name,
            group_body,
            creator_authz_id,
            self.compression(),
        )?;
        let (revision_row_id, serialized_object) = ensure_policy_revision(
            &tx,
            org_id,
            &policy_id,
            policy_name,
            revision_id,
            body,
            creator_authz_id,
            self.compression(),
        )?;

        let existing_id: Option<String> = tx
            .query_row(
                "SELECT id FROM policy_group_revision_associations
                 WHERE org_id = ?1 AND policy_group_name = ?2 AND policy_revision_name = ?3",
                params![org_id, group_name, policy_name],
                |row| row.get(0),
            )
            .optional()?;

        let (id, created) = if let Some(id) = existing_id {
            tx.execute(
                "UPDATE policy_group_revision_associations
                 SET policy_revision_id = ?2, policy_revision_revision_id = ?3,
                     last_updated_by = ?4, updated_at = ?5
                 WHERE id = ?1",
                params![id, revision_row_id, revision_id, creator_authz_id, now],
            )?;
            (id, false)
        } else {
            let id = new_id();
            tx.execute(
                "INSERT INTO policy_group_revision_associations
                 (id, org_id, policy_revision_id, policy_group_authz_id,
                  policy_revision_name, policy_revision_revision_id, policy_group_name,
                  last_updated_by, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    id,
                    org_id,
                    revision_row_id,
                    group_authz_id,
                    policy_name,
                    revision_id,
                    group_name,
                    creator_authz_id,
                    now
                ],
            )?;
            (id, true)
        };
        tx.commit()?;

        Ok((
            StoredPolicyGroupAssociation {
                id,
                policy_group_name: group_name.into(),
                policy_group_authz_id: group_authz_id,
                policy_name: policy_name.into(),
                revision_id: revision_id.into(),
                serialized_object,
            },
            created,
        ))
    }

    /// Load one group-to-policy association with the revision body decoded, or
    /// `None` when the policy is not in the group.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when the stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn find_policy_group_association(
        &self,
        org_id: &str,
        group_name: &str,
        policy_name: &str,
    ) -> Result<Option<StoredPolicyGroupAssociation>, StoreError> {
        let connection = self.connection();
        let association = connection
            .query_row(
                "SELECT a.id, a.policy_group_name, a.policy_group_authz_id,
                        a.policy_revision_name, a.policy_revision_revision_id,
                        pr.serialized_object
                 FROM policy_group_revision_associations a
                 JOIN policy_revisions pr ON pr.id = a.policy_revision_id
                 WHERE a.org_id = ?1 AND a.policy_group_name = ?2
                   AND a.policy_revision_name = ?3",
                params![org_id, group_name, policy_name],
                policy_group_association_from_row,
            )
            .optional()?;
        decode_policy_group_association_option(association)
    }

    /// Every association of a policy group, ordered by policy name, with bodies
    /// decoded.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Compression`] when a stored body cannot be
    /// decoded, and [`StoreError::Sqlite`] when the query fails.
    pub fn list_policy_group_associations(
        &self,
        org_id: &str,
        group_name: &str,
    ) -> Result<Vec<StoredPolicyGroupAssociation>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT a.id, a.policy_group_name, a.policy_group_authz_id,
                    a.policy_revision_name, a.policy_revision_revision_id,
                    pr.serialized_object
             FROM policy_group_revision_associations a
             JOIN policy_revisions pr ON pr.id = a.policy_revision_id
             WHERE a.org_id = ?1 AND a.policy_group_name = ?2
             ORDER BY a.policy_revision_name",
        )?;
        let rows = statement.query_map(
            params![org_id, group_name],
            policy_group_association_from_row,
        )?;
        let mut associations = Vec::new();
        for row in rows {
            associations.push(decode_policy_group_association(row?)?);
        }
        Ok(associations)
    }

    /// Names of the policy groups that reference one `(policy, revision)` pair,
    /// in insertion order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] when the query fails.
    pub fn list_policy_groups_for_revision(
        &self,
        org_id: &str,
        policy_name: &str,
        revision_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let connection = self.connection();
        let mut statement = connection.prepare(
            "SELECT policy_group_name
             FROM policy_group_revision_associations
             WHERE org_id = ?1 AND policy_revision_name = ?2
               AND policy_revision_revision_id = ?3
             ORDER BY rowid",
        )?;
        let rows = statement.query_map(params![org_id, policy_name, revision_id], |row| {
            row.get::<_, String>(0)
        })?;
        let mut groups = Vec::new();
        for row in rows {
            groups.push(row?);
        }
        Ok(groups)
    }

    /// Remove a policy from a policy group. The policy, its revision and the
    /// group itself are left untouched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] when the policy is not in the group,
    /// and [`StoreError::Sqlite`] when the delete fails.
    pub fn delete_policy_group_association(
        &self,
        org_id: &str,
        group_name: &str,
        policy_name: &str,
    ) -> Result<(), StoreError> {
        let connection = self.connection();
        let changed = connection.execute(
            "DELETE FROM policy_group_revision_associations
             WHERE org_id = ?1 AND policy_group_name = ?2 AND policy_revision_name = ?3",
            params![org_id, group_name, policy_name],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "policy {policy_name} in policy group {group_name}"
            )));
        }
        Ok(())
    }
}

fn ensure_policy(
    tx: &Transaction<'_>,
    org_id: &str,
    name: &str,
    creator_authz_id: &str,
) -> Result<(String, String), StoreError> {
    if let Some(policy) = tx
        .query_row(
            "SELECT id, authz_id FROM policies WHERE org_id = ?1 AND name = ?2",
            params![org_id, name],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        return Ok(policy);
    }

    let id = new_id();
    let authz_id = create_object_authz(tx, org_id, "policies", creator_authz_id)?;
    let now = now();
    tx.execute(
        "INSERT INTO policies
         (id, org_id, name, authz_id, last_updated_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![id, org_id, name, authz_id, creator_authz_id, now],
    )
    .map_err(|error| conflict(error, format!("policy {name} already exists")))?;
    Ok((id, authz_id))
}

fn ensure_policy_group(
    tx: &Transaction<'_>,
    org_id: &str,
    name: &str,
    body: &str,
    creator_authz_id: &str,
    compression: Compression,
) -> Result<(String, String), StoreError> {
    if let Some(group) = tx
        .query_row(
            "SELECT id, authz_id FROM policy_groups WHERE org_id = ?1 AND name = ?2",
            params![org_id, name],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        return Ok(group);
    }

    let id = new_id();
    let authz_id = create_object_authz(tx, org_id, "policy_groups", creator_authz_id)?;
    let now = now();
    let serialized_object = encode_serialized(body, compression)?;
    tx.execute(
        "INSERT INTO policy_groups
         (id, org_id, name, authz_id, serialized_object, last_updated_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            id,
            org_id,
            name,
            authz_id,
            serialized_object,
            creator_authz_id,
            now
        ],
    )
    .map_err(|error| conflict(error, format!("policy group {name} already exists")))?;
    Ok((id, authz_id))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper that inserts a revision row; the columns are passed straight through"
)]
fn ensure_policy_revision(
    tx: &Transaction<'_>,
    org_id: &str,
    policy_id: &str,
    name: &str,
    revision_id: &str,
    body: &str,
    creator_authz_id: &str,
    compression: Compression,
) -> Result<(String, String), StoreError> {
    if let Some((id, serialized_object)) = tx
        .query_row(
            "SELECT id, serialized_object FROM policy_revisions
             WHERE org_id = ?1 AND name = ?2 AND revision_id = ?3",
            params![org_id, name, revision_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        return Ok((id, decode_serialized(&serialized_object)?));
    }

    let id = new_id();
    let now = now();
    let serialized_object = encode_serialized(body, compression)?;
    insert_revision(
        tx,
        &id,
        org_id,
        policy_id,
        name,
        revision_id,
        &serialized_object,
        creator_authz_id,
        &now,
    )?;
    Ok((id, body.into()))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirroring the policy_revisions columns one-to-one"
)]
fn insert_revision(
    tx: &Transaction<'_>,
    id: &str,
    org_id: &str,
    policy_id: &str,
    name: &str,
    revision_id: &str,
    serialized_object: &str,
    creator_authz_id: &str,
    now: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO policy_revisions
         (id, org_id, policy_id, revision_id, name, serialized_object,
          last_updated_by, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![
            id,
            org_id,
            policy_id,
            revision_id,
            name,
            serialized_object,
            creator_authz_id,
            now
        ],
    )
    .map_err(|error| {
        conflict(
            error,
            format!("policy {name} revision {revision_id} already exists"),
        )
    })?;
    Ok(())
}

fn validate_policy_name(name: &str) -> Result<(), StoreError> {
    if name.is_empty() || name.len() > 255 || !valid_token(name) {
        return Err(StoreError::Invalid("Field 'name' invalid".into()));
    }
    Ok(())
}

fn validate_revision_id(revision_id: &str) -> Result<(), StoreError> {
    if revision_id.is_empty() || revision_id.len() > 255 || !valid_token(revision_id) {
        return Err(StoreError::Invalid("Field 'revision_id' invalid".into()));
    }
    Ok(())
}

fn valid_token(value: &str) -> bool {
    value.chars().all(|character| {
        character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | ':' | '.')
    })
}

fn validate_revision_body(body: &str) -> Result<(), StoreError> {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Object(_)) => Ok(()),
        _ => Err(StoreError::Invalid(
            "policy revision must be a JSON object".into(),
        )),
    }
}

fn policy_revision_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredPolicyRevision> {
    Ok(StoredPolicyRevision {
        id: row.get(0)?,
        policy_id: row.get(1)?,
        policy_authz_id: row.get(2)?,
        name: row.get(3)?,
        revision_id: row.get(4)?,
        serialized_object: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn policy_group_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredPolicyGroup> {
    Ok(StoredPolicyGroup {
        id: row.get(0)?,
        authz_id: row.get(1)?,
        name: row.get(2)?,
        serialized_object: row.get(3)?,
    })
}

fn policy_group_association_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<StoredPolicyGroupAssociation> {
    Ok(StoredPolicyGroupAssociation {
        id: row.get(0)?,
        policy_group_name: row.get(1)?,
        policy_group_authz_id: row.get(2)?,
        policy_name: row.get(3)?,
        revision_id: row.get(4)?,
        serialized_object: row.get(5)?,
    })
}

fn decode_policy_revision(
    mut revision: StoredPolicyRevision,
) -> Result<StoredPolicyRevision, StoreError> {
    revision.serialized_object = decode_serialized(&revision.serialized_object)?;
    Ok(revision)
}

fn decode_policy_revision_option(
    revision: Option<StoredPolicyRevision>,
) -> Result<Option<StoredPolicyRevision>, StoreError> {
    revision.map(decode_policy_revision).transpose()
}

fn decode_policy_group(mut group: StoredPolicyGroup) -> Result<StoredPolicyGroup, StoreError> {
    group.serialized_object = decode_serialized(&group.serialized_object)?;
    Ok(group)
}

fn decode_policy_group_option(
    group: Option<StoredPolicyGroup>,
) -> Result<Option<StoredPolicyGroup>, StoreError> {
    group.map(decode_policy_group).transpose()
}

fn decode_policy_group_association(
    mut association: StoredPolicyGroupAssociation,
) -> Result<StoredPolicyGroupAssociation, StoreError> {
    association.serialized_object = decode_serialized(&association.serialized_object)?;
    Ok(association)
}

fn decode_policy_group_association_option(
    association: Option<StoredPolicyGroupAssociation>,
) -> Result<Option<StoredPolicyGroupAssociation>, StoreError> {
    association.map(decode_policy_group_association).transpose()
}

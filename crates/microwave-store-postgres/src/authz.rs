use async_trait::async_trait;
use microwave_store::{
    Acl, AclEntry, AuthzRepository, Container, GlobalContainer, Group, GroupMembers, Permission,
    StoreError,
};
use sqlx::postgres::Postgres;
use sqlx::AssertSqlSafe;
use sqlx::{Row, Transaction};

use crate::store::{db, is_transient, new_id, now, unique, PostgresStore};

/// Predicate over `authz_entities` that matches an entity no organization,
/// user, client, group, container, or stored object references.
///
/// Keep in sync with the SQLite implementation and every column that stores an
/// `authz_entities` primary key. The `authz_acl_*`/`authz_group_*` relation
/// tables are deliberately excluded: a grant with no underlying actor or
/// object is what cleanup removes.
const ORPHAN_AUTHZ_ENTITY_PREDICATE: &str = "\
    NOT EXISTS (SELECT 1 FROM orgs WHERE orgs.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM users WHERE users.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM clients WHERE clients.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM containers WHERE containers.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM groups WHERE groups.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM global_groups WHERE global_groups.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM global_containers WHERE global_containers.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM nodes WHERE nodes.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM roles WHERE roles.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM environments WHERE environments.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM data_bags WHERE data_bags.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM cookbooks WHERE cookbooks.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM cookbook_artifacts WHERE cookbook_artifacts.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM policies WHERE policies.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (SELECT 1 FROM policy_groups WHERE policy_groups.authz_id = authz_entities.authz_id)\
    AND NOT EXISTS (\
        SELECT 1 FROM policy_group_revision_associations association \
        WHERE association.policy_group_authz_id = authz_entities.authz_id\
    )";

/// Targets that predate container ACL inheritance, with the container each
/// inherits from and, where creation grants self-service, the relation that
/// grant uses.
///
/// `self_grant` is `'actor'` for users and non-validator clients and `'group'`
/// for global groups. Global groups and organizations have no container of
/// their own: creation self-grants a global group through `authz_acl_group`,
/// while an organization is an actor inside the global `organizations`
/// container.
const LEGACY_ACL_TARGETS: &str = "
SELECT authz_id, org_id, 'actor' AS entity_type, 'clients' AS container, FALSE AS container_global,
       CASE WHEN validator THEN NULL ELSE 'actor' END AS self_grant FROM clients
UNION ALL SELECT authz_id, org_id, 'container', 'containers', FALSE, NULL FROM containers
UNION ALL SELECT authz_id, org_id, 'group', 'groups', FALSE, NULL FROM groups
UNION ALL SELECT authz_id, id, 'actor', 'organizations', TRUE, NULL FROM orgs
UNION ALL SELECT authz_id, org_id, 'object', 'nodes', FALSE, NULL FROM nodes
UNION ALL SELECT authz_id, org_id, 'object', 'roles', FALSE, NULL FROM roles
UNION ALL SELECT authz_id, org_id, 'object', 'environments', FALSE, NULL FROM environments
UNION ALL SELECT authz_id, org_id, 'object', 'data', FALSE, NULL FROM data_bags
UNION ALL SELECT authz_id, org_id, 'object', 'cookbooks', FALSE, NULL FROM cookbooks
UNION ALL SELECT authz_id, org_id, 'object', 'cookbook_artifacts', FALSE, NULL FROM cookbook_artifacts
UNION ALL SELECT authz_id, org_id, 'object', 'policies', FALSE, NULL FROM policies
UNION ALL SELECT authz_id, org_id, 'object', 'policy_groups', FALSE, NULL FROM policy_groups
UNION ALL SELECT authz_id, NULL, 'actor', 'users', TRUE, 'actor' FROM users
UNION ALL SELECT authz_id, NULL, 'group', NULL, FALSE, 'group' FROM global_groups
";

/// Candidates repaired per transaction.
const ACL_BACKFILL_BATCH: usize = 100;

/// Advisory lock key that serializes concurrent repairs.
const ACL_BACKFILL_LOCK: i64 = 0x6d77_6163_6c00_0001;

#[derive(Clone, Copy)]
enum SelfGrant {
    None,
    Actor,
    Group,
}

struct LegacyAclTarget {
    authz_id: String,
    org_id: Option<String>,
    entity_type: String,
    container: Option<String>,
    container_global: bool,
    self_grant: SelfGrant,
}

/// Repair one candidate inside the pass transaction.
///
/// Returns whether the target gained an ACE. A target whose container has none
/// stays ACL-less, so it is not counted and is retried on the next start.
async fn backfill_acl_target(
    transaction: &mut Transaction<'_, Postgres>,
    candidate: &LegacyAclTarget,
    timestamp: &str,
) -> Result<bool, StoreError> {
    // The candidate list is read before the batches, so a row that gained an
    // ACE in the meantime (another replica, an API write) is left alone.
    let has_ace: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM authz_acl_actor WHERE target_authz_id = $1)
             OR EXISTS (SELECT 1 FROM authz_acl_group WHERE target_authz_id = $1)",
    )
    .bind(&candidate.authz_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(db)?;
    if has_ace {
        return Ok(false);
    }
    let container_authz_id = container_authz_id_for(transaction, candidate).await?;
    // Imported data can lack the container; leave the record alone instead of
    // failing startup.
    if candidate.container.is_some() && container_authz_id.is_none() {
        return Ok(false);
    }
    // Re-create a lost entity before any ACE insert, so the target-type
    // triggers see a valid target.
    let mut wrote = sqlx::query(
        "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT DO NOTHING",
    )
    .bind(&candidate.authz_id)
    .bind(&candidate.entity_type)
    .bind(&candidate.org_id)
    .bind(timestamp)
    .execute(&mut **transaction)
    .await
    .map_err(db)?
    .rows_affected()
        > 0;

    if let Some(container_authz_id) = container_authz_id {
        wrote |= sqlx::query(
            "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
             SELECT $1, permission, actor_authz_id FROM authz_acl_actor
             WHERE target_authz_id = $2
             ON CONFLICT DO NOTHING",
        )
        .bind(&candidate.authz_id)
        .bind(&container_authz_id)
        .execute(&mut **transaction)
        .await
        .map_err(db)?
        .rows_affected()
            > 0;
        wrote |= sqlx::query(
            "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
             SELECT $1, permission, group_authz_id FROM authz_acl_group
             WHERE target_authz_id = $2
             ON CONFLICT DO NOTHING",
        )
        .bind(&candidate.authz_id)
        .bind(&container_authz_id)
        .execute(&mut **transaction)
        .await
        .map_err(db)?
        .rows_affected()
            > 0;
    }
    wrote |= backfill_self_grant(transaction, &candidate.authz_id, candidate.self_grant).await?;
    Ok(wrote)
}

/// Resolve the authz id of the container a legacy target inherited from, if the
/// target names one and it still exists.
async fn container_authz_id_for(
    transaction: &mut Transaction<'_, Postgres>,
    candidate: &LegacyAclTarget,
) -> Result<Option<String>, StoreError> {
    let Some(container) = candidate.container.as_deref() else {
        return Ok(None);
    };
    if candidate.container_global {
        return sqlx::query_scalar("SELECT authz_id FROM global_containers WHERE name = $1")
            .bind(container)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(db);
    }
    let Some(org_id) = candidate.org_id.as_deref() else {
        return Ok(None);
    };
    sqlx::query_scalar("SELECT authz_id FROM containers WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(container)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(db)
}

/// Grant every permission on a target to itself or to a group of the same name.
///
/// Returns whether a row was actually written, so the repaired count only
/// advances for targets this pass changed.
async fn backfill_self_grant(
    transaction: &mut Transaction<'_, Postgres>,
    authz_id: &str,
    self_grant: SelfGrant,
) -> Result<bool, StoreError> {
    let mut wrote = false;
    // Same rows as `grant_actor_all`, but counted: a candidate another replica
    // repaired between the read and this batch already holds them and must not
    // advance the repaired count again.
    let sql = match self_grant {
        SelfGrant::None => return Ok(false),
        SelfGrant::Actor => {
            "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
             VALUES ($1, $2, $1)
             ON CONFLICT DO NOTHING"
        }
        SelfGrant::Group => {
            "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
             VALUES ($1, $2, $1)
             ON CONFLICT DO NOTHING"
        }
    };
    for permission in Permission::ALL {
        wrote |= sqlx::query(sql)
            .bind(authz_id)
            .bind(permission.as_str())
            .execute(&mut **transaction)
            .await
            .map_err(db)?
            .rows_affected()
            > 0;
    }
    Ok(wrote)
}

impl PostgresStore {
    /// Repair records written before object ACLs were inherited at creation.
    ///
    /// Only targets with no ACE at all are touched: each gets its container's
    /// actor and group ACEs and, where creation grants self-service, every
    /// permission on itself. Returns the number of targets that gained an ACE.
    async fn backfill_inherited_acls_pass(&self) -> Result<u64, StoreError> {
        let statement = format!(
            "SELECT c.authz_id, c.org_id, c.entity_type, c.container,
                    c.container_global, c.self_grant
             FROM ({LEGACY_ACL_TARGETS}) AS c
             WHERE NOT EXISTS (
                 SELECT 1 FROM authz_acl_actor a WHERE a.target_authz_id = c.authz_id
             )
             AND NOT EXISTS (
                 SELECT 1 FROM authz_acl_group g WHERE g.target_authz_id = c.authz_id
             )
             ORDER BY c.authz_id"
        );
        let rows = sqlx::query(AssertSqlSafe(statement))
            .fetch_all(self.pool())
            .await
            .map_err(db)?;
        let candidates: Vec<LegacyAclTarget> = rows
            .into_iter()
            .map(|row| LegacyAclTarget {
                authz_id: row.get("authz_id"),
                org_id: row.get("org_id"),
                entity_type: row.get("entity_type"),
                container: row.get("container"),
                container_global: row.get("container_global"),
                self_grant: match row.get::<Option<String>, _>("self_grant").as_deref() {
                    Some("actor") => SelfGrant::Actor,
                    Some("group") => SelfGrant::Group,
                    _ => SelfGrant::None,
                },
            })
            .collect();

        let timestamp = now();
        let mut repaired = 0;
        // One transaction per batch keeps the locks short while a replica is
        // serving, and a batch that lost a race is retried as a whole. The pass is
        // idempotent, so a retry only repeats work.
        for batch in candidates.chunks(ACL_BACKFILL_BATCH) {
            let mut attempt: u32 = 0;
            loop {
                attempt += 1;
                match repair_acl_batch(self, batch, &timestamp).await {
                    Ok(count) => {
                        repaired += count;
                        break;
                    }
                    Err(error) if attempt < 3 && is_transient(&error) => {
                        tracing::warn!(attempt, %error, "ACL repair batch interrupted, retrying");
                        tokio::time::sleep(std::time::Duration::from_millis(
                            50 * u64::from(attempt),
                        ))
                        .await;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(repaired)
    }
}

/// Repair one batch inside its own transaction; returns how many targets gained
/// an ACE.
async fn repair_acl_batch(
    store: &PostgresStore,
    batch: &[LegacyAclTarget],
    timestamp: &str,
) -> Result<u64, StoreError> {
    let mut transaction = store.pool().begin().await.map_err(db)?;
    // Serialize concurrent pass instances (another replica starting at the same
    // time) on one key; the lock dies with this batch.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(ACL_BACKFILL_LOCK)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
    let mut repaired = 0;
    for candidate in batch {
        match backfill_acl_target(&mut transaction, candidate, timestamp).await {
            Ok(true) => repaired += 1,
            Ok(false) => {}
            Err(error) => {
                // A single bad record stops the start; name it so the operator
                // does not have to guess. The batch rolls back whole, so only
                // the batches before it stay repaired.
                tracing::warn!(
                    target = %candidate.authz_id,
                    container = candidate.container.as_deref().unwrap_or(""),
                    %error,
                    "ACL repair failed"
                );
                return Err(StoreError::Invalid(format!(
                    "ACL repair for target {} in container {:?} failed: {error}",
                    candidate.authz_id, candidate.container
                )));
            }
        }
    }
    transaction.commit().await.map_err(db)?;
    Ok(repaired)
}

impl PostgresStore {
    async fn create_authz_entity(&self, entity_type: &str) -> Result<String, StoreError> {
        let authz_id = new_id();
        let timestamp = now();
        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, $2, NULL, $3)",
        )
        .bind(&authz_id)
        .bind(entity_type)
        .bind(&timestamp)
        .execute(self.pool())
        .await
        .map_err(db)?;
        Ok(authz_id)
    }
}

#[async_trait]
impl AuthzRepository for PostgresStore {
    async fn create_actor(&self) -> Result<String, StoreError> {
        self.create_authz_entity("actor").await
    }

    async fn create_object(&self) -> Result<String, StoreError> {
        self.create_authz_entity("object").await
    }

    async fn create_group(&self, _name: &str) -> Result<String, StoreError> {
        self.create_authz_entity("group").await
    }

    async fn create_container(&self) -> Result<String, StoreError> {
        self.create_authz_entity("container").await
    }

    async fn create_container_for_org(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Container, StoreError> {
        let id = new_id();
        let authz_id = new_id();
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, 'container', $2, $3)",
        )
        .bind(&authz_id)
        .bind(org_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO containers (id, org_id, authz_id, name, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(&id)
        .bind(org_id)
        .bind(&authz_id)
        .bind(name)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(|error| unique(error, format!("container {name} already exists")))?;
        transaction.commit().await.map_err(db)?;
        Ok(Container {
            id,
            authz_id,
            name: name.into(),
        })
    }

    async fn create_container_for_org_with_acl(
        &self,
        org_id: &str,
        name: &str,
        creator_authz_id: &str,
    ) -> Result<Container, StoreError> {
        let id = new_id();
        let authz_id = new_id();
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, 'container', $2, $3)",
        )
        .bind(&authz_id)
        .bind(org_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        for permission in Permission::ALL {
            sqlx::query(
                "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(&authz_id)
            .bind(permission.as_str())
            .bind(creator_authz_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        sqlx::query(
            "INSERT INTO containers (id, org_id, authz_id, name, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(&id)
        .bind(org_id)
        .bind(&authz_id)
        .bind(name)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(|error| unique(error, format!("container {name} already exists")))?;
        transaction.commit().await.map_err(db)?;
        Ok(Container {
            id,
            authz_id,
            name: name.into(),
        })
    }

    async fn create_group_for_org(&self, org_id: &str, name: &str) -> Result<Group, StoreError> {
        let id = new_id();
        let authz_id = new_id();
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, 'group', $2, $3)",
        )
        .bind(&authz_id)
        .bind(org_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO groups (id, org_id, authz_id, name, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(&id)
        .bind(org_id)
        .bind(&authz_id)
        .bind(name)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(|error| unique(error, format!("group {name} already exists")))?;
        transaction.commit().await.map_err(db)?;
        Ok(Group {
            id,
            authz_id,
            name: name.into(),
        })
    }

    async fn create_group_for_org_with_acl(
        &self,
        org_id: &str,
        name: &str,
        creator_authz_id: &str,
    ) -> Result<Group, StoreError> {
        let id = new_id();
        let authz_id = new_id();
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        let container_authz_id: String = sqlx::query_scalar(
            "SELECT authz_id FROM containers WHERE org_id = $1 AND name = 'groups'",
        )
        .bind(org_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(db)?
        .ok_or_else(|| StoreError::NotFound("container groups".into()))?;

        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, 'group', $2, $3)",
        )
        .bind(&authz_id)
        .bind(org_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
             SELECT $1, permission, actor_authz_id FROM authz_acl_actor
             WHERE target_authz_id = $2
             ON CONFLICT DO NOTHING",
        )
        .bind(&authz_id)
        .bind(&container_authz_id)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
             SELECT $1, permission, group_authz_id FROM authz_acl_group
             WHERE target_authz_id = $2
             ON CONFLICT DO NOTHING",
        )
        .bind(&authz_id)
        .bind(&container_authz_id)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        for permission in Permission::ALL {
            sqlx::query(
                "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(&authz_id)
            .bind(permission.as_str())
            .bind(creator_authz_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        sqlx::query(
            "INSERT INTO groups (id, org_id, authz_id, name, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(&id)
        .bind(org_id)
        .bind(&authz_id)
        .bind(name)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(|error| unique(error, format!("group {name} already exists")))?;
        transaction.commit().await.map_err(db)?;
        Ok(Group {
            id,
            authz_id,
            name: name.into(),
        })
    }

    async fn find_group(&self, org_id: &str, name: &str) -> Result<Option<Group>, StoreError> {
        let row =
            sqlx::query("SELECT id, authz_id, name FROM groups WHERE org_id = $1 AND name = $2")
                .bind(org_id)
                .bind(name)
                .fetch_optional(self.pool())
                .await
                .map_err(db)?;
        row.map(|row| {
            Ok(Group {
                id: row.try_get(0)?,
                authz_id: row.try_get(1)?,
                name: row.try_get(2)?,
            })
        })
        .transpose()
        .map_err(db)
    }

    async fn find_container(
        &self,
        org_id: &str,
        name: &str,
    ) -> Result<Option<Container>, StoreError> {
        let row = sqlx::query(
            "SELECT id, authz_id, name FROM containers WHERE org_id = $1 AND name = $2",
        )
        .bind(org_id)
        .bind(name)
        .fetch_optional(self.pool())
        .await
        .map_err(db)?;
        row.map(|row| {
            Ok(Container {
                id: row.try_get(0)?,
                authz_id: row.try_get(1)?,
                name: row.try_get(2)?,
            })
        })
        .transpose()
        .map_err(db)
    }

    async fn list_groups(&self, org_id: &str) -> Result<Vec<Group>, StoreError> {
        let rows =
            sqlx::query("SELECT id, authz_id, name FROM groups WHERE org_id = $1 ORDER BY name")
                .bind(org_id)
                .fetch_all(self.pool())
                .await
                .map_err(db)?;
        rows.iter()
            .map(|row| {
                Ok(Group {
                    id: row.try_get(0)?,
                    authz_id: row.try_get(1)?,
                    name: row.try_get(2)?,
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(db)
    }

    async fn list_containers(&self, org_id: &str) -> Result<Vec<Container>, StoreError> {
        let rows = sqlx::query(
            "SELECT id, authz_id, name FROM containers WHERE org_id = $1 ORDER BY name",
        )
        .bind(org_id)
        .fetch_all(self.pool())
        .await
        .map_err(db)?;
        rows.iter()
            .map(|row| {
                Ok(Container {
                    id: row.try_get(0)?,
                    authz_id: row.try_get(1)?,
                    name: row.try_get(2)?,
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(db)
    }

    async fn rename_group(
        &self,
        org_id: &str,
        name: &str,
        new_name: &str,
    ) -> Result<Group, StoreError> {
        let timestamp = now();
        let result = sqlx::query(
            "UPDATE groups SET name = $3, updated_at = $4 WHERE org_id = $1 AND name = $2",
        )
        .bind(org_id)
        .bind(name)
        .bind(new_name)
        .bind(&timestamp)
        .execute(self.pool())
        .await
        .map_err(|error| unique(error, format!("group {new_name} already exists")))?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("group {name}")));
        }
        self.find_group(org_id, new_name)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("group {new_name}")))
    }

    async fn delete_group(&self, org_id: &str, name: &str) -> Result<(), StoreError> {
        let group = self
            .find_group(org_id, name)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("group {name}")))?;
        sqlx::query("DELETE FROM authz_entities WHERE authz_id = $1")
            .bind(&group.authz_id)
            .execute(self.pool())
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn delete_container(&self, org_id: &str, name: &str) -> Result<(), StoreError> {
        let container = self
            .find_container(org_id, name)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("container {name}")))?;
        sqlx::query("DELETE FROM authz_entities WHERE authz_id = $1")
            .bind(&container.authz_id)
            .execute(self.pool())
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn list_group_members(
        &self,
        org_id: &str,
        group_authz_id: &str,
    ) -> Result<GroupMembers, StoreError> {
        let users: Vec<String> = sqlx::query_scalar(
            "SELECT u.username
             FROM authz_group_actors member
             JOIN users u ON u.authz_id = member.actor_authz_id
             WHERE member.group_authz_id = $1
             ORDER BY u.username",
        )
        .bind(group_authz_id)
        .fetch_all(self.pool())
        .await
        .map_err(db)?;
        let clients: Vec<String> = sqlx::query_scalar(
            "SELECT c.name
             FROM authz_group_actors member
             JOIN clients c ON c.authz_id = member.actor_authz_id
             WHERE member.group_authz_id = $1 AND c.org_id = $2
             ORDER BY c.name",
        )
        .bind(group_authz_id)
        .bind(org_id)
        .fetch_all(self.pool())
        .await
        .map_err(db)?;
        let groups: Vec<String> = sqlx::query(
            "SELECT g.name, g.org_id, o.name
             FROM authz_group_groups relation
             JOIN groups g ON g.authz_id = relation.child_group_authz_id
             JOIN orgs o ON o.id = g.org_id
             WHERE relation.parent_group_authz_id = $1
             UNION ALL
             SELECT gg.name, NULL, NULL
             FROM authz_group_groups relation
             JOIN global_groups gg ON gg.authz_id = relation.child_group_authz_id
             WHERE relation.parent_group_authz_id = $1",
        )
        .bind(group_authz_id)
        .fetch_all(self.pool())
        .await
        .map_err(db)?
        .into_iter()
        .map(|row| {
            let name: String = row.try_get(0)?;
            let group_org_id: Option<String> = row.try_get(1)?;
            let org_name: Option<String> = row.try_get(2)?;
            Ok(render_group_name(
                Some(org_id),
                &name,
                group_org_id.as_deref(),
                org_name.as_deref(),
            ))
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(db)?;
        let mut groups = groups;
        groups.sort();
        Ok(GroupMembers {
            users,
            clients,
            groups,
        })
    }

    async fn replace_group_members(
        &self,
        org_id: &str,
        group_authz_id: &str,
        users: Option<&[String]>,
        clients: Option<&[String]>,
        groups: Option<&[String]>,
    ) -> Result<(), StoreError> {
        let current = self.list_group_members(org_id, group_authz_id).await?;
        let users = users.unwrap_or(&current.users);
        let clients = clients.unwrap_or(&current.clients);
        let groups = groups.unwrap_or(&current.groups);

        let mut transaction = self.pool().begin().await.map_err(db)?;
        let mut child_group_ids = Vec::with_capacity(groups.len());
        for name in groups {
            let child = find_scoped_group(&mut transaction, Some(org_id), name)
                .await?
                .ok_or_else(|| {
                    StoreError::Invalid(format!("group {name} does not exist in this organization"))
                })?;
            let child = child.authz_id;
            if child == group_authz_id {
                return Err(StoreError::Invalid("a group cannot contain itself".into()));
            }
            let creates_cycle: bool = sqlx::query_scalar(
                "WITH RECURSIVE descendants(authz_id) AS (
                     SELECT child_group_authz_id
                     FROM authz_group_groups
                     WHERE parent_group_authz_id = $1
                     UNION
                     SELECT relation.child_group_authz_id
                     FROM authz_group_groups relation
                     JOIN descendants ON relation.parent_group_authz_id = descendants.authz_id
                 )
                 SELECT EXISTS (SELECT 1 FROM descendants WHERE authz_id = $2)",
            )
            .bind(&child)
            .bind(group_authz_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(db)?;
            if creates_cycle {
                return Err(StoreError::Invalid("group cycle detected".into()));
            }
            child_group_ids.push(child);
        }

        let mut actor_ids = Vec::with_capacity(users.len() + clients.len());
        for name in users {
            let id: Option<String> =
                sqlx::query_scalar("SELECT authz_id FROM users WHERE username = $1")
                    .bind(name)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(db)?;
            actor_ids.push(
                id.ok_or_else(|| StoreError::Invalid(format!("user {name} does not exist")))?,
            );
        }
        for name in clients {
            let id: Option<String> =
                sqlx::query_scalar("SELECT authz_id FROM clients WHERE org_id = $1 AND name = $2")
                    .bind(org_id)
                    .bind(name)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(db)?;
            actor_ids.push(
                id.ok_or_else(|| StoreError::Invalid(format!("client {name} does not exist")))?,
            );
        }

        sqlx::query("DELETE FROM authz_group_actors WHERE group_authz_id = $1")
            .bind(group_authz_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM authz_group_groups WHERE parent_group_authz_id = $1")
            .bind(group_authz_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        for actor_id in actor_ids {
            sqlx::query(
                "INSERT INTO authz_group_actors (group_authz_id, actor_authz_id)
                 VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(group_authz_id)
            .bind(&actor_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        for child_id in child_group_ids {
            sqlx::query(
                "INSERT INTO authz_group_groups (parent_group_authz_id, child_group_authz_id)
                 VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(group_authz_id)
            .bind(&child_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn add_group_member(
        &self,
        group_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO authz_group_actors (group_authz_id, actor_authz_id)
             VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(group_authz_id)
        .bind(actor_authz_id)
        .execute(self.pool())
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn remove_group_member(
        &self,
        group_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "DELETE FROM authz_group_actors
             WHERE group_authz_id = $1 AND actor_authz_id = $2",
        )
        .bind(group_authz_id)
        .bind(actor_authz_id)
        .execute(self.pool())
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn add_group_child(
        &self,
        parent_group_authz_id: &str,
        child_group_authz_id: &str,
    ) -> Result<(), StoreError> {
        // Lock both endpoint rows before checking reachability. Concurrent
        // calls that try to add opposite edges serialize here, so the second
        // caller observes the first edge and rejects the resulting cycle.
        let mut transaction = self.pool().begin().await.map_err(db)?;
        ensure_acyclic_locked(
            &mut transaction,
            parent_group_authz_id,
            child_group_authz_id,
        )
        .await?;
        sqlx::query(
            "INSERT INTO authz_group_groups (parent_group_authz_id, child_group_authz_id)
             VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(parent_group_authz_id)
        .bind(child_group_authz_id)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn ensure_acyclic(
        &self,
        parent_group_authz_id: &str,
        child_group_authz_id: &str,
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool().begin().await.map_err(db)?;
        match ensure_acyclic_locked(
            &mut transaction,
            parent_group_authz_id,
            child_group_authz_id,
        )
        .await
        {
            Ok(()) => {
                transaction.rollback().await.map_err(db)?;
                Ok(())
            }
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error)
            }
        }
    }

    async fn set_acl(
        &self,
        target_authz_id: &str,
        permission: Permission,
        actor_authz_id: Option<&str>,
        group_authz_id: Option<&str>,
    ) -> Result<(), StoreError> {
        if let Some(actor_authz_id) = actor_authz_id {
            sqlx::query(
                "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(actor_authz_id)
            .execute(self.pool())
            .await
            .map_err(db)?;
        }
        if let Some(group_authz_id) = group_authz_id {
            sqlx::query(
                "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(group_authz_id)
            .execute(self.pool())
            .await
            .map_err(db)?;
        }
        Ok(())
    }

    async fn get_acl(&self, target_authz_id: &str) -> Result<Acl, StoreError> {
        Ok(self
            .get_acl_entries(target_authz_id)
            .await?
            .into_iter()
            .map(|entry| {
                let mut actors = entry.clients;
                actors.extend(entry.users);
                (entry.permission, actors, entry.groups)
            })
            .collect())
    }

    async fn get_acl_entries(&self, target_authz_id: &str) -> Result<Vec<AclEntry>, StoreError> {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM authz_entities WHERE authz_id = $1)")
                .bind(target_authz_id)
                .fetch_one(self.pool())
                .await
                .map_err(db)?;
        if !exists {
            return Err(StoreError::NotFound(format!(
                "ACL target {target_authz_id}"
            )));
        }
        let context_org_id: Option<String> =
            sqlx::query_scalar("SELECT org_id FROM authz_entities WHERE authz_id = $1")
                .bind(target_authz_id)
                .fetch_one(self.pool())
                .await
                .map_err(db)?;

        let mut entries = Vec::with_capacity(Permission::ALL.len());
        for permission in Permission::ALL {
            let users: Vec<String> = sqlx::query_scalar(
                "SELECT u.username
                 FROM authz_acl_actor ace
                 JOIN users u ON u.authz_id = ace.actor_authz_id
                 WHERE ace.target_authz_id = $1 AND ace.permission = $2
                 ORDER BY u.username",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .fetch_all(self.pool())
            .await
            .map_err(db)?;
            let clients: Vec<String> = sqlx::query_scalar(
                "SELECT c.name
                 FROM authz_acl_actor ace
                 JOIN clients c ON c.authz_id = ace.actor_authz_id
                 WHERE ace.target_authz_id = $1 AND ace.permission = $2
                 ORDER BY c.name",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .fetch_all(self.pool())
            .await
            .map_err(db)?;
            let groups: Vec<String> = sqlx::query(
                "SELECT g.name, g.org_id, o.name
                 FROM authz_acl_group ace
                 JOIN groups g ON g.authz_id = ace.group_authz_id
                 JOIN orgs o ON o.id = g.org_id
                 WHERE ace.target_authz_id = $1 AND ace.permission = $2
                 UNION ALL
                 SELECT gg.name, NULL, NULL
                 FROM authz_acl_group ace
                 JOIN global_groups gg ON gg.authz_id = ace.group_authz_id
                 WHERE ace.target_authz_id = $1 AND ace.permission = $2",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .fetch_all(self.pool())
            .await
            .map_err(db)?
            .into_iter()
            .map(|row| {
                let name: String = row.try_get(0)?;
                let group_org_id: Option<String> = row.try_get(1)?;
                let org_name: Option<String> = row.try_get(2)?;
                Ok(render_group_name(
                    context_org_id.as_deref(),
                    &name,
                    group_org_id.as_deref(),
                    org_name.as_deref(),
                ))
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(db)?;
            let mut groups = groups;
            groups.sort();
            entries.push(AclEntry {
                permission,
                users,
                clients,
                groups,
            });
        }
        Ok(entries)
    }

    async fn set_acl_for_permission(
        &self,
        target_authz_id: &str,
        permission: Permission,
        actors: &[String],
        groups: &[String],
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool().begin().await.map_err(db)?;
        let org_id: Option<String> =
            sqlx::query_scalar("SELECT org_id FROM authz_entities WHERE authz_id = $1")
                .bind(target_authz_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(db)?
                .ok_or_else(|| StoreError::NotFound(format!("ACL target {target_authz_id}")))?;

        let mut actor_ids = Vec::with_capacity(actors.len());
        for name in actors {
            actor_ids
                .push(resolve_actor_authz_id(&mut transaction, org_id.as_deref(), name).await?);
        }

        let mut group_ids = Vec::with_capacity(groups.len());
        for name in groups {
            let group = find_scoped_group(&mut transaction, org_id.as_deref(), name)
                .await?
                .ok_or_else(|| {
                    StoreError::Invalid(format!("group {name} does not exist in this organization"))
                })?;
            group_ids.push(group.authz_id);
        }

        sqlx::query("DELETE FROM authz_acl_actor WHERE target_authz_id = $1 AND permission = $2")
            .bind(target_authz_id)
            .bind(permission.as_str())
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM authz_acl_group WHERE target_authz_id = $1 AND permission = $2")
            .bind(target_authz_id)
            .bind(permission.as_str())
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        for actor_id in actor_ids {
            sqlx::query(
                "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(&actor_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        for group_id in group_ids {
            sqlx::query(
                "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(&group_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn set_acl_for_permission_split(
        &self,
        target_authz_id: &str,
        permission: Permission,
        users: &[String],
        clients: &[String],
        groups: &[String],
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool().begin().await.map_err(db)?;
        let org_id: Option<String> =
            sqlx::query_scalar("SELECT org_id FROM authz_entities WHERE authz_id = $1")
                .bind(target_authz_id)
                .fetch_optional(&mut *transaction)
                .await
                .map_err(db)?
                .ok_or_else(|| StoreError::NotFound(format!("ACL target {target_authz_id}")))?;

        let mut actor_ids = Vec::with_capacity(users.len() + clients.len());
        for name in users {
            let id: Option<String> =
                sqlx::query_scalar("SELECT authz_id FROM users WHERE username = $1")
                    .bind(name)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(db)?;
            actor_ids.push(
                id.ok_or_else(|| StoreError::Invalid(format!("user {name} does not exist")))?,
            );
        }
        for name in clients {
            let Some(org_id) = org_id.as_deref() else {
                return Err(StoreError::Invalid(format!(
                    "client {name} is not allowed in this context"
                )));
            };
            let id: Option<String> =
                sqlx::query_scalar("SELECT authz_id FROM clients WHERE org_id = $1 AND name = $2")
                    .bind(org_id)
                    .bind(name)
                    .fetch_optional(&mut *transaction)
                    .await
                    .map_err(db)?;
            actor_ids.push(id.ok_or_else(|| {
                StoreError::Invalid(format!("client {name} does not exist in this organization"))
            })?);
        }

        let mut group_ids = Vec::with_capacity(groups.len());
        for name in groups {
            let group = find_scoped_group(&mut transaction, org_id.as_deref(), name)
                .await?
                .ok_or_else(|| {
                    StoreError::Invalid(format!("group {name} does not exist in this organization"))
                })?;
            group_ids.push(group.authz_id);
        }

        sqlx::query("DELETE FROM authz_acl_actor WHERE target_authz_id = $1 AND permission = $2")
            .bind(target_authz_id)
            .bind(permission.as_str())
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        sqlx::query("DELETE FROM authz_acl_group WHERE target_authz_id = $1 AND permission = $2")
            .bind(target_authz_id)
            .bind(permission.as_str())
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        for actor_id in actor_ids {
            sqlx::query(
                "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(&actor_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        for group_id in group_ids {
            sqlx::query(
                "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(&group_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn grant_actor_all(
        &self,
        target_authz_id: &str,
        actor_authz_id: &str,
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool().begin().await.map_err(db)?;
        for permission in Permission::ALL {
            sqlx::query(
                "INSERT INTO authz_acl_actor (target_authz_id, permission, actor_authz_id)
                 VALUES ($1, $2, $3)
                 ON CONFLICT DO NOTHING",
            )
            .bind(target_authz_id)
            .bind(permission.as_str())
            .bind(actor_authz_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn ensure_global_group(&self, name: &str) -> Result<Group, StoreError> {
        if let Some(group) = self.find_global_group(name).await? {
            return Ok(group);
        }

        let id = new_id();
        let authz_id = new_id();
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, 'group', NULL, $2)",
        )
        .bind(&authz_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        // Concurrent first-user/first-org startup can race here. One caller
        // wins the unique name; the losers discard their authz entity and
        // return the winner instead of surfacing a spurious conflict.
        let inserted = sqlx::query(
            "INSERT INTO global_groups (id, authz_id, name, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $4)
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(&id)
        .bind(&authz_id)
        .bind(name)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        if inserted.rows_affected() == 0 {
            transaction.rollback().await.map_err(db)?;
            return self.find_global_group(name).await?.ok_or_else(|| {
                StoreError::Conflict(format!("group {name} was created concurrently"))
            });
        }
        for permission in Permission::ALL {
            sqlx::query(
                "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
                 VALUES ($1, $2, $3)",
            )
            .bind(&authz_id)
            .bind(permission.as_str())
            .bind(&authz_id)
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        transaction.commit().await.map_err(db)?;
        Ok(Group {
            id,
            authz_id,
            name: name.into(),
        })
    }

    async fn find_global_group(&self, name: &str) -> Result<Option<Group>, StoreError> {
        let row = sqlx::query("SELECT id, authz_id, name FROM global_groups WHERE name = $1")
            .bind(name)
            .fetch_optional(self.pool())
            .await
            .map_err(db)?;
        row.map(|row| {
            Ok(Group {
                id: row.try_get(0)?,
                authz_id: row.try_get(1)?,
                name: row.try_get(2)?,
            })
        })
        .transpose()
        .map_err(db)
    }

    async fn list_global_groups(&self) -> Result<Vec<Group>, StoreError> {
        let rows = sqlx::query("SELECT id, authz_id, name FROM global_groups ORDER BY name")
            .fetch_all(self.pool())
            .await
            .map_err(db)?;
        rows.into_iter()
            .map(|row| {
                Ok(Group {
                    id: row.try_get(0)?,
                    authz_id: row.try_get(1)?,
                    name: row.try_get(2)?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(db)
    }

    async fn delete_global_group(&self, name: &str) -> Result<(), StoreError> {
        let mut transaction = self.pool().begin().await.map_err(db)?;
        delete_global_group_in_transaction(&mut transaction, name).await?;
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn ensure_global_container(&self, name: &str) -> Result<GlobalContainer, StoreError> {
        if let Some(container) = self.find_global_container(name).await? {
            return Ok(container);
        }

        // Resolve the group before opening the write transaction; both helpers
        // take the pool themselves.
        let server_admins = if name == "users" {
            Some(self.ensure_global_group("server-admins").await?)
        } else {
            None
        };

        let id = new_id();
        let authz_id = new_id();
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO authz_entities (authz_id, entity_type, org_id, created_at)
             VALUES ($1, 'container', NULL, $2)",
        )
        .bind(&authz_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        // Concurrent first-user/first-org startup can race here. One caller
        // wins the unique name; the losers discard their authz entity and
        // return the winner instead of surfacing a spurious conflict.
        let inserted = sqlx::query(
            "INSERT INTO global_containers (id, authz_id, name, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $4)
             ON CONFLICT (name) DO NOTHING",
        )
        .bind(&id)
        .bind(&authz_id)
        .bind(name)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        if inserted.rows_affected() == 0 {
            transaction.rollback().await.map_err(db)?;
            return self.find_global_container(name).await?.ok_or_else(|| {
                StoreError::Conflict(format!("container {name} was created concurrently"))
            });
        }
        if let Some(server_admins) = &server_admins {
            for permission in [
                Permission::Create,
                Permission::Read,
                Permission::Update,
                Permission::Delete,
            ] {
                sqlx::query(
                    "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
                     VALUES ($1, $2, $3)",
                )
                .bind(&authz_id)
                .bind(permission.as_str())
                .bind(&server_admins.authz_id)
                .execute(&mut *transaction)
                .await
                .map_err(db)?;
            }
        }
        transaction.commit().await.map_err(db)?;
        Ok(GlobalContainer {
            id,
            authz_id,
            name: name.into(),
        })
    }

    async fn find_global_container(
        &self,
        name: &str,
    ) -> Result<Option<GlobalContainer>, StoreError> {
        let row = sqlx::query("SELECT id, authz_id, name FROM global_containers WHERE name = $1")
            .bind(name)
            .fetch_optional(self.pool())
            .await
            .map_err(db)?;
        row.map(|row| {
            Ok(GlobalContainer {
                id: row.try_get(0)?,
                authz_id: row.try_get(1)?,
                name: row.try_get(2)?,
            })
        })
        .transpose()
        .map_err(db)
    }

    async fn list_global_containers(&self) -> Result<Vec<GlobalContainer>, StoreError> {
        let rows = sqlx::query("SELECT id, authz_id, name FROM global_containers ORDER BY name")
            .fetch_all(self.pool())
            .await
            .map_err(db)?;
        rows.into_iter()
            .map(|row| {
                Ok(GlobalContainer {
                    id: row.try_get(0)?,
                    authz_id: row.try_get(1)?,
                    name: row.try_get(2)?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(db)
    }

    async fn revoke_group_acl(
        &self,
        target_authz_id: &str,
        group_authz_id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "DELETE FROM authz_acl_group
             WHERE target_authz_id = $1 AND group_authz_id = $2",
        )
        .bind(target_authz_id)
        .bind(group_authz_id)
        .execute(self.pool())
        .await
        .map_err(db)?;
        Ok(())
    }

    async fn count_orphan_authz_entities(&self) -> Result<u64, StoreError> {
        let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM authz_entities WHERE {ORPHAN_AUTHZ_ENTITY_PREDICATE}"
        )))
        .fetch_one(self.pool())
        .await
        .map_err(db)?;
        u64::try_from(count).map_err(|_| StoreError::Invalid("negative authz entity count".into()))
    }

    async fn delete_orphan_authz_entities(&self) -> Result<u64, StoreError> {
        let orphans =
            format!("SELECT authz_id FROM authz_entities WHERE {ORPHAN_AUTHZ_ENTITY_PREDICATE}");
        let mut transaction = self.pool().begin().await.map_err(db)?;
        for (table, columns) in [
            ("authz_acl_actor", ["target_authz_id", "actor_authz_id"]),
            ("authz_acl_group", ["target_authz_id", "group_authz_id"]),
            ("authz_group_actors", ["group_authz_id", "actor_authz_id"]),
            (
                "authz_group_groups",
                ["parent_group_authz_id", "child_group_authz_id"],
            ),
        ] {
            let predicates = columns
                .map(|column| format!("{column} IN ({orphans})"))
                .join(" OR ");
            sqlx::query(AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE {predicates}"
            )))
            .execute(&mut *transaction)
            .await
            .map_err(db)?;
        }
        let result = sqlx::query(AssertSqlSafe(format!(
            "DELETE FROM authz_entities WHERE {ORPHAN_AUTHZ_ENTITY_PREDICATE}"
        )))
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        transaction.commit().await.map_err(db)?;
        Ok(result.rows_affected())
    }

    async fn check_permissions(
        &self,
        actor_authz_id: &str,
        target_authz_ids: &[String],
        permission: Permission,
    ) -> Result<std::collections::HashSet<String>, StoreError> {
        if target_authz_ids.is_empty() {
            return Ok(std::collections::HashSet::new());
        }
        let rows: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE actor_groups(group_authz_id) AS (
                 SELECT group_authz_id
                 FROM authz_group_actors
                 WHERE actor_authz_id = $1
                 UNION
                 SELECT relation.parent_group_authz_id
                 FROM authz_group_groups relation
                 JOIN actor_groups ON relation.child_group_authz_id = actor_groups.group_authz_id
             )
             SELECT target_authz_id FROM authz_acl_actor
             WHERE actor_authz_id = $1 AND permission = $2 AND target_authz_id = ANY($3)
             UNION
             SELECT target_authz_id FROM authz_acl_group
             WHERE permission = $2
               AND group_authz_id IN (SELECT group_authz_id FROM actor_groups)
               AND target_authz_id = ANY($3)",
        )
        .bind(actor_authz_id)
        .bind(permission.as_str())
        .bind(target_authz_ids)
        .fetch_all(self.pool())
        .await
        .map_err(db)?;
        Ok(rows.into_iter().collect())
    }

    async fn backfill_inherited_acls(&self) -> Result<u64, StoreError> {
        self.backfill_inherited_acls_pass().await
    }

    async fn check_permission(
        &self,
        actor_authz_id: &str,
        target_authz_id: &str,
        permission: Permission,
    ) -> Result<bool, StoreError> {
        let allowed: bool = sqlx::query_scalar(
            "WITH RECURSIVE actor_groups(group_authz_id) AS (
                 SELECT group_authz_id
                 FROM authz_group_actors
                 WHERE actor_authz_id = $1
                 UNION
                 SELECT relation.parent_group_authz_id
                 FROM authz_group_groups relation
                 JOIN actor_groups ON relation.child_group_authz_id = actor_groups.group_authz_id
             )
             SELECT EXISTS (
                 SELECT 1
                 FROM authz_acl_actor
                 WHERE target_authz_id = $2
                   AND actor_authz_id = $1
                   AND permission = $3
                 UNION ALL
                 SELECT 1
                 FROM authz_acl_group
                 WHERE target_authz_id = $2
                   AND permission = $3
                   AND group_authz_id IN (SELECT group_authz_id FROM actor_groups)
             )",
        )
        .bind(actor_authz_id)
        .bind(target_authz_id)
        .bind(permission.as_str())
        .fetch_one(self.pool())
        .await
        .map_err(db)?;
        Ok(allowed)
    }

    async fn find_acl_target(
        &self,
        org_id: &str,
        object_type: &str,
        name: &str,
    ) -> Result<Option<String>, StoreError> {
        let table = match object_type {
            "clients" => "clients",
            "groups" => "groups",
            "containers" => "containers",
            "data" => "data_bags",
            "nodes" => "nodes",
            "roles" => "roles",
            "environments" => "environments",
            "cookbooks" => "cookbooks",
            "policies" => "policies",
            "policy_groups" => "policy_groups",
            "cookbook_artifacts" => "cookbook_artifacts",
            _ => return Ok(None),
        };
        let sql = format!("SELECT authz_id FROM {table} WHERE org_id = $1 AND name = $2");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(org_id)
            .bind(name)
            .fetch_optional(self.pool())
            .await
            .map_err(db)
    }

    async fn associate_user_org(&self, org_id: &str, user_id: &str) -> Result<(), StoreError> {
        let timestamp = now();
        let mut transaction = self.pool().begin().await.map_err(db)?;
        sqlx::query(
            "INSERT INTO org_user_associations
             (org_id, user_id, last_updated_by, created_at, updated_at)
             VALUES ($1, $2, '', $3, $3)
             ON CONFLICT DO NOTHING",
        )
        .bind(org_id)
        .bind(user_id)
        .bind(&timestamp)
        .execute(&mut *transaction)
        .await
        .map_err(db)?;
        let user_authz_id: String = sqlx::query_scalar("SELECT authz_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *transaction)
            .await
            .map_err(db)?;
        add_org_read_access_ace(&mut transaction, org_id, &user_authz_id).await?;
        transaction.commit().await.map_err(db)?;
        Ok(())
    }

    async fn delete_org(&self, org_id: &str) -> Result<(), StoreError> {
        let mut transaction = self.pool().begin().await.map_err(db)?;
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM orgs WHERE id = $1")
            .bind(org_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(db)?;

        // `cookbook_version_checksums` and
        // `cookbook_artifact_version_checksums` reference `checksums` with
        // ON DELETE RESTRICT, and `cookbook_versions.cookbook_id` references
        // `cookbooks` with ON DELETE RESTRICT. A bare `DELETE FROM orgs`
        // therefore fails as soon as an organization owns a cookbook or
        // artifact with uploaded checksums. Delete the link/version rows
        // first, then the checksums, then let the remaining org-owned rows
        // cascade.
        for statement in [
            "DELETE FROM cookbook_version_checksums WHERE org_id = $1",
            "DELETE FROM cookbook_artifact_version_checksums WHERE org_id = $1",
            "DELETE FROM cookbook_versions WHERE org_id = $1",
            "DELETE FROM cookbooks WHERE org_id = $1",
            "DELETE FROM cookbook_artifact_versions WHERE org_id = $1",
            "DELETE FROM cookbook_artifacts WHERE org_id = $1",
            "DELETE FROM sandboxes WHERE org_id = $1",
            "DELETE FROM sandboxed_checksums WHERE org_id = $1",
            // actor_keys has no foreign key to clients, so cascade alone
            // would leave the org's client keys behind.
            "DELETE FROM actor_keys
             WHERE actor_type = 'client'
               AND actor_id IN (SELECT id FROM clients WHERE org_id = $1)",
            "DELETE FROM checksums WHERE org_id = $1",
            "DELETE FROM orgs WHERE id = $1",
        ] {
            sqlx::query(statement)
                .bind(org_id)
                .execute(&mut *transaction)
                .await
                .map_err(db)?;
        }

        if let Some(name) = name {
            // Keep the org row, its dependents and the global read-access
            // group in one transaction. A failure here rolls the org delete
            // back instead of leaving an unrecoverable half-deleted org.
            delete_global_group_in_transaction(
                &mut transaction,
                &format!("{name}_read_access_group"),
            )
            .await?;
        }
        transaction.commit().await.map_err(db)?;
        Ok(())
    }
}

async fn delete_global_group_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    name: &str,
) -> Result<(), StoreError> {
    let authz_id: Option<String> =
        sqlx::query_scalar("DELETE FROM global_groups WHERE name = $1 RETURNING authz_id")
            .bind(name)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(db)?;
    let Some(authz_id) = authz_id else {
        return Ok(());
    };

    for statement in [
        "DELETE FROM authz_acl_actor
         WHERE target_authz_id = $1 OR actor_authz_id = $1",
        "DELETE FROM authz_acl_group
         WHERE target_authz_id = $1 OR group_authz_id = $1",
        "DELETE FROM authz_group_actors
         WHERE group_authz_id = $1 OR actor_authz_id = $1",
        "DELETE FROM authz_group_groups
         WHERE parent_group_authz_id = $1 OR child_group_authz_id = $1",
    ] {
        sqlx::query(statement)
            .bind(&authz_id)
            .execute(&mut **transaction)
            .await
            .map_err(db)?;
    }
    sqlx::query("DELETE FROM authz_entities WHERE authz_id = $1")
        .bind(&authz_id)
        .execute(&mut **transaction)
        .await
        .map_err(db)?;
    Ok(())
}

async fn ensure_acyclic_locked(
    transaction: &mut Transaction<'_, Postgres>,
    parent_group_authz_id: &str,
    child_group_authz_id: &str,
) -> Result<(), StoreError> {
    if parent_group_authz_id == child_group_authz_id {
        return Err(StoreError::Invalid("a group cannot contain itself".into()));
    }

    // A deterministic lock order avoids deadlocks when two transactions add
    // opposite edges at the same time.
    let ids = vec![
        parent_group_authz_id.to_string(),
        child_group_authz_id.to_string(),
    ];
    sqlx::query(
        "SELECT authz_id FROM authz_entities
         WHERE authz_id = ANY ($1)
         ORDER BY authz_id
         FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut **transaction)
    .await
    .map_err(db)?;

    let creates_cycle: bool = sqlx::query_scalar(
        "WITH RECURSIVE descendants(authz_id) AS (
             SELECT child_group_authz_id
             FROM authz_group_groups
             WHERE parent_group_authz_id = $1
             UNION
             SELECT relation.child_group_authz_id
             FROM authz_group_groups relation
             JOIN descendants ON relation.parent_group_authz_id = descendants.authz_id
         )
         SELECT EXISTS (SELECT 1 FROM descendants WHERE authz_id = $2)",
    )
    .bind(child_group_authz_id)
    .bind(parent_group_authz_id)
    .fetch_one(&mut **transaction)
    .await
    .map_err(db)?;
    if creates_cycle {
        return Err(StoreError::Invalid("group cycle detected".into()));
    }
    Ok(())
}

async fn resolve_actor_authz_id(
    transaction: &mut Transaction<'_, Postgres>,
    org_id: Option<&str>,
    name: &str,
) -> Result<String, StoreError> {
    let user_id: Option<String> =
        sqlx::query_scalar("SELECT authz_id FROM users WHERE username = $1")
            .bind(name)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(db)?;

    let client_id = match org_id {
        Some(org_id) => {
            sqlx::query_scalar("SELECT authz_id FROM clients WHERE org_id = $1 AND name = $2")
                .bind(org_id)
                .bind(name)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(db)?
        }
        None => None,
    };

    match (user_id, client_id) {
        (Some(_), Some(_)) => Err(StoreError::Invalid(format!(
            "actor {name} exists as both a client and a user in this organization"
        ))),
        (Some(user_id), None) => Ok(user_id),
        (None, Some(client_id)) => Ok(client_id),
        (None, None) => Err(StoreError::Invalid(match org_id {
            Some(_) => format!("actor {name} does not exist in this organization"),
            None => format!("actor {name} does not exist"),
        })),
    }
}

async fn find_scoped_group(
    transaction: &mut Transaction<'_, Postgres>,
    org_id: Option<&str>,
    name: &str,
) -> Result<Option<Group>, StoreError> {
    if let Some(global_name) = name.strip_prefix("::") {
        let row = sqlx::query("SELECT id, authz_id, name FROM global_groups WHERE name = $1")
            .bind(global_name)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(db)?;
        return row
            .map(|row| {
                Ok(Group {
                    id: row.try_get(0)?,
                    authz_id: row.try_get(1)?,
                    name: row.try_get(2)?,
                })
            })
            .transpose()
            .map_err(db);
    }
    if let Some((org_name, group_name)) = name.split_once("::") {
        let org_id: Option<String> = sqlx::query_scalar("SELECT id FROM orgs WHERE name = $1")
            .bind(org_name)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(db)?;
        let Some(org_id) = org_id else {
            return Ok(None);
        };
        return find_group_in_org(transaction, &org_id, group_name).await;
    }
    match org_id {
        Some(org_id) => find_group_in_org(transaction, org_id, name).await,
        None => Ok(None),
    }
}

async fn find_group_in_org(
    transaction: &mut Transaction<'_, Postgres>,
    org_id: &str,
    name: &str,
) -> Result<Option<Group>, StoreError> {
    let row = sqlx::query("SELECT id, authz_id, name FROM groups WHERE org_id = $1 AND name = $2")
        .bind(org_id)
        .bind(name)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(db)?;
    row.map(|row| {
        Ok(Group {
            id: row.try_get(0)?,
            authz_id: row.try_get(1)?,
            name: row.try_get(2)?,
        })
    })
    .transpose()
    .map_err(db)
}

/// Render a group name relative to `context_org_id`, using the same syntax as
/// the SQLite backend: local groups are unqualified, other organizations are
/// `org::name`, and global groups are `::name`.
fn render_group_name(
    context_org_id: Option<&str>,
    name: &str,
    group_org_id: Option<&str>,
    org_name: Option<&str>,
) -> String {
    match (group_org_id, org_name) {
        (None, _) => format!("::{name}"),
        (Some(group_org_id), Some(org_name)) => {
            if context_org_id == Some(group_org_id) {
                name.to_string()
            } else {
                format!("{org_name}::{name}")
            }
        }
        (Some(_), None) => name.to_string(),
    }
}

/// Grant the organization's read-access global group read on `actor_authz_id`.
/// A missing read-access group (older databases or bootstrap order) is a no-op,
/// matching `SqliteStore::associate_user_org`.
pub(crate) async fn add_org_read_access_ace(
    transaction: &mut Transaction<'_, Postgres>,
    org_id: &str,
    actor_authz_id: &str,
) -> Result<(), StoreError> {
    let Some(group_authz_id) = org_read_access_group_authz_id(transaction, org_id).await? else {
        return Ok(());
    };
    sqlx::query(
        "INSERT INTO authz_acl_group (target_authz_id, permission, group_authz_id)
         VALUES ($1, 'read', $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(actor_authz_id)
    .bind(&group_authz_id)
    .execute(&mut **transaction)
    .await
    .map_err(db)?;
    Ok(())
}

/// Remove only the organization read-access ACE for `actor_authz_id`, leaving
/// every unrelated ACL entry intact.
pub(crate) async fn remove_org_read_access_ace(
    transaction: &mut Transaction<'_, Postgres>,
    org_id: &str,
    actor_authz_id: &str,
) -> Result<(), StoreError> {
    let Some(group_authz_id) = org_read_access_group_authz_id(transaction, org_id).await? else {
        return Ok(());
    };
    sqlx::query(
        "DELETE FROM authz_acl_group
         WHERE target_authz_id = $1 AND permission = 'read' AND group_authz_id = $2",
    )
    .bind(actor_authz_id)
    .bind(&group_authz_id)
    .execute(&mut **transaction)
    .await
    .map_err(db)?;
    Ok(())
}

async fn org_read_access_group_authz_id(
    transaction: &mut Transaction<'_, Postgres>,
    org_id: &str,
) -> Result<Option<String>, StoreError> {
    let org_name: Option<String> = sqlx::query_scalar("SELECT name FROM orgs WHERE id = $1")
        .bind(org_id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(db)?;
    let Some(org_name) = org_name else {
        return Ok(None);
    };
    let group_name = format!("{org_name}_read_access_group");
    sqlx::query_scalar("SELECT authz_id FROM global_groups WHERE name = $1")
        .bind(group_name)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(db)
}

# Legacy ACL Backfill Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** An idempotent startup pass that gives records written before ACL inheritance existed the ACL their container carries, so legacy clients can rotate their keys and legacy nodes stay manageable.

**Architecture:** One `AuthzRepository` method selects authz targets that hold no ACE at all, re-creates a missing `authz_entities` row for them, copies the container's actor and group ACEs, and grants users plus non-validator clients every permission on themselves. The SQLite and PostgreSQL backends implement it; `main.rs` calls it after `ensure_superuser`.

**Tech Stack:** Rust, rusqlite (SQLite store), sqlx (PostgreSQL store), axum server bootstrap.

**Spec:** `docs/superpowers/specs/2026-11-23-legacy-acl-backfill.md`

## Global Constraints

- Only targets with **zero** ACE rows are touched; existing grants are never revoked or replaced.
- Validators get no self-grant.
- No creator is invented for legacy records; the pass only copies container ACEs plus the self-grant.
- The pass must be safe to run on every start and from several replicas at once.
- No fixed sleeps in tests; SQLite tests use `SqliteStore::open_in_memory()`.
- Rust changes end with `cargo fmt --all` and `cargo clippy --workspace --all-targets`.

## Review Focus

- A target that already has one ACE (for example only the creator grant) must keep exactly that ACL and gain nothing: `backfill_keeps_partial_acls_and_is_idempotent`.
- A cleared validator client must not gain self-service: `backfill_leaves_validator_clients_without_self_service`.
- Two processes inserting the same ACE concurrently must not conflict: both inserts use `INSERT OR IGNORE` / `ON CONFLICT DO NOTHING`, exercised by running the pass twice.
- An organization whose `clients` container is missing (imported data) must not abort startup: `backfill_skips_targets_without_a_container`.
- A target whose `authz_entities` row was lost must still be repaired instead of tripping the ACL triggers: `backfill_recreates_a_missing_authz_entity`.

---

### Task 1: Client and object ACL backfill on SQLite

**Files:**
- Modify: `crates/microwave-store/src/backend.rs:377` (add the method to `AuthzRepository`)
- Modify: `crates/microwave-store/src/authz.rs` (implementation; private `LegacyAclTarget` struct and `LEGACY_ACL_TARGETS` constant)
- Test: `crates/microwave-store/tests/acl_test.rs`

**Interfaces:**
- Consumes: the ACE-copy statements from `create_acl_object` (`crates/microwave-store/src/objects.rs:805-824`) and `crate::objects::grant_actor_all(&Transaction, &str, &str)` (`crates/microwave-store/src/objects.rs:826`).
- Produces: `async fn backfill_inherited_acls(&self) -> Result<u64, StoreError>` on `AuthzRepository`, returning the number of repaired targets. Tasks 2 and 3 implement and call the same name and signature.

- [x] **Step 1: Write the failing tests**

In `crates/microwave-store/tests/acl_test.rs` add helpers. The new tests use the synchronous `SqliteStore` methods, so they stay `#[test]` like the rest of the file:

```rust
use microwave_store::{NewNode, Permission, SqliteStore};

fn container(store: &SqliteStore, org_id: &str, name: &str) -> String {
    store.create_container_for_org(org_id, name).unwrap().authz_id
}

/// Clear an ACL the way a record written before container inheritance has it.
///
/// `set_acl` only adds ACEs, so the replacing variant is what empties it.
fn wipe_acl(store: &SqliteStore, target: &str) {
    for permission in Permission::ALL {
        store
            .set_acl_for_permission(target, permission, &[], &[])
            .unwrap();
    }
}
```

Then append:

```rust
#[test]
fn backfill_grants_container_aces_and_self_service_to_legacy_clients() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let client_container = container(&store, &org.id, "clients");
    let admins = store.create_group_for_org(&org.id, "admins").unwrap();
    let alice = user(&store, "alice");
    store
        .set_acl(&client_container, Permission::Update, None, Some(&admins.authz_id))
        .unwrap();
    let client = store
        .create_client_with_acl(&org.id, "web1", false, false, Some(&alice))
        .unwrap();
    wipe_acl(&store, &client.authz_id);

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    let acl = store.get_acl(&client.authz_id).unwrap();
    let update = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Update)
        .unwrap();
    assert_eq!(update.1, vec!["web1".to_string()]);
    assert_eq!(update.2, vec!["admins".to_string()]);
    assert!(store
        .check_permission(&client.authz_id, &client.authz_id, Permission::Delete)
        .unwrap());
}

#[test]
fn backfill_leaves_validator_clients_without_self_service() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let client_container = container(&store, &org.id, "clients");
    let admins = store.create_group_for_org(&org.id, "admins").unwrap();
    store
        .set_acl(&client_container, Permission::Update, None, Some(&admins.authz_id))
        .unwrap();
    let validator = store
        .create_client_with_acl(&org.id, "validator", true, false, None)
        .unwrap();
    wipe_acl(&store, &validator.authz_id);

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    assert!(!store
        .check_permission(&validator.authz_id, &validator.authz_id, Permission::Update)
        .unwrap());
    // Groups are not actors, so read the group ACE through the ACL directly.
    let acl = store.get_acl(&validator.authz_id).unwrap();
    let update = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Update)
        .unwrap();
    assert!(update.1.is_empty());
    assert_eq!(update.2, vec!["admins".to_string()]);
}

#[test]
fn backfill_makes_legacy_nodes_writable_by_the_container_grants() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let node_container = container(&store, &org.id, "nodes");
    let alice = user(&store, "alice");
    let bob = user(&store, "bob");
    store
        .set_acl(&node_container, Permission::Update, Some(&bob), None)
        .unwrap();
    let node = store
        .create_node(
            &org.id,
            NewNode {
                name: "web1",
                body: "{}",
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &alice,
            },
        )
        .unwrap();
    wipe_acl(&store, &node.authz_id);

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    assert!(store
        .check_permission(&bob, &node.authz_id, Permission::Update)
        .unwrap());
    // The creator is not recorded on legacy rows, so the pass does not
    // re-grant it.
    assert!(!store
        .check_permission(&alice, &node.authz_id, Permission::Update)
        .unwrap());
}

#[test]
fn backfill_keeps_partial_acls_and_is_idempotent() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let node_container = container(&store, &org.id, "nodes");
    let alice = user(&store, "alice");
    let bob = user(&store, "bob");
    store
        .set_acl(&node_container, Permission::Update, Some(&bob), None)
        .unwrap();
    let node = store
        .create_node(
            &org.id,
            NewNode {
                name: "web1",
                body: "{}",
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &alice,
            },
        )
        .unwrap();
    wipe_acl(&store, &node.authz_id);
    store
        .set_acl(&node.authz_id, Permission::Read, Some(&alice), None)
        .unwrap();
    let before = format!("{:?}", store.get_acl(&node.authz_id).unwrap());

    assert_eq!(store.backfill_inherited_acls().unwrap(), 0);
    assert_eq!(store.backfill_inherited_acls().unwrap(), 0);

    assert_eq!(format!("{:?}", store.get_acl(&node.authz_id).unwrap()), before);
    assert!(!store
        .check_permission(&bob, &node.authz_id, Permission::Update)
        .unwrap());
}

#[test]
fn backfill_skips_targets_without_a_container() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let _ = container(&store, &org.id, "clients");
    let client = store
        .create_client_with_acl(&org.id, "web1", false, false, None)
        .unwrap();
    wipe_acl(&store, &client.authz_id);
    // An imported organization can lack the container; the pass must skip the
    // client instead of failing startup.
    store.delete_container(&org.id, "clients").unwrap();

    assert_eq!(store.backfill_inherited_acls().unwrap(), 0);
    assert!(store
        .get_acl(&client.authz_id)
        .unwrap()
        .iter()
        .all(|(_, actors, groups)| actors.is_empty() && groups.is_empty()));
}

#[test]
fn backfill_recreates_a_missing_authz_entity() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let client_container = container(&store, &org.id, "clients");
    let admins = store.create_group_for_org(&org.id, "admins").unwrap();
    store
        .set_acl(&client_container, Permission::Read, None, Some(&admins.authz_id))
        .unwrap();
    let client = store
        .create_client_with_acl(&org.id, "web1", false, false, None)
        .unwrap();
    wipe_acl(&store, &client.authz_id);
    // Deleting the entity cascades its ACL rows away; the client row itself has
    // no foreign key and survives, so the pass has to re-create the entity.
    store
        .lock_connection_for_test()
        .execute(
            "DELETE FROM authz_entities WHERE authz_id = ?1",
            [&client.authz_id],
        )
        .unwrap();

    assert!(store.backfill_inherited_acls().unwrap() >= 1);
    let acl = store.get_acl(&client.authz_id).unwrap();
    let read = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Read)
        .unwrap();
    assert_eq!(read.2, vec!["admins".to_string()]);
}
```

- [x] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p microwave-store --test acl_test backfill`
Expected: FAIL with `no method named backfill_inherited_acls found`.

- [x] **Step 3: Add the contract method**

In `crates/microwave-store/src/backend.rs`, inside `AuthzRepository` next to `delete_orphan_authz_entities` (line ~377):

```rust
/// Repair records written before object ACLs were inherited at creation.
///
/// Only targets with no ACE at all are touched: each gets its container's
/// actor and group ACEs and, for users and non-validator clients, every
/// permission on itself. Returns the number of repaired targets.
async fn backfill_inherited_acls(&self) -> Result<u64, StoreError>;
```

- [x] **Step 4: Implement it in `crates/microwave-store/src/authz.rs`**

Add a file-level constant. `container` is the container name; `self_grant` is 1 for users and non-validator clients:

```rust
/// Targets that predate container ACL inheritance, with the container each
/// inherits from and whether creation would have granted them self-service.
const LEGACY_ACL_TARGETS: &str = "
SELECT authz_id, org_id, 'actor' AS entity_type, 'clients' AS container,
       CASE WHEN validator THEN 0 ELSE 1 END AS self_grant FROM clients
UNION ALL SELECT authz_id, org_id, 'object', 'containers', 0 FROM containers
UNION ALL SELECT authz_id, org_id, 'object', 'groups', 0 FROM groups
UNION ALL SELECT authz_id, org_id, 'object', 'nodes', 0 FROM nodes
UNION ALL SELECT authz_id, org_id, 'object', 'roles', 0 FROM roles
UNION ALL SELECT authz_id, org_id, 'object', 'environments', 0 FROM environments
UNION ALL SELECT authz_id, org_id, 'object', 'data', 0 FROM data_bags
UNION ALL SELECT authz_id, org_id, 'object', 'cookbooks', 0 FROM cookbooks
UNION ALL SELECT authz_id, org_id, 'object', 'cookbook_artifacts', 0 FROM cookbook_artifacts
UNION ALL SELECT authz_id, org_id, 'object', 'policies', 0 FROM policies
UNION ALL SELECT authz_id, org_id, 'object', 'policy_groups', 0 FROM policy_groups
UNION ALL SELECT authz_id, NULL, 'actor', 'users', 1 FROM users
";
```

Implementation, added to `impl SqliteStore` beside `delete_orphan_authz_entities`:

```rust
pub fn backfill_inherited_acls(&self) -> Result<u64, StoreError>
```

- Collect candidates first, because the query statement borrows the connection the transaction then writes through. A private `struct LegacyAclTarget { authz_id: String, org_id: Option<String>, entity_type: String, container: String, self_grant: bool }`.
- Query: `SELECT c.authz_id, c.org_id, c.entity_type, c.container, c.self_grant FROM ({LEGACY_ACL_TARGETS}) AS c WHERE NOT EXISTS (SELECT 1 FROM authz_acl_actor a WHERE a.target_authz_id = c.authz_id) AND NOT EXISTS (SELECT 1 FROM authz_acl_group g WHERE g.target_authz_id = c.authz_id)`.
- For each candidate, in one transaction:
  1. Resolve the container authz id: `SELECT authz_id FROM containers WHERE org_id = ?1 AND name = ?2` when `org_id` is `Some`, else `SELECT authz_id FROM global_containers WHERE name = ?1`. Skip the candidate when either is missing.
  2. `INSERT OR IGNORE INTO authz_entities (authz_id, entity_type, org_id, created_at) VALUES (?1, ?2, ?3, ?4)` with `crate::identity::now()`.
  3. `INSERT OR IGNORE INTO authz_acl_actor ... SELECT ... FROM authz_acl_actor WHERE target_authz_id = ?2` and the same for `authz_acl_group`, exactly as in `create_acl_object`.
  4. When `self_grant`, `crate::objects::grant_actor_all(&transaction, &candidate.authz_id, &candidate.authz_id)?`.
  5. Count it.
- Commit and return the count.

- [x] **Step 5: Run the tests to verify they pass**

Run: `cargo test -p microwave-store --test acl_test`
Expected: PASS, including all six `backfill_*` tests and the existing suite.

- [x] **Step 6: Format, lint and commit**

```bash
cargo fmt --all && cargo clippy -p microwave-store --all-targets
git add crates/microwave-store/src/backend.rs crates/microwave-store/src/authz.rs crates/microwave-store/tests/acl_test.rs
git commit -m "feat(store): backfill inherited ACLs for legacy records"
```

---

### Task 2: The same backfill on PostgreSQL

**Files:**
- Modify: `crates/microwave-store-postgres/src/authz.rs` (`impl AuthzRepository for PostgresStore`, next to `delete_orphan_authz_entities`)
- Test: `crates/microwave-store-postgres/tests/postgres_integration.rs`

**Interfaces:**
- Consumes: `backfill_inherited_acls(&self) -> Result<u64, StoreError>` from Task 1 (same name, same behaviour); `microwave_store_postgres::objects::grant_actor_all(&mut Transaction<'_, Postgres>, &str, &str)` at `crates/microwave-store-postgres/src/objects.rs:866`.
- Produces: nothing new for later tasks; Task 3's startup call works against either backend.

- [x] **Step 1: Write the failing test**

Append to `crates/microwave-store-postgres/tests/postgres_integration.rs`, following the file's existing skip pattern and its `suffix()` helper (organizations are not reset between tests):

```rust
#[tokio::test]
async fn backfill_repairs_legacy_client_acl_once() {
    let Some(store) = test_store().await else {
        return;
    };
    let name = format!("backfill{}", suffix());
    let org = store.create_org(&name, "Backfill").await.unwrap();
    let client_container = store
        .create_container_for_org(&org.id, "clients")
        .await
        .unwrap();
    let admins = store.create_group_for_org(&org.id, "admins").await.unwrap();
    store
        .set_acl(
            &client_container.authz_id,
            Permission::Update,
            None,
            Some(&admins.authz_id),
        )
        .await
        .unwrap();
    let client = store
        .create_client_with_acl(&org.id, "web1", false, false, None)
        .await
        .unwrap();
    for permission in Permission::ALL {
        store
            .set_acl_for_permission(&client.authz_id, permission, &[], &[])
            .await
            .unwrap();
    }

    assert!(store.backfill_inherited_acls().await.unwrap() >= 1);
    // Other tests share the database, so only this client proves idempotency.
    let repaired = format!("{:?}", store.get_acl(&client.authz_id).await.unwrap());
    store.backfill_inherited_acls().await.unwrap();
    assert_eq!(
        format!("{:?}", store.get_acl(&client.authz_id).await.unwrap()),
        repaired
    );

    assert!(store
        .check_permission(&client.authz_id, &client.authz_id, Permission::Delete)
        .await
        .unwrap());
    let acl = store.get_acl(&client.authz_id).await.unwrap();
    let update = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Update)
        .unwrap();
    assert_eq!(update.2, vec!["admins".to_string()]);
}
```

- [x] **Step 2: Run the test to verify it fails**

Run: `scripts/run-postgres-tests.sh backfill`
Expected: FAIL with `no method named backfill_inherited_acls found`. Without Docker the test skips; start the script's database before continuing.

- [x] **Step 3: Implement `backfill_inherited_acls`**

Mirror Task 1 with sqlx: the same `LEGACY_ACL_TARGETS` union (the `CASE WHEN validator THEN 0 ELSE 1 END` expression works on a `BOOLEAN` column too) and the same `WHERE NOT EXISTS` guard, `fetch_all` into a `Vec` of a private struct, then one transaction with `INSERT INTO authz_entities ... ON CONFLICT DO NOTHING`, both ACE copies with `ON CONFLICT DO NOTHING`, and `objects::grant_actor_all` for `self_grant`. Skip candidates whose container is missing (`fetch_optional`).

- [x] **Step 4: Run the test to verify it passes**

Run: `scripts/run-postgres-tests.sh backfill`
Expected: PASS.

- [x] **Step 5: Format, lint and commit**

```bash
cargo fmt --all && cargo clippy -p microwave-store-postgres --all-targets
git add crates/microwave-store-postgres/src/authz.rs crates/microwave-store-postgres/tests/postgres_integration.rs
git commit -m "feat(store-postgres): backfill inherited ACLs for legacy records"
```

---

### Task 3: Run the pass at startup, document it

**Files:**
- Modify: `bin/microwave-server/src/bootstrap.rs` (new function after `ensure_platform_acl`, line ~130)
- Modify: `bin/microwave-server/src/main.rs:155` (call it right after `ensure_superuser`)
- Modify: `docs/deployment.md:2702` (`## 14. Upgrades and rollback`)
- Test: `bin/microwave-server/src/bootstrap.rs` (`mod tests`)

**Interfaces:**
- Consumes: `MetadataStore::backfill_inherited_acls` from Tasks 1 and 2.
- Produces: `pub async fn upgrade_legacy_acls(store: &dyn MetadataStore) -> Result<u64, StoreError>`.

- [x] **Step 1: Write the failing test**

Add to `mod tests` in `bin/microwave-server/src/bootstrap.rs`:

```rust
#[tokio::test]
async fn upgrade_legacy_acls_repairs_cleared_client_acls() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let client_container = store
        .create_container_for_org(&org.id, "clients")
        .unwrap();
    let admins = store.create_group_for_org(&org.id, "admins").unwrap();
    store
        .set_acl(
            &client_container.authz_id,
            Permission::Update,
            None,
            Some(&admins.authz_id),
        )
        .unwrap();
    let client = store
        .create_client_with_acl(&org.id, "web1", false, false, None)
        .unwrap();
    for permission in Permission::ALL {
        store
            .set_acl_for_permission(&client.authz_id, permission, &[], &[])
            .unwrap();
    }

    // `upgrade_legacy_acls` takes the store through the async trait.
    assert!(upgrade_legacy_acls(&store).await.unwrap() >= 1);
    assert_eq!(upgrade_legacy_acls(&store).await.unwrap(), 0);
    assert!(store
        .check_permission(&client.authz_id, &client.authz_id, Permission::Update)
        .unwrap());
    let acl = store.get_acl(&client.authz_id).unwrap();
    let update = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Update)
        .unwrap();
    assert_eq!(update.2, vec!["admins".to_string()]);
}
```

`Permission` is already imported at module level for `ensure_platform_acl`; extend the imports if the test scope needs it.

- [x] **Step 2: Run the test to verify it fails**

Run: `cargo test -p microwave-server upgrade_legacy_acls`
Expected: FAIL with `cannot find function upgrade_legacy_acls`.

- [x] **Step 3: Implement and wire it**

In `bootstrap.rs`, after `ensure_platform_acl`:

```rust
/// Repair records that predate container ACL inheritance.
///
/// Runs on every start and is a no-op once every record has an ACL. A client
/// created by an older build has none, so only the superuser could manage its
/// keys and it could not rotate its own.
pub async fn upgrade_legacy_acls(store: &dyn MetadataStore) -> Result<u64, StoreError> {
    let repaired = store.backfill_inherited_acls().await?;
    if repaired > 0 {
        tracing::info!(repaired, "repaired ACLs inherited from containers");
    }
    Ok(repaired)
}
```

In `main.rs`, directly after `bootstrap::ensure_superuser(store.as_ref(), &config).await?;`:

```rust
bootstrap::upgrade_legacy_acls(store.as_ref()).await?;
```

- [x] **Step 4: Run the test to verify it passes**

Run: `cargo test -p microwave-server upgrade_legacy_acls`
Expected: PASS.

- [x] **Step 5: Document the upgrade**

Under `## 14. Upgrades and rollback` in `docs/deployment.md`, add one sentence: the first start of a new version repairs the ACL of records written by an older version automatically, so nothing has to be run by hand before clients resume key rotation.

- [x] **Step 6: Full verification and commit**

Run: `cargo test --workspace && cargo fmt --all && cargo clippy --workspace --all-targets`
Expected: no failures, no warnings.

```bash
git add bin/microwave-server/src/bootstrap.rs bin/microwave-server/src/main.rs docs/deployment.md
git commit -m "feat(server): repair legacy ACLs on startup"
```

## Post-review adjustments

The review of `049d7d7..86dd38b` found the items below; all landed before merge.

- The pass now also repairs organizations (from the global `organizations`
  container) and global groups (self-grant through group ACEs, no container).
  Both are ACL targets that creation seeds, so leaving them out left legacy
  rows superuser-only.
- The union carries `container_global` and `self_grant` markers instead of
  inferring the container table from `org_id`; organizations are the case where
  both are set.
- A re-created entity uses the type creation uses (`group`, `container`,
  `actor`), not `object`, so group membership keeps working.
- The repaired count only advances when an ACE or a lost entity is written, so
  a record whose container is empty does not count on every start.
- SQLite takes the write lock with `TransactionBehavior::Immediate`, matching
  `add_group_child`, so a concurrent replica cannot turn the pass into
  `SQLITE_BUSY`.
- A failing record is logged and named in the returned error; the count reached
  before the rollback is logged with it.
- `upgrade_legacy_acls` revokes `server-admins` from the configured superuser
  after the pass, because the `users` container re-grants it on a legacy
  superuser that `ensure_superuser` had just cleared.
- Tests added: organization and global-group repair, lost-entity type, repeated
  ACE, and the superuser/`server-admins` case.
- The sweep is batched (100 records, one transaction each) and ordered by authz
  id, PostgreSQL takes a transaction-scoped advisory lock per batch and retries
  a deadlock three times. One database-wide transaction deadlocked against a
  concurrently serving replica.
- The PostgreSQL tests are prefixed `postgres_` so libtest does not schedule the
  sweep inside the schema-setup window, and the shared test connects that only
  need a pool no longer re-apply the schema.
- The self-grant is counted per row instead of assumed, so a candidate another
  replica repaired between the candidate read and its batch does not advance the
  repaired count a second time.
- Every record is re-checked for an ACE inside its batch, and a batch a live
  replica interrupted (deadlock, serialization failure, lock timeout, foreign
  key race) is retried up to three times. The retry sits per batch, so the count
  stays truthful, and the error names the container as well.
- Two-pass tests on both backends cover the concurrency path.
- `PostgresStore::migrate` retries a transients failure too: a replica that
  starts later re-applies the schema while the running one writes, and the
  schema re-run was the remaining source of rotating suite failures.

## Deferred

Not part of this change, recorded so they are not lost:

- SQLite `INSERT OR IGNORE` also swallows a foreign-key violation. A record
  whose target entity disappears while a replica is serving would be repaired
  without its ACE and counted. PostgreSQL raises instead.
- The candidate query scans every object table once per start. Fine for a
  startup repair; a marker column or partial index would make it cheap if the
  cost ever shows.

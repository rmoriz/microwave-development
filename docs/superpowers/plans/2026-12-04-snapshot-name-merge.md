# Snapshot Name Merge Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A knife backup can merge into a target that already received a `from-api` crawl, and a snapshot import can merge into a knife-restored target, without losing the target's ids, grants, secrets or target-only objects.

**Architecture:** One pure function, `merge_snapshot_into(existing, incoming)`, indexes the target by natural key and rewrites the incoming `StoreSnapshot` to reuse target ids and authz ids. It runs before `store.import_snapshot` in both plain snapshot imports and both knife apply paths. Users stay outside the generic merge so `--merge-users` keeps its safety gate.

**Tech Stack:** Rust, `microwave-store::StoreSnapshot`, existing SQLite/PostgreSQL export methods.

**Spec:** `docs/superpowers/specs/2026-12-04-knife-backup-full-restore-design.md`

## Global Constraints

- No store schema or snapshot-format change.
- `existing` is read-only; the function rewrites only `incoming`.
- Target-only rows are never deleted; target secrets are never read.
- Users are not merged: a plain import still fails on a username collision; the knife path uses `--merge-users`.
- Deterministic results: merging the same pair twice is a no-op.
- No fixed sleeps in tests.
- `cargo fmt --all`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` before the plan is done.

## Review Focus

- A target row whose id and authz differ from the incoming row must keep its id/authz, and every incoming ACL/group reference must point at the kept authz.
- Versioned children (cookbook versions, policy revisions, artifact versions) must reuse the target child id, not collide on the natural unique key.
- Link rows (`cookbook_version_checksums`, artifact checksum links, policy-group associations) must not duplicate after a second merge.
- An incoming org with a different id but the same name must rewrite every `org_id` in the snapshot.
- A plain import with a user name collision must still fail; the merge must not bypass it.

---

### Task 1: Merge organizations, clients and named objects

**Files:**
- Create: `crates/microwave-migrate/src/merge.rs`
- Modify: `crates/microwave-migrate/src/lib.rs` (`mod merge;` and test-only export)
- Test: `crates/microwave-migrate/tests/merge_test.rs` (new)

**Interfaces:**
- Produces: `pub fn merge_snapshot_into(existing: &StoreSnapshot, incoming: &mut StoreSnapshot) -> MergeSummary` (public because the integration test crate consumes it; documented as migration-internal).
- Produces: `pub struct MergeSummary { pub renamed_orgs: usize, pub reused_rows: usize, pub reused_children: usize }`.
- Consumes: `StoreSnapshot` row types only.

- [ ] **Step 1: Write the failing named-object test**

Create `crates/microwave-migrate/tests/merge_test.rs`:

```rust
use microwave_migrate::merge_snapshot_into;
use microwave_store::{
    AuthzAclActorRow, AuthzEntityRow, ContainerRow, CookbookVersionChecksumRow,
    CookbookVersionRow, NodeRow, OrgRow, PolicyGroupRevisionAssociationRow, PolicyGroupRow,
    PolicyRevisionRow, PolicyRow, StoreSnapshot, UserRow,
};

fn org(name: &str, id: &str, authz: &str) -> OrgRow {
    OrgRow {
        id: id.into(),
        authz_id: authz.into(),
        name: name.into(),
        full_name: name.into(),
        ..OrgRow::default()
    }
}

fn node(org_id: &str, id: &str, authz: &str, name: &str) -> NodeRow {
    NodeRow {
        id: id.into(),
        authz_id: authz.into(),
        org_id: org_id.into(),
        name: name.into(),
        ..NodeRow::default()
    }
}

fn acl(target: &str, actor: &str) -> AuthzAclActorRow {
    AuthzAclActorRow {
        target_authz_id: target.into(),
        permission: "read".into(),
        actor_authz_id: actor.into(),
    }
}

#[test]
fn reuses_target_ids_and_authz_for_matching_named_rows() {
    let mut existing = StoreSnapshot::default();
    existing.orgs.push(org("acme", "org-old", "org-authz-old"));
    existing.containers.push(ContainerRow {
        id: "container-old".into(),
        org_id: "org-old".into(),
        authz_id: "container-authz-old".into(),
        name: "nodes".into(),
        ..ContainerRow::default()
    });
    existing.nodes.push(node("org-old", "node-old", "node-authz-old", "web1"));
    existing.authz_entities.push(AuthzEntityRow {
        authz_id: "node-authz-old".into(),
        entity_type: "object".into(),
        org_id: Some("org-old".into()),
        ..AuthzEntityRow::default()
    });

    let mut incoming = StoreSnapshot::default();
    incoming.orgs.push(org("acme", "org-new", "org-authz-new"));
    incoming.containers.push(ContainerRow {
        id: "container-new".into(),
        org_id: "org-new".into(),
        authz_id: "container-authz-new".into(),
        name: "nodes".into(),
        ..ContainerRow::default()
    });
    incoming.nodes.push(node("org-new", "node-new", "node-authz-new", "web1"));
    incoming.authz_entities.push(AuthzEntityRow {
        authz_id: "node-authz-new".into(),
        entity_type: "object".into(),
        org_id: Some("org-new".into()),
        ..AuthzEntityRow::default()
    });
    incoming.authz_acl_actor.push(acl("node-authz-new", "org-authz-new"));

    let summary = merge_snapshot_into(&existing, &mut incoming);

    assert_eq!(incoming.orgs[0].id, "org-old");
    assert_eq!(incoming.orgs[0].authz_id, "org-authz-old");
    assert_eq!(incoming.containers[0].id, "container-old");
    assert_eq!(incoming.containers[0].authz_id, "container-authz-old");
    assert_eq!(incoming.containers[0].org_id, "org-old");
    assert_eq!(incoming.nodes[0].id, "node-old");
    assert_eq!(incoming.nodes[0].authz_id, "node-authz-old");
    assert_eq!(incoming.nodes[0].org_id, "org-old");
    assert_eq!(incoming.authz_acl_actor[0].target_authz_id, "node-authz-old");
    assert_eq!(incoming.authz_acl_actor[0].actor_authz_id, "org-authz-old");
    assert!(incoming
        .authz_entities
        .iter()
        .all(|entity| entity.authz_id != "node-authz-new"));
    assert!(summary.reused_rows >= 3);
}

#[test]
fn keeps_incoming_rows_without_a_natural_key_match() {
    let existing = StoreSnapshot::default();
    let mut incoming = StoreSnapshot::default();
    incoming.orgs.push(org("beta", "beta-id", "beta-authz"));
    incoming.nodes.push(node("beta-id", "node-id", "node-authz", "db1"));

    merge_snapshot_into(&existing, &mut incoming);

    assert_eq!(incoming.orgs[0].id, "beta-id");
    assert_eq!(incoming.nodes[0].id, "node-id");
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p microwave-migrate --test merge_test`
Expected: FAIL — the module and function do not exist.

- [ ] **Step 3: Implement the core merge**

Create `crates/microwave-migrate/src/merge.rs`. Add `mod merge;` and
`pub use merge::{merge_snapshot_into, MergeSummary};` in `lib.rs`.

Implementation outline:

```rust
use microwave_store::StoreSnapshot;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeSummary {
    pub renamed_orgs: usize,
    pub reused_rows: usize,
    pub reused_children: usize,
}

struct Index {
    orgs: HashMap<String, (String, String)>,
    org_ids: HashMap<String, String>, // incoming org id -> existing org id
    clients: HashMap<(String, String), (String, String)>,
    containers: HashMap<(String, String), (String, String)>,
    groups: HashMap<(String, String), (String, String)>,
    nodes: HashMap<(String, String), (String, String)>,
    roles: HashMap<(String, String), (String, String)>,
    environments: HashMap<(String, String), (String, String)>,
    data_bags: HashMap<(String, String), (String, String)>,
    cookbooks: HashMap<(String, String), (i64, String)>,
    policies: HashMap<(String, String), (String, String)>,
    policy_groups: HashMap<(String, String), (String, String)>,
    cookbook_artifacts: HashMap<(String, String), (i64, String)>,
    ids: HashMap<String, String>,     // incoming row id -> existing id
    authz: HashMap<String, String>,   // incoming authz -> existing authz
}

impl Index {
    fn build(existing: &StoreSnapshot) -> Self { /* fill maps from existing rows */ }
    fn map_id(&self, value: &mut String) { /* apply ids */ }
    fn map_authz(&self, value: &mut String) { /* apply authz */ }
}
```

Build the named maps from `existing` using `(row.org_id, row.name)`.
For cookbooks and artifacts key by `(org_id, name)` to `(id, authz)`.

Then:

1. For every incoming org, look up by name. If found, record
   `org_ids[incoming.id] = existing.id`, `authz[incoming.authz] = existing.authz`,
   and replace the row's id/authz. Increment `renamed_orgs` when the id changes.
2. Rewrite `org_id` on every collection row that carries it.
3. For each named collection (clients, containers, groups, nodes, roles,
   environments, data_bags, cookbooks, policies, policy_groups,
   cookbook_artifacts), look up `(org_id, name)`; on match, record
   `ids[incoming.id] = existing.id` and
   `authz[incoming.authz] = existing.authz`, then rewrite the row.
   Increment `reused_rows`.
4. Rewrite every `authz_*` reference and drop incoming `authz_entities` whose
   authz id is in the replacement map.
5. Rewrite `actor_keys.actor_id`, `org_user_associations`, and
   `org_user_invites` via the org/user maps.

Use `i64::to_string()` for the id map where the row id is an integer, or keep
separate typed maps for cookbooks/artifacts and rewrite them inline.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p microwave-migrate --test merge_test`
Expected: PASS for both tests.

- [ ] **Step 5: Commit**

```bash
git commit -m "feat(migrate): merge snapshots by natural key" -- \
  crates/microwave-migrate/src/lib.rs \
  crates/microwave-migrate/src/merge.rs \
  crates/microwave-migrate/tests/merge_test.rs
```

---

### Task 2: Reuse versioned children and link rows

**Files:**
- Modify: `crates/microwave-migrate/src/merge.rs`
- Test: `crates/microwave-migrate/tests/merge_test.rs`

**Interfaces:**
- Consumes: the named-row maps from Task 1.
- Produces: child-id and link-row reconciliation for cookbooks, artifacts and
  policies.

- [ ] **Step 1: Add the failing child/link tests**

```rust
#[test]
fn reuses_child_ids_and_rewrites_checksum_links() {
    let mut existing = StoreSnapshot::default();
    existing.orgs.push(org("acme", "org", "org-authz"));
    existing.cookbooks.push(CookbookRow {
        id: 1,
        org_id: "org".into(),
        name: "app".into(),
        authz_id: "cookbook-authz".into(),
    });
    existing.cookbook_versions.push(CookbookVersionRow {
        id: "version-old".into(),
        cookbook_id: 1,
        org_id: "org".into(),
        name: "app".into(),
        major: 1,
        minor: 2,
        patch: 3,
        ..CookbookVersionRow::default()
    });
    existing.cookbook_version_checksums.push(CookbookVersionChecksumRow {
        cookbook_version_id: "version-old".into(),
        org_id: "org".into(),
        checksum: "abc".into(),
    });

    let mut incoming = StoreSnapshot::default();
    incoming.orgs.push(org("acme", "org", "org-authz"));
    incoming.cookbooks.push(CookbookRow {
        id: 2,
        org_id: "org".into(),
        name: "app".into(),
        authz_id: "cookbook-authz".into(),
    });
    incoming.cookbook_versions.push(CookbookVersionRow {
        id: "version-new".into(),
        cookbook_id: 2,
        org_id: "org".into(),
        name: "app".into(),
        major: 1,
        minor: 2,
        patch: 3,
        ..CookbookVersionRow::default()
    });
    incoming.cookbook_version_checksums.push(CookbookVersionChecksumRow {
        cookbook_version_id: "version-new".into(),
        org_id: "org".into(),
        checksum: "abc".into(),
    });

    merge_snapshot_into(&existing, &mut incoming);

    assert_eq!(incoming.cookbooks[0].id, 1);
    assert_eq!(incoming.cookbook_versions[0].cookbook_id, 1);
    assert_eq!(incoming.cookbook_versions[0].id, "version-old");
    assert_eq!(
        incoming.cookbook_version_checksums[0].cookbook_version_id,
        "version-old"
    );
    assert_eq!(incoming.cookbook_version_checksums.len(), 1);
}
```

Add an equivalent policy case with full assertions:

```rust
#[test]
fn reuses_policy_revisions_and_group_association_ids() {
    let mut existing = StoreSnapshot::default();
    existing.orgs.push(org("acme", "org", "org-authz"));
    existing.policies.push(PolicyRow {
        id: "policy-old".into(),
        org_id: "org".into(),
        name: "app".into(),
        authz_id: "policy-authz-old".into(),
        ..PolicyRow::default()
    });
    existing.policy_revisions.push(PolicyRevisionRow {
        id: "revision-old".into(),
        org_id: "org".into(),
        policy_id: "policy-old".into(),
        revision_id: "1.0.0".into(),
        name: "app".into(),
        ..PolicyRevisionRow::default()
    });
    existing.policy_groups.push(PolicyGroupRow {
        id: "group-old".into(),
        org_id: "org".into(),
        name: "prod".into(),
        authz_id: "group-authz-old".into(),
        ..PolicyGroupRow::default()
    });
    existing
        .policy_group_revision_associations
        .push(PolicyGroupRevisionAssociationRow {
            id: "association-old".into(),
            org_id: "org".into(),
            policy_revision_id: "revision-old".into(),
            policy_group_authz_id: "group-authz-old".into(),
            policy_revision_name: "app".into(),
            policy_revision_revision_id: "1.0.0".into(),
            policy_group_name: "prod".into(),
            ..PolicyGroupRevisionAssociationRow::default()
        });

    let mut incoming = StoreSnapshot::default();
    incoming.orgs.push(org("acme", "org", "org-authz"));
    incoming.policies.push(PolicyRow {
        id: "policy-new".into(),
        org_id: "org".into(),
        name: "app".into(),
        authz_id: "policy-authz-new".into(),
        ..PolicyRow::default()
    });
    incoming.policy_revisions.push(PolicyRevisionRow {
        id: "revision-new".into(),
        org_id: "org".into(),
        policy_id: "policy-new".into(),
        revision_id: "1.0.0".into(),
        name: "app".into(),
        ..PolicyRevisionRow::default()
    });
    incoming.policy_groups.push(PolicyGroupRow {
        id: "group-new".into(),
        org_id: "org".into(),
        name: "prod".into(),
        authz_id: "group-authz-new".into(),
        ..PolicyGroupRow::default()
    });
    incoming
        .policy_group_revision_associations
        .push(PolicyGroupRevisionAssociationRow {
            id: "association-new".into(),
            org_id: "org".into(),
            policy_revision_id: "revision-new".into(),
            policy_group_authz_id: "group-authz-new".into(),
            policy_revision_name: "app".into(),
            policy_revision_revision_id: "1.0.0".into(),
            policy_group_name: "prod".into(),
            ..PolicyGroupRevisionAssociationRow::default()
        });

    merge_snapshot_into(&existing, &mut incoming);

    assert_eq!(incoming.policies[0].id, "policy-old");
    assert_eq!(incoming.policy_revisions[0].policy_id, "policy-old");
    assert_eq!(incoming.policy_revisions[0].id, "revision-old");
    assert_eq!(incoming.policy_groups[0].id, "group-old");
    assert_eq!(incoming.policy_groups[0].authz_id, "group-authz-old");
    assert_eq!(
        incoming.policy_group_revision_associations[0].policy_revision_id,
        "revision-old"
    );
    assert_eq!(
        incoming.policy_group_revision_associations[0].policy_group_authz_id,
        "group-authz-old"
    );
    assert_eq!(incoming.policy_group_revision_associations.len(), 1);
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p microwave-migrate --test merge_test reuses_`
Expected: FAIL — child ids and links are not remapped yet.

- [ ] **Step 3: Implement child and link reconciliation**

In `Index::build` add maps keyed by natural keys:

```rust
cookbook_versions: HashMap<(String, String, u32, u32, u32), String>,
artifact_versions: HashMap<(String, String, String), i64>,
policy_revisions: HashMap<(String, String, String), String>,
data_bag_items: HashMap<(String, String, String), String>,
policy_associations: HashMap<(String, String, String), String>,
invites: HashMap<(String, String), String>,
```

For cookbook versions use the parent cookbook name (resolved from
`existing.cookbooks`) plus `(major, minor, patch)`. For artifacts use the
artifact name plus `identifier`; for policy revisions the policy name plus
`revision_id`; for data bag items the row's `data_bag_name` plus `item_name`;
for policy group associations `(org_id, policy_group_name,
policy_revision_name)`; for invites `(org_id, user_id)`.

In the rewrite pass:

- cookbooks: rewrite `id` (i64) to the existing id.
- cookbook versions: rewrite `cookbook_id`, then `id` on a natural-key match.
- cookbook version checksums: rewrite `cookbook_version_id`; drop a pair that
  already exists in `existing` (collect existing `(version id, checksum)`
  pairs into a `HashSet`).
- policies and policy revisions: rewrite `policy_id`/`id`.
- artifacts and artifact versions: rewrite `cookbook_artifact_id`/`id`.
- artifact checksum links: rewrite and dedupe like cookbook checksums.
- data bag items: rewrite `id`.
- policy group associations: rewrite `policy_revision_id`,
  `policy_group_authz_id`, and `id`; drop/remap using the association map.
- org user invites: rewrite `org_id`/`user_id` and `id` by `(org, user)`.

- [ ] **Step 4: Add the no-duplicate-link assertion**

Re-run `merge_snapshot_into` on the already-merged incoming snapshot with the
same existing snapshot and assert:
- the checksum link count is unchanged;
- all ids are unchanged;
- `MergeSummary::reused_children` is 0 on the second run (or the counts are
  stable).

- [ ] **Step 5: Run the tests**

Run: `cargo test -p microwave-migrate --test merge_test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git commit -m "feat(migrate): merge versioned snapshot children" -- \
  crates/microwave-migrate/src/merge.rs \
  crates/microwave-migrate/tests/merge_test.rs
```

---

### Task 3: Hook the merge into both import paths

**Files:**
- Modify: `crates/microwave-migrate/src/lib.rs` (`import_database_with_compression`, `import_postgres_with_compression`)
- Modify: `crates/microwave-migrate/src/knife_backup.rs` (both apply paths)
- Test: `crates/microwave-migrate/tests/merge_test.rs`
- Test: `crates/microwave-migrate/tests/knife_backup_test.rs`

- [ ] **Step 1: Add the failing SQLite import test**

In `merge_test.rs`, add a helper that writes a snapshot envelope and imports it:

```rust
fn write_snapshot(path: &Path, data: StoreSnapshot) {
    let snapshot = microwave_migrate::Snapshot {
        format: microwave_migrate::SNAPSHOT_FORMAT.into(),
        version: microwave_migrate::SNAPSHOT_VERSION,
        generated_at: "2026-01-01T00:00:00Z".into(),
        source: microwave_migrate::SnapshotSource {
            kind: microwave_migrate::SnapshotSourceKind::LocalStore,
            url: None,
            data_dir: None,
            layout: None,
        },
        secrets_included: false,
        data,
    };
    microwave_migrate::write_snapshot(&snapshot, path).unwrap();
}

#[test]
fn import_merges_a_second_snapshot_by_natural_key() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();

    let mut snapshot = StoreSnapshot::default();
    snapshot.orgs.push(org("acme", "org-a", "org-authz-a"));
    snapshot.nodes.push(node("org-a", "node-a", "node-authz-a", "web1"));
    write_snapshot(&first.path().join("first.json"), snapshot);

    let mut snapshot = StoreSnapshot::default();
    snapshot.orgs.push(org("acme", "org-b", "org-authz-b"));
    snapshot.nodes.push(node("org-b", "node-b", "node-authz-b", "web1"));
    write_snapshot(&second.path().join("second.json"), snapshot);

    microwave_migrate::import(target.path(), &first.path().join("first.json")).unwrap();
    microwave_migrate::import(target.path(), &second.path().join("second.json")).unwrap();

    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().unwrap();
    assert_eq!(org.id, "org-a");
    let nodes = store.list_nodes(&org.id).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].id, "node-a");
}
```

(Check the exact `Snapshot`/`SnapshotSourceKind` exports and adjust; they are
public in `lib.rs`.)

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p microwave-migrate --test merge_test import_merges_a_second_snapshot`
Expected: FAIL — the second import conflicts on `(org_id, name)`.

- [ ] **Step 3: Implement the SQLite and PostgreSQL hooks**

In `import_database_with_compression`, after the global reconciles and before
`store.import_snapshot`:

```rust
if counts.orgs > 0 || counts.users > 0 {
    let existing = store.export_snapshot_with_options(false)?;
    merge_snapshot_into(&existing, &mut snapshot.data);
}
```

In `import_postgres_with_compression`, do the same with the store's async
export on the existing runtime.

In `apply_knife_backup_plan_sqlite_with_options`, make the
`reconcile_users` result mutable, then merge after it and before
`write_blobs`/ACL capture:

```rust
let (mut plan, merged_admins) = reconcile_users(...)?;
let existing = store.export_snapshot_with_options(false)?;
merge_snapshot_into(&existing, &mut plan.snapshot);
```

Continue using the owned `plan` for `write_blobs`, ACL capture and
`import_snapshot`. Do the same in the PostgreSQL apply path using the async
export.

- [ ] **Step 4: Add the knife-on-live-target integration test**

In `knife_backup_test.rs` (add `NewNode` to the `microwave_store` import):

```rust
#[test]
fn applies_a_knife_backup_on_top_of_a_live_target() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "on-live");
    let data = tempfile::tempdir().unwrap();
    let bookshelf = data.path().join("bookshelf");

    let store = SqliteStore::open(&database(data.path())).unwrap();
    let target_org = store.create_org("acme-on-live", "Acme Live").unwrap();
    for name in microwave_authz::DEFAULT_CONTAINERS {
        store.create_container_for_org(&target_org.id, name).unwrap();
    }
    for name in microwave_authz::DEFAULT_GROUPS {
        store.create_group_for_org(&target_org.id, name).unwrap();
    }
    let creator = store.create_actor().unwrap();
    let target_node = store
        .create_node(
            &target_org.id,
            NewNode {
                name: "web1",
                body: "{}",
                environment: "_default",
                policy_name: None,
                policy_group: None,
                creator_authz_id: &creator,
            },
        )
        .unwrap();
    drop(store);

    let plan = prepare_knife_backup(&backup).unwrap();
    apply_knife_backup_plan_sqlite(data.path(), &plan, &bookshelf, Compression::None).unwrap();
    apply_knife_backup_plan_sqlite(data.path(), &plan, &bookshelf, Compression::None).unwrap();

    let store = SqliteStore::open(&database(data.path())).unwrap();
    let org = store.find_org("acme-on-live").unwrap().unwrap();
    assert_eq!(org.id, target_org.id);
    assert_eq!(
        store.list_containers(&org.id).unwrap().len(),
        microwave_authz::DEFAULT_CONTAINERS.len()
    );
    let groups = store.list_groups(&org.id).unwrap();
    let mut group_names: Vec<String> = groups.iter().map(|group| group.name.clone()).collect();
    group_names.sort();
    group_names.dedup();
    assert_eq!(group_names.len(), groups.len(), "duplicate group rows");
    assert!(group_names.iter().any(|name| name == "admins"));
    let node = store.find_node(&org.id, "web1").unwrap().unwrap();
    assert_eq!(node.authz_id, target_node.authz_id);
    assert_eq!(node.serialized_object, NODE_BODY);
}
```

Add a PostgreSQL twin gated on `postgres_url()`, skipping when absent.

- [ ] **Step 5: Run the tests**

Run: `cargo test -p microwave-migrate --test merge_test`
Run: `cargo test -p microwave-migrate --test knife_backup_test applies_a_knife_backup_on_top_of_a_live_target`
Expected: PASS.

- [ ] **Step 6: Verify a user collision still fails**

Add to `merge_test.rs`:

```rust
#[test]
fn a_plain_import_still_rejects_a_user_name_collision() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();

    let mut snapshot = StoreSnapshot::default();
    snapshot.users.push(UserRow {
        id: "alice-a".into(),
        authz_id: "alice-authz-a".into(),
        username: "alice".into(),
        ..UserRow::default()
    });
    write_snapshot(&first.path().join("first.json"), snapshot);

    let mut snapshot = StoreSnapshot::default();
    snapshot.users.push(UserRow {
        id: "alice-b".into(),
        authz_id: "alice-authz-b".into(),
        username: "alice".into(),
        ..UserRow::default()
    });
    write_snapshot(&second.path().join("second.json"), snapshot);

    microwave_migrate::import(target.path(), &first.path().join("first.json")).unwrap();
    let result = microwave_migrate::import(target.path(), &second.path().join("second.json"));
    assert!(result.is_err(), "a plain import must not merge users");
    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    assert_eq!(store.find_user("alice").unwrap().unwrap().id, "alice-a");
}
```

Add `UserRow` to the test imports. (The plain import surfaces the store's
unique-username error; the important assertion is that the target user is
unchanged.)

- [ ] **Step 7: Commit**

```bash
git commit -m "feat(migrate): merge imports by natural key" -- \
  crates/microwave-migrate/src/lib.rs \
  crates/microwave-migrate/src/knife_backup.rs \
  crates/microwave-migrate/tests/merge_test.rs \
  crates/microwave-migrate/tests/knife_backup_test.rs
```

---

### Task 4: Documentation and full verification

**Files:**
- Modify: `docs/deployment.md`
- Modify: `crates/microwave-migrate/README.md`

- [ ] **Step 1: Restore the combined-path documentation**

Replace the "They cannot currently be combined in one store" paragraph in
`docs/deployment.md` with:

```markdown
The two paths can share one target: imports reconcile by natural key
(organization, object name, version/revision/identifier) and reuse the
target's ids and authz ids, so existing grants stay attached. Users still need
`--merge-users` on the knife step. Target-only objects and secrets are never
deleted, and re-running an import is idempotent.
```

- [ ] **Step 2: README**

In the knife-import section, add:

```markdown
Imports merge by natural key. A snapshot imported into a non-empty store reuses
the target's ids and authz ids for matching organizations, clients, containers,
groups, nodes, roles, environments, data bags, cookbooks, policies, policy
groups, cookbook artifacts, and their versions/checksums/associations. Incoming
content updates the matched row; target-only rows, grants and secret values are
left alone. Users remain opt-in through `--merge-users`.
```

- [ ] **Step 3: Run the focused suites**

Run: `cargo test -p microwave-migrate`
Run: `cargo test -p microwave-migrate-bin`
Run: `cargo fmt --all`
Run: `cargo clippy --workspace --all-targets`
Run: `cargo test --workspace`

- [ ] **Step 4: Commit**

```bash
git commit -m "docs(migrate): document natural-key import merging" -- \
  docs/deployment.md crates/microwave-migrate/README.md
```

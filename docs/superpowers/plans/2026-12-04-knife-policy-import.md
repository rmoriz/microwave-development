# Knife Policy Import Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `import-knife-backup` restores `policies` and `policy_groups` from a knife-ec-backup repository, including their ACLs, so a policyfile node's policy metadata survives the migration.

**Architecture:** Two new readers in the existing `knife_backup::Builder` mirror the cookbook/named-object readers. Rows use the same deterministic-id helpers, the revision registry is kept on the builder, and the existing ACL machinery gains three ACL kinds and their `object_authz` targets.

**Tech Stack:** Rust, `serde_json`, existing `microwave-store` snapshot rows, `knife_backup_test` fixtures.

**Spec:** `docs/superpowers/specs/2026-12-04-knife-backup-full-restore-design.md`

## Global Constraints

- No store schema or snapshot-format change.
- Deterministic ids via `stable_id`; re-import is idempotent.
- Missing `policies/` or `policy_groups/` directories are normal and silent.
- Malformed files warn and skip, never abort.
- No user secrets or file contents in warnings.
- `cargo fmt --all`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` before the plan is done.

## Review Focus

- A policy file whose body name/revision disagrees with its file name must use the body and warn, not create a duplicate or a wrong revision.
- A policy group that references a revision absent from the backup must warn and keep the group, not drop the group or panic.
- A missing `policies/` directory must not produce a warning on every classic backup.
- Policy ACLs must resolve to the policy/policy-group authz id, not the revision id.
- `--replace-acls` must keep the new policy targets in `plan.acl_targets`.

---

### Task 1: Read policy revisions

**Files:**
- Modify: `crates/microwave-migrate/src/knife_backup.rs` (`KnifeBackupSummary`, `Builder`, `read_org`, new `read_policies`)
- Test: `crates/microwave-migrate/tests/knife_backup_test.rs`

**Interfaces:**
- Produces: `fn read_policies(&mut self, org_name: &str, dir: &Path) -> Result<(), MigrateError>` on `Builder`; `policies`, `policy_revisions` fields on `KnifeBackupSummary`.
- Consumes: `stable_id`, `ensure_authz`, `string_field`, `json_files_within`, `read_json`, `file_stem`.

- [ ] **Step 1: Add the failing fixture and test**

In `crates/microwave-migrate/tests/knife_backup_test.rs`, add:

```rust
fn add_policy_files(backup: &Path, org: &str, alice: &str, pivotal: &str) {
    let org_dir = backup.join("organizations").join(org);
    write_json(
        &org_dir.join("policies/app-1.0.0.json"),
        &json!({
            "name": "app",
            "revision_id": "1.0.0",
            "run_list": ["recipe[app::default]"],
            "cookbook_locks": {}
        }),
    );
    write_json(
        &org_dir.join("policies/app-1.1.0.json"),
        &json!({
            "name": "app",
            "revision_id": "1.1.0",
            "run_list": ["recipe[app::default]"],
            "cookbook_locks": {}
        }),
    );
    write_json(
        &org_dir.join("acls/policies/app.json"),
        &acl_document(&[alice, pivotal], &["admins", "ops"]),
    );
}

#[test]
fn imports_policies_and_policy_revisions_from_a_knife_backup() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "policy");
    add_policy_files(&backup, "acme-policy", "alice-policy", "pivotal-policy");

    let plan = prepare_knife_backup(&backup).unwrap();

    assert_eq!(plan.summary.policies, 1);
    assert_eq!(plan.summary.policy_revisions, 2);
    assert_eq!(plan.snapshot.policies.len(), 1);
    assert_eq!(plan.snapshot.policy_revisions.len(), 2);
    let policy = &plan.snapshot.policies[0];
    assert_eq!(policy.name, "app");
    assert!(plan
        .snapshot
        .policy_revisions
        .iter()
        .any(|revision| revision.policy_id == policy.id
            && revision.revision_id == "1.0.0"
            && revision.serialized_object.as_deref().unwrap().contains("app::default")));
    assert!(plan.acl_targets.contains(&policy.authz_id));
}

#[test]
fn policy_body_wins_over_the_file_name() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "policy-mismatch");
    let org_dir = backup.join("organizations/acme-policy-mismatch");
    write_json(
        &org_dir.join("policies/app-9.9.9.json"),
        &json!({
            "name": "app",
            "revision_id": "1.0.0",
            "run_list": [],
            "cookbook_locks": {}
        }),
    );

    let plan = prepare_knife_backup(&backup).unwrap();
    assert_eq!(plan.snapshot.policy_revisions.len(), 1);
    assert_eq!(plan.snapshot.policy_revisions[0].revision_id, "1.0.0");
    assert!(plan
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("disagrees with its body")));
}

#[test]
fn malformed_policy_file_warns_and_skips() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "policy-broken");
    let org_dir = backup.join("organizations/acme-policy-broken");
    write_text(&org_dir.join("policies/broken.json"), "{not json");

    let plan = prepare_knife_backup(&backup).unwrap();
    assert!(plan.snapshot.policies.is_empty());
    assert!(plan
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("skipping policy")));
}

#[test]
fn missing_policy_directories_are_silent() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "no-policies");

    let plan = prepare_knife_backup(&backup).unwrap();
    assert!(plan.snapshot.policies.is_empty());
    assert!(!plan
        .summary
        .warnings
        .iter()
        .any(|warning| warning.to_lowercase().contains("polic")));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p microwave-migrate --test knife_backup_test imports_policies_and_policy_revisions_from_a_knife_backup`
Expected: FAIL — `KnifeBackupSummary` has no `policies` field and no rows are read.

- [ ] **Step 3: Implement the reader**

In `crates/microwave-migrate/src/knife_backup.rs`:

Add to `KnifeBackupSummary`:

```rust
pub policies: usize,
pub policy_revisions: usize,
```

Append them to `display_line` (after the cookbook counts):
`", {} policies ({} revisions)"`.

Add to `Builder`:

```rust
seen_policies: HashSet<(String, String)>,
seen_policy_revisions: HashSet<(String, String, String)>,
```

Initialize both in `Builder::new`; add `self.read_policies(&name, dir)?;` in
`read_org` after `self.read_cookbooks(&name, dir)?;`.

Implement:

```rust
fn read_policies(&mut self, org_name: &str, dir: &Path) -> Result<(), MigrateError> {
    let Some(org_id) = self.org_ids.get(org_name).cloned() else {
        return Ok(());
    };
    let policies_dir = dir.join("policies");
    if !policies_dir.is_dir() {
        return Ok(());
    }
    for path in json_files_within(dir, &policies_dir)? {
        let value = match read_json(&path) {
            Ok(value) => value,
            Err(error) => {
                self.warn(format!("skipping policy {}: {error}", path.display()));
                continue;
            }
        };
        let file = file_stem(&path).unwrap_or_default();
        let (file_name, file_revision) = match file.rsplit_once('-') {
            Some((name, revision)) => (Some(name.to_string()), Some(revision.to_string())),
            None => (None, None),
        };
        let Some(name) = string_field(&value, "name").or(file_name) else {
            self.warn(format!("skipping policy {} without a name", path.display()));
            continue;
        };
        let Some(revision_id) =
            string_field(&value, "revision_id").or(file_revision)
        else {
            self.warn(format!(
                "skipping policy revision {} without a revision id",
                path.display()
            ));
            continue;
        };
        if file_name.as_deref().is_some_and(|value| value != name)
            || file_revision.as_deref().is_some_and(|value| value != revision_id)
        {
            self.warn(format!(
                "policy file {} disagrees with its body; using body name/revision",
                path.display()
            ));
        }
        let policy_key = (org_name.to_string(), name.clone());
        let policy_id =
            stable_id(&format!("policy:id:{org_name}:{name}"));
        if self.seen_policies.insert(policy_key) {
            let authz_id =
                stable_id(&format!("policy:authz:{org_name}:{name}"));
            self.ensure_authz(&authz_id, "object", Some(&org_id));
            self.object_authz.insert(
                (org_name.to_string(), "policy".into(), name.clone()),
                authz_id.clone(),
            );
            self.data.policies.push(PolicyRow {
                id: policy_id.clone(),
                org_id: org_id.clone(),
                name: name.clone(),
                authz_id,
                last_updated_by: String::new(),
                created_at: self.generated_at.clone(),
                updated_at: self.generated_at.clone(),
            });
            self.summary.policies += 1;
        }
        if !self.seen_policy_revisions.insert((
            org_name.to_string(),
            name.clone(),
            revision_id.clone(),
        )) {
            self.warn(format!(
                "duplicate policy revision {name} {revision_id}; keeping the first"
            ));
            continue;
        }
        self.data.policy_revisions.push(PolicyRevisionRow {
            id: stable_id(&format!(
                "policy_revision:id:{org_name}:{name}:{revision_id}"
            )),
            org_id: org_id.clone(),
            policy_id: policy_id.clone(),
            revision_id,
            name,
            serialized_object: Some(
                serde_json::to_string(&value).map_err(MigrateError::InvalidJson)?,
            ),
            last_updated_by: String::new(),
            created_at: self.generated_at.clone(),
            updated_at: self.generated_at.clone(),
        });
        self.summary.policy_revisions += 1;
    }
    Ok(())
}
```

Add `PolicyRow` and `PolicyRevisionRow` to the `microwave_store` import
(already imported in this module? verify and add if missing).

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p microwave-migrate --test knife_backup_test imports_policies_and_policy_revisions_from_a_knife_backup`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git commit -m "feat(migrate): import knife policies and revisions" -- \
  crates/microwave-migrate/src/knife_backup.rs \
  crates/microwave-migrate/tests/knife_backup_test.rs
```

---

### Task 2: Read policy groups and revision associations

**Files:**
- Modify: `crates/microwave-migrate/src/knife_backup.rs` (`Builder`, new `read_policy_groups`)
- Test: `crates/microwave-migrate/tests/knife_backup_test.rs`

**Interfaces:**
- Produces: `fn read_policy_groups(&mut self, org_name: &str, dir: &Path) -> Result<(), MigrateError>`; `policy_groups` summary field.
- Consumes: the policy revision rows written by Task 1.

- [ ] **Step 1: Extend the fixture and add the failing test**

In `add_policy_files`, add:

```rust
write_json(
    &org_dir.join("policy_groups/production.json"),
    &json!({
        "name": "production",
        "policies": {"app": {"revision_id": "1.1.0"}}
    }),
);
write_json(
    &org_dir.join("acls/policy_groups/production.json"),
    &acl_document(&[alice, pivotal], &["admins"]),
);
```

Add:

```rust
#[test]
fn imports_policy_groups_and_revision_associations() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "group");
    add_policy_files(&backup, "acme-group", "alice-group", "pivotal-group");

    let plan = prepare_knife_backup(&backup).unwrap();
    assert_eq!(plan.summary.policy_groups, 1);
    assert_eq!(plan.snapshot.policy_groups.len(), 1);
    assert_eq!(plan.snapshot.policy_group_revision_associations.len(), 1);

    let group = &plan.snapshot.policy_groups[0];
    assert_eq!(group.name, "production");
    let association = &plan.snapshot.policy_group_revision_associations[0];
    assert_eq!(association.policy_group_name, "production");
    assert_eq!(association.policy_revision_name, "app");
    assert_eq!(association.policy_revision_revision_id, "1.1.0");
    let revision = plan
        .snapshot
        .policy_revisions
        .iter()
        .find(|revision| revision.revision_id == "1.1.0")
        .unwrap();
    assert_eq!(association.policy_revision_id, revision.id);
    assert!(plan.acl_targets.contains(&group.authz_id));

    let data = tempfile::tempdir().unwrap();
    let bookshelf = data.path().join("bookshelf");
    apply_knife_backup_plan_sqlite(data.path(), &plan, &bookshelf, Compression::None).unwrap();
    let store = SqliteStore::open(&database(data.path())).unwrap();
    let org = store.find_org("acme-group").unwrap().unwrap();
    assert!(store.find_policy(&org.id, "app").unwrap().is_some());
    assert!(store
        .find_policy_revision(&org.id, "app", "1.1.0")
        .unwrap()
        .is_some());
    assert!(store
        .find_policy_group_association(&org.id, "production", "app")
        .unwrap()
        .is_some());
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p microwave-migrate --test knife_backup_test imports_policy_groups_and_revision_associations`
Expected: FAIL — `policy_groups` is empty.

- [ ] **Step 3: Implement the group reader**

Add `pub policy_groups: usize` to `KnifeBackupSummary` and the display line.
Add to `Builder`:

```rust
seen_policy_groups: HashSet<(String, String)>,
```

Initialize it; call `self.read_policy_groups(&name, dir)?;` after
`self.read_policies(&name, dir)?;`.

Implement:

```rust
fn read_policy_groups(&mut self, org_name: &str, dir: &Path) -> Result<(), MigrateError> {
    let Some(org_id) = self.org_ids.get(org_name).cloned() else {
        return Ok(());
    };
    let groups_dir = dir.join("policy_groups");
    if !groups_dir.is_dir() {
        return Ok(());
    }
    for path in json_files_within(dir, &groups_dir)? {
        let value = match read_json(&path) {
            Ok(value) => value,
            Err(error) => {
                self.warn(format!("skipping policy group {}: {error}", path.display()));
                continue;
            }
        };
        let Some(name) = string_field(&value, "name").or_else(|| file_stem(&path)) else {
            self.warn(format!(
                "skipping policy group {} without a name",
                path.display()
            ));
            continue;
        };
        if !self
            .seen_policy_groups
            .insert((org_name.to_string(), name.clone()))
        {
            self.warn(format!("duplicate policy group {name:?}; keeping the first"));
            continue;
        }
        let authz_id =
            stable_id(&format!("policy_group:authz:{org_name}:{name}"));
        self.ensure_authz(&authz_id, "object", Some(&org_id));
        self.object_authz.insert(
            (org_name.to_string(), "policy_group".into(), name.clone()),
            authz_id.clone(),
        );
        self.data.policy_groups.push(PolicyGroupRow {
            id: stable_id(&format!("policy_group:id:{org_name}:{name}")),
            org_id: org_id.clone(),
            name: name.clone(),
            authz_id: authz_id.clone(),
            serialized_object: Some(
                serde_json::to_string(&value).map_err(MigrateError::InvalidJson)?,
            ),
            last_updated_by: String::new(),
            created_at: self.generated_at.clone(),
            updated_at: self.generated_at.clone(),
        });
        self.summary.policy_groups += 1;

        if let Some(policies) = value.get("policies").and_then(Value::as_object) {
            for (policy_name, policy) in policies {
                let Some(revision_id) = string_field(policy, "revision_id") else {
                    self.warn(format!(
                        "policy group {name:?} has no revision for policy {policy_name:?}; skipping"
                    ));
                    continue;
                };
                let Some(revision) = self.data.policy_revisions.iter().find(|revision| {
                    revision.org_id == org_id
                        && revision.name == *policy_name
                        && revision.revision_id == revision_id
                }) else {
                    self.warn(format!(
                        "policy group {name:?} references unknown revision {policy_name} {revision_id}; skipping"
                    ));
                    continue;
                };
                self.data
                    .policy_group_revision_associations
                    .push(PolicyGroupRevisionAssociationRow {
                        id: stable_id(&format!(
                            "policy_group_association:{org_name}:{name}:{policy_name}"
                        )),
                        org_id: org_id.clone(),
                        policy_revision_id: revision.id.clone(),
                        policy_group_authz_id: authz_id.clone(),
                        policy_revision_name: policy_name.clone(),
                        policy_revision_revision_id: revision_id,
                        policy_group_name: name.clone(),
                        last_updated_by: String::new(),
                        created_at: self.generated_at.clone(),
                        updated_at: self.generated_at.clone(),
                    });
            }
        }
    }
    Ok(())
}
```

Add the required `microwave_store` row imports.

- [ ] **Step 4: Add the edge-case test**

```rust
#[test]
fn policy_groups_warn_and_skip_unknown_revisions() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "missing-rev");
    let org_dir = backup.join("organizations/acme-missing-rev");
    write_json(
        &org_dir.join("policy_groups/production.json"),
        &json!({
            "name": "production",
            "policies": {"app": {"revision_id": "9.9.9"}}
        }),
    );

    let plan = prepare_knife_backup(&backup).unwrap();
    assert_eq!(plan.snapshot.policy_groups.len(), 1);
    assert!(plan.snapshot.policy_group_revision_associations.is_empty());
    assert!(plan
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("unknown revision")));
}
#[test]
fn malformed_policy_group_file_warns_and_skips() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "group-broken");
    let org_dir = backup.join("organizations/acme-group-broken");
    write_text(&org_dir.join("policy_groups/broken.json"), "{not json");

    let plan = prepare_knife_backup(&backup).unwrap();
    assert!(plan.snapshot.policy_groups.is_empty());
    assert!(plan
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("skipping policy group")));
}
```

- [ ] **Step 5: Run both tests**

Run: `cargo test -p microwave-migrate --test knife_backup_test policy`
Expected: PASS for both new tests.

- [ ] **Step 6: Commit**

```bash
git commit -m "feat(migrate): import knife policy groups" -- \
  crates/microwave-migrate/src/knife_backup.rs \
  crates/microwave-migrate/tests/knife_backup_test.rs
```

---

### Task 3: Apply policy ACLs

**Files:**
- Modify: `crates/microwave-migrate/src/knife_backup.rs` (`normalize_acl_kind`, `resolve_acl_target`)
- Test: `crates/microwave-migrate/tests/knife_backup_test.rs`

**Interfaces:**
- Consumes: `object_authz` entries written by Tasks 1 and 2.
- Produces: ACL target resolution for `policies`, `policy_groups` (and reserves `cookbook_artifacts` for the artifact plan).

- [ ] **Step 1: Add the failing ACL test**

```rust
#[test]
fn policy_acl_files_target_the_policy_and_group() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "policy-acl");
    add_policy_files(&backup, "acme-policy-acl", "alice-policy-acl", "pivotal-policy-acl");

    let plan = prepare_knife_backup(&backup).unwrap();
    let policy = &plan.snapshot.policies[0];
    let group = &plan.snapshot.policy_groups[0];
    assert!(plan.acl_targets.contains(&policy.authz_id));
    assert!(plan.acl_targets.contains(&group.authz_id));

    let data = tempfile::tempdir().unwrap();
    apply_knife_backup_plan_sqlite(
        data.path(),
        &plan,
        &data.path().join("bookshelf"),
        Compression::None,
    )
    .unwrap();
    let store = SqliteStore::open(&database(data.path())).unwrap();
    let org = store.find_org("acme-policy-acl").unwrap().unwrap();
    let alice = store.find_user("alice-policy-acl").unwrap().unwrap();
    let policy_authz = store
        .find_acl_target(&org.id, "policies", "app")
        .unwrap()
        .unwrap();
    assert!(store
        .check_permission(&alice.authz_id, &policy_authz, Permission::Read)
        .unwrap());
    let group_authz = store
        .find_acl_target(&org.id, "policy_groups", "production")
        .unwrap()
        .unwrap();
    assert!(store
        .check_permission(&alice.authz_id, &group_authz, Permission::Read)
        .unwrap());
}
```

- [ ] **Step 2: Run it to verify it fails**

Run: `cargo test -p microwave-migrate --test knife_backup_test policy_acl_files_target_the_policy_and_group`
Expected: FAIL — the ACL is skipped because `normalize_acl_kind` returns `None`.

- [ ] **Step 3: Add the kinds and targets**

In `normalize_acl_kind` add:

```rust
"policies" | "policy" => "policies",
"policy_groups" | "policy_group" => "policy_groups",
"cookbook_artifacts" | "cookbook_artifact" => "cookbook_artifacts",
```

In `resolve_acl_target`, add before the generic object arm:

```rust
"policies" => self
    .object_authz
    .get(&(acl.org_name.clone()?, "policy".into(), acl.name.clone()))
    .cloned()
    .map(|authz| (authz, false)),
"policy_groups" => self
    .object_authz
    .get(&(acl.org_name.clone()?, "policy_group".into(), acl.name.clone()))
    .cloned()
    .map(|authz| (authz, false)),
"cookbook_artifacts" => self
    .object_authz
    .get(&(
        acl.org_name.clone()?,
        "cookbook_artifact".into(),
        acl.name.clone(),
    ))
    .cloned()
    .map(|authz| (authz, false)),
```

- [ ] **Step 4: Add a `--replace-acls` assertion**

Extend the test to apply a second time with
`replace_acls: true` and assert both targets still resolve:

```rust
let options = KnifeBackupApplyOptions {
    replace_acls: true,
    ..KnifeBackupApplyOptions::default()
};
apply_knife_backup_plan_sqlite_with_options(
    data.path(),
    &plan,
    &data.path().join("bookshelf"),
    Compression::None,
    &options,
)
.unwrap();
let store = SqliteStore::open(&database(data.path())).unwrap();
assert!(store
    .find_acl_target(&org.id, "policies", "app")
    .unwrap()
    .is_some());
assert!(store
    .find_acl_target(&org.id, "policy_groups", "production")
    .unwrap()
    .is_some());
```

- [ ] **Step 5: Run the test**

Run: `cargo test -p microwave-migrate --test knife_backup_test policy_acl`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git commit -m "feat(migrate): resolve knife policy ACL targets" -- \
  crates/microwave-migrate/src/knife_backup.rs \
  crates/microwave-migrate/tests/knife_backup_test.rs
```

---

### Task 4: Document the policy coverage

**Files:**
- Modify: `crates/microwave-migrate/README.md`
- Modify: `docs/deployment.md`

- [ ] **Step 1: README**

Add `policies/<name>-<revision>.json` and `policy_groups/<group>.json` to the
supported layout. Add a paragraph after the cookbook bullet list:

```markdown
Policy revisions and policy groups are read from `policies/` and
`policy_groups/`. Policy revision files are `NAME-REVISION.json`; the body's
`name` and `revision_id` win over the file name, and a disagreement warns.
Policy groups keep their `policies` map and resolve each revision against the
policies read for the same organization; an unknown revision warns and skips
that association. ACLs under `acls/policies` and `acls/policy_groups` are
applied to the policy and group authz ids.
```

Remove "policies/policy groups" from the "remaining gaps" list.

- [ ] **Step 2: Deployment guide**

In the knife-restore section, add one sentence: a knife backup now restores
policies, policy groups and their ACLs; cookbook artifacts are a separate
follow-up.

- [ ] **Step 3: Run the focused suites**

Run: `cargo test -p microwave-migrate --test knife_backup_test`
Run: `cargo clippy -p microwave-migrate --all-targets`

- [ ] **Step 4: Commit**

```bash
git commit -m "docs(migrate): document knife policy import" -- \
  crates/microwave-migrate/README.md docs/deployment.md
```

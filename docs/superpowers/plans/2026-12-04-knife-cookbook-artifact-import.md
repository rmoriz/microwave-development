# Knife Cookbook Artifact Import Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `import-knife-backup` restores Policyfile cookbook artifacts — manifests, checksums, blobs and ACLs — so a restored policyfile node can fetch its cookbooks.

**Architecture:** A new `read_cookbook_artifacts` reader walks `cookbook_artifacts/<name>-<identifier>/` as a ChefFS cookbook tree, reuses the cookbook file walker and blob staging, and builds the policy-mode manifest that ChefFS would have uploaded. Rows go into the existing artifact snapshot collections.

**Tech Stack:** Rust, `serde_json`, `microwave-store` artifact rows, existing `collect_cookbook_files`/blob helpers.

**Spec:** `docs/superpowers/specs/2026-12-04-knife-backup-full-restore-design.md`

## Global Constraints

- No store schema or snapshot-format change.
- Deterministic artifact and version ids; re-import is idempotent.
- Artifact files are MD5-hashed and copied into the plan blobs like cookbook files.
- Invalid identifiers warn and skip; they never abort the import.
- No new runtime dependency.
- `cargo fmt --all`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` before the plan is done.

## Review Focus

- The manifest must be policy-mode (`name` + `identifier` + `version` + `all_files` + segments), not the cookbook-version shape (`cookbook_name`, no identifier).
- Artifact files that share a checksum with a cookbook must not duplicate the `checksums` row, but must still link to the artifact version.
- A directory name with no dash, an empty identifier, or an identifier with invalid characters must warn and skip.
- Two organizations with the same artifact name/identifier must not collide.
- A re-import must not duplicate checksum links or blobs.

---

### Task 1: Read artifact directories and build policy-mode manifests

**Files:**
- Modify: `crates/microwave-migrate/src/knife_backup.rs` (`KnifeBackupSummary`, `Builder`, `read_org`, new `read_cookbook_artifacts`, `valid_artifact_identifier`)
- Test: `crates/microwave-migrate/tests/knife_backup_test.rs`

**Interfaces:**
- Produces: `fn read_cookbook_artifacts(&mut self, org_name: &str, dir: &Path) -> Result<(), MigrateError>`; `cookbook_artifacts` and `cookbook_artifact_versions` summary fields.
- Consumes: `collect_cookbook_files`, `cookbook_segment`, `cookbook_specificity`, `SEGMENTS`, `md5_hex`, `sorted_entries_within`, `reject_symlink`, `dir_name`, `stable_id`, `synthetic_i64`.

- [ ] **Step 1: Add the failing fixture and test**

In `crates/microwave-migrate/tests/knife_backup_test.rs`, add:

```rust
const ARTIFACT_IDENTIFIER: &str = "deadbeefcafebabe";

fn add_artifact_files(backup: &Path, org: &str) -> std::path::PathBuf {
    let artifact = backup
        .join("organizations")
        .join(org)
        .join("cookbook_artifacts")
        .join(format!("app-{ARTIFACT_IDENTIFIER}"));
    write_text(&artifact.join("metadata.rb"), METADATA_RB);
    write_text(&artifact.join("recipes/default.rb"), RECIPE);
    write_text(&artifact.join("files/default/fixture.txt"), COOKBOOK_FILE);
    artifact
}

#[test]
fn imports_policyfile_cookbook_artifacts_with_manifests_and_blobs() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "artifact");
    let artifact_dir = add_artifact_files(&backup, "acme-artifact");

    let plan = prepare_knife_backup(&backup).unwrap();
    assert_eq!(plan.summary.cookbook_artifacts, 1);
    assert_eq!(plan.summary.cookbook_artifact_versions, 1);
    assert_eq!(plan.snapshot.cookbook_artifacts.len(), 1);
    assert_eq!(plan.snapshot.cookbook_artifact_versions.len(), 1);

    let artifact = &plan.snapshot.cookbook_artifacts[0];
    assert_eq!(artifact.name, "app");
    let version = &plan.snapshot.cookbook_artifact_versions[0];
    assert_eq!(version.identifier, ARTIFACT_IDENTIFIER);
    assert_eq!(version.cookbook_artifact_id, artifact.id);

    let manifest: Value =
        serde_json::from_str(version.serialized_object.as_deref().unwrap()).unwrap();
    assert_eq!(manifest["name"], "app");
    assert_eq!(manifest["identifier"], ARTIFACT_IDENTIFIER);
    assert_eq!(manifest["version"], "1.2.3");
    assert!(manifest["cookbook_name"].is_null());
    let recipe = manifest["recipes"].as_array().unwrap().first().unwrap();
    let recipe_checksum = recipe["checksum"].as_str().unwrap();
    assert!(manifest["all_files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| file["checksum"] == recipe_checksum));
    assert!(version
        .metadata
        .as_deref()
        .unwrap()
        .contains("\"name\":\"app\""));

    let data = tempfile::tempdir().unwrap();
    let bookshelf = data.path().join("bookshelf");
    apply_knife_backup_plan_sqlite(data.path(), &plan, &bookshelf, Compression::None).unwrap();
    let store = SqliteStore::open(&database(data.path())).unwrap();
    let org = store.find_org("acme-artifact").unwrap().unwrap();
    let stored = store
        .find_cookbook_artifact_version(&org.id, "app", ARTIFACT_IDENTIFIER)
        .unwrap()
        .unwrap();
    assert_eq!(stored.manifest, *version.serialized_object.as_ref().unwrap());
    assert!(!stored.checksums.is_empty());
    for checksum in &stored.checksums {
        assert!(bookshelf
            .join(format!("organization-{}", org.id))
            .join(format!("checksum-{checksum}"))
            .is_file());
    }
    assert!(artifact_dir.is_dir());
}
```

- [ ] **Step 2: Run it to verify it fails**

Run: `cargo test -p microwave-migrate --test knife_backup_test imports_policyfile_cookbook_artifacts_with_manifests_and_blobs`
Expected: FAIL — no `cookbook_artifacts` summary field and no rows.

- [ ] **Step 3: Implement the reader**

Add `pub cookbook_artifacts: usize` and
`pub cookbook_artifact_versions: usize` to `KnifeBackupSummary`; append them
to `display_line`.

Add to `Builder`:

```rust
seen_cookbook_artifacts: HashSet<(String, String)>,
seen_cookbook_artifact_versions: HashSet<(String, String, String)>,
```

Initialize both and call `self.read_cookbook_artifacts(&name, dir)?;` after
`self.read_cookbooks(&name, dir)?;`.

Implement:

```rust
fn read_cookbook_artifacts(
    &mut self,
    org_name: &str,
    dir: &Path,
) -> Result<(), MigrateError> {
    let Some(org_id) = self.org_ids.get(org_name).cloned() else {
        return Ok(());
    };
    for artifact_dir in sorted_entries_within(dir, &dir.join("cookbook_artifacts"))? {
        reject_symlink(&artifact_dir)?;
        if !artifact_dir.is_dir() {
            continue;
        }
        let dir_name = dir_name(&artifact_dir).unwrap_or_default();
        let Some((prefix, identifier)) = dir_name.rsplit_once('-') else {
            self.warn(format!(
                "skipping cookbook artifact {} without a name-identifier directory",
                artifact_dir.display()
            ));
            continue;
        };
        if !valid_artifact_identifier(identifier) {
            self.warn(format!(
                "skipping cookbook artifact {} with invalid identifier {identifier:?}",
                artifact_dir.display()
            ));
            continue;
        }
        let metadata_source = read_artifact_metadata(&artifact_dir, prefix, self)?;
        let Some(name) = string_field(&metadata_source, "name").filter(|name| !name.is_empty())
            .or_else(|| Some(prefix.to_string()))
        else {
            continue;
        };
        if prefix != name {
            self.warn(format!(
                "cookbook artifact directory {prefix:?} contains metadata name {name:?}; using the metadata name"
            ));
        }
        let version = string_field(&metadata_source, "version").unwrap_or_default();
        let mut metadata = metadata_source.as_object().cloned().unwrap_or_default();
        metadata.insert("name".into(), json!(name));
        metadata.insert("version".into(), json!(version));
        metadata.entry("attributes").or_insert_with(|| json!({}));
        metadata.entry("dependencies").or_insert_with(|| json!({}));
        metadata
            .entry("long_description")
            .or_insert_with(|| json!(""));

        let artifact_key = (org_name.to_string(), name.clone());
        let artifact_id = *self
            .cookbook_artifact_ids
            .entry(artifact_key.clone())
            .or_insert_with(|| {
                synthetic_i64(&format!("cookbook_artifact:id:{org_name}:{name}"))
            });
        let artifact_authz = self
            .object_authz
            .entry((org_name.to_string(), "cookbook_artifact".into(), name.clone()))
            .or_insert_with(|| {
                stable_id(&format!("cookbook_artifact:authz:{org_name}:{name}"))
            })
            .clone();
        self.ensure_authz(&artifact_authz, "object", Some(&org_id));
        if self.seen_cookbook_artifacts.insert(artifact_key) {
            self.data.cookbook_artifacts.push(CookbookArtifactRow {
                id: artifact_id,
                org_id: org_id.clone(),
                name: name.clone(),
                authz_id: artifact_authz,
            });
            self.summary.cookbook_artifacts += 1;
        }
        if !self.seen_cookbook_artifact_versions.insert((
            org_name.to_string(),
            name.clone(),
            identifier.to_string(),
        )) {
            self.warn(format!(
                "duplicate cookbook artifact {name} {identifier}; keeping the first"
            ));
            continue;
        }

        let files = collect_cookbook_files(&artifact_dir)?;
        let mut segments: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        let mut all_files = Vec::new();
        let mut checksums = Vec::new();
        for (relative, bytes) in &files {
            let checksum = md5_hex(bytes);
            checksums.push(checksum.clone());
            if self
                .seen_checksums
                .insert((org_id.clone(), checksum.clone()))
            {
                self.data.checksums.push(ChecksumRow {
                    org_id: org_id.clone(),
                    checksum: checksum.clone(),
                    created_at: self.generated_at.clone(),
                });
                self.summary.checksums += 1;
            }
            self.blobs
                .entry((org_id.clone(), checksum.clone()))
                .or_insert_with(|| bytes.clone());
            let segment = cookbook_segment(relative);
            let filename = relative.rsplit('/').next().unwrap_or(relative);
            let spec = json!({
                "name": filename,
                "path": relative,
                "checksum": checksum,
                "specificity": cookbook_specificity(relative),
            });
            segments.entry(segment).or_default().push(spec.clone());
            all_files.push(spec);
        }
        checksums.sort();
        checksums.dedup();

        let mut manifest = Map::new();
        manifest.insert("name".into(), json!(name));
        manifest.insert("identifier".into(), json!(identifier));
        manifest.insert("version".into(), json!(version));
        manifest.insert("metadata".into(), Value::Object(metadata.clone()));
        manifest.insert("all_files".into(), Value::Array(all_files));
        for segment in SEGMENTS {
            manifest.insert(
                segment.into(),
                Value::Array(segments.remove(segment).unwrap_or_default()),
            );
        }
        let manifest_text =
            serde_json::to_string(&Value::Object(manifest)).map_err(MigrateError::InvalidJson)?;
        let metadata_text =
            serde_json::to_string(&Value::Object(metadata)).map_err(MigrateError::InvalidJson)?;

        let version_id = synthetic_i64(&format!(
            "cookbook_artifact_version:id:{org_name}:{name}:{identifier}"
        ));
        self.data
            .cookbook_artifact_versions
            .push(CookbookArtifactVersionRow {
                id: version_id,
                cookbook_artifact_id: artifact_id,
                org_id: org_id.clone(),
                identifier: identifier.to_string(),
                metadata: Some(metadata_text),
                serialized_object: Some(manifest_text),
                created_at: self.generated_at.clone(),
                created_by: String::new(),
            });
        for checksum in checksums {
            self.data
                .cookbook_artifact_version_checksums
                .push(CookbookArtifactVersionChecksumRow {
                    cookbook_artifact_version_id: version_id,
                    org_id: org_id.clone(),
                    checksum,
                });
        }
        self.summary.cookbook_artifact_versions += 1;
    }
    Ok(())
}

fn valid_artifact_identifier(identifier: &str) -> bool {
    !identifier.is_empty()
        && identifier.len() <= 255
        && identifier.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '_' | '.' | '-' | ':')
        })
}
```

Add `read_artifact_metadata`:

```rust
fn read_artifact_metadata(
    dir: &Path,
    fallback_name: &str,
    builder: &mut Builder,
) -> Result<Value, MigrateError> {
    let json_path = dir.join("metadata.json");
    let rb_path = dir.join("metadata.rb");
    if json_path.is_file() {
        return read_json(&json_path);
    }
    if rb_path.is_file() {
        return parse_metadata_rb(&rb_path);
    }
    builder.warn(format!(
        "cookbook artifact {} has no metadata.rb or metadata.json; using the directory name",
        dir.display()
    ));
    Ok(json!({"name": fallback_name}))
}
```

Add `cookbook_artifact_ids: HashMap<(String, String), i64>` to `Builder` and
initialize it.

Add `CookbookArtifactRow`, `CookbookArtifactVersionRow` and
`CookbookArtifactVersionChecksumRow` to the `microwave_store` imports.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p microwave-migrate --test knife_backup_test imports_policyfile_cookbook_artifacts_with_manifests_and_blobs`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git commit -m "feat(migrate): import knife cookbook artifacts" -- \
  crates/microwave-migrate/src/knife_backup.rs \
  crates/microwave-migrate/tests/knife_backup_test.rs
```

---

### Task 2: Artifact edge cases, ACLs and idempotency

**Files:**
- Modify: `crates/microwave-migrate/src/knife_backup.rs` (ACL target already reserved by the policy plan)
- Test: `crates/microwave-migrate/tests/knife_backup_test.rs`

- [ ] **Step 1: Add the invalid-identifier test**

```rust
#[test]
fn cookbook_artifact_invalid_identifiers_warn_and_are_skipped() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "bad-artifact");
    let org_dir = backup.join("organizations/acme-bad-artifact");
    let artifact = org_dir.join("cookbook_artifacts/app-bad identifier");
    write_text(&artifact.join("metadata.rb"), METADATA_RB);

    let plan = prepare_knife_backup(&backup).unwrap();
    assert!(plan.snapshot.cookbook_artifacts.is_empty());
    assert!(plan
        .summary
        .warnings
        .iter()
        .any(|warning| warning.contains("invalid identifier")));
}
```

- [ ] **Step 2: Add the ACL and idempotency test**

```rust
#[test]
fn cookbook_artifact_acls_target_the_artifact_and_reimport_is_stable() {
    let root = tempfile::tempdir().unwrap();
    let backup = fixture(root.path(), "artifact-acl");
    add_artifact_files(&backup, "acme-artifact-acl");
    let org_dir = backup.join("organizations/acme-artifact-acl");
    write_json(
        &org_dir.join("acls/cookbook_artifacts/app.json"),
        &acl_document(&["alice-artifact-acl", "pivotal-artifact-acl"], &["admins"]),
    );

    let plan = prepare_knife_backup(&backup).unwrap();
    let artifact = &plan.snapshot.cookbook_artifacts[0];
    assert!(plan.acl_targets.contains(&artifact.authz_id));

    let data = tempfile::tempdir().unwrap();
    let bookshelf = data.path().join("bookshelf");
    apply_knife_backup_plan_sqlite(data.path(), &plan, &bookshelf, Compression::None).unwrap();
    let first_checksums = plan.snapshot.cookbook_artifact_version_checksums.len();
    apply_knife_backup_plan_sqlite(data.path(), &plan, &bookshelf, Compression::None).unwrap();

    let store = SqliteStore::open(&database(data.path())).unwrap();
    let org = store.find_org("acme-artifact-acl").unwrap().unwrap();
    let alice = store.find_user("alice-artifact-acl").unwrap().unwrap();
    let authz = store
        .find_acl_target(&org.id, "cookbook_artifacts", "app")
        .unwrap()
        .unwrap();
    assert!(store
        .check_permission(&alice.authz_id, &authz, Permission::Read)
        .unwrap());
    let stored = store
        .find_cookbook_artifact_version(&org.id, "app", ARTIFACT_IDENTIFIER)
        .unwrap()
        .unwrap();
    assert_eq!(stored.checksums.len(), first_checksums);
}
```

- [ ] **Step 3: Run the tests**

Run: `cargo test -p microwave-migrate --test knife_backup_test artifact`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git commit -m "test(migrate): cover knife artifact ACLs and idempotency" -- \
  crates/microwave-migrate/tests/knife_backup_test.rs
```

---

### Task 3: Document artifact coverage

**Files:**
- Modify: `crates/microwave-migrate/README.md`
- Modify: `docs/deployment.md`

- [ ] **Step 1: README**

Add `cookbook_artifacts/<name>-<identifier>/...` to the supported layout. Add:

```markdown
Policyfile cookbook artifacts are read from `cookbook_artifacts/`. Each
`NAME-IDENTIFIER` directory is a ChefFS cookbook tree; metadata and files are
hashed and copied into the bookshelf, and the stored manifest is the
policy-mode form (`name`, `identifier`, `version`, `metadata`, `all_files`,
and the nine segments). Identifiers must match the server rule
`[A-Za-z0-9_.:-]{1,255}`; invalid directories warn and are skipped. ACLs under
`acls/cookbook_artifacts` target the artifact authz id.
```

Remove "cookbook artifacts" from the remaining-gaps sentence.

- [ ] **Step 2: Deployment guide**

In the knife-restore section, add: a knife backup now restores policyfile
cookbook artifacts, their checksums and blobs, so policyfile nodes can fetch
cookbooks after the restore.

- [ ] **Step 3: Run the focused suites**

Run: `cargo test -p microwave-migrate --test knife_backup_test`
Run: `cargo clippy -p microwave-migrate --all-targets`

- [ ] **Step 4: Commit**

```bash
git commit -m "docs(migrate): document knife cookbook artifact import" -- \
  crates/microwave-migrate/README.md docs/deployment.md
```

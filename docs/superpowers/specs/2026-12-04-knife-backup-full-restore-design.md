# Full knife-ec-backup restoration

## Problem

`knife ec backup` already writes everything needed for a policyfile-capable
Chef Infra Server: classic objects, users and keys, cookbooks, **policies**,
**policy groups**, and **cookbook artifacts**. `import-knife-backup` reads only
the classic subset. Three gaps remain:

1. `organizations/<org>/policies/<name>-<revision>.json` is ignored. No
   `policies` or `policy_revisions` rows, no ACL target.
2. `organizations/<org>/policy_groups/<group>.json` is ignored. No
   `policy_groups` rows and no revision associations.
3. `organizations/<org>/cookbook_artifacts/<name>-<identifier>/` is ignored.
   No artifact rows, manifests, checksums or blobs, so a restored policyfile
   node has nothing to fetch.
4. ACLs for `policies`, `policy_groups` and `cookbook_artifacts` are dropped by
   `normalize_acl_kind`.

Separately, a knife backup cannot currently be applied to a target that
already received a `from-api` crawl. Both importers derive different ids for
the same natural objects, and every named table is `UNIQUE (org_id, name)`, so
the second import fails before it can merge. The documented combined migration
is therefore blocked (see `docs/deployment.md`, "Combining both paths").

## Goals

- A knife backup restores policies, policy groups, cookbook artifacts and
  their ACLs into a fresh Microwave store.
- Policyfile clients can fetch their cookbook artifacts (manifest, checksums,
  blobs) after the restore.
- A knife backup can merge into a target populated by a `from-api` crawl, and
  a snapshot import can merge into a target populated by a knife backup, for
  objects other than users (users keep the existing `--merge-users` gate).
- Existing grants, target-only objects and target secrets are never deleted or
  blanked by the merge.
- Repeated imports of the same backup stay idempotent.

## Non-goals

- OAuth applications/grants/tokens, `kvpair`, Data Collector config, search
  indexes and client/user private keys are still not in a knife backup.
- Server secrets continue to use `--secrets-dir` / `--secrets-archive`.
- No snapshot format or store schema change.
- Global `users`/`organizations` containers and global groups keep their
  existing bootstrap/reconcile behaviour.
- A plain `import` still refuses a username collision; merging users remains
  opt-in through knife's `--merge-users`.

## Approaches considered

### Policy and artifact readers

1. **Shell out to `knife`/ChefFS.** Rejected: the importer is deliberately
   offline and never calls a server or Ruby.
2. **Read the files with the existing backup builder.** Chosen: the layout and
   helpers (`json_files_within`, `collect_cookbook_files`, blob staging,
   `ensure_authz`, `object_authz`) already exist.

### Cross-importer merge

1. **Canonical ids shared by both importers.** Rejected: changing the id scope
   makes every previously written snapshot collide by name instead of id, so
   upgrades would need a one-off rewrite anyway.
2. **Upsert by natural key inside the store.** Rejected: keeping the target id
   while inserting the incoming authz id leaves ACLs pointing at an authz
   entity that is no longer attached to the row.
3. **Reconcile the incoming snapshot against an export of the target, by
   natural key, before import.** Chosen: one pure function, testable with two
   `StoreSnapshot`s, no schema change, and the target's ids/authz ids are
   reused so its grants stay valid.

## Sub-projects and order

Each plan produces working, independently tested software:

1. **Policy import** — policies, policy groups, associations, policy ACLs.
2. **Cookbook artifact import** — artifact manifests, checksums, blobs, ACLs.
3. **Snapshot name merge** — natural-key reconciliation used by both import
   paths; makes 1 and 2 mergeable with a `from-api` target.

Order: 1, 2, 3. Plans 1 and 2 are independent; 3 maps the collections they
introduce but can be implemented without them.

## Behavior

### Policies

Read `organizations/<org>/policies/*.json`. The file name is
`<name>-<revision>.json`; the body is a policy revision document.

- `name` comes from the body `name`, else the file-name prefix; `revision_id`
  comes from the body, else the suffix. A mismatch warns and the body wins.
- The policy row is created once per `(org, name)` with
  `stable_id("policy:id:<org>:<name>")` and
  `stable_id("policy:authz:<org>:<name>")`; the authz entity is type `object`.
- Each revision becomes a `policy_revisions` row with
  `stable_id("policy_revision:id:<org>:<name>:<revision_id>")` and the raw
  JSON as `serialized_object`.
- The revision registry is kept so policy groups can resolve revisions.
- A missing `policies/` directory is normal (older backups) and silent.
  Malformed files warn and are skipped, never abort the import.
- ACL: `acls/policies/<name>.json` targets the policy authz id. The ACL read
  goes through `normalize_acl_kind` and `object_authz`.

### Policy groups

Read `organizations/<org>/policy_groups/*.json`.

- `name` comes from the body, else the file stem.
- One `policy_groups` row per name with
  `stable_id("policy_group:id:<org>:<name>")`,
  `stable_id("policy_group:authz:<org>:<name>")`, and the raw JSON as
  `serialized_object`.
- Each `policies` entry `{ "<policy>": { "revision_id": "<rev>" } }` becomes a
  `policy_group_revision_associations` row. The revision must exist in the
  snapshot for this organization; a missing revision warns and skips that
  association. The association id is
  `stable_id("policy_group_association:<org>:<group>:<policy>")`.
- ACL: `acls/policy_groups/<group>.json` targets the policy group authz id.

### Cookbook artifacts

Read `organizations/<org>/cookbook_artifacts/<name>-<identifier>/` as a
ChefFS cookbook directory. Split the directory at the **last** dash, matching
ChefFS (`name-identifier`).

- `name` comes from `metadata.json`/`metadata.rb`, falling back to the
  directory prefix. `identifier` is the directory suffix; it must be non-empty,
  at most 255 characters, and use only `[A-Za-z0-9_.:-]`. Invalid directories
  warn and are skipped.
- The artifact row is created once per `(org, name)` with
  `synthetic_i64("cookbook_artifact:id:<org>:<name>")` and
  `stable_id("cookbook_artifact:authz:<org>:<name>")`; authz entity type
  `object`.
- Files are collected with the existing cookbook file walker (metadata and
  `status.json` excluded), MD5-hashed, deduplicated into `checksums`, and
  staged into `blobs` exactly like cookbook files.
- The serialized manifest is built in policy mode, matching
  `Chef::CookbookManifest`:
  `name` (artifact name), `identifier`, `version` (metadata version),
  `metadata`, `all_files`, and the nine segment arrays. No `cookbook_name`,
  `json_class` or `frozen?`.
- One `cookbook_artifact_versions` row per `(org, name, identifier)` with
  `synthetic_i64("cookbook_artifact_version:id:<org>:<name>:<identifier>")`,
  the manifest as `serialized_object`, and the metadata JSON as `metadata`.
- One `cookbook_artifact_version_checksums` link per unique checksum.
- ACL: `acls/cookbook_artifacts/<name>.json` targets the artifact authz id.

### ACL support

`normalize_acl_kind` accepts the singular and plural spellings for the three
new kinds. `resolve_acl_target` resolves:

| ACL directory | `object_authz` key |
|---|---|
| `policies` | `(org, "policy", name)` |
| `policy_groups` | `(org, "policy_group", name)` |
| `cookbook_artifacts` | `(org, "cookbook_artifact", name)` |

`--replace-acls` needs no extra code: new targets are queued like every other
ACL and appear in `plan.acl_targets`.

### Name-based snapshot merge

A new pure function in `microwave-migrate`:

```rust
pub(crate) fn merge_snapshot_into(existing: &StoreSnapshot, incoming: &mut StoreSnapshot)
```

It rewrites `incoming` in place and never touches `existing` or the store.

1. Build a natural-key index from `existing`:
   - organizations by name;
   - clients, containers, groups, nodes, roles, environments, data bags,
     cookbooks, policies, policy groups, cookbook artifacts by
     `(org_id, name)`;
   - data bag items by `(org_id, bag, item)`;
   - cookbook versions by `(org_id, cookbook name, version)`;
   - policy revisions by `(org_id, policy name, revision_id)`;
   - artifact versions by `(org_id, artifact name, identifier)`;
   - policy group associations by `(org_id, group name, policy name)`.
2. Rewrite organization ids/authz ids by name and propagate the new `org_id`
   to every incoming row.
3. For every matched named row, replace its `id` and `authz_id` with the
   existing values and record the authz replacement. Keep the row so incoming
   content updates the target row.
4. For matched children, replace the child id and parent id; rewrite link rows
   (`cookbook_version_checksums`, `policy_group_revision_associations`) to the
   existing ids, dropping duplicate link rows.
5. Rewrite every authz reference in ACLs and group membership through the
   replacement map, then drop incoming `authz_entities` rows whose authz id was
   replaced.
6. Rows without a match are left unchanged and insert normally.

Users are deliberately excluded: the knife path already reconciles them with
`--merge-users`, and a plain import keeps its unique-username error. Target-only
rows are never deleted. Target secrets are never read into the incoming row
set, so they stay untouched.

Hooks:

- SQLite snapshot import: after the empty-target/goiardi preflight and global
  reconciliation, if the target is non-empty, export it with
  `export_snapshot_with_options(false)` and merge before `import_snapshot`.
- PostgreSQL snapshot import: same with the async export.
- Knife apply (SQLite and PostgreSQL): after `reconcile_users` and the global
  reconciles, export the target, merge, then continue with blob writing and
  ACL capture.

## Constraints

- No new runtime dependency.
- No fixed sleeps in tests.
- Deterministic ids for every new row; re-import is idempotent.
- Warnings never contain user secrets or file contents.
- `cargo fmt --all`, `cargo clippy --workspace --all-targets`, and
  `cargo test --workspace` before each plan is called done.

## Placement

- `crates/microwave-migrate/src/knife_backup.rs` — policy/artifact readers,
  summary fields, ACL kinds and targets.
- `crates/microwave-migrate/src/knife_backup.rs` (builder state) — seen sets,
  revision registry, artifact authz maps.
- `crates/microwave-migrate/src/merge.rs` (new) — natural-key merge.
- `crates/microwave-migrate/src/lib.rs` — hooks in SQLite/PostgreSQL imports;
  module export.
- `crates/microwave-migrate/tests/knife_backup_test.rs` — policy/artifact
  fixtures and apply tests.
- `crates/microwave-migrate/tests/merge_test.rs` (new) — pure merge tests.
- `bin/microwave-migrate/tests/cli_test.rs` — one end-to-end knife restore.
- `crates/microwave-migrate/README.md`, `docs/deployment.md`.

## Tests

- Policies: two revisions of one policy, one group referencing one revision;
  snapshot rows, association, summary counts, and an apply that finds them in
  the store.
- Policy ACL: `acls/policies/app.json` and `acls/policy_groups/prod.json` apply
  to the correct authz ids; `--replace-acls` keeps the new targets.
- Policy edge cases: missing directory is silent; missing revision warns and
  skips; malformed file warns and skips.
- Artifacts: one artifact with two files; artifact/version rows, policy-mode
  manifest (`identifier`, `all_files`, segments), checksums, blobs at
  `organization-<org_id>/checksum-<md5>`, and an apply that serves it.
- Artifact edge cases: invalid identifier warns and skips; duplicate directory
  keeps the first; same identifier in two orgs stays independent.
- Artifact ACL resolves to the artifact authz id.
- Merge: pure tests for each natural-key family (named rows, org id, versioned
  children, links, ACL authz rewrite) with synthetic snapshots.
- Merge integration: import a synthetic-id snapshot, then a stable-id snapshot
  describing the same objects; assert no conflict, target ids retained,
  incoming content applied, target-only rows and secrets intact.
- Merge knife integration: seed a target organization with default
  containers/groups and a node, apply a knife plan for the same org, assert it
  succeeds and reuses the target ids; gate PostgreSQL on the existing URL env.
- Full workspace suite.

## Known limitations

- Users still need `--merge-users`; the generic merge does not bypass it.
- A plain `import` of a `from-api` snapshot into a knife target still fails on
  the user collision unless done through the knife path.
- Older backups without `policies/` or `cookbook_artifacts/` restore the
  classic subset without warnings.
- `cookbook_artifacts` reconstruction uses metadata and files; a backup that
  omits a file or metadata cannot invent it, and the resulting manifest mirrors
  what was present.

//! Merge semantics when `import` meets a populated target.

use microwave_migrate::{
    import, merge_snapshot_into, write_snapshot, Snapshot, SnapshotSource, SnapshotSourceKind,
    SNAPSHOT_FORMAT, SNAPSHOT_VERSION,
};
use microwave_store::{
    AuthzAclActorRow, AuthzEntityRow, ContainerRow, CookbookRow, CookbookVersionChecksumRow,
    CookbookVersionRow, KvPairRow, NodeRow, OrgRow, PolicyGroupRevisionAssociationRow,
    PolicyGroupRow, PolicyRevisionRow, PolicyRow, SqliteStore, StoreSnapshot, UserRow,
};
use std::path::Path;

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
        environment: "_default".into(),
        serialized_object: Some("{}".into()),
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

fn entity(authz: &str, kind: &str, org_id: &str) -> AuthzEntityRow {
    AuthzEntityRow {
        authz_id: authz.into(),
        entity_type: kind.into(),
        org_id: Some(org_id.into()),
        ..AuthzEntityRow::default()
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
    existing
        .nodes
        .push(node("org-old", "node-old", "node-authz-old", "web1"));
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
    incoming
        .nodes
        .push(node("org-new", "node-new", "node-authz-new", "web1"));
    incoming.authz_entities.push(AuthzEntityRow {
        authz_id: "node-authz-new".into(),
        entity_type: "object".into(),
        org_id: Some("org-new".into()),
        ..AuthzEntityRow::default()
    });
    incoming
        .authz_acl_actor
        .push(acl("node-authz-new", "org-authz-new"));

    let summary = merge_snapshot_into(&existing, &mut incoming);

    assert_eq!(incoming.orgs[0].id, "org-old");
    assert_eq!(incoming.orgs[0].authz_id, "org-authz-old");
    assert_eq!(incoming.containers[0].id, "container-old");
    assert_eq!(incoming.containers[0].authz_id, "container-authz-old");
    assert_eq!(incoming.containers[0].org_id, "org-old");
    assert_eq!(incoming.nodes[0].id, "node-old");
    assert_eq!(incoming.nodes[0].authz_id, "node-authz-old");
    assert_eq!(incoming.nodes[0].org_id, "org-old");
    assert_eq!(
        incoming.authz_acl_actor[0].target_authz_id,
        "node-authz-old"
    );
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
    incoming
        .nodes
        .push(node("beta-id", "node-id", "node-authz", "db1"));

    merge_snapshot_into(&existing, &mut incoming);

    assert_eq!(incoming.orgs[0].id, "beta-id");
    assert_eq!(incoming.nodes[0].id, "node-id");
}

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
    existing
        .cookbook_version_checksums
        .push(CookbookVersionChecksumRow {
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
    incoming
        .cookbook_version_checksums
        .push(CookbookVersionChecksumRow {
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

    let stable_version = incoming.cookbook_versions[0].id.clone();
    merge_snapshot_into(&existing, &mut incoming);
    assert_eq!(incoming.cookbook_versions[0].id, stable_version);
    assert_eq!(incoming.cookbook_version_checksums.len(), 1);
}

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
    assert_eq!(
        incoming.policy_group_revision_associations[0].id,
        "association-old"
    );
}

fn write_snapshot_file(path: &Path, data: StoreSnapshot) {
    let snapshot = Snapshot {
        format: SNAPSHOT_FORMAT.into(),
        version: SNAPSHOT_VERSION,
        generated_at: "2026-01-01T00:00:00Z".into(),
        source: SnapshotSource {
            kind: SnapshotSourceKind::LocalStore,
            url: None,
            data_dir: None,
            layout: None,
        },
        secrets_included: false,
        data,
    };
    write_snapshot(&snapshot, path).expect("write_snapshot failed");
}

#[test]
fn import_merges_a_second_snapshot_by_natural_key() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();

    let mut snapshot = StoreSnapshot::default();
    snapshot.orgs.push(org("acme", "org-a", "org-authz-a"));
    snapshot
        .authz_entities
        .push(entity("org-authz-a", "actor", "org-a"));
    snapshot
        .nodes
        .push(node("org-a", "node-a", "node-authz-a", "web1"));
    snapshot
        .authz_entities
        .push(entity("node-authz-a", "object", "org-a"));
    snapshot.kvpair.push(KvPairRow {
        key: "secret:test".into(),
        value: Some("keep-me".into()),
        updated_at: "2026-01-01T00:00:00Z".into(),
    });
    write_snapshot_file(&first.path().join("first.json"), snapshot);

    let mut snapshot = StoreSnapshot::default();
    snapshot.orgs.push(org("acme", "org-b", "org-authz-b"));
    snapshot
        .authz_entities
        .push(entity("org-authz-b", "actor", "org-b"));
    snapshot
        .nodes
        .push(node("org-b", "node-b", "node-authz-b", "web1"));
    snapshot
        .authz_entities
        .push(entity("node-authz-b", "object", "org-b"));
    write_snapshot_file(&second.path().join("second.json"), snapshot);

    import(target.path(), &first.path().join("first.json")).unwrap();
    import(target.path(), &second.path().join("second.json")).unwrap();

    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    let org = store.find_org("acme").unwrap().unwrap();
    assert_eq!(org.id, "org-a");
    let nodes = store.list_nodes(&org.id).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].id, "node-a");
    let exported = store.export_snapshot_with_options(true).unwrap();
    assert!(exported
        .kvpair
        .iter()
        .any(|row| { row.key == "secret:test" && row.value.as_deref() == Some("keep-me") }));
}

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
    write_snapshot_file(&first.path().join("first.json"), snapshot);

    let mut snapshot = StoreSnapshot::default();
    snapshot.users.push(UserRow {
        id: "alice-b".into(),
        authz_id: "alice-authz-b".into(),
        username: "alice".into(),
        ..UserRow::default()
    });
    write_snapshot_file(&second.path().join("second.json"), snapshot);

    import(target.path(), &first.path().join("first.json")).unwrap();
    let result = import(target.path(), &second.path().join("second.json"));
    assert!(result.is_err(), "a plain import must not merge users");
    let store = SqliteStore::open(&target.path().join("microwave.db")).unwrap();
    assert_eq!(store.find_user("alice").unwrap().unwrap().id, "alice-a");
}

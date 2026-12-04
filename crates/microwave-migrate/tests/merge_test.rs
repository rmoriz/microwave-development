use microwave_migrate::merge_snapshot_into;
use microwave_store::{
    AuthzAclActorRow, AuthzEntityRow, ContainerRow, NodeRow, OrgRow, StoreSnapshot,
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

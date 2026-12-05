//! Client provisioning: key material, validator flags and the groups a
//! provisioned client is granted.

use microwave_store::{ActorType, Admin, SqliteStore, Validator};

#[test]
fn provisioned_creation_writes_the_key_and_both_groups() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme").unwrap();
    store
        .create_container_for_org_with_acl(&org.id, "clients", &org.authz_id)
        .unwrap();
    let clients = store.create_group_for_org(&org.id, "clients").unwrap();
    let admins = store.create_group_for_org(&org.id, "admins").unwrap();

    let client = store
        .create_client_provisioned(
            &org.id,
            "web1",
            Validator::No,
            Admin::Yes,
            Some(&org.authz_id),
            Some("PUBLIC-KEY"),
        )
        .unwrap();

    let keys = store
        .find_actor_keys(&client.id, ActorType::Client)
        .unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].key_name, "default");
    assert_eq!(keys[0].public_key, "PUBLIC-KEY");

    let members = store
        .list_group_members(&org.id, &clients.authz_id)
        .unwrap();
    assert!(members.clients.contains(&"web1".to_string()));
    let members = store.list_group_members(&org.id, &admins.authz_id).unwrap();
    assert!(members.clients.contains(&"web1".to_string()));
}

#[test]
fn a_failed_provisioned_creation_leaves_no_client_row() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme").unwrap();
    // No `clients` container: the transaction fails before the row is written.
    assert!(store
        .create_client_provisioned(&org.id, "web1", Validator::No, Admin::No, None, Some("KEY"))
        .is_err());
    assert!(store.find_client(&org.id, "web1").unwrap().is_none());
}

//! ACL storage and permission checks, including inheritance and legacy
//! containers whose ACLs predate it.

use microwave_store::{Admin, NewNode, Permission, SqliteStore, Validator};

fn user(store: &SqliteStore, name: &str) -> String {
    store
        .create_user(
            name,
            &format!("{name}@example.com"),
            "bcrypt",
            "h",
            "s",
            Admin::No,
        )
        .expect("create test user")
        .authz_id
}

fn container(store: &SqliteStore, org_id: &str, name: &str) -> String {
    store
        .create_container_for_org(org_id, name)
        .expect("create test container")
        .authz_id
}

/// Clear an ACL the way a record written before container inheritance has it.
///
/// `set_acl` only adds ACEs, so the replacing variant is what empties it.
fn wipe_acl(store: &SqliteStore, target: &str) {
    for permission in Permission::ALL {
        store
            .set_acl_for_permission(target, permission, &[], &[])
            .expect("wipe the ACL for one permission");
    }
}

#[test]
fn get_acl_lists_names_for_every_permission() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let target = store
        .create_container_for_org(&org.id, "nodes")
        .unwrap()
        .authz_id;
    let alice = user(&store, "alice");
    let bob = user(&store, "bob");
    let admins = store
        .create_group_for_org(&org.id, "admins")
        .unwrap()
        .authz_id;

    store
        .set_acl(&target, Permission::Read, Some(&alice), Some(&admins))
        .unwrap();
    store
        .set_acl(&target, Permission::Create, Some(&bob), None)
        .unwrap();

    let acl = store.get_acl(&target).unwrap();
    assert_eq!(acl.len(), 5);

    let read = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Read)
        .unwrap();
    assert_eq!(read.1, vec!["alice".to_string()]);
    assert_eq!(read.2, vec!["admins".to_string()]);

    let create = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Create)
        .unwrap();
    assert_eq!(create.1, vec!["bob".to_string()]);
    assert_eq!(
        create.2,
        Vec::<std::string::String>::new(),
        "create ACE must not grant groups directly"
    );

    let update = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Update)
        .unwrap();
    assert_eq!(
        update.1,
        Vec::<std::string::String>::new(),
        "update ACE must not name users"
    );
    assert_eq!(
        update.2,
        Vec::<std::string::String>::new(),
        "update ACE must not grant groups"
    );
}

#[test]
fn granular_acl_separates_users_and_clients() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let target = store
        .create_container_for_org(&org.id, "nodes")
        .unwrap()
        .authz_id;
    let alice = user(&store, "alice");
    let robot = store
        .create_client(&org.id, "robot", Validator::No, Admin::No)
        .unwrap();
    let admins = store
        .create_group_for_org(&org.id, "admins")
        .unwrap()
        .authz_id;

    store
        .set_acl(&target, Permission::Read, Some(&alice), None)
        .unwrap();
    store
        .set_acl(
            &target,
            Permission::Update,
            Some(&robot.authz_id),
            Some(&admins),
        )
        .unwrap();

    let acl = store.get_acl_entries(&target).unwrap();
    let read = acl
        .iter()
        .find(|entry| entry.permission == Permission::Read)
        .unwrap();
    assert_eq!(read.users, vec!["alice".to_string()]);
    assert_eq!(
        read.clients,
        Vec::<std::string::String>::new(),
        "read ACE must not name clients"
    );

    let update = acl
        .iter()
        .find(|entry| entry.permission == Permission::Update)
        .unwrap();
    assert_eq!(
        update.users,
        Vec::<std::string::String>::new(),
        "update ACE must not name users"
    );
    assert_eq!(update.clients, vec!["robot".to_string()]);
    assert_eq!(update.groups, vec!["admins".to_string()]);
}

#[test]
fn set_acl_for_permission_replaces_only_that_permission() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let target = store
        .create_container_for_org(&org.id, "nodes")
        .unwrap()
        .authz_id;
    let alice = user(&store, "alice");
    let _bob = user(&store, "bob");
    store.create_group_for_org(&org.id, "admins").unwrap();

    store
        .set_acl_for_permission(
            &target,
            Permission::Read,
            &["alice".to_string()],
            &["admins".to_string()],
        )
        .unwrap();
    store
        .set_acl(&target, Permission::Update, Some(&alice), None)
        .unwrap();

    store
        .set_acl_for_permission(&target, Permission::Read, &["bob".to_string()], &[])
        .unwrap();

    let acl = store.get_acl(&target).unwrap();
    let read = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Read)
        .unwrap();
    assert_eq!(read.1, vec!["bob".to_string()]);
    assert_eq!(
        read.2,
        Vec::<std::string::String>::new(),
        "read ACE must not grant groups"
    );

    let update = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Update)
        .unwrap();
    assert_eq!(update.1, vec!["alice".to_string()]);

    // The resolved ids remain usable for authorization checks.
    let bob_user = store.find_user("bob").unwrap().unwrap();
    let admins_group = store.find_group(&org.id, "admins").unwrap().unwrap();
    assert!(store
        .check_permission(&bob_user.authz_id, &target, Permission::Read)
        .unwrap());
    assert!(!store
        .check_permission(&bob_user.authz_id, &target, Permission::Update)
        .unwrap());

    store
        .set_acl_for_permission(&target, Permission::Read, &[], &["admins".to_string()])
        .unwrap();
    let alice_user = store.find_user("alice").unwrap().unwrap();
    store
        .add_group_member(&admins_group.authz_id, &alice_user.authz_id)
        .unwrap();
    assert!(store
        .check_permission(&alice_user.authz_id, &target, Permission::Read)
        .unwrap());
    assert!(!store
        .check_permission(&bob_user.authz_id, &target, Permission::Read)
        .unwrap());

    let _ = alice;
}

#[test]
fn set_acl_rejects_unknown_actor_and_group_names_atomically() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let target = store
        .create_container_for_org(&org.id, "nodes")
        .unwrap()
        .authz_id;
    let _alice = user(&store, "alice");

    store
        .set_acl_for_permission(&target, Permission::Read, &["alice".to_string()], &[])
        .unwrap();

    let error = store
        .set_acl_for_permission(&target, Permission::Read, &["nobody".to_string()], &[])
        .unwrap_err();
    assert!(matches!(error, microwave_store::StoreError::Invalid(_)));

    let error = store
        .set_acl_for_permission(
            &target,
            Permission::Read,
            &[],
            &["missing-group".to_string()],
        )
        .unwrap_err();
    assert!(matches!(error, microwave_store::StoreError::Invalid(_)));

    let acl = store.get_acl(&target).unwrap();
    let read = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Read)
        .unwrap();
    assert_eq!(read.1, vec!["alice".to_string()]);
}

#[test]
fn acl_target_must_exist() {
    let store = SqliteStore::open_in_memory().unwrap();

    let error = store.get_acl("does-not-exist").unwrap_err();
    assert!(matches!(error, microwave_store::StoreError::NotFound(_)));

    let error = store
        .set_acl_for_permission("does-not-exist", Permission::Read, &[], &[])
        .unwrap_err();
    assert!(matches!(error, microwave_store::StoreError::NotFound(_)));
}

#[test]
fn global_user_acl_only_accepts_users() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let alice = store
        .create_user("alice", "alice@example.com", "bcrypt", "h", "s", Admin::No)
        .unwrap();
    store
        .create_user("bob", "bob@example.com", "bcrypt", "h", "s", Admin::No)
        .unwrap();
    store
        .create_client(&org.id, "robot", Validator::No, Admin::No)
        .unwrap();

    store
        .set_acl_for_permission(&alice.authz_id, Permission::Read, &["bob".to_string()], &[])
        .unwrap();

    let acl = store.get_acl(&alice.authz_id).unwrap();
    let read = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Read)
        .unwrap();
    assert_eq!(read.1, vec!["bob".to_string()]);

    let error = store
        .set_acl_for_permission(
            &alice.authz_id,
            Permission::Read,
            &["robot".to_string()],
            &[],
        )
        .unwrap_err();
    assert!(matches!(error, microwave_store::StoreError::Invalid(_)));
}

/// Two replicas opened on the same database file run the pass at once.
///
/// The ordered candidate list, the immediate transaction per batch and the
/// retry must keep the two passes from failing each other.
#[test]
fn backfill_survives_a_second_store_writing_at_the_same_time() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("microwave.sqlite");
    let first = SqliteStore::open(&path).unwrap();
    let second = SqliteStore::open(&path).unwrap();
    let org = first.create_org("acme", "Acme Corp").unwrap();
    container(&first, &org.id, "clients");
    for index in 0..50 {
        let client = first
            .create_client(&org.id, &format!("web{index}"), Validator::No, Admin::No)
            .unwrap();
        wipe_acl(&first, &client.authz_id);
    }

    std::thread::scope(|scope| {
        let left = scope.spawn(|| first.backfill_inherited_acls());
        let right = scope.spawn(|| second.backfill_inherited_acls());
        left.join().unwrap().expect("first pass");
        right.join().unwrap().expect("second pass");
    });
}

#[test]
fn backfill_grants_container_aces_and_self_service_to_legacy_clients() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let client_container = container(&store, &org.id, "clients");
    let admins = store.create_group_for_org(&org.id, "admins").unwrap();
    let alice = user(&store, "alice");
    store
        .set_acl(
            &client_container,
            Permission::Update,
            None,
            Some(&admins.authz_id),
        )
        .unwrap();
    let client = store
        .create_client_with_acl(&org.id, "web1", Validator::No, Admin::No, Some(&alice))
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
        .set_acl(
            &client_container,
            Permission::Update,
            None,
            Some(&admins.authz_id),
        )
        .unwrap();
    let validator = store
        .create_client_with_acl(&org.id, "validator", Validator::Yes, Admin::No, None)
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
    assert_eq!(
        update.1,
        Vec::<std::string::String>::new(),
        "update ACE must not name users"
    );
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

    assert_eq!(
        format!("{:?}", store.get_acl(&node.authz_id).unwrap()),
        before
    );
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
        .create_client_with_acl(&org.id, "web1", Validator::No, Admin::No, None)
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
        .set_acl(
            &client_container,
            Permission::Read,
            None,
            Some(&admins.authz_id),
        )
        .unwrap();
    let client = store
        .create_client_with_acl(&org.id, "web1", Validator::No, Admin::No, None)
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

#[test]
fn backfill_repairs_legacy_orgs_from_the_organizations_container() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let organizations = store.ensure_global_container("organizations").unwrap();
    let alice = user(&store, "alice");
    store
        .set_acl(
            &organizations.authz_id,
            Permission::Read,
            Some(&alice),
            None,
        )
        .unwrap();
    wipe_acl(&store, &org.authz_id);

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    assert!(store
        .check_permission(&alice, &org.authz_id, Permission::Read)
        .unwrap());
}

#[test]
fn backfill_self_grants_legacy_global_groups() {
    let store = SqliteStore::open_in_memory().unwrap();
    let group = store.ensure_global_group("read_access").unwrap();
    wipe_acl(&store, &group.authz_id);

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    // A global group has no container; creation grants it all permissions on
    // itself, and it is a group, so the ACE is a group ACE.
    let acl = store.get_acl(&group.authz_id).unwrap();
    for (_, actors, groups) in &acl {
        assert_eq!(
            actors,
            &Vec::<std::string::String>::new(),
            "group ACE must not name actors"
        );
        assert_eq!(groups, &vec!["::read_access".to_string()]);
    }
}

#[test]
fn backfill_recreates_a_missing_group_entity_as_a_group() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let _ = container(&store, &org.id, "groups");
    let alice = user(&store, "alice");
    let group = store.create_group_for_org(&org.id, "admins").unwrap();
    wipe_acl(&store, &group.authz_id);
    // The groups row normally cascades with its entity; forcing the orphan
    // keeps the row so the repair runs against it.
    store
        .lock_connection_for_test()
        .execute_batch("PRAGMA foreign_keys = OFF")
        .unwrap();
    store
        .lock_connection_for_test()
        .execute(
            "DELETE FROM authz_entities WHERE authz_id = ?1",
            [&group.authz_id],
        )
        .unwrap();

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    let entity_type: String = store
        .lock_connection_for_test()
        .query_row(
            "SELECT entity_type FROM authz_entities WHERE authz_id = ?1",
            [&group.authz_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(entity_type, "group");
    // Membership rows validate the type, so a group repaired as an object
    // would fail here.
    store.add_group_member(&group.authz_id, &alice).unwrap();
}

#[test]
fn backfill_tolerates_an_ace_the_self_grant_repeats() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let client_container = container(&store, &org.id, "clients");
    let client = store
        .create_client_with_acl(&org.id, "web1", Validator::No, Admin::No, None)
        .unwrap();
    wipe_acl(&store, &client.authz_id);
    // The container already names the client: the copy inserts that ACE and
    // the self-grant inserts the same one again.
    store
        .set_acl(
            &client_container,
            Permission::Read,
            Some(&client.authz_id),
            None,
        )
        .unwrap();

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    let acl = store.get_acl(&client.authz_id).unwrap();
    let read = acl
        .iter()
        .find(|(permission, _, _)| *permission == Permission::Read)
        .unwrap();
    assert_eq!(read.1, vec!["web1".to_string()]);
}

#[test]
fn backfill_hands_a_legacy_container_to_admins_instead_of_inheriting() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let legacy = store.create_container_for_org(&org.id, "legacy").unwrap();
    store.create_group_for_org(&org.id, "admins").unwrap();
    let users = store.create_group_for_org(&org.id, "users").unwrap();
    // The `containers` container grants read to every member so they can list
    // containers; inheriting that would hand them every individual container.
    let containers = container(&store, &org.id, "containers");
    store
        .set_acl(&containers, Permission::Read, None, Some(&users.authz_id))
        .unwrap();

    assert!(store.backfill_inherited_acls().unwrap() >= 1);

    let acl = store.get_acl(&legacy.authz_id).unwrap();
    for permission in Permission::ALL {
        let entry = acl
            .iter()
            .find(|(entry_permission, _, _)| *entry_permission == permission)
            .unwrap();
        assert_eq!(entry.2, vec!["admins".to_string()], "{permission:?}");
        assert!(entry.1.is_empty(), "{permission:?}");
        assert!(
            !entry.2.iter().any(|group| group == "users"),
            "{permission:?} must not inherit the containers grant"
        );
    }
}

#[test]
fn batch_permission_check_matches_direct_and_group_grants() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme Corp").unwrap();
    let alice = user(&store, "alice");
    let group = store.create_group_for_org(&org.id, "admins").unwrap();
    store.add_group_member(&group.authz_id, &alice).unwrap();
    let direct = container(&store, &org.id, "direct");
    let inherited = container(&store, &org.id, "inherited");
    let denied = container(&store, &org.id, "denied");
    store
        .set_acl(&direct, Permission::Read, Some(&alice), None)
        .unwrap();
    store
        .set_acl(&inherited, Permission::Read, None, Some(&group.authz_id))
        .unwrap();

    let allowed = store
        .check_permissions(
            &alice,
            &[direct.clone(), inherited.clone(), denied.clone()],
            Permission::Read,
        )
        .unwrap();

    assert!(allowed.contains(&direct));
    assert!(allowed.contains(&inherited));
    assert!(!allowed.contains(&denied));
    assert_eq!(allowed.len(), 2);
}

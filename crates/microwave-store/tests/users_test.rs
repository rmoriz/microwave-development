//! User creation, provisioning and patch updates.

use microwave_store::{ActorType, Admin, NewUserProvision, Permission, SqliteStore, UserProfile};

#[test]
fn provisioned_creation_writes_the_key_recovery_flag_and_creator_grant() {
    let store = SqliteStore::open_in_memory().unwrap();
    let creator = store
        .create_user("root", "root@example.com", "bcrypt", "h", "s", Admin::Yes)
        .unwrap();
    let profile = UserProfile {
        display_name: Some("Alice".into()),
        ..Default::default()
    };

    let user = store
        .create_user_provisioned(&NewUserProvision {
            username: "alice",
            email: Some("alice@example.com"),
            hash_type: "bcrypt",
            password_hash: "h",
            password_salt: "s",
            admin: false,
            profile: &profile,
            creator_authz_id: Some(&creator.authz_id),
            public_key: Some("PUBLIC-KEY"),
            recovery_authentication_enabled: true,
        })
        .unwrap();

    assert!(user.recovery_authentication_enabled);
    assert_eq!(user.display_name.as_deref(), Some("Alice"));
    let keys = store.find_actor_keys(&user.id, ActorType::User).unwrap();
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].public_key, "PUBLIC-KEY");
    assert!(store
        .check_permission(&creator.authz_id, &user.authz_id, Permission::Read)
        .unwrap());
}

#[test]
fn a_failed_provisioned_creation_leaves_no_user_row() {
    let store = SqliteStore::open_in_memory().unwrap();
    store
        .create_user("root", "root@example.com", "bcrypt", "h", "s", Admin::Yes)
        .unwrap();
    let profile = UserProfile::default();

    // The username collides: nothing of the second request may be written.
    let error = store
        .create_user_provisioned(&NewUserProvision {
            username: "root",
            email: Some("other@example.com"),
            hash_type: "bcrypt",
            password_hash: "h",
            password_salt: "s",
            admin: false,
            profile: &profile,
            creator_authz_id: None,
            public_key: Some("KEY"),
            recovery_authentication_enabled: true,
        })
        .unwrap_err();

    assert!(error.to_string().contains("already in use"), "{error}");
    let root = store.find_user("root").unwrap().unwrap();
    assert_eq!(
        store.find_actor_keys(&root.id, ActorType::User).unwrap(),
        Vec::<microwave_store::ActorKey>::new()
    );
}

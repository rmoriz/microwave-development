//! Cookbook version updates and their interaction with the frozen flag.

use microwave_store::Frozen;
use microwave_store::SqliteStore;

#[test]
fn updating_a_version_does_not_clear_a_concurrent_freeze() {
    let store = SqliteStore::open_in_memory().unwrap();
    let org = store.create_org("acme", "Acme").unwrap();
    store
        .create_container_for_org_with_acl(&org.id, "cookbooks", &org.authz_id)
        .unwrap();
    let manifest = r#"{"name":"apache","version":"1.0.0"}"#;
    store
        .create_cookbook_version(
            &org.id,
            "apache",
            "1.0.0",
            manifest,
            &[],
            Frozen::No,
            &org.authz_id,
        )
        .unwrap();

    // Writer A freezes the version.
    store
        .update_cookbook_version(
            &org.id,
            "apache",
            "1.0.0",
            manifest,
            &[],
            Frozen::Yes,
            &org.authz_id,
        )
        .unwrap();
    // Writer B still believes it read `frozen = false`; the flag must stay set.
    store
        .update_cookbook_version(
            &org.id,
            "apache",
            "1.0.0",
            manifest,
            &[],
            Frozen::No,
            &org.authz_id,
        )
        .unwrap();

    let stored = store
        .find_cookbook_version(&org.id, "apache", "1.0.0")
        .unwrap()
        .unwrap();
    assert!(stored.frozen);
}

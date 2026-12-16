//! Portable smoke suite runnable against any Chef-compatible server.
//!
//! It creates an organization, a client and a data bag, and deletes only the
//! item. The organization, client and bag remain on the target, so run this
//! against a disposable server.

use microwave_conformance::{unique_name, World};

#[tokio::test(flavor = "multi_thread")]
async fn portable_org_and_object_lifecycle() {
    let world = World::from_env().await.expect("portable world starts");
    let org_name = unique_name("smoke");
    let org = world.create_org(&org_name).await.expect("create org");
    let client = world
        .create_client(&org_name, "smoke-client", false)
        .await
        .expect("create client");
    assert_eq!(client.name, "smoke-client");
    org.validator
        .client()
        .get(&format!("/organizations/{org_name}/nodes"))
        .await
        .expect("validator request")
        .assert_status(200);

    let su = world.superuser();
    su.post_json(
        &format!("/organizations/{org_name}/data"),
        &serde_json::json!({"name": "bag"}),
    )
    .await
    .expect("create data bag")
    .assert_status(201);
    su.post_json(
        &format!("/organizations/{org_name}/data/bag"),
        &serde_json::json!({"id": "item", "value": 7}),
    )
    .await
    .expect("create item")
    .assert_status(201);
    let item = su
        .get(&format!("/organizations/{org_name}/data/bag/item"))
        .await
        .expect("get item")
        .assert_status(200);
    assert_eq!(item.json().expect("json")["value"], 7);
    su.delete(&format!("/organizations/{org_name}/data/bag/item"))
        .await
        .expect("delete item")
        .assert_status(200);
}

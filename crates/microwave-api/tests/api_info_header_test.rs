//! The deprecated `X-Ops-API-Info` response header.
mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use microwave_config::Config;
use microwave_crypto::SignVersion;
use tower::ServiceExt;

const API_INFO: &str = concat!(
    "flavor=cs;version=12.0.0;microwave-server=",
    env!("CARGO_PKG_VERSION")
);

fn app_with_api_info() -> axum::Router {
    let mut config = Config::default();
    config.server.include_x_ops_api_info = true;
    support::app(support::state_with_config(config))
}

#[tokio::test]
async fn api_info_header_is_absent_by_default() {
    let app = support::app(support::state_with_pivotal());
    let request = support::signed_request("GET", "/users", &[], SignVersion::V1_3, "pivotal");
    let response = app.oneshot(request).await.expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("x-ops-api-info").is_none());
}

#[tokio::test]
async fn api_info_header_is_emitted_when_enabled() {
    let app = app_with_api_info();
    let request = support::signed_request("GET", "/users", &[], SignVersion::V1_3, "pivotal");
    let response = app.oneshot(request).await.expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ops-api-info"], API_INFO);
}

#[tokio::test]
async fn api_info_header_covers_authentication_failures() {
    let app = app_with_api_info();
    let request = Request::builder()
        .uri("/users")
        .header("x-chef-version", "15.0.0")
        .body(Body::empty())
        .expect("the request builder accepts the URI");
    let response = app.oneshot(request).await.expect("the router answers");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.headers()["x-ops-api-info"], API_INFO);
}

#[tokio::test]
async fn api_info_header_skips_the_landing_page() {
    let app = app_with_api_info();
    let request = Request::builder()
        .uri("/")
        .body(Body::empty())
        .expect("the request builder accepts the URI");
    let response = app.oneshot(request).await.expect("the router answers");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().get("x-ops-api-info").is_none());
}

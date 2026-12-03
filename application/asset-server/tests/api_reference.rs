//! The API reference: an OpenAPI document generated from the handlers, served at
//! `/openapi.json`, and an interactive page at `/api-docs`.

mod common;

use common::TestApp;
use serde_json::Value;

async fn spec(app: &TestApp) -> Value {
    app.get_json("/openapi.json").await
}

#[tokio::test]
async fn the_spec_is_an_openapi_3_document() {
    let app = TestApp::start().await;

    let spec = spec(&app).await;

    assert!(
        spec["openapi"].as_str().unwrap().starts_with("3."),
        "{}",
        spec["openapi"]
    );
    assert!(spec["info"]["title"].is_string());
    assert!(spec["paths"]["/movies"]["get"].is_object());
}

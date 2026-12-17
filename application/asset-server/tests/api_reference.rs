//! The API reference: an OpenAPI document generated from the handlers, served at
//! `/openapi.json`, and an interactive page at `/api-docs`.

mod common;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::Request;
use common::TestApp;
use serde_json::Value;
use tower::ServiceExt;

async fn spec(app: &TestApp) -> Value {
    app.get_json("/openapi.json").await
}

#[tokio::test]
async fn api_docs_is_an_interactive_page_of_the_spec() {
    let app = TestApp::start().await;

    let (status, content_type, body) = app.get_bytes("/api-docs").await;
    let page = String::from_utf8(body).unwrap();

    assert_eq!(status, 200);
    assert!(content_type.unwrap().starts_with("text/html"));
    assert!(
        page.contains("/admin/unassigned-media-files/{id}/attach"),
        "with the spec"
    );
}

/// The page works without internet: its script comes from the asset server.
#[tokio::test]
async fn api_docs_references_no_other_host() {
    let app = TestApp::start().await;

    let (_, _, body) = app.get_bytes("/api-docs").await;
    let page = String::from_utf8(body).unwrap();
    let (before_spec, rest) = page
        .split_once(r#"type="application/json">"#)
        .expect("the spec, embedded");
    let (_, after_spec) = rest.split_once("</script>").unwrap();
    for html in [before_spec, after_spec] {
        assert!(!html.contains("//"), "another host: {html}");
    }

    let (_, src) = after_spec.split_once(r#"<script src=""#).expect("a script");
    let (src, _) = src.split_once('"').unwrap();
    let (status, content_type, script) = app.get_bytes(src).await;
    assert_eq!(status, 200, "{src}");
    assert_eq!(content_type.as_deref(), Some("text/javascript"));
    assert!(script.len() > 1_000_000, "{src}: {} bytes", script.len());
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

    let operations: Vec<&Value> = spec["paths"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|item| item.as_object().unwrap().values())
        .collect();
    let ids: BTreeSet<&str> = operations
        .iter()
        .map(|operation| operation["operationId"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), operations.len(), "operationIds are unique");
}

#[tokio::test]
async fn schemas_are_named_in_the_glossarys_terms() {
    let app = TestApp::start().await;

    let spec = spec(&app).await;

    for schema in [
        "Movie",
        "Show",
        "Season",
        "Episode",
        "MediaFile",
        "Rating",
        "LockedFields",
        "PickMatch",
        "TranscodeJob",
        "UnassignedMediaFile",
    ] {
        assert!(
            spec["components"]["schemas"][schema].is_object(),
            "schema {schema}"
        );
    }
}

#[tokio::test]
async fn request_bodies_come_with_examples() {
    let app = TestApp::start().await;

    let spec = spec(&app).await;
    let body = |method: &str, path: &str| {
        spec["paths"][path][method]["requestBody"]["content"]["application/json"].clone()
    };

    let attach = body("post", "/admin/unassigned-media-files/{id}/attach");
    let attach_examples: Vec<&Value> = attach["examples"]
        .as_object()
        .unwrap()
        .values()
        .map(|example| &example["value"])
        .collect();
    for to in ["movie", "episode", "new_movie", "new_episode"] {
        assert!(
            attach_examples.iter().any(|value| value.get(to).is_some()),
            "attach to {to}"
        );
    }
    for (method, path) in [
        ("patch", "/admin/movies/{movie}"),
        ("patch", "/admin/shows/{show}"),
        ("patch", "/admin/shows/{show}/seasons/{season}"),
        (
            "patch",
            "/admin/shows/{show}/seasons/{season}/episodes/{episode}",
        ),
        ("put", "/admin/movies/{movie}/match"),
        ("put", "/admin/shows/{show}/match"),
        ("patch", "/admin/media-files/{id}"),
    ] {
        let content = body(method, path);
        let schema = content["schema"]["$ref"]
            .as_str()
            .and_then(|r| r.strip_prefix("#/components/schemas/"))
            .map(|name| &spec["components"]["schemas"][name]);
        assert!(
            content["example"].is_object()
                || schema.is_some_and(|schema| schema["example"].is_object()),
            "{method} {path} has an example: {content}"
        );
    }
}

/// That every route is in the spec is checked by clippy (see `clippy.toml`); this checks that the
/// spec's paths are served, with exactly the documented methods.
#[tokio::test]
async fn every_path_of_the_spec_is_served_with_exactly_its_methods() {
    let app = TestApp::start().await;
    let spec = spec(&app).await;

    for (path, item) in spec["paths"].as_object().unwrap() {
        let documented: BTreeSet<String> = item
            .as_object()
            .unwrap()
            .keys()
            .filter(|key| *key != "parameters")
            .map(|method| method.to_uppercase())
            .collect();
        assert_eq!(served_methods(&app, path).await, documented, "{path}");
    }
}

/// The methods `path` (its parameters filled in) is served with, HEAD left out as it comes with
/// every GET: what the `Allow` header of a 405 lists (RFC 9110, 15.5.6). Empty without a route.
async fn served_methods(app: &TestApp, path: &str) -> BTreeSet<String> {
    let uri: Vec<&str> = path
        .split('/')
        .map(|part| if part.starts_with('{') { "1" } else { part })
        .collect();
    let request = Request::builder()
        .method("TRACE") // no endpoint uses it
        .uri(uri.join("/"))
        .body(Body::empty())
        .unwrap();
    let response = app.router().clone().oneshot(request).await.unwrap();
    response
        .headers()
        .get("allow")
        .map(|allow| allow.to_str().unwrap())
        .unwrap_or_default()
        .split(',')
        .map(|method| method.trim().to_string())
        .filter(|method| !method.is_empty() && method != "HEAD")
        .collect()
}

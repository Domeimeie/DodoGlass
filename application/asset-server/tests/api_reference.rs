//! The API reference: an OpenAPI document generated from the handlers, served at
//! `/openapi.json`, and an interactive page at `/api-docs`.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use axum::Router;
use common::TestApp;
use serde_json::Value;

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
    assert!(page.contains("@scalar/api-reference"), "Scalar: {page}");
    assert!(
        page.contains("/admin/unassigned-media-files/{id}/attach"),
        "with the spec"
    );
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

/// The reference itself is not in the reference.
const NOT_IN_SPEC: [&str; 2] = ["GET /openapi.json", "GET /api-docs"];

#[tokio::test]
async fn every_route_is_in_the_spec_and_nothing_else() {
    let app = TestApp::start().await;

    let mut routes: BTreeSet<String> = routes(app.router());
    let spec = spec(&app).await;
    let documented: BTreeSet<String> = spec["paths"]
        .as_object()
        .unwrap()
        .iter()
        .flat_map(|(path, item)| {
            item.as_object()
                .unwrap()
                .keys()
                .filter(|key| *key != "parameters")
                .map(move |method| format!("{} {path}", method.to_uppercase()))
        })
        .collect();

    assert!(routes.len() > 20, "found the routes: {routes:?}");
    for route in NOT_IN_SPEC {
        assert!(routes.remove(route), "{route} is served");
    }
    let undocumented: Vec<_> = routes.difference(&documented).collect();
    let unrouted: Vec<_> = documented.difference(&routes).collect();
    assert!(
        undocumented.is_empty(),
        "routes missing from the spec (annotate them with #[utoipa::path]): {undocumented:?}"
    );
    assert!(
        unrouted.is_empty(),
        "spec entries without a route: {unrouted:?}"
    );
}

/// Every route of `router` as `"METHOD /path"`, a wildcard `{*key}` written
/// `{key}` as OpenAPI does. axum has no API to list routes, so this reads
/// them from its `Debug` output (`RouteId(n): MethodRouter(… allow_header:
/// Bytes(b"GET,HEAD") })` and `paths: {RouteId(n): "/path"}`); HEAD comes
/// with every GET.
fn routes(router: &Router) -> BTreeSet<String> {
    let debug = format!("{router:?}");
    let path_router = &debug[..debug
        .find("fallback_router:")
        .expect("axum's Debug output changed")];
    let mut methods = BTreeMap::new();
    let mut paths = BTreeMap::new();
    for entry in path_router.split("RouteId(").skip(1) {
        let (id, rest) = entry.split_once(')').unwrap();
        if let Some(path) = rest.strip_prefix(": \"") {
            let path = &path[..path.find('"').unwrap()];
            paths.insert(id.to_string(), path.replace("{*", "{"));
        } else if let Some((_, allowed)) = rest.split_once("allow_header: Bytes(b\"") {
            let allowed = &allowed[..allowed.find('"').unwrap()];
            methods.insert(id.to_string(), allowed.to_string());
        }
    }
    methods
        .iter()
        .flat_map(|(id, allowed)| {
            let path = &paths[id];
            allowed
                .split(',')
                .filter(|method| *method != "HEAD")
                .map(move |method| format!("{method} {path}"))
        })
        .collect()
}

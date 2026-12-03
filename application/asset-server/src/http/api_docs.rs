//! The API reference: the OpenAPI document the handlers' `#[utoipa::path]`
//! annotations make up, at `GET /openapi.json`, and an interactive page for it
//! at `GET /api-docs`. These two routes are not in the document themselves.

use axum::Router;
use axum::http::header;
use axum::routing::get;
use utoipa::OpenApi;
use utoipa::openapi::OpenApi as Spec;

/// What every path's annotations do not say: the title and the tags.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "DodoGlass asset server",
        description = "The catalogue of Movies and Shows and their Media files."
    ),
    tags(
        (name = "read", description = "What viewers see: only entries that are not Hidden."),
        (name = "admin", description = "The admin's view and changes; no authentication, localhost only."),
        (name = "jobs", description = "Transcode jobs (admin)."),
    )
)]
pub struct ApiDoc;

pub fn routes(spec: Spec) -> Router {
    let json = spec.to_json().expect("the OpenAPI document serialises");
    Router::new().route(
        "/openapi.json",
        get(move || {
            std::future::ready(([(header::CONTENT_TYPE, "application/json")], json.clone()))
        }),
    )
}

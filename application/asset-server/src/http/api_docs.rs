//! The API reference: the OpenAPI document the handlers' `#[utoipa::path]`
//! annotations make up, at `GET /openapi.json`, and an interactive page for it
//! at `GET /api-docs`. These two routes are not in the document themselves.

use axum::Router;
use axum::http::header;
use axum::routing::get;
use utoipa::OpenApi;
use utoipa::openapi::OpenApi as Spec;
use utoipa_scalar::{Scalar, Servable};

/// What every path's annotations do not say: the title and the tags.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "DodoGlass asset server",
        description = "The catalogue of Movies and Shows and their Media files. \
            Every path under `/admin` is the admin API: no authentication, localhost only."
    ),
    tags(
        (name = "start", description = "The start page."),
        (name = "read", description = "What viewers see: only entries that are not Hidden."),
        (name = "corrections", description = "Admin: Needs review, Matches, Locked fields."),
        (name = "media files", description = "Admin: Media files, Unassigned ones, Labels, the default."),
        (name = "hidden", description = "Admin: Hidden entries, and deleting them."),
        (name = "jobs", description = "Admin: Transcode jobs."),
    )
)]
pub struct ApiDoc;

/// `/openapi.json` and `/api-docs` (Scalar, its script from a CDN: the browser needs the internet).
#[expect(
    clippy::disallowed_methods,
    reason = "the reference does not list itself"
)]
pub fn routes(spec: Spec) -> Router {
    let json = spec.to_json().expect("the OpenAPI document serialises");
    let page = Scalar::with_url("/api-docs", spec).title("DodoGlass asset server API");
    Router::new()
        .route(
            "/openapi.json",
            get(move || {
                std::future::ready(([(header::CONTENT_TYPE, "application/json")], json.clone()))
            }),
        )
        .merge(page)
}

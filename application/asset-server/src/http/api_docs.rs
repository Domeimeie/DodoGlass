//! The API reference: the OpenAPI document the handlers' `#[utoipa::path]`
//! annotations make up, at `GET /openapi.json`, and an interactive page for it
//! at `GET /api-docs`. These routes are not in the document themselves.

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

/// Scalar's script, gzipped (see `vendor/scalar/README.md`).
const SCALAR_JS_GZ: &[u8] = include_bytes!("../../vendor/scalar/standalone.js.gz");

/// The page around the spec; utoipa-scalar's own loads the script from a CDN.
const PAGE: &str = include_str!("api_docs.html");

/// `/openapi.json`, `/api-docs` (Scalar) and its script, so that the page works offline.
#[expect(
    clippy::disallowed_methods,
    reason = "the reference does not list itself"
)]
pub fn routes(spec: Spec) -> Router {
    let json = spec.to_json().expect("the OpenAPI document serialises");
    let page = Scalar::with_url("/api-docs", spec)
        .title("DodoGlass asset server API")
        .custom_html(PAGE);
    Router::new()
        .route(
            "/openapi.json",
            get(move || {
                std::future::ready(([(header::CONTENT_TYPE, "application/json")], json.clone()))
            }),
        )
        .route(
            "/api-docs/scalar.js",
            get(async || {
                let headers = [
                    (header::CONTENT_TYPE, "text/javascript"),
                    // Every browser accepts gzip, so there is no plain variant.
                    (header::CONTENT_ENCODING, "gzip"),
                ];
                (headers, SCALAR_JS_GZ)
            }),
        )
        .merge(page)
}

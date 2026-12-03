//! The HTTP API (axum). Handlers are thin: they call the Catalogue (or, for
//! what needs TMDB, the Matcher) and turn its answer into JSON. Each part of
//! the API is its own module with its own `routes()`, merged here. The admin
//! API is nested under `/admin` (see [`admin`]).
//!
//! Every handler is annotated with `#[utoipa::path]` and registered with
//! `utoipa_axum::routes!`, which adds it to the router and to the OpenAPI
//! document at once (see [`api_docs`]).

mod admin;
mod api_docs;
mod error;
mod images;
mod index;
mod movies;
mod shows;

use std::sync::Arc;

use axum::Router;
use axum::extract::FromRef;
use object_store::ObjectStore;
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;

use crate::catalogue::Catalogue;
use crate::jobs::Jobs;
use crate::matcher::Matcher;

pub use error::ApiError;

/// What handlers can take as `State<Catalogue>`, `State<Matcher>` or `State<Jobs>`.
#[derive(Clone)]
pub struct ApiState {
    pub catalogue: Catalogue,
    pub matcher: Matcher,
    pub jobs: Jobs,
}

impl FromRef<ApiState> for Jobs {
    fn from_ref(state: &ApiState) -> Self {
        state.jobs.clone()
    }
}

impl FromRef<ApiState> for Catalogue {
    fn from_ref(state: &ApiState) -> Self {
        state.catalogue.clone()
    }
}

impl FromRef<ApiState> for Matcher {
    fn from_ref(state: &ApiState) -> Self {
        state.matcher.clone()
    }
}

/// The whole HTTP API, with its reference at `/openapi.json` and `/api-docs`.
pub fn router(state: ApiState, assets: Arc<dyn ObjectStore>) -> Router {
    let (router, spec) = OpenApiRouter::with_openapi(api_docs::ApiDoc::openapi())
        .merge(index::routes().into())
        .merge(movies::routes())
        .merge(shows::routes().into())
        .nest("/admin", admin::routes().into())
        .with_state(state)
        .merge(images::routes(assets))
        .split_for_parts();
    router.merge(api_docs::routes(spec))
}

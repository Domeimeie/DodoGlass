//! Admin API: the Needs review list. Picking a Match comes with the other
//! admin corrections.

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::catalogue::{Catalogue, NeedsReviewMovie, NeedsReviewShow};
use crate::http::ApiError;
use crate::http::ApiState;

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new().routes(routes!(needs_review))
}

#[derive(Serialize, ToSchema)]
struct NeedsReview {
    movies: Vec<NeedsReviewMovie>,
    shows: Vec<NeedsReviewShow>,
}

/// Every Movie and Show in Needs review, with its candidates.
#[utoipa::path(get, path = "/needs-review", tag = "corrections", responses(
    (status = 200, description = "The entries in Needs review", body = NeedsReview),
))]
async fn needs_review(State(catalogue): State<Catalogue>) -> Result<Json<NeedsReview>, ApiError> {
    Ok(Json(NeedsReview {
        movies: catalogue.movies_needing_review().await?,
        shows: catalogue.shows_needing_review().await?,
    }))
}

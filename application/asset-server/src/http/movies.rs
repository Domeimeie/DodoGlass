//! Read API for Movies.

use axum::Json;
use axum::extract::State;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::ApiError;
use super::ApiState;
use crate::catalogue::{Catalogue, MovieView};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new().routes(routes!(list_movies))
}

/// The Movies that are not Hidden, with their Ready Media files.
#[utoipa::path(get, path = "/movies", tag = "read", responses(
    (status = 200, description = "The Movies", body = Vec<MovieView>),
))]
async fn list_movies(State(catalogue): State<Catalogue>) -> Result<Json<Vec<MovieView>>, ApiError> {
    Ok(Json(catalogue.visible_movies().await?))
}

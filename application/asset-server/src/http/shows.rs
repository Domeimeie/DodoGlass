//! Read API for Shows, their Seasons and their Episodes.

use axum::Json;
use axum::extract::{Path, State};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::{ApiError, ApiState, ErrorBody};
use crate::catalogue::{Catalogue, EpisodeView, SeasonView, ShowView};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new()
        .routes(routes!(list_shows))
        .routes(routes!(list_seasons))
        .routes(routes!(list_episodes))
}

/// The Shows that are not Hidden.
#[utoipa::path(get, path = "/shows", tag = "read", responses(
    (status = 200, description = "The Shows", body = Vec<ShowView>),
))]
async fn list_shows(State(catalogue): State<Catalogue>) -> Result<Json<Vec<ShowView>>, ApiError> {
    Ok(Json(catalogue.visible_shows().await?))
}

/// The Seasons of a Show that are not Hidden.
#[utoipa::path(get, path = "/shows/{show}/seasons", tag = "read",
    params(("show" = i32, Path, description = "The Show's id")),
    responses(
        (status = 200, description = "Its Seasons", body = Vec<SeasonView>),
        (status = 404, description = "No such Show, or it is Hidden", body = ErrorBody),
    ),
)]
async fn list_seasons(
    State(catalogue): State<Catalogue>,
    Path(show): Path<i32>,
) -> Result<Json<Vec<SeasonView>>, ApiError> {
    catalogue
        .visible_seasons(show)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("no such show"))
}

/// The Episodes of a Season that are not Hidden, with their Ready Media files.
#[utoipa::path(get, path = "/shows/{show}/seasons/{season}/episodes", tag = "read",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
    ),
    responses(
        (status = 200, description = "Its Episodes", body = Vec<EpisodeView>),
        (status = 404, description = "No such Season, or it is Hidden", body = ErrorBody),
    ),
)]
async fn list_episodes(
    State(catalogue): State<Catalogue>,
    Path((show, season)): Path<(i32, i32)>,
) -> Result<Json<Vec<EpisodeView>>, ApiError> {
    catalogue
        .visible_episodes(show, season)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("no such season"))
}

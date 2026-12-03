//! Admin API: listing Hidden Movies, Shows, Seasons and Episodes, and
//! deleting them for good. The paths follow the read API's; an entry that is
//! not Hidden is refused (409).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::media_files::answer;
use crate::catalogue::{Catalogue, Entry, HiddenEntries};
use crate::http::{ApiError, ApiState, ErrorBody};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new()
        .routes(routes!(list_hidden))
        .routes(routes!(delete_movie))
        .routes(routes!(delete_show))
        .routes(routes!(delete_season))
        .routes(routes!(delete_episode))
}

/// Every Hidden entry, with the ids deleting it takes.
#[utoipa::path(get, path = "/hidden", tag = "hidden", responses(
    (status = 200, description = "The Hidden entries", body = HiddenEntries),
))]
async fn list_hidden(State(catalogue): State<Catalogue>) -> Result<Json<HiddenEntries>, ApiError> {
    Ok(Json(catalogue.hidden_entries().await?))
}

async fn delete_entry(catalogue: Catalogue, entry: Entry) -> Result<StatusCode, ApiError> {
    answer(catalogue.delete_hidden(entry).await?, "such entry")
}

/// Deletes a Hidden Movie with its metadata and Media files.
#[utoipa::path(delete, path = "/movies/{movie}", tag = "hidden",
    params(("movie" = i32, Path, description = "The Movie's id")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 404, description = "No such Movie", body = ErrorBody),
        (status = 409, description = "It is not Hidden", body = ErrorBody),
    ),
)]
async fn delete_movie(
    State(catalogue): State<Catalogue>,
    Path(movie): Path<i32>,
) -> Result<StatusCode, ApiError> {
    delete_entry(catalogue, Entry::Movie(movie)).await
}

/// Deletes a Hidden Show with its Seasons, Episodes and Media files.
#[utoipa::path(delete, path = "/shows/{show}", tag = "hidden",
    params(("show" = i32, Path, description = "The Show's id")),
    responses(
        (status = 204, description = "Deleted"),
        (status = 404, description = "No such Show", body = ErrorBody),
        (status = 409, description = "It is not Hidden", body = ErrorBody),
    ),
)]
async fn delete_show(
    State(catalogue): State<Catalogue>,
    Path(show): Path<i32>,
) -> Result<StatusCode, ApiError> {
    delete_entry(catalogue, Entry::Show(show)).await
}

/// Deletes a Hidden Season with its Episodes and Media files.
#[utoipa::path(delete, path = "/shows/{show}/seasons/{season}", tag = "hidden",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 404, description = "No such Season", body = ErrorBody),
        (status = 409, description = "It is not Hidden", body = ErrorBody),
    ),
)]
async fn delete_season(
    State(catalogue): State<Catalogue>,
    Path((show, number)): Path<(i32, i32)>,
) -> Result<StatusCode, ApiError> {
    delete_entry(catalogue, Entry::Season { show, number }).await
}

/// Deletes a Hidden Episode with its Media files.
#[utoipa::path(delete, path = "/shows/{show}/seasons/{season}/episodes/{episode}", tag = "hidden",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
        ("episode" = i32, Path, description = "The Episode's number"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 404, description = "No such Episode", body = ErrorBody),
        (status = 409, description = "It is not Hidden", body = ErrorBody),
    ),
)]
async fn delete_episode(
    State(catalogue): State<Catalogue>,
    Path((show, season, number)): Path<(i32, i32, i32)>,
) -> Result<StatusCode, ApiError> {
    let entry = Entry::Episode {
        show,
        season,
        number,
    };
    delete_entry(catalogue, entry).await
}

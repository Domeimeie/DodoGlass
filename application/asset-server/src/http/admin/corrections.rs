//! Admin API: metadata corrections. Picking a Match for a Movie or Show (one
//! of its candidates, or any TMDB id), refreshing an entry from TMDB, editing
//! fields by hand (which locks them) and unlocking them. The paths follow the read API's.
//!
//! TMDB refusing (no such id) is a 400, TMDB being unavailable a 503.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::catalogue::{Catalogue, Edited, Entry};
use crate::http::{ApiError, ApiState, ErrorBody};
use crate::matcher::{Corrected, CorrectionFailed, Matcher};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new()
        .routes(routes!(pick_movie_match))
        .routes(routes!(refresh_movie))
        .routes(routes!(pick_show_match))
        .routes(routes!(refresh_show))
        .routes(routes!(refresh_season))
        .routes(routes!(refresh_episode))
        .routes(routes!(edit_movie))
        .routes(routes!(edit_show))
        .routes(routes!(edit_season))
        .routes(routes!(edit_episode))
        .routes(routes!(unlock_movie))
        .routes(routes!(unlock_show))
        .routes(routes!(unlock_season))
        .routes(routes!(unlock_episode))
}

/// A [`Corrected`] as an answer: 204, or as [`failure`].
fn answer(corrected: Corrected) -> Result<StatusCode, ApiError> {
    corrected.map(|()| StatusCode::NO_CONTENT).map_err(failure)
}

/// Why a correction was not done, as an error: 404, 409, 400 (TMDB refused)
/// or 503 (TMDB unavailable).
pub(super) fn failure(failed: CorrectionFailed) -> ApiError {
    match failed {
        CorrectionFailed::NotFound(message) => ApiError::not_found(message),
        CorrectionFailed::Refused(message) => ApiError::conflict(message),
        CorrectionFailed::Rejected(message) => ApiError::bad_request(message),
        CorrectionFailed::Unavailable(message) => ApiError::unavailable(message),
    }
}

/// The TMDB entry to make the Match: one of the candidates, or any TMDB id.
#[derive(Deserialize, ToSchema)]
#[schema(as = PickMatch, example = json!({"tmdb_id": 603}))]
struct Pick {
    tmdb_id: i64,
}

/// Makes a TMDB Movie the Movie's Match; every field that is not locked is refilled.
#[utoipa::path(put, path = "/movies/{movie}/match", tag = "corrections",
    params(("movie" = i32, Path, description = "The Movie's id")),
    request_body = Pick,
    responses(
        (status = 204, description = "Matched"),
        (status = 400, description = "TMDB does not know the id", body = ErrorBody),
        (status = 404, description = "No such Movie", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn pick_movie_match(
    State(matcher): State<Matcher>,
    Path(movie): Path<i32>,
    Json(pick): Json<Pick>,
) -> Result<StatusCode, ApiError> {
    answer(matcher.pick_movie_match(movie, pick.tmdb_id).await?)
}

/// Fetches a Movie from TMDB again, by its Match or a new search; Locked fields are kept.
#[utoipa::path(post, path = "/movies/{movie}/refresh", tag = "corrections",
    params(("movie" = i32, Path, description = "The Movie's id")),
    responses(
        (status = 204, description = "Refreshed"),
        (status = 404, description = "No such Movie", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn refresh_movie(
    State(matcher): State<Matcher>,
    Path(movie): Path<i32>,
) -> Result<StatusCode, ApiError> {
    answer(matcher.refresh_movie(movie).await?)
}

/// Makes a TMDB Show the Show's Match; its Seasons and Episodes are looked up again by number.
///
/// Every field that is not locked is refilled; what the Seasons and Episodes had from the old
/// Match is cleared, Locked fields kept.
#[utoipa::path(put, path = "/shows/{show}/match", tag = "corrections",
    params(("show" = i32, Path, description = "The Show's id")),
    request_body(content = Pick, example = json!({"tmdb_id": 1396})),
    responses(
        (status = 204, description = "Matched"),
        (status = 400, description = "TMDB does not know the id", body = ErrorBody),
        (status = 404, description = "No such Show", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn pick_show_match(
    State(matcher): State<Matcher>,
    Path(show): Path<i32>,
    Json(pick): Json<Pick>,
) -> Result<StatusCode, ApiError> {
    answer(matcher.pick_show_match(show, pick.tmdb_id).await?)
}

/// Fetches a Show, its Seasons and Episodes from TMDB again; Locked fields are kept.
#[utoipa::path(post, path = "/shows/{show}/refresh", tag = "corrections",
    params(("show" = i32, Path, description = "The Show's id")),
    responses(
        (status = 204, description = "Refreshed"),
        (status = 404, description = "No such Show", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn refresh_show(
    State(matcher): State<Matcher>,
    Path(show): Path<i32>,
) -> Result<StatusCode, ApiError> {
    answer(matcher.refresh_show(show).await?)
}

/// Looks a Season up again by number (not its Episodes).
#[utoipa::path(post, path = "/shows/{show}/seasons/{season}/refresh", tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
    ),
    responses(
        (status = 204, description = "Refreshed"),
        (status = 404, description = "No such Season", body = ErrorBody),
        (status = 409, description = "The Show has no Match", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn refresh_season(
    State(matcher): State<Matcher>,
    Path((show, number)): Path<(i32, i32)>,
) -> Result<StatusCode, ApiError> {
    answer(matcher.refresh_part(Entry::Season { show, number }).await?)
}

/// Looks an Episode up again by number.
#[utoipa::path(post, path = "/shows/{show}/seasons/{season}/episodes/{episode}/refresh",
    tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
        ("episode" = i32, Path, description = "The Episode's number"),
    ),
    responses(
        (status = 204, description = "Refreshed"),
        (status = 404, description = "No such Episode", body = ErrorBody),
        (status = 409, description = "The Show has no Match", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn refresh_episode(
    State(matcher): State<Matcher>,
    Path((show, season, number)): Path<(i32, i32, i32)>,
) -> Result<StatusCode, ApiError> {
    let entry = Entry::Episode {
        show,
        season,
        number,
    };
    answer(matcher.refresh_part(entry).await?)
}

/// The entry's Locked fields after the change.
#[derive(Serialize, ToSchema)]
#[schema(as = LockedFields, example = json!({"locked_fields": ["description", "year"]}))]
struct Locked {
    locked_fields: Vec<String>,
}

/// An [`Edited`] as an answer: the Locked fields, 404 or 400.
fn edited(edited: Edited) -> Result<Json<Locked>, ApiError> {
    match edited {
        Edited::Locked(locked_fields) => Ok(Json(Locked { locked_fields })),
        Edited::NotFound => Err(ApiError::not_found("no such entry")),
        Edited::Invalid(message) => Err(ApiError::bad_request(message)),
    }
}

async fn edit(
    catalogue: Catalogue,
    entry: Entry,
    fields: Map<String, Value>,
) -> Result<Json<Locked>, ApiError> {
    edited(catalogue.edit_fields(entry, fields).await?)
}

// What an edit may set, for the reference only: the handlers take any JSON object and the
// catalogue checks it. Any subset; `null` clears a field (not the `name` of a Movie or Show).
// The Rating is never edited.

/// Fields of a Movie or Show to set and lock.
#[derive(ToSchema)]
#[schema(example = json!({"description": "A hacker learns what the Matrix is.", "year": 1999}))]
#[allow(
    dead_code,
    reason = "describes the request body; the handler reads a map"
)]
struct MovieOrShowFields {
    name: Option<String>,
    year: Option<i32>,
    imdb_id: Option<String>,
    description: Option<String>,
    /// An image key, as served at `/images/{key}`.
    image: Option<String>,
}

/// Fields of a Season to set and lock.
#[derive(ToSchema)]
#[schema(example = json!({"name": "Specials"}))]
#[allow(
    dead_code,
    reason = "describes the request body; the handler reads a map"
)]
struct SeasonFields {
    name: Option<String>,
    description: Option<String>,
    image: Option<String>,
}

/// Fields of an Episode to set and lock.
#[derive(ToSchema)]
#[schema(example = json!({"name": "Cat's in the Bag...", "air_date": "2008-01-27"}))]
#[allow(
    dead_code,
    reason = "describes the request body; the handler reads a map"
)]
struct EpisodeFields {
    name: Option<String>,
    description: Option<String>,
    image: Option<String>,
    /// ISO date, `2008-01-27`.
    air_date: Option<String>,
    imdb_id: Option<String>,
}

/// Sets fields of a Movie by hand and locks them.
#[utoipa::path(patch, path = "/movies/{movie}", tag = "corrections",
    params(("movie" = i32, Path, description = "The Movie's id")),
    request_body = MovieOrShowFields,
    responses(
        (status = 200, description = "Its Locked fields", body = Locked),
        (status = 400, description = "No field, an unknown field or a wrong value", body = ErrorBody),
        (status = 404, description = "No such Movie", body = ErrorBody),
    ),
)]
async fn edit_movie(
    State(catalogue): State<Catalogue>,
    Path(movie): Path<i32>,
    Json(fields): Json<Map<String, Value>>,
) -> Result<Json<Locked>, ApiError> {
    edit(catalogue, Entry::Movie(movie), fields).await
}

/// Sets fields of a Show by hand and locks them.
#[utoipa::path(patch, path = "/shows/{show}", tag = "corrections",
    params(("show" = i32, Path, description = "The Show's id")),
    request_body(content = MovieOrShowFields, example = json!({"name": "Breaking Bad"})),
    responses(
        (status = 200, description = "Its Locked fields", body = Locked),
        (status = 400, description = "No field, an unknown field or a wrong value", body = ErrorBody),
        (status = 404, description = "No such Show", body = ErrorBody),
    ),
)]
async fn edit_show(
    State(catalogue): State<Catalogue>,
    Path(show): Path<i32>,
    Json(fields): Json<Map<String, Value>>,
) -> Result<Json<Locked>, ApiError> {
    edit(catalogue, Entry::Show(show), fields).await
}

/// Sets fields of a Season by hand and locks them.
#[utoipa::path(patch, path = "/shows/{show}/seasons/{season}", tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
    ),
    request_body = SeasonFields,
    responses(
        (status = 200, description = "Its Locked fields", body = Locked),
        (status = 400, description = "No field, an unknown field or a wrong value", body = ErrorBody),
        (status = 404, description = "No such Season", body = ErrorBody),
    ),
)]
async fn edit_season(
    State(catalogue): State<Catalogue>,
    Path((show, number)): Path<(i32, i32)>,
    Json(fields): Json<Map<String, Value>>,
) -> Result<Json<Locked>, ApiError> {
    edit(catalogue, Entry::Season { show, number }, fields).await
}

/// Sets fields of an Episode by hand and locks them.
#[utoipa::path(patch, path = "/shows/{show}/seasons/{season}/episodes/{episode}",
    tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
        ("episode" = i32, Path, description = "The Episode's number"),
    ),
    request_body = EpisodeFields,
    responses(
        (status = 200, description = "Its Locked fields", body = Locked),
        (status = 400, description = "No field, an unknown field or a wrong value", body = ErrorBody),
        (status = 404, description = "No such Episode", body = ErrorBody),
    ),
)]
async fn edit_episode(
    State(catalogue): State<Catalogue>,
    Path((show, season, number)): Path<(i32, i32, i32)>,
    Json(fields): Json<Map<String, Value>>,
) -> Result<Json<Locked>, ApiError> {
    let entry = Entry::Episode {
        show,
        season,
        number,
    };
    edit(catalogue, entry, fields).await
}

/// Unlocks a field of a Movie; the next Match or refresh fills it from TMDB.
#[utoipa::path(delete, path = "/movies/{movie}/locks/{field}", tag = "corrections",
    params(
        ("movie" = i32, Path, description = "The Movie's id"),
        ("field" = String, Path, description = "The field, e.g. `description`"),
    ),
    responses(
        (status = 200, description = "Its Locked fields left", body = Locked),
        (status = 400, description = "It has no such field", body = ErrorBody),
        (status = 404, description = "No such Movie", body = ErrorBody),
    ),
)]
async fn unlock_movie(
    State(catalogue): State<Catalogue>,
    Path((movie, field)): Path<(i32, String)>,
) -> Result<Json<Locked>, ApiError> {
    edited(catalogue.unlock_field(Entry::Movie(movie), field).await?)
}

/// Unlocks a field of a Show; the next Match or refresh fills it from TMDB.
#[utoipa::path(delete, path = "/shows/{show}/locks/{field}", tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("field" = String, Path, description = "The field, e.g. `description`"),
    ),
    responses(
        (status = 200, description = "Its Locked fields left", body = Locked),
        (status = 400, description = "It has no such field", body = ErrorBody),
        (status = 404, description = "No such Show", body = ErrorBody),
    ),
)]
async fn unlock_show(
    State(catalogue): State<Catalogue>,
    Path((show, field)): Path<(i32, String)>,
) -> Result<Json<Locked>, ApiError> {
    edited(catalogue.unlock_field(Entry::Show(show), field).await?)
}

/// Unlocks a field of a Season; the next Match or refresh fills it from TMDB.
#[utoipa::path(delete, path = "/shows/{show}/seasons/{season}/locks/{field}", tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
        ("field" = String, Path, description = "The field, e.g. `description`"),
    ),
    responses(
        (status = 200, description = "Its Locked fields left", body = Locked),
        (status = 400, description = "It has no such field", body = ErrorBody),
        (status = 404, description = "No such Season", body = ErrorBody),
    ),
)]
async fn unlock_season(
    State(catalogue): State<Catalogue>,
    Path((show, number, field)): Path<(i32, i32, String)>,
) -> Result<Json<Locked>, ApiError> {
    let entry = Entry::Season { show, number };
    edited(catalogue.unlock_field(entry, field).await?)
}

/// Unlocks a field of an Episode; the next Match or refresh fills it from TMDB.
#[utoipa::path(delete, path = "/shows/{show}/seasons/{season}/episodes/{episode}/locks/{field}",
    tag = "corrections",
    params(
        ("show" = i32, Path, description = "The Show's id"),
        ("season" = i32, Path, description = "The Season's number"),
        ("episode" = i32, Path, description = "The Episode's number"),
        ("field" = String, Path, description = "The field, e.g. `description`"),
    ),
    responses(
        (status = 200, description = "Its Locked fields left", body = Locked),
        (status = 400, description = "It has no such field", body = ErrorBody),
        (status = 404, description = "No such Episode", body = ErrorBody),
    ),
)]
async fn unlock_episode(
    State(catalogue): State<Catalogue>,
    Path((show, season, number, field)): Path<(i32, i32, i32, String)>,
) -> Result<Json<Locked>, ApiError> {
    let entry = Entry::Episode {
        show,
        season,
        number,
    };
    edited(catalogue.unlock_field(entry, field).await?)
}

//! Admin API for single Media files: their state, including Missing ones,
//! which the read API does not list, and the admin's changes to them.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::catalogue::{Catalogue, Change, MediaFileState, MediaFileStatus};
use crate::http::{ApiError, ApiState, ErrorBody};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new()
        .routes(routes!(list_media_files))
        .routes(routes!(show_media_file, rename_label, remove_media_file))
        .routes(routes!(set_default))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ListQuery {
    /// `missing`: only the Missing ones; every Media file if absent.
    #[param(example = "missing")]
    state: Option<String>,
}

/// The Missing Media files (every one without `state`), by upload key.
///
/// Only finished output is in the catalogue (ADR 0006), so there is no other state to filter by.
#[utoipa::path(get, path = "/media-files", tag = "media files", params(ListQuery), responses(
    (status = 200, description = "The Media files", body = Vec<MediaFileStatus>),
    (status = 400, description = "A `state` other than `missing`", body = ErrorBody),
))]
async fn list_media_files(
    State(catalogue): State<Catalogue>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<MediaFileStatus>>, ApiError> {
    let states = match query.state.as_deref().map(str::trim) {
        None => vec![MediaFileState::Ready, MediaFileState::Missing],
        Some("missing") => vec![MediaFileState::Missing],
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown state filter {other:?}: only \"missing\" is accepted"
            )));
        }
    };
    Ok(Json(catalogue.media_files_in(states).await?))
}

/// A [`Change`] as an answer: 204, 404, 409 with the rule it breaks, or 400.
pub(super) fn answer(change: Change, what: &str) -> Result<StatusCode, ApiError> {
    match change {
        Change::Done => Ok(StatusCode::NO_CONTENT),
        Change::NotFound => Err(ApiError::not_found(format!("no {what}"))),
        Change::Refused(message) => Err(ApiError::conflict(message)),
        Change::Invalid(message) => Err(ApiError::bad_request(message)),
    }
}

/// Deletes a Media file's output in `final` and its entry; its Movie or Episode stays.
#[utoipa::path(delete, path = "/media-files/{id}", tag = "media files",
    params(("id" = String, Path, description = "The Media file's id")),
    responses(
        (status = 204, description = "Removed; another Media file becomes the default for good"),
        (status = 404, description = "No such Media file", body = ErrorBody),
    ),
)]
async fn remove_media_file(
    State(catalogue): State<Catalogue>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    answer(catalogue.remove_media_file(&id).await?, "such Media file")
}

/// A new Label for a Media file.
#[derive(Deserialize, ToSchema)]
#[schema(example = json!({"label": "directors-cut"}))]
struct RenameLabel {
    label: String,
}

/// Renames a Media file's Label.
#[utoipa::path(patch, path = "/media-files/{id}", tag = "media files",
    params(("id" = String, Path, description = "The Media file's id")),
    request_body = RenameLabel,
    responses(
        (status = 204, description = "Renamed"),
        (status = 400, description = "The Label is empty", body = ErrorBody),
        (status = 404, description = "No such Media file", body = ErrorBody),
        (status = 409, description = "Another Media file of the same Movie or Episode has it", body = ErrorBody),
    ),
)]
async fn rename_label(
    State(catalogue): State<Catalogue>,
    Path(id): Path<String>,
    Json(edit): Json<RenameLabel>,
) -> Result<StatusCode, ApiError> {
    answer(
        catalogue.rename_label(&id, &edit.label).await?,
        "such Media file",
    )
}

/// One Media file's state, Ready or Missing.
#[utoipa::path(get, path = "/media-files/{id}", tag = "media files",
    params(("id" = String, Path, description = "The Media file's id")),
    responses(
        (status = 200, description = "The Media file", body = MediaFileStatus),
        (status = 404, description = "No such Media file", body = ErrorBody),
    ),
)]
async fn show_media_file(
    State(catalogue): State<Catalogue>,
    Path(id): Path<String>,
) -> Result<Json<MediaFileStatus>, ApiError> {
    catalogue
        .media_file_status(&id)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no Media file {id}")))
}

/// Makes this Ready Media file the Default media file of its Movie or Episode.
#[utoipa::path(put, path = "/media-files/{id}/default", tag = "media files",
    params(("id" = String, Path, description = "The Media file's id")),
    responses(
        (status = 204, description = "It is the default"),
        (status = 404, description = "No such Media file", body = ErrorBody),
        (status = 409, description = "It is not Ready, or Unassigned", body = ErrorBody),
    ),
)]
async fn set_default(
    State(catalogue): State<Catalogue>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    answer(
        catalogue.set_default_media_file(&id).await?,
        "such Media file",
    )
}

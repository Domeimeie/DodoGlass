//! Admin API for Unassigned media files.

use axum::Json;
use axum::extract::{Path, State};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use super::corrections::failure;
use crate::catalogue::{AttachTo, Attached, Catalogue, UnassignedView};
use crate::http::{ApiError, ApiState, ErrorBody};
use crate::matcher::{AttachNew, Matcher};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new()
        .routes(routes!(list_unassigned))
        .routes(routes!(attach))
}

/// Every Unassigned media file, with its upload path, why it did not fit, and its state.
#[utoipa::path(get, path = "/unassigned-media-files", tag = "media files", responses(
    (status = 200, description = "The Unassigned media files", body = Vec<UnassignedView>),
))]
async fn list_unassigned(
    State(catalogue): State<Catalogue>,
) -> Result<Json<Vec<UnassignedView>>, ApiError> {
    Ok(Json(catalogue.unassigned_media_files().await?))
}

/// Where to attach: an existing Movie or Episode (by the names and years of its upload folders),
/// or a new one created from TMDB with that Match.
#[derive(Deserialize, ToSchema)]
#[serde(untagged)]
enum AttachBody {
    Existing(AttachTo),
    New(AttachNew),
}

/// The attached Media file.
#[derive(Serialize, ToSchema)]
struct AttachedMediaFile {
    id: String,
    label: String,
}

/// Attaches an Unassigned media file to a Movie or Episode.
#[utoipa::path(post, path = "/unassigned-media-files/{id}/attach", tag = "media files",
    params(("id" = String, Path, description = "The Unassigned media file's id")),
    request_body(content = AttachBody, examples(
        ("Existing Movie" = (value = json!({"movie": {"name": "The Matrix", "year": 1999}}))),
        ("Existing Episode" = (value = json!(
            {"episode": {"show": "Breaking Bad", "year": 2008, "season": 1, "number": 2}}
        ))),
        ("New Movie" = (value = json!({"new_movie": {"tmdb_id": 603}}))),
        ("New Episode" = (summary = "Episode 2 of Season 1 of a new Show",
            value = json!({"new_episode": {"tmdb_id": 1396, "season": 1, "number": 2}}))),
    )),
    responses(
        (status = 200, description = "Attached", body = AttachedMediaFile),
        (status = 400, description = "TMDB does not know the id", body = ErrorBody),
        (status = 404, description = "The Media file is not Unassigned, or no such Movie or Episode", body = ErrorBody),
        (status = 503, description = "TMDB is unavailable", body = ErrorBody),
    ),
)]
async fn attach(
    State(catalogue): State<Catalogue>,
    State(matcher): State<Matcher>,
    Path(id): Path<String>,
    Json(to): Json<AttachBody>,
) -> Result<Json<AttachedMediaFile>, ApiError> {
    let label = match to {
        AttachBody::Existing(to) => match catalogue.attach(&id, to).await? {
            Attached::Attached { label } => label,
            Attached::NoSuchMediaFile => {
                return Err(ApiError::not_found("no such unassigned media file"));
            }
            Attached::NoSuchTarget => return Err(ApiError::not_found("no such movie or episode")),
        },
        AttachBody::New(to) => matcher.attach_new(&id, to).await?.map_err(failure)?,
    };
    Ok(Json(AttachedMediaFile { id, label }))
}

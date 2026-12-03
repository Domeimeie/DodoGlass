//! Admin API for Transcode jobs (ADR 0008): listing them, one job, and
//! restarting one by hand. Viewers never see jobs.

use axum::Json;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use utoipa::IntoParams;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::catalogue::{Catalogue, JobState, JobView};
use crate::http::{ApiError, ApiState, ErrorBody};
use crate::jobs::{Jobs, Restarted};

pub fn routes() -> OpenApiRouter<ApiState> {
    OpenApiRouter::new()
        .routes(routes!(list_jobs))
        .routes(routes!(show_job))
        .routes(routes!(restart_job))
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ListQuery {
    /// Comma-separated states (`queued`, `running`, `done`, `failed`, `closed`); every job if absent.
    #[param(example = "failed,queued")]
    state: Option<String>,
}

/// The Transcode jobs in the given states, the most recently changed first.
#[utoipa::path(get, path = "/jobs", tag = "jobs", params(ListQuery), responses(
    (status = 200, description = "The jobs", body = Vec<JobView>),
    (status = 400, description = "An unknown state", body = ErrorBody),
))]
async fn list_jobs(
    State(catalogue): State<Catalogue>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<JobView>>, ApiError> {
    let states = match query.state.as_deref() {
        None => JobState::ALL.to_vec(),
        Some(states) => states
            .split(',')
            .map(|s| {
                JobState::parse(s.trim()).ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "unknown job state {s:?}: use queued, running, done, failed or closed"
                    ))
                })
            })
            .collect::<Result<_, _>>()?,
    };
    Ok(Json(catalogue.jobs_in(states).await?))
}

/// One Transcode job.
#[utoipa::path(get, path = "/jobs/{id}", tag = "jobs",
    params(("id" = String, Path, description = "The job's id")),
    responses(
        (status = 200, description = "The job", body = JobView),
        (status = 404, description = "No such job", body = ErrorBody),
    ),
)]
async fn show_job(
    State(catalogue): State<Catalogue>,
    Path(id): Path<String>,
) -> Result<Json<JobView>, ApiError> {
    catalogue
        .job(&id)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no job {id}")))
}

/// Restarts a Failed, Closed or Queued job: a new round of three attempts.
#[utoipa::path(post, path = "/jobs/{id}/restart", tag = "jobs",
    params(("id" = String, Path, description = "The job's id")),
    responses(
        (status = 200, description = "The job: Queued, or Closed if its upload is gone", body = JobView),
        (status = 404, description = "No such job", body = ErrorBody),
        (status = 409, description = "It is Running or Done", body = ErrorBody),
    ),
)]
async fn restart_job(
    State(jobs): State<Jobs>,
    Path(id): Path<String>,
) -> Result<Json<JobView>, ApiError> {
    match jobs.admin_restart(&id).await? {
        Restarted::Done(job) => Ok(Json(job)),
        Restarted::NotFound => Err(ApiError::not_found(format!("no job {id}"))),
        Restarted::Refused(message) => Err(ApiError::conflict(message)),
    }
}

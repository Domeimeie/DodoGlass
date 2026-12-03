//! Admin API for Transcode jobs (ADR 0008): listing them, one job, and
//! restarting one by hand. Viewers never see jobs.

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;

use crate::catalogue::{Catalogue, JobState, JobView};
use crate::http::{ApiError, ApiState};
use crate::jobs::{Jobs, Restarted};

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/jobs", get(list))
        .route("/jobs/{id}", get(show))
        .route("/jobs/{id}/restart", post(restart))
}

#[derive(Deserialize)]
struct ListQuery {
    /// Comma-separated states, e.g. `queued,running`; every job if absent.
    state: Option<String>,
}

/// `GET /admin/jobs?state=failed,queued`: the jobs in those states (every
/// one without `state`), the most recently changed first. 400 for an
/// unknown state.
async fn list(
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

/// `GET /admin/jobs/<id>`.
async fn show(
    State(catalogue): State<Catalogue>,
    Path(id): Path<String>,
) -> Result<Json<JobView>, ApiError> {
    catalogue
        .job(&id)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no job {id}")))
}

/// `POST /admin/jobs/<id>/restart`: a new round of three attempts for a
/// Failed (or Closed, or Queued) job; answers the job. 409 if it is Running
/// or Done.
async fn restart(
    State(jobs): State<Jobs>,
    Path(id): Path<String>,
) -> Result<Json<JobView>, ApiError> {
    match jobs.admin_restart(&id).await? {
        Restarted::Done(job) => Ok(Json(job)),
        Restarted::NotFound => Err(ApiError::not_found(format!("no job {id}"))),
        Restarted::Refused(message) => Err(ApiError::conflict(message)),
    }
}

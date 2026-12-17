//! Transcode jobs (ADR 0008): one per upload, from `ingest` until its Media
//! file is Ready.
//!
//! | Event | Job |
//! |---|---|
//! | a new upload | Queued, attempt 1 |
//! | `accepted` | Running on that worker |
//! | `completed` | Done (the caller places the Media file) |
//! | `failed`, or the worker is gone | restarted while attempts are left, else Failed |
//! | a job event for an unknown job | opens it in the state the event says, as if its upload had been seen |
//! | restart | Queued, next attempt; Closed if the upload is gone |
//! | published again, its message was lost | still Queued, same attempt |
//!
//! Every event may arrive twice: each one only changes a job that is in the
//! state it expects, so the second time changes nothing.

use anyhow::Result;
use diesel::prelude::*;
use dodoglass_ids::{ObjectVersion, task_id_from_key};
use serde::Serialize;
use utoipa::ToSchema;

use super::Catalogue;
use super::ratings::timestamp;
use super::schema::transcode_job;

/// Attempts per round: after the third ended without output, the job is
/// Failed and waits for an admin.
pub const MAX_ATTEMPTS: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Done,
    Failed,
    /// Its restart found the upload gone from `ingest`, or replaced.
    Closed,
}

impl JobState {
    pub const ALL: [JobState; 5] = [
        JobState::Queued,
        JobState::Running,
        JobState::Done,
        JobState::Failed,
        JobState::Closed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Closed => "closed",
        }
    }

    /// `queued` → Queued, as the API spells states.
    pub fn parse(s: &str) -> Option<Self> {
        JobState::ALL.into_iter().find(|state| state.as_str() == s)
    }
}

/// A job, as the admin API shows it.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[schema(as = TranscodeJob)]
pub struct JobView {
    pub id: String,
    /// The upload key, byte for byte.
    pub key: String,
    pub state: JobState,
    /// The transcoder it is Running (or last ran) on; `null` while Queued.
    pub worker: Option<String>,
    /// Which attempt of the current round (1 to 3).
    pub attempt: i32,
    pub restarts: i32,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// A job to restart: the restart is published for `input`, then
/// [`Catalogue::job_restarted`] records it.
#[derive(Debug, Clone)]
pub struct RestartDue {
    pub id: String,
    pub input: ObjectVersion,
    pub cause: Cause,
}

/// Why a job is restarted.
#[derive(Debug, Clone)]
pub enum Cause {
    /// Its transcoder reported this failure.
    Failed(String),
    /// Its transcoder is gone (as far as anyone can tell).
    Gone(String),
    /// An admin asked: a new round.
    Admin,
    /// It is Queued, but its message was lost: the same attempt.
    Lost,
}

/// A job that takes a slot of a transcoder: Running on it, or Queued again
/// while the transcoder may still be busy with the attempt before.
#[derive(Debug, Clone)]
pub struct Held {
    pub id: String,
    pub state: JobState,
    pub worker: String,
    /// By the transcoder's clock.
    pub accepted_ms: Option<i64>,
    pub updated_ms: i64,
}

/// What an admin's restart found.
pub enum AdminRestart {
    Due(RestartDue),
    NotFound,
    /// Running or Done: nothing to restart.
    Refused(JobState),
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = transcode_job)]
struct Row {
    id: String,
    bucket: String,
    source_key: String,
    etag: Option<String>,
    state: String,
    /// While Queued: the transcoder that may still be busy with the attempt
    /// before (a new upload arrived, or its connection broke).
    worker: Option<String>,
    attempt: i32,
    restarts: i32,
    last_error: Option<String>,
    created_ms: i64,
    updated_ms: i64,
    uploaded_ms: Option<i64>,
    accepted_ms: Option<i64>,
}

impl Row {
    fn state(&self) -> JobState {
        JobState::parse(&self.state).unwrap_or(JobState::Closed)
    }

    fn input(&self) -> ObjectVersion {
        ObjectVersion {
            bucket: self.bucket.clone(),
            key: self.source_key.clone(),
            etag: self.etag.clone(),
        }
    }

    /// Whether `input`, uploaded at `uploaded_ms`, is another upload than the
    /// one this job is for, and not the event of the same one again (or of
    /// an older one). The eTag alone cannot tell: the same file uploaded
    /// again has the same one.
    fn is_new_upload(&self, input: &ObjectVersion, uploaded_ms: Option<i64>) -> bool {
        let other_version = self.etag.is_none() || self.etag != input.etag;
        match (uploaded_ms, self.uploaded_ms) {
            (Some(new), Some(known)) => new > known || (new == known && other_version),
            // Opened without its upload event: that one was made before the
            // job last changed.
            (Some(new), None) => other_version || new > self.updated_ms,
            (None, _) => other_version,
        }
    }

    fn view(self) -> JobView {
        let state = self.state();
        JobView {
            state,
            id: self.id,
            key: self.source_key,
            worker: self.worker.filter(|_| state != JobState::Queued),
            attempt: self.attempt,
            restarts: self.restarts,
            last_error: self.last_error,
            created_at: timestamp(self.created_ms),
            updated_at: timestamp(self.updated_ms),
        }
    }
}

fn find(conn: &mut SqliteConnection, id: &str) -> Result<Option<Row>> {
    Ok(transcode_job::table
        .find(id)
        .select(Row::as_select())
        .first(conn)
        .optional()?)
}

/// A new job for `input` in `state`, or the job `id` made a new round for it.
/// `uploaded_ms` is `None` if its upload event has not been seen; `worker` is
/// the transcoder and when it accepted.
fn open(
    conn: &mut SqliteConnection,
    id: &str,
    input: &ObjectVersion,
    uploaded_ms: Option<i64>,
    state: JobState,
    worker: Option<(&str, Option<i64>)>,
    now: i64,
) -> Result<()> {
    diesel::insert_into(transcode_job::table)
        .values((
            transcode_job::id.eq(id),
            transcode_job::bucket.eq(&input.bucket),
            transcode_job::source_key.eq(&input.key),
            transcode_job::etag.eq(&input.etag),
            transcode_job::state.eq(state.as_str()),
            transcode_job::worker.eq(worker.map(|(name, _)| name)),
            transcode_job::accepted_ms.eq(worker.and_then(|(_, at)| at)),
            transcode_job::attempt.eq(1),
            transcode_job::restarts.eq(0),
            transcode_job::last_error.eq(None::<String>),
            transcode_job::created_ms.eq(now),
            transcode_job::updated_ms.eq(now),
            transcode_job::uploaded_ms.eq(uploaded_ms),
        ))
        .on_conflict(transcode_job::id)
        .do_update()
        .set((
            transcode_job::bucket.eq(&input.bucket),
            transcode_job::source_key.eq(&input.key),
            transcode_job::etag.eq(&input.etag),
            transcode_job::state.eq(state.as_str()),
            transcode_job::worker.eq(worker.map(|(name, _)| name)),
            transcode_job::accepted_ms.eq(worker.and_then(|(_, at)| at)),
            transcode_job::attempt.eq(1),
            transcode_job::restarts.eq(0),
            transcode_job::last_error.eq(None::<String>),
            transcode_job::updated_ms.eq(now),
            transcode_job::uploaded_ms.eq(uploaded_ms),
        ))
        .execute(conn)?;
    Ok(())
}

/// The attempt of Running job `row` ended without output: restarted if
/// attempts are left, else Failed.
fn attempt_ended(
    conn: &mut SqliteConnection,
    row: &Row,
    cause: Cause,
    now: i64,
) -> Result<Option<RestartDue>> {
    if row.attempt < MAX_ATTEMPTS {
        return Ok(Some(RestartDue {
            id: row.id.clone(),
            input: row.input(),
            cause,
        }));
    }
    let error = match cause {
        Cause::Failed(error) | Cause::Gone(error) => Some(error),
        Cause::Admin | Cause::Lost => None,
    };
    diesel::update(transcode_job::table.find(&row.id))
        .set((
            transcode_job::state.eq(JobState::Failed.as_str()),
            transcode_job::last_error.eq(error),
            transcode_job::updated_ms.eq(now),
        ))
        .execute(conn)?;
    Ok(None)
}

/// The attempt of `row` on `worker` ended, but the job has moved on (Queued
/// again): that transcoder is no longer busy with it.
fn release(conn: &mut SqliteConnection, row: &Row, worker: &str) -> Result<()> {
    if row.state() == JobState::Queued && row.worker.as_deref() == Some(worker) {
        diesel::update(transcode_job::table.find(&row.id))
            .set((
                transcode_job::worker.eq(None::<String>),
                transcode_job::accepted_ms.eq(None::<i64>),
            ))
            .execute(conn)?;
    }
    Ok(())
}

fn gone(worker: &str) -> Cause {
    Cause::Gone(format!("transcoder {worker} is gone"))
}

impl Catalogue {
    /// An upload in `ingest`, made at `uploaded_ms`: a new job, Queued; for
    /// a known key a new round, also if it is the same file again. The event
    /// of the same upload again changes nothing.
    pub async fn upload_seen(&self, input: ObjectVersion, uploaded_ms: Option<i64>) -> Result<()> {
        let id = task_id_from_key(&input.key);
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    match find(conn, &id)? {
                        Some(row) if !row.is_new_upload(&input, uploaded_ms) => {
                            if row.uploaded_ms.is_none() {
                                diesel::update(transcode_job::table.find(&id))
                                    .set(transcode_job::uploaded_ms.eq(uploaded_ms))
                                    .execute(conn)?;
                            }
                        }
                        known => {
                            let busy = known.as_ref().and_then(|row| match row.state() {
                                JobState::Running | JobState::Queued => {
                                    Some((row.worker.as_deref()?, row.accepted_ms))
                                }
                                _ => None,
                            });
                            let state = JobState::Queued;
                            open(conn, &id, &input, uploaded_ms, state, busy, now)?;
                        }
                    }
                    Ok(())
                })
            })
            .await
    }

    /// `worker` took job `id` for `input` at `accepted_ms` (its own clock):
    /// Running on it.
    pub async fn job_accepted(
        &self,
        id: &str,
        input: ObjectVersion,
        worker: &str,
        accepted_ms: i64,
    ) -> Result<()> {
        let (id, worker) = (id.to_string(), worker.to_string());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    let on = Some((worker.as_str(), Some(accepted_ms)));
                    let Some(row) = find(conn, &id)? else {
                        let state = JobState::Running;
                        return open(conn, &id, &input, None, state, on, now);
                    };
                    let same_version = row.etag == input.etag;
                    let state = row.state();
                    if same_version && state == JobState::Done {
                        return Ok(());
                    }
                    if same_version
                        && state == JobState::Running
                        && row.worker.as_deref() == Some(&worker)
                    {
                        // Taken again by a new process under the same name,
                        // or (the same time) the same message again.
                        if row.accepted_ms < Some(accepted_ms) {
                            diesel::update(transcode_job::table.find(&id))
                                .set(transcode_job::accepted_ms.eq(accepted_ms))
                                .execute(conn)?;
                        }
                        return Ok(());
                    }
                    if !same_version {
                        // A version the job had not heard of: a new round.
                        let state = JobState::Running;
                        return open(conn, &id, &input, None, state, on, now);
                    }
                    diesel::update(transcode_job::table.find(&id))
                        .set((
                            transcode_job::state.eq(JobState::Running.as_str()),
                            transcode_job::worker.eq(&worker),
                            transcode_job::accepted_ms.eq(accepted_ms),
                            transcode_job::updated_ms.eq(now),
                        ))
                        .execute(conn)?;
                    Ok(())
                })
            })
            .await
    }

    /// `worker` completed job `id` for `input`: Done. `true` if its Media
    /// file is to be placed now; `false` if the job is Done already, or is
    /// for a newer version of the upload (whose transcode replaces this output).
    pub async fn job_completed(
        &self,
        id: &str,
        input: ObjectVersion,
        worker: &str,
    ) -> Result<bool> {
        let (id, worker) = (id.to_string(), worker.to_string());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    match find(conn, &id)? {
                        Some(row) if row.etag != input.etag => {
                            release(conn, &row, &worker)?;
                            return Ok(false);
                        }
                        Some(row) if row.state() == JobState::Done => return Ok(false),
                        Some(_) => {}
                        None => {
                            let state = JobState::Done;
                            open(conn, &id, &input, None, state, Some((&worker, None)), now)?;
                        }
                    }
                    diesel::update(transcode_job::table.find(&id))
                        .set((
                            transcode_job::state.eq(JobState::Done.as_str()),
                            transcode_job::worker.eq(&worker),
                            transcode_job::updated_ms.eq(now),
                        ))
                        .execute(conn)?;
                    Ok(true)
                })
            })
            .await
    }

    /// `worker`'s attempt at job `id` failed. For a known job it only counts
    /// while that is Running on that worker for that version; for an unknown
    /// one (its `accepted` was missed) it is the first attempt. Returns the
    /// restart that is due, if attempts are left; otherwise the job is now
    /// Failed.
    pub async fn job_failed(
        &self,
        id: &str,
        input: ObjectVersion,
        worker: &str,
        error: String,
    ) -> Result<Option<RestartDue>> {
        let (id, worker) = (id.to_string(), worker.to_string());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    if find(conn, &id)?.is_none() {
                        let on = Some((worker.as_str(), None));
                        open(conn, &id, &input, None, JobState::Running, on, now)?;
                    }
                    match find(conn, &id)? {
                        Some(row)
                            if row.state() == JobState::Running
                                && row.etag == input.etag
                                && row.worker.as_deref() == Some(&worker) =>
                        {
                            attempt_ended(conn, &row, Cause::Failed(error), now)
                        }
                        Some(row) => release(conn, &row, &worker).map(|()| None),
                        None => Ok(None),
                    }
                })
            })
            .await
    }

    /// `worker` is gone: the attempt of every job Running on it ended.
    /// Returns the restarts that are due; the others are now Failed.
    pub async fn worker_gone(&self, worker: &str) -> Result<Vec<RestartDue>> {
        let worker = worker.to_string();
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    let rows: Vec<Row> = transcode_job::table
                        .filter(transcode_job::state.eq(JobState::Running.as_str()))
                        .filter(transcode_job::worker.eq(&worker))
                        .order(transcode_job::id.asc())
                        .select(Row::as_select())
                        .load(conn)?;
                    let mut due = Vec::new();
                    for row in rows {
                        due.extend(attempt_ended(conn, &row, gone(&worker), now)?);
                    }
                    Ok(due)
                })
            })
            .await
    }

    /// The transcoder Running job `id` is gone without a last will: as
    /// [`worker_gone`](Self::worker_gone), for this job only.
    pub async fn job_abandoned(&self, id: &str) -> Result<Option<RestartDue>> {
        let id = id.to_string();
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| match find(conn, &id)? {
                    Some(row) if row.state() == JobState::Running => {
                        let cause = gone(row.worker.as_deref().unwrap_or("(unknown)"));
                        attempt_ended(conn, &row, cause, now)
                    }
                    _ => Ok(None),
                })
            })
            .await
    }

    /// The jobs that take a slot of a transcoder.
    pub async fn held_slots(&self) -> Result<Vec<Held>> {
        self.db
            .run(move |conn| {
                let open = [JobState::Running, JobState::Queued].map(JobState::as_str);
                let rows: Vec<Row> = transcode_job::table
                    .filter(transcode_job::state.eq_any(open))
                    .filter(transcode_job::worker.is_not_null())
                    .order(transcode_job::id.asc())
                    .select(Row::as_select())
                    .load(conn)?;
                Ok(rows
                    .into_iter()
                    .filter_map(|row| {
                        Some(Held {
                            state: row.state(),
                            worker: row.worker?,
                            id: row.id,
                            accepted_ms: row.accepted_ms,
                            updated_ms: row.updated_ms,
                        })
                    })
                    .collect())
            })
            .await
    }

    /// The jobs last published at `before_ms` or earlier and still Queued,
    /// the oldest first.
    pub async fn queued_since(&self, before_ms: i64) -> Result<Vec<RestartDue>> {
        self.db
            .run(move |conn| {
                let rows: Vec<Row> = transcode_job::table
                    .filter(transcode_job::state.eq(JobState::Queued.as_str()))
                    .filter(transcode_job::updated_ms.le(before_ms))
                    .order((transcode_job::updated_ms.asc(), transcode_job::id.asc()))
                    .select(Row::as_select())
                    .load(conn)?;
                Ok(rows
                    .into_iter()
                    .map(|row| RestartDue {
                        input: row.input(),
                        id: row.id,
                        cause: Cause::Lost,
                    })
                    .collect())
            })
            .await
    }

    /// An admin asks to restart job `id`: a new round of attempts, for a job
    /// that is Failed, Closed or Queued.
    pub async fn admin_restart(&self, id: &str) -> Result<AdminRestart> {
        let id = id.to_string();
        self.db
            .run(move |conn| {
                let Some(row) = find(conn, &id)? else {
                    return Ok(AdminRestart::NotFound);
                };
                Ok(match row.state() {
                    state @ (JobState::Running | JobState::Done) => AdminRestart::Refused(state),
                    _ => AdminRestart::Due(RestartDue {
                        input: row.input(),
                        id: row.id,
                        cause: Cause::Admin,
                    }),
                })
            })
            .await
    }

    /// Restart `due` was published: Queued again, on its next attempt (or
    /// the first of a new round, for an admin's; a lost one on the same).
    pub async fn job_restarted(&self, due: &RestartDue) -> Result<()> {
        let (id, cause) = (due.id.clone(), due.cause.clone());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    let Some(row) = find(conn, &id)? else {
                        return Ok(());
                    };
                    // A transcoder that seems gone may only have lost its
                    // connection: if it registers again, it is still busy.
                    let busy = matches!(cause, Cause::Gone(_)) || row.state() == JobState::Queued;
                    let (worker, accepted_ms) = match busy {
                        true => (row.worker, row.accepted_ms),
                        false => (None, None),
                    };
                    let (attempt, restarts, last_error) = match cause {
                        Cause::Failed(error) | Cause::Gone(error) => {
                            (row.attempt + 1, row.restarts + 1, Some(error))
                        }
                        Cause::Admin => (1, row.restarts + 1, row.last_error),
                        Cause::Lost => (row.attempt, row.restarts, row.last_error),
                    };
                    diesel::update(transcode_job::table.find(&id))
                        .set((
                            transcode_job::state.eq(JobState::Queued.as_str()),
                            transcode_job::worker.eq(worker),
                            transcode_job::accepted_ms.eq(accepted_ms),
                            transcode_job::attempt.eq(attempt),
                            transcode_job::restarts.eq(restarts),
                            transcode_job::last_error.eq(last_error),
                            transcode_job::updated_ms.eq(now),
                        ))
                        .execute(conn)?;
                    Ok(())
                })
            })
            .await
    }

    /// Job `id` cannot be restarted (`reason`): Closed.
    pub async fn job_closed(&self, id: &str, reason: &str) -> Result<()> {
        let (id, reason) = (id.to_string(), reason.to_string());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                diesel::update(transcode_job::table.find(&id))
                    .set((
                        transcode_job::state.eq(JobState::Closed.as_str()),
                        transcode_job::worker.eq(None::<String>),
                        transcode_job::last_error.eq(reason),
                        transcode_job::updated_ms.eq(now),
                    ))
                    .execute(conn)?;
                Ok(())
            })
            .await
    }

    /// Job `id`, if there is one.
    pub async fn job(&self, id: &str) -> Result<Option<JobView>> {
        let id = id.to_string();
        self.db
            .run(move |conn| Ok(find(conn, &id)?.map(Row::view)))
            .await
    }

    /// The jobs in any of `states`, the most recently changed first.
    pub async fn jobs_in(&self, states: Vec<JobState>) -> Result<Vec<JobView>> {
        let states: Vec<&'static str> = states.into_iter().map(JobState::as_str).collect();
        self.db
            .run(move |conn| {
                let rows: Vec<Row> = transcode_job::table
                    .filter(transcode_job::state.eq_any(states))
                    .order((transcode_job::updated_ms.desc(), transcode_job::id.asc()))
                    .select(Row::as_select())
                    .load(conn)?;
                Ok(rows.into_iter().map(Row::view).collect())
            })
            .await
    }
}

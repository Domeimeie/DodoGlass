//! Transcode jobs (ADR 0008): one per upload, from `ingest` until its Media
//! file is Ready.
//!
//! | Event | Job |
//! |---|---|
//! | a new upload | Queued, attempt 1 |
//! | `accepted` | Running on that worker |
//! | `completed` | Done (the caller places the Media file) |
//! | `failed`, or the worker is gone | restarted while attempts are left, else Failed |
//! | restart | Queued, next attempt; Closed if the upload is gone |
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
    /// The transcoder it is Running (or last ran) on.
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
    /// Why the attempt ended; `None` for an admin's restart.
    pub error: Option<String>,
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
    worker: Option<String>,
    attempt: i32,
    restarts: i32,
    last_error: Option<String>,
    created_ms: i64,
    updated_ms: i64,
    uploaded_ms: Option<i64>,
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
        JobView {
            state: self.state(),
            id: self.id,
            key: self.source_key,
            worker: self.worker,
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
/// `uploaded_ms` is `None` if its upload event has not been seen.
fn open(
    conn: &mut SqliteConnection,
    id: &str,
    input: &ObjectVersion,
    uploaded_ms: Option<i64>,
    state: JobState,
    worker: Option<&str>,
    now: i64,
) -> Result<()> {
    diesel::insert_into(transcode_job::table)
        .values((
            transcode_job::id.eq(id),
            transcode_job::bucket.eq(&input.bucket),
            transcode_job::source_key.eq(&input.key),
            transcode_job::etag.eq(&input.etag),
            transcode_job::state.eq(state.as_str()),
            transcode_job::worker.eq(worker),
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
            transcode_job::worker.eq(worker),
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
    error: String,
    now: i64,
) -> Result<Option<RestartDue>> {
    if row.attempt < MAX_ATTEMPTS {
        return Ok(Some(RestartDue {
            id: row.id.clone(),
            input: row.input(),
            error: Some(error),
        }));
    }
    diesel::update(transcode_job::table.find(&row.id))
        .set((
            transcode_job::state.eq(JobState::Failed.as_str()),
            transcode_job::last_error.eq(error),
            transcode_job::updated_ms.eq(now),
        ))
        .execute(conn)?;
    Ok(None)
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
                        _ => {
                            let state = JobState::Queued;
                            open(conn, &id, &input, uploaded_ms, state, None, now)?;
                        }
                    }
                    Ok(())
                })
            })
            .await
    }

    /// `worker` took job `id` for `input`: Running on it.
    pub async fn job_accepted(&self, id: &str, input: ObjectVersion, worker: &str) -> Result<()> {
        let (id, worker) = (id.to_string(), worker.to_string());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    let Some(row) = find(conn, &id)? else {
                        let state = JobState::Running;
                        return open(conn, &id, &input, None, state, Some(&worker), now);
                    };
                    let same_version = row.etag == input.etag;
                    let state = row.state();
                    if same_version
                        && (state == JobState::Done
                            || (state == JobState::Running
                                && row.worker.as_deref() == Some(&worker)))
                    {
                        return Ok(());
                    }
                    if !same_version {
                        // A version the job had not heard of: a new round.
                        let state = JobState::Running;
                        return open(conn, &id, &input, None, state, Some(&worker), now);
                    }
                    diesel::update(transcode_job::table.find(&id))
                        .set((
                            transcode_job::state.eq(JobState::Running.as_str()),
                            transcode_job::worker.eq(&worker),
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
                        Some(row) if row.etag != input.etag => return Ok(false),
                        Some(row) if row.state() == JobState::Done => return Ok(false),
                        Some(_) => {}
                        None => {
                            let state = JobState::Done;
                            open(conn, &id, &input, None, state, Some(&worker), now)?;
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

    /// `worker`'s attempt at job `id` failed. Only counts while the job is
    /// Running on that worker for that version. Returns the restart that is
    /// due, if attempts are left; otherwise the job is now Failed.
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
                conn.transaction(|conn| match find(conn, &id)? {
                    Some(row)
                        if row.state() == JobState::Running
                            && row.etag == input.etag
                            && row.worker.as_deref() == Some(&worker) =>
                    {
                        attempt_ended(conn, &row, error, now)
                    }
                    _ => Ok(None),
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
                        let error = format!("transcoder {worker} is gone");
                        due.extend(attempt_ended(conn, &row, error, now)?);
                    }
                    Ok(due)
                })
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
                        error: None,
                    }),
                })
            })
            .await
    }

    /// Restart `due` was published: Queued again, on its next attempt (or
    /// the first of a new round, for an admin's).
    pub async fn job_restarted(&self, due: &RestartDue) -> Result<()> {
        let (id, error) = (due.id.clone(), due.error.clone());
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    let Some(row) = find(conn, &id)? else {
                        return Ok(());
                    };
                    let (attempt, last_error) = match error {
                        Some(error) => (row.attempt + 1, Some(error)),
                        None => (1, row.last_error),
                    };
                    diesel::update(transcode_job::table.find(&id))
                        .set((
                            transcode_job::state.eq(JobState::Queued.as_str()),
                            transcode_job::worker.eq(None::<String>),
                            transcode_job::attempt.eq(attempt),
                            transcode_job::restarts.eq(row.restarts + 1),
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

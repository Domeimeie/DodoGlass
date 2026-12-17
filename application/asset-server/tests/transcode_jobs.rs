//! Transcode jobs (ADR 0008): the asset server tracks every upload from
//! `ingest` until its Media file is Ready, and restarts the jobs whose
//! attempt ended without output (a `failed`, or the transcoder's last will),
//! up to three attempts. Jobs are seen in the admin API only.

mod common;

use std::time::Duration;

use asset_server::ports::broker::Source;
use asset_server::ports::clock::Clock;
use common::{TestApp, WORKER};
use serde_json::{Value, json};

const MATRIX: &str = "movies/The Matrix (1999)/matrix.mkv";
/// The task id of `MATRIX` (ADR 0004).
const MATRIX_ID: &str = "movies_The_Matrix__1999__matrix-48c3476c";
const CLIP: &str = "misc/clip.mp4";

const MINUTE: Duration = Duration::from_secs(60);

fn job_uri(id: &str) -> String {
    format!("/admin/jobs/{id}")
}

async fn job(app: &TestApp) -> Value {
    app.get_json(&job_uri(MATRIX_ID)).await
}

fn restart_task(etag: &str) -> Value {
    json!({"bucket": "ingest", "key": MATRIX, "etag": etag})
}

// --- the way of one upload ---------------------------------------------------

#[tokio::test]
async fn an_upload_is_a_queued_job() {
    let app = TestApp::start().await;

    app.upload(MATRIX).await;

    assert_eq!(
        job(&app).await,
        json!({
            "id": MATRIX_ID,
            "key": MATRIX,
            "state": "queued",
            "worker": null,
            "attempt": 1,
            "restarts": 0,
            "last_error": null,
            "created_at": "2026-11-17T00:00:00Z",
            "updated_at": "2026-11-17T00:00:00Z",
        })
    );
    assert_eq!(app.get_json("/movies").await, json!([]));
}

#[tokio::test]
async fn accepted_makes_it_running_on_that_worker() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;

    app.accept(MATRIX, "transcoder-7").await;

    let job = job(&app).await;
    assert_eq!(job["state"], "running");
    assert_eq!(job["worker"], "transcoder-7");
}

#[tokio::test]
async fn completed_makes_it_done_and_its_media_file_ready() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.complete(MATRIX, WORKER).await;

    assert_eq!(job(&app).await["state"], "done");
    let movies = app.get_json("/movies").await;
    assert_eq!(movies[0]["name"], "The Matrix");
    assert_eq!(
        movies[0]["media_files"][0]["manifests"],
        json!({
            "hls": format!("final/{MATRIX_ID}/hls/master.m3u8"),
            "dash": format!("final/{MATRIX_ID}/dash/manifest.mpd"),
        })
    );
}

#[tokio::test]
async fn every_event_delivered_twice_changes_nothing_the_second_time() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    let queued = job(&app).await;

    app.advance(MINUTE);
    app.redeliver_upload(MATRIX).await;
    assert_eq!(job(&app).await, queued);

    app.accept(MATRIX, WORKER).await;
    let running = job(&app).await;
    app.advance(MINUTE);
    app.accept(MATRIX, WORKER).await;
    assert_eq!(job(&app).await, running);

    app.complete(MATRIX, WORKER).await;
    let (done, movies) = (job(&app).await, app.get_json("/movies").await);
    app.advance(MINUTE);
    app.complete(MATRIX, WORKER).await;
    app.redeliver_upload(MATRIX).await;
    assert_eq!(job(&app).await, done);
    assert_eq!(app.get_json("/movies").await, movies);
}

#[tokio::test]
async fn a_late_accepted_does_not_undo_done() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;

    app.accept(MATRIX, WORKER).await;

    assert_eq!(job(&app).await["state"], "done");
}

#[tokio::test]
async fn an_upload_that_is_not_a_video_opens_no_job() {
    let app = TestApp::start().await;

    app.upload("movies/The Matrix (1999)/notes.txt").await;

    assert_eq!(app.get_json("/admin/jobs").await, json!([]));
}

#[tokio::test]
async fn job_events_that_cannot_be_read_are_acknowledged_and_change_nothing() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    let queued = job(&app).await;

    app.send_job_event(json!({"event": "accepted"})).await;
    app.send(Source::Ingest, b"{".to_vec()).await;
    // A transcoder on the mock PubSub: its input is a local file.
    app.send_job_event(json!({
        "event": "accepted", "task": MATRIX_ID, "worker": "w",
        "input": "/videos/matrix.mkv", "time_ms": 1,
    }))
    .await;

    assert_eq!(job(&app).await, queued);
}

#[tokio::test]
async fn a_new_upload_of_the_same_key_starts_a_new_job_round() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    app.fail(MATRIX, WORKER, "broken file").await;
    app.accept(MATRIX, WORKER).await;

    app.upload(MATRIX).await;

    let job = job(&app).await;
    assert_eq!(job["state"], "queued");
    assert_eq!(job["attempt"], 1);
    assert_eq!(job["restarts"], 0);
    assert_eq!(job["last_error"], Value::Null);
}

#[tokio::test]
async fn the_event_of_an_older_upload_arriving_again_changes_nothing() {
    let app = TestApp::start().await;
    let old = app.upload(MATRIX).await;
    let old = common::ingest_event(MATRIX, &old, app.clock.now_ms());
    app.advance(MINUTE);
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    let running = job(&app).await;

    app.send(Source::Ingest, old).await;

    assert_eq!(job(&app).await, running);
}

#[tokio::test]
async fn completed_for_an_older_version_does_not_place_it() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    let old = app.job_event(
        MATRIX,
        WORKER,
        json!({"event": "completed", "manifests": {"hls": format!("{MATRIX_ID}/hls/master.m3u8")}}),
    );

    app.upload(MATRIX).await; // a new version arrives before the old one completes
    app.send_job_event(old).await;

    assert_eq!(job(&app).await["state"], "queued");
    assert_eq!(app.get_json("/movies").await, json!([]));
}

// --- the same file uploaded again ---------------------------------------------

#[tokio::test]
async fn a_removed_media_file_comes_back_when_the_same_file_is_uploaded_again() {
    let app = TestApp::start().await;
    let etag = app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    app.complete(MATRIX, WORKER).await;
    let uri = format!("/admin/media-files/{MATRIX_ID}");
    let (status, _) = app.send_json("DELETE", &uri, json!({})).await;
    assert!(status.is_success());
    assert_eq!(app.get_json("/movies").await, json!([]));

    app.advance(MINUTE);
    assert_eq!(app.upload_same(MATRIX).await, etag);
    let queued = job(&app).await;
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["attempt"], 1);
    app.accept(MATRIX, WORKER).await;
    assert_eq!(job(&app).await["state"], "running");
    app.complete(MATRIX, WORKER).await;

    assert_eq!(job(&app).await["state"], "done");
    let movies = app.get_json("/movies").await;
    assert_eq!(movies[0]["media_files"][0]["id"], MATRIX_ID);
}

#[tokio::test]
async fn the_same_file_again_keeps_the_media_files_label_default_and_locked_fields() {
    let app = TestApp::start().await;
    app.finish_transcode("movies/The Matrix (1999)/cut.mkv")
        .await;
    app.finish_transcode(MATRIX).await;
    let media_file = format!("/admin/media-files/{MATRIX_ID}");
    app.send_json("PATCH", &media_file, json!({"label": "1080p"}))
        .await;
    let movie = app.get_json("/movies").await[0]["id"].clone();
    for (method, uri, body) in [
        ("PUT", format!("{media_file}/default"), json!({})),
        (
            "PATCH",
            format!("/admin/movies/{movie}"),
            json!({"description": "By hand"}),
        ),
    ] {
        let (status, body) = app.send_json(method, &uri, body).await;
        assert!(status.is_success(), "{method} {uri}: {status} {body}");
    }
    let before = app.get_json("/movies").await;

    app.advance(MINUTE);
    app.upload_same(MATRIX).await;
    assert_eq!(job(&app).await["state"], "queued");
    app.accept(MATRIX, WORKER).await;
    app.complete(MATRIX, WORKER).await;

    assert_eq!(job(&app).await["state"], "done");
    assert_eq!(app.get_json("/movies").await, before);
}

#[tokio::test]
async fn a_transcoder_that_dies_on_the_same_file_again_has_its_job_restarted() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;
    app.advance(MINUTE);
    let etag = app.upload_same(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.worker_gone(WORKER).await;

    assert_eq!(job(&app).await["state"], "queued");
    assert_eq!(job(&app).await["attempt"], 2);
    assert_eq!(app.published_tasks(), [restart_task(&etag)]);
}

#[tokio::test]
async fn accepted_before_its_upload_event_runs_and_the_late_event_changes_nothing() {
    let app = TestApp::start().await;
    app.upload_without_event(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    let running = job(&app).await;
    assert_eq!(running["state"], "running");
    assert_eq!(running["worker"], WORKER);

    app.advance(MINUTE);
    app.redeliver_upload(MATRIX).await;
    assert_eq!(job(&app).await, running);

    // From here on it is a job like any other: the same file again is a new round.
    app.complete(MATRIX, WORKER).await;
    app.advance(MINUTE);
    app.upload_same(MATRIX).await;
    assert_eq!(job(&app).await["state"], "queued");
}

/// As every job from before upload times were kept.
#[tokio::test]
async fn the_same_file_again_is_a_new_round_for_a_done_job_that_never_saw_an_upload_event() {
    let app = TestApp::start().await;
    app.upload_without_event(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    app.complete(MATRIX, WORKER).await;

    app.advance(MINUTE);
    app.upload_same(MATRIX).await;

    assert_eq!(job(&app).await["state"], "queued");
}

// --- dead transcoders --------------------------------------------------------

#[tokio::test]
async fn a_workers_last_will_restarts_its_running_jobs_only() {
    let app = TestApp::start().await;
    let etag = app.upload(MATRIX).await;
    app.accept(MATRIX, "transcoder-1").await;
    app.upload(CLIP).await;
    app.accept(CLIP, "transcoder-2").await;

    app.worker_gone("transcoder-1").await;

    let job = job(&app).await;
    assert_eq!(job["state"], "queued");
    assert_eq!(job["worker"], Value::Null);
    assert_eq!(job["attempt"], 2);
    assert_eq!(job["restarts"], 1);
    assert_eq!(job["last_error"], "transcoder transcoder-1 is gone");
    assert_eq!(app.published_tasks(), [restart_task(&etag)]);
    let clip = app
        .get_json(&job_uri(&dodoglass_ids::task_id_from_key(CLIP)))
        .await;
    assert_eq!(clip["state"], "running");
    assert_eq!(clip["worker"], "transcoder-2");
}

#[tokio::test]
async fn the_same_last_will_twice_restarts_once() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.worker_gone(WORKER).await;
    app.worker_gone(WORKER).await;

    assert_eq!(app.published_tasks().len(), 1);
    assert_eq!(job(&app).await["restarts"], 1);
}

#[tokio::test]
async fn a_restarted_job_runs_on_another_worker_and_completes() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, "transcoder-1").await;
    app.worker_gone("transcoder-1").await;

    app.accept(MATRIX, "transcoder-2").await;
    app.complete(MATRIX, "transcoder-2").await;

    let job = job(&app).await;
    assert_eq!(job["state"], "done");
    assert_eq!(job["worker"], "transcoder-2");
    assert_eq!(app.get_json("/movies").await[0]["name"], "The Matrix");
}

#[tokio::test]
async fn a_restart_whose_input_is_gone_closes_the_job() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    app.remove_upload(MATRIX).await;

    app.worker_gone(WORKER).await;

    let job = job(&app).await;
    assert_eq!(job["state"], "closed");
    assert_eq!(job["last_error"], "the upload is no longer in ingest");
    assert_eq!(app.published_tasks(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_restart_whose_input_is_another_version_closes_the_job() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    // Replaced in ingest, but its event has not arrived (yet).
    app.put(&app.buckets.ingest, MATRIX, b"another version")
        .await;

    app.worker_gone(WORKER).await;

    let job = job(&app).await;
    assert_eq!(job["state"], "closed");
    assert_eq!(
        job["last_error"],
        "ingest holds another version of the upload"
    );
    assert_eq!(app.published_tasks(), Vec::<Value>::new());
}

#[tokio::test]
async fn a_registration_is_not_a_last_will() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.send(
        Source::Worker(WORKER.into()),
        br#"{"id":"transcoder-1","pid":1,"slots":2,"started_ms":1,"version":"0.1.0"}"#.to_vec(),
    )
    .await;

    assert_eq!(job(&app).await["state"], "running");
    assert!(app.published_tasks().is_empty());
}

// --- the job check: transcoders gone without a last will -----------------------

#[tokio::test]
async fn a_job_whose_transcoder_went_down_with_the_broker_is_restarted() {
    let app = TestApp::start().await;
    app.register("transcoder-1", 4).await;
    let etag = app.upload(MATRIX).await;
    app.accept(MATRIX, "transcoder-1").await;

    app.restart_broker().await;
    app.register("transcoder-2", 4).await;
    app.check_jobs_for(MINUTE).await;
    assert_eq!(job(&app).await["state"], "running"); // it may still come back
    app.check_jobs_for(MINUTE).await;

    let restarted = job(&app).await;
    assert_eq!(restarted["state"], "queued");
    assert_eq!(restarted["attempt"], 2);
    assert_eq!(restarted["last_error"], "transcoder transcoder-1 is gone");
    assert_eq!(app.published_tasks(), [restart_task(&etag)]);
}

#[tokio::test]
async fn a_transcoder_that_only_reconnects_keeps_its_job() {
    let app = TestApp::start().await;
    app.register(WORKER, 4).await;
    app.upload(MATRIX).await;
    app.advance(MINUTE);
    app.accept(MATRIX, WORKER).await;

    app.restart_broker().await;
    app.check_jobs_for(MINUTE).await;
    app.register(WORKER, 4).await;
    app.check_jobs_for(60 * MINUTE).await;

    assert_eq!(job(&app).await["state"], "running");
    assert!(app.published_tasks().is_empty());
}

#[tokio::test]
async fn after_an_asset_server_restart_only_jobs_of_missing_transcoders_are_restarted() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, "transcoder-1").await;
    app.upload(CLIP).await;
    app.accept(CLIP, "transcoder-2").await;

    let app = app.restart().await; // transcoder-1 died meanwhile, its last will got lost
    app.register("transcoder-2", 4).await;
    app.check_jobs_for(5 * MINUTE).await;

    assert_eq!(job(&app).await["attempt"], 2);
    let clip = job_uri(&dodoglass_ids::task_id_from_key(CLIP));
    assert_eq!(app.get_json(&clip).await["state"], "running");
}

#[tokio::test]
async fn a_new_process_under_the_same_name_does_not_back_the_old_ones_job() {
    let app = TestApp::start().await;
    app.register(WORKER, 4).await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.restart_broker().await;
    app.kill_silently(WORKER);
    app.advance(MINUTE);
    app.register(WORKER, 4).await;
    app.check_jobs().await;
    assert_eq!(job(&app).await["attempt"], 2);
    assert_eq!(app.published_tasks().len(), 1);

    app.advance(MINUTE);
    app.accept(MATRIX, WORKER).await;
    app.check_jobs_for(60 * MINUTE).await;
    assert_eq!(job(&app).await["state"], "running");
}

#[tokio::test]
async fn while_the_broker_is_away_nothing_is_decided() {
    let app = TestApp::start().await;
    app.register(WORKER, 4).await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    app.upload(CLIP).await;

    app.send(Source::Disconnected, Vec::new()).await;
    app.check_jobs_for(60 * MINUTE).await;

    assert_eq!(job(&app).await["state"], "running");
    assert!(app.published_tasks().is_empty());
}

// --- the job check: lost uploads ------------------------------------------------

#[tokio::test]
async fn an_upload_made_while_no_transcoder_runs_goes_out_once_one_registers() {
    let app = TestApp::start().await;
    let etag = app.upload(MATRIX).await;
    app.check_jobs_for(60 * MINUTE).await;
    assert!(app.published_tasks().is_empty()); // it would be lost again

    app.register(WORKER, 4).await;
    app.check_jobs_for(2 * MINUTE).await;

    assert_eq!(app.published_tasks()[0], restart_task(&etag));
    let queued = job(&app).await;
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["attempt"], 1); // not a failed attempt
    assert_eq!(queued["restarts"], 0);
    assert_eq!(queued["last_error"], Value::Null);
}

#[tokio::test]
async fn an_upload_whose_transcoder_died_before_accepted_goes_to_another() {
    let app = TestApp::start().await;
    app.register("transcoder-1", 4).await;
    app.register("transcoder-2", 4).await;
    let etag = app.upload(MATRIX).await;
    app.worker_gone("transcoder-1").await;

    app.check_jobs_for(MINUTE).await;

    assert_eq!(app.published_tasks(), [restart_task(&etag)]);
    app.accept(MATRIX, "transcoder-2").await;
    app.check_jobs_for(60 * MINUTE).await;
    assert_eq!(app.published_tasks().len(), 1);
}

#[tokio::test]
async fn an_upload_just_made_is_not_published_again() {
    let app = TestApp::start().await;
    app.register(WORKER, 4).await;
    app.advance(60 * MINUTE);
    app.upload(MATRIX).await;

    app.check_jobs().await;

    assert!(app.published_tasks().is_empty());
}

#[tokio::test]
async fn a_job_waiting_for_a_busy_transcoder_is_not_published_again() {
    let app = TestApp::start().await;
    app.register("transcoder-1", 1).await;
    app.register("transcoder-2", 1).await; // idle, but the broker may have chosen the other
    app.upload(CLIP).await;
    app.accept(CLIP, "transcoder-1").await;
    app.upload(MATRIX).await;
    app.check_jobs_for(60 * MINUTE).await;
    assert!(app.published_tasks().is_empty());

    // The busy one is done; the job it was holding up is about to start.
    app.complete(CLIP, "transcoder-1").await;
    app.check_jobs().await;
    assert!(app.published_tasks().is_empty());
    app.accept(MATRIX, "transcoder-1").await;
    app.check_jobs_for(60 * MINUTE).await;
    assert!(app.published_tasks().is_empty());
}

#[tokio::test]
async fn a_re_upload_waiting_for_the_transcoder_of_the_version_before_is_not_published_again() {
    let app = TestApp::start().await;
    app.register(WORKER, 1).await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.advance(MINUTE);
    let old = app.job_event(
        MATRIX,
        WORKER,
        json!({"event": "failed", "error": "replaced"}),
    );
    app.upload(MATRIX).await;
    assert_eq!(job(&app).await["worker"], Value::Null);
    app.check_jobs_for(60 * MINUTE).await;
    assert!(app.published_tasks().is_empty());

    // The old version's attempt ends, and the new upload never starts: it was lost.
    app.send_job_event(old).await;
    app.check_jobs().await;
    assert!(app.published_tasks().is_empty());
    app.check_jobs_for(MINUTE).await;
    assert_eq!(app.published_tasks().len(), 1);
}

#[tokio::test]
async fn a_lost_job_whose_upload_is_gone_is_closed() {
    let app = TestApp::start().await;
    app.register(WORKER, 4).await;
    app.upload(MATRIX).await;
    app.remove_upload(MATRIX).await;

    app.check_jobs_for(MINUTE).await;

    assert_eq!(job(&app).await["state"], "closed");
    assert!(app.published_tasks().is_empty());
}

#[tokio::test]
async fn broker_and_only_transcoder_down_together_the_job_waits_for_the_next_one() {
    let app = TestApp::start().await;
    app.register("transcoder-1", 4).await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, "transcoder-1").await;

    app.restart_broker().await;
    app.check_jobs_for(10 * MINUTE).await;
    assert_eq!(job(&app).await["state"], "queued");
    assert_eq!(job(&app).await["attempt"], 2);
    assert!(app.published_tasks().is_empty());

    app.register("transcoder-2", 4).await;
    app.check_jobs_for(2 * MINUTE).await;
    assert!(!app.published_tasks().is_empty());
    assert_eq!(job(&app).await["attempt"], 2);
}

// --- failed attempts ---------------------------------------------------------

#[tokio::test]
async fn a_failed_attempt_is_restarted() {
    let app = TestApp::start().await;
    let etag = app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    app.fail(MATRIX, WORKER, "no progress from ffmpeg for 300 s")
        .await;

    let job = job(&app).await;
    assert_eq!(job["state"], "queued");
    assert_eq!(job["attempt"], 2);
    assert_eq!(job["last_error"], "no progress from ffmpeg for 300 s");
    assert_eq!(app.published_tasks(), [restart_task(&etag)]);
}

#[tokio::test]
async fn the_third_failed_attempt_makes_it_failed_with_no_restart() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    for error in ["first", "second"] {
        app.accept(MATRIX, WORKER).await;
        app.fail(MATRIX, WORKER, error).await;
    }
    app.accept(MATRIX, "transcoder-2").await;
    app.worker_gone("transcoder-2").await; // a dead worker counts as an attempt too

    let job = job(&app).await;
    assert_eq!(job["state"], "failed");
    assert_eq!(job["attempt"], 3);
    assert_eq!(job["restarts"], 2);
    assert_eq!(job["last_error"], "transcoder transcoder-2 is gone");
    assert_eq!(app.published_tasks().len(), 2);
    assert_eq!(
        app.get_json("/admin/jobs?state=failed").await[0]["id"],
        MATRIX_ID
    );
}

#[tokio::test]
async fn a_failed_from_a_worker_that_no_longer_runs_the_job_changes_nothing() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, "transcoder-1").await;
    app.fail(MATRIX, "transcoder-1", "boom").await;
    app.accept(MATRIX, "transcoder-2").await;
    let running = job(&app).await;

    app.fail(MATRIX, "transcoder-1", "boom").await; // delivered again

    assert_eq!(job(&app).await, running);
    assert_eq!(app.published_tasks().len(), 1);
}

#[tokio::test]
async fn an_admin_restarts_a_failed_job_with_a_new_round_of_attempts() {
    let app = TestApp::start().await;
    let etag = app.upload(MATRIX).await;
    for _ in 0..3 {
        app.accept(MATRIX, WORKER).await;
        app.fail(MATRIX, WORKER, "boom").await;
    }
    assert_eq!(job(&app).await["state"], "failed");

    let (status, body) = app
        .send_json(
            "POST",
            &format!("{}/restart", job_uri(MATRIX_ID)),
            json!({}),
        )
        .await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "queued");
    assert_eq!(body["attempt"], 1);
    assert_eq!(body["restarts"], 3);
    assert_eq!(app.published_tasks().len(), 3);
    assert_eq!(app.published_tasks()[2], restart_task(&etag));
    // And the new round has three attempts again.
    app.accept(MATRIX, WORKER).await;
    app.fail(MATRIX, WORKER, "boom").await;
    assert_eq!(job(&app).await["state"], "queued");
}

#[tokio::test]
async fn an_admin_cannot_restart_a_running_or_done_job() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;
    let restart = format!("{}/restart", job_uri(MATRIX_ID));

    let (running, _) = app.send_json("POST", &restart, json!({})).await;
    app.complete(MATRIX, WORKER).await;
    let (done, _) = app.send_json("POST", &restart, json!({})).await;
    let (unknown, _) = app
        .send_json("POST", "/admin/jobs/nope-00000000/restart", json!({}))
        .await;

    assert_eq!((running.as_u16(), done.as_u16()), (409, 409));
    assert_eq!(unknown, 404);
    assert!(app.published_tasks().is_empty());
}

// --- failed for a job nobody has heard of ------------------------------------

#[tokio::test]
async fn failed_for_an_unknown_job_counts_as_its_first_attempt_once() {
    let app = TestApp::start().await;
    app.upload_without_event(MATRIX).await; // the asset server was away

    app.fail(MATRIX, WORKER, "boom").await;

    let restarted = job(&app).await;
    assert_eq!(restarted["key"], MATRIX);
    assert_eq!(restarted["state"], "queued");
    assert_eq!(restarted["attempt"], 2);
    assert_eq!(restarted["last_error"], "boom");
    assert_eq!(app.published_tasks().len(), 1);

    app.fail(MATRIX, WORKER, "boom").await; // the same message again
    assert_eq!(job(&app).await, restarted);
    assert_eq!(app.published_tasks().len(), 1);
}

#[tokio::test]
async fn failed_for_an_unknown_job_whose_upload_is_gone_closes_it() {
    let app = TestApp::start().await;
    app.upload_without_event(MATRIX).await;
    app.remove_upload(MATRIX).await;

    app.fail(MATRIX, WORKER, "boom").await;

    let job = job(&app).await;
    assert_eq!(job["state"], "closed");
    assert_eq!(job["last_error"], "the upload is no longer in ingest");
    assert!(app.published_tasks().is_empty());
}

// --- the admin list ----------------------------------------------------------

#[tokio::test]
async fn jobs_are_listed_and_filtered_by_state() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;
    app.upload(CLIP).await;

    let all = app.get_json("/admin/jobs").await;
    let queued = app.get_json("/admin/jobs?state=queued,running").await;
    let (bad, _) = app.get("/admin/jobs?state=processing").await;

    assert_eq!(all.as_array().unwrap().len(), 2);
    assert_eq!(queued.as_array().unwrap().len(), 1);
    assert_eq!(queued[0]["key"], CLIP);
    assert_eq!(bad, 400);
    assert_eq!(app.get("/admin/jobs/nope-00000000").await.0, 404);
}

#[tokio::test]
async fn viewers_never_see_jobs() {
    let app = TestApp::start().await;

    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    assert_eq!(app.get_json("/movies").await, json!([]));
}

#[tokio::test]
async fn jobs_survive_a_restart_of_the_asset_server() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, WORKER).await;

    let app = app.restart().await;
    app.worker_gone(WORKER).await;

    assert_eq!(job(&app).await["state"], "queued");
    assert_eq!(app.published_tasks().len(), 1);
}

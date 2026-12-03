//! How a Media file gets into the catalogue (ADR 0008): when its Transcode
//! job is Done (`completed` on `dodoglass/jobs`), it is placed as Ready from
//! its upload path (ADR 0003). The reconcile never places anything.

mod common;

use common::TestApp;
use serde_json::json;

const MATRIX: &str = "movies/The Matrix (1999)/matrix.mkv";
/// The task id of `MATRIX` (ADR 0004).
const MATRIX_ID: &str = "movies_The_Matrix__1999__matrix-48c3476c";

#[tokio::test]
async fn a_completed_job_for_a_movie_path_lists_the_movie_with_a_ready_media_file() {
    let app = TestApp::start().await;

    app.finish_transcode(MATRIX).await;

    assert_eq!(
        app.get_json("/movies").await,
        json!([{
            "id": 1,
            "name": "The Matrix",
            "year": 1999,
            "rating": null,
            "votes": null,
            "rating_updated_at": null,
            "media_files": [{
                "id": MATRIX_ID,
                "label": "matrix",
                "default": true,
                "manifests": {
                    "hls": format!("final/{MATRIX_ID}/hls/master.m3u8"),
                    "dash": format!("final/{MATRIX_ID}/dash/manifest.mpd"),
                },
            }],
        }])
    );
}

#[tokio::test]
async fn a_completed_job_for_an_episode_path_lists_its_show_season_and_episode() {
    let app = TestApp::start().await;

    app.finish_transcode("shows/Breaking Bad (2008)/Season 01/S01E02.mkv")
        .await;

    let shows = app.get_json("/shows").await;
    assert_eq!(shows[0]["name"], "Breaking Bad");
    let show = shows[0]["id"].as_i64().unwrap();
    let seasons = app.get_json(&format!("/shows/{show}/seasons")).await;
    assert_eq!(seasons[0]["number"], 1);
    let episodes = app
        .get_json(&format!("/shows/{show}/seasons/1/episodes"))
        .await;
    assert_eq!(episodes[0]["number"], 2);
    assert_eq!(episodes[0]["media_files"][0]["label"], "S01E02");
    assert_eq!(episodes[0]["media_files"][0]["default"], true);
}

#[tokio::test]
async fn a_completed_job_for_a_path_that_does_not_fit_makes_a_ready_unassigned_media_file() {
    let app = TestApp::start().await;

    app.finish_transcode("misc/clip.mp4").await;

    let unassigned = app.get_json("/admin/unassigned-media-files").await;
    assert_eq!(unassigned[0]["path"], "misc/clip.mp4");
    assert_eq!(unassigned[0]["state"], "ready");
}

#[tokio::test]
async fn an_output_in_final_without_a_completed_job_is_never_placed() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    app.accept(MATRIX, common::WORKER).await;
    for file in ["hls/master.m3u8", "dash/manifest.mpd"] {
        app.put(&app.buckets.final_, &format!("{MATRIX_ID}/{file}"), b"m")
            .await;
    }

    app.reconcile().await;
    let app = app.restart().await;

    assert_eq!(app.get_json("/movies").await, json!([]));
}

#[tokio::test]
async fn a_completed_job_whose_task_id_does_not_fit_its_key_places_nothing() {
    let app = TestApp::start().await;
    app.upload(MATRIX).await;
    let mut completed = app.job_event(
        MATRIX,
        common::WORKER,
        json!({"event": "completed", "manifests": {"hls": "copied-folder/hls/master.m3u8"}}),
    );
    completed["task"] = json!("copied-folder");

    app.send_job_event(completed).await;

    assert_eq!(app.get_json("/movies").await, json!([]));
}

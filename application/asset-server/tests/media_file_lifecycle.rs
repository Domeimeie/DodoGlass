//! The Media file lifecycle: Ready once its Transcode job is Done, Missing
//! while the reconcile finds its manifests gone from `final`, Ready again once
//! they are back (ADR 0008).
//!
//! Missing Media files are not in the read API; their state is read from
//! `GET /admin/media-files/<id>`.

mod common;

use std::time::Duration;

use common::TestApp;
use serde_json::json;

const MATRIX: &str = "movies/The Matrix (1999)/matrix.mkv";
/// The task id of `MATRIX` (ADR 0004).
const MATRIX_ID: &str = "movies_The_Matrix__1999__matrix-48c3476c";

const HOUR: Duration = Duration::from_secs(3600);

fn status_uri() -> String {
    format!("/admin/media-files/{MATRIX_ID}")
}

#[tokio::test]
async fn a_finished_transcode_has_a_ready_admin_status() {
    let app = TestApp::start().await;

    app.finish_transcode(MATRIX).await;

    assert_eq!(
        app.get_json(&status_uri()).await,
        json!({
            "id": MATRIX_ID,
            "key": MATRIX,
            "label": "matrix",
            "state": "ready",
        })
    );
}

// --- Missing ----------------------------------------------------------------

#[tokio::test]
async fn a_ready_media_file_whose_output_disappears_is_missing_until_it_comes_back() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;

    app.delete_prefix(&app.buckets.final_, MATRIX_ID).await;
    app.reconcile().await;
    assert_eq!(app.get_json(&status_uri()).await["state"], "missing");
    assert_eq!(app.get_json("/movies").await, json!([]));

    app.finish_transcode(MATRIX).await;
    assert_eq!(app.get_json(&status_uri()).await["state"], "ready");
    let movies = app.get_json("/movies").await;
    assert_eq!(movies[0]["media_files"][0]["id"], MATRIX_ID);
}

#[tokio::test]
async fn a_re_upload_is_missing_while_transcoded_and_keeps_its_label() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;
    app.send_json("PATCH", &status_uri(), json!({ "label": "1080p" }))
        .await;

    app.start_retranscode(MATRIX).await;
    app.reconcile().await;
    assert_eq!(app.get_json(&status_uri()).await["state"], "missing");

    app.finish_transcode(MATRIX).await;
    let status = app.get_json(&status_uri()).await;
    assert_eq!(status["state"], "ready");
    assert_eq!(status["label"], "1080p");
}

#[tokio::test]
async fn a_missing_media_file_is_ready_again_once_its_output_is_back() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;
    app.lose_output(MATRIX).await;
    assert_eq!(app.get_json(&status_uri()).await["state"], "missing");

    for file in ["hls/master.m3u8", "dash/manifest.mpd"] {
        app.put(&app.buckets.final_, &format!("{MATRIX_ID}/{file}"), b"m")
            .await;
    }
    app.reconcile().await;

    assert_eq!(app.get_json(&status_uri()).await["state"], "ready");
}

#[tokio::test]
async fn one_manifest_gone_is_enough_for_missing() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;

    app.delete_prefix(&app.buckets.final_, &format!("{MATRIX_ID}/dash/"))
        .await;
    app.reconcile().await;

    assert_eq!(app.get_json(&status_uri()).await["state"], "missing");
}

#[tokio::test]
async fn a_missing_media_file_is_never_deleted() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;
    app.delete_prefix(&app.buckets.final_, MATRIX_ID).await;

    app.advance(30 * 24 * HOUR);
    app.reconcile().await;
    let app = app.restart().await;

    assert_eq!(app.get_json(&status_uri()).await["state"], "missing");
}

#[tokio::test]
async fn an_unknown_media_file_has_no_admin_status() {
    let app = TestApp::start().await;

    let (status, _) = app.get(&status_uri()).await;

    assert_eq!(status, 404);
}

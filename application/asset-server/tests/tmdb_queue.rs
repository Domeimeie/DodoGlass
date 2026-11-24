//! One prioritised queue for all TMDB requests (ADR 0007): new entries
//! first, then due retries, then Ratings; first in, first out within each;
//! one job per entry; one rate limiter for every request. Tests drain the
//! queue with `drain_tmdb_queue()` and read the order of the requests from
//! the fake TMDB; the limiter's waits move the fake clock.

mod common;

use std::time::Duration;

use asset_server::ports::tmdb::MovieDetails;
use axum::http::StatusCode;
use common::TestApp;
use common::tmdb::{movie, rated};
use serde_json::json;

const DAY: Duration = Duration::from_secs(24 * 3600);

const MATRIX: &str = "movies/The Matrix (1999)/matrix.mkv";
const ALIEN: &str = "movies/Alien (1979)/alien.mkv";
const HEAT: &str = "movies/Heat (1995)/heat.mkv";

/// One request at a time, so that the order of the requests is the order of
/// the jobs.
async fn one_at_a_time() -> TestApp {
    TestApp::start_with(|config| config.tmdb_concurrency = 1).await
}

fn add_movies(app: &TestApp) {
    app.tmdb.add_movie(movie(603, "The Matrix", 1999));
    app.tmdb.add_movie(movie(348, "Alien", 1979));
    app.tmdb.add_movie(movie(949, "Heat", 1995));
}

#[tokio::test]
async fn new_entries_are_looked_up_in_arrival_order() {
    let app = one_at_a_time().await;
    add_movies(&app);
    app.finish_transcode(HEAT).await;
    app.finish_transcode(MATRIX).await;
    app.finish_transcode(ALIEN).await;

    app.drain_tmdb_queue().await;

    assert_eq!(
        app.tmdb.asked(),
        [
            "search_movie Heat",
            "movie 949",
            "search_movie The Matrix",
            "movie 603",
            "search_movie Alien",
            "movie 348",
        ]
    );
}

/// `count` Movies TMDB knows (ids 1..), each placed, matched and rated;
/// then 8 days pass, so that all their Ratings are stale.
async fn stale_library(app: &TestApp, count: i64) {
    for id in 1..=count {
        let name = format!("Film {id}");
        app.tmdb.add_movie(MovieDetails {
            rating: rated(7.0, 100),
            ..movie(id, &name, 2000)
        });
        app.finish_transcode(&format!("movies/{name} (2000)/film.mkv"))
            .await;
    }
    app.drain_tmdb_queue().await;
    app.advance(8 * DAY);
}

/// What was asked of TMDB after the first `before` requests.
fn asked_since(app: &TestApp, before: usize) -> Vec<String> {
    app.tmdb.asked().split_off(before)
}

#[tokio::test]
async fn a_new_movie_is_looked_up_before_any_queued_rating() {
    let app = one_at_a_time().await;
    stale_library(&app, 5).await;
    app.sweep_ratings().await;
    app.tmdb.add_movie(movie(949, "Heat", 1995));
    let before = app.tmdb.requests().len();

    app.finish_transcode(HEAT).await;
    app.drain_tmdb_queue().await;

    assert_eq!(
        asked_since(&app, before),
        [
            "search_movie Heat",
            "movie 949",
            "movie 1",
            "movie 2",
            "movie 3",
            "movie 4",
            "movie 5"
        ]
    );
}

#[tokio::test]
async fn a_queued_rating_of_a_movie_placed_again_is_fetched_once() {
    let app = TestApp::start().await;
    stale_library(&app, 1).await;
    app.sweep_ratings().await;
    let before = app.tmdb.requests().len();

    // A second Media file for the same Movie: queued as new as well.
    app.finish_transcode("movies/Film 1 (2000)/film-directors-cut.mkv")
        .await;
    app.drain_tmdb_queue().await;

    assert_eq!(asked_since(&app, before), ["movie 1"]);
}

#[tokio::test]
async fn a_queued_rating_is_not_fetched_again_after_a_refresh() {
    let app = TestApp::start().await;
    stale_library(&app, 1).await;
    app.sweep_ratings().await;
    let id = app.get_json("/movies").await[0]["id"].clone();
    app.tmdb.add_movie(MovieDetails {
        rating: rated(7.5, 200),
        ..movie(1, "Film 1", 2000)
    });
    let before = app.tmdb.requests().len();

    let (status, body) = app
        .send_json("POST", &format!("/admin/movies/{id}/refresh"), json!({}))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    app.drain_tmdb_queue().await;

    // The refresh's request only: it brought the Rating along.
    assert_eq!(asked_since(&app, before), ["movie 1"]);
    assert_eq!(app.get_json("/movies").await[0]["rating"], json!(7.5));
}

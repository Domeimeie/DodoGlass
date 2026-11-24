//! One prioritised queue for all TMDB requests (ADR 0007): new entries
//! first, then due retries, then Ratings; first in, first out within each;
//! one job per entry; one rate limiter for every request. Tests drain the
//! queue with `drain_tmdb_queue()` and read the order of the requests from
//! the fake TMDB; the limiter's waits move the fake clock.

mod common;

use std::time::Duration;

use asset_server::ports::clock::Clock;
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

/// The most requests that started within any one second.
fn most_in_a_second(app: &TestApp) -> usize {
    let starts: Vec<i64> = app.tmdb.requests().iter().map(|r| r.at_ms).collect();
    starts
        .iter()
        .map(|from| {
            starts
                .iter()
                .filter(|at| (*from..*from + 1000).contains(*at))
                .count()
        })
        .max()
        .unwrap_or(0)
}

#[tokio::test]
async fn requests_stay_within_the_concurrency_and_the_rate() {
    let app = TestApp::start_with(|config| {
        config.tmdb_concurrency = 2;
        config.tmdb_rate = 5;
    })
    .await;
    let start = app.clock.now_ms();

    stale_library(&app, 12).await;

    let requests = app.tmdb.requests();
    assert_eq!(requests.len(), 24, "a search and the details per Movie");
    assert_eq!(app.tmdb.max_in_flight(), 2, "two at once, never more");
    assert_eq!(most_in_a_second(&app), 5);
    // 24 requests at 5 a second: the last starts after 4 seconds (of the
    // fake clock: the limiter's waits move it).
    assert_eq!(requests[23].at_ms - start, 4000);
    assert_eq!(app.get_json("/movies").await.as_array().unwrap().len(), 12);
    assert!(
        app.get_json("/movies").await[11]["tmdb_id"].is_number(),
        "all matched"
    );
}

#[tokio::test]
async fn by_default_at_most_four_requests_are_in_flight_and_twenty_a_second() {
    let app = TestApp::start().await;

    stale_library(&app, 30).await;

    assert_eq!(app.tmdb.requests().len(), 60);
    let most = app.tmdb.max_in_flight();
    assert!((2..=4).contains(&most), "{most} in flight");
    assert_eq!(most_in_a_second(&app), 20);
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

/// `(what, ms after start)` of every request.
fn timeline(app: &TestApp, start: i64) -> Vec<(String, i64)> {
    let requests = app.tmdb.requests().into_iter();
    requests.map(|r| (r.what, r.at_ms - start)).collect()
}

#[tokio::test]
async fn a_429_pauses_every_request_for_its_retry_after_and_the_job_is_retried() {
    let app = one_at_a_time().await;
    add_movies(&app);
    let start = app.clock.now_ms();
    app.tmdb.rate_limit_next(Some(Duration::from_secs(30)));

    app.finish_transcode(MATRIX).await;
    app.finish_transcode(ALIEN).await;
    app.drain_tmdb_queue().await;

    // Nothing for 30 s; then the next new entry, then The Matrix again as a
    // retry.
    let at = |s: i64| s * 1000;
    assert_eq!(
        timeline(&app, start),
        [
            ("search_movie The Matrix".into(), 0),
            ("search_movie Alien".into(), at(30)),
            ("movie 348".into(), at(30)),
            ("search_movie The Matrix".into(), at(30)),
            ("movie 603".into(), at(30)),
        ]
    );
    let movies = app.get_json("/movies").await;
    let tmdb_ids: Vec<_> = movies
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["tmdb_id"].clone())
        .collect();
    assert_eq!(
        tmdb_ids,
        [json!(348), json!(603)],
        "Alien, The Matrix: both matched"
    );
    assert_eq!(
        app.get_json("/admin/needs-review").await,
        json!({ "movies": [], "shows": [] })
    );
}

#[tokio::test]
async fn a_429_without_retry_after_pauses_for_ten_seconds() {
    let app = TestApp::start().await;
    add_movies(&app);
    let start = app.clock.now_ms();
    app.tmdb.rate_limit_next(None);

    app.finish_transcode(HEAT).await;
    app.drain_tmdb_queue().await;

    assert_eq!(
        timeline(&app, start),
        [
            ("search_movie Heat".into(), 0),
            ("search_movie Heat".into(), 10_000),
            ("movie 949".into(), 10_000),
        ]
    );
    assert_eq!(app.get_json("/movies").await[0]["tmdb_id"], json!(949));
}

#[tokio::test]
async fn a_rating_rate_limited_is_fetched_after_the_pause() {
    let app = TestApp::start().await;
    stale_library(&app, 1).await;
    app.tmdb.add_movie(MovieDetails {
        rating: rated(9.0, 300),
        ..movie(1, "Film 1", 2000)
    });
    app.sweep_ratings().await;
    let before = app.tmdb.requests().len();
    let start = app.clock.now_ms();
    app.tmdb.rate_limit_next(Some(Duration::from_secs(5)));

    app.drain_tmdb_queue().await;

    let since: Vec<_> = timeline(&app, start).split_off(before);
    assert_eq!(since, [("movie 1".into(), 0), ("movie 1".into(), 5000)]);
    assert_eq!(app.get_json("/movies").await[0]["rating"], json!(9.0));
}

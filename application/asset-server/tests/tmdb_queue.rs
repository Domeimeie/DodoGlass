//! One prioritised queue for all TMDB requests (ADR 0007): new entries
//! first, then due retries, then Ratings; first in, first out within each;
//! one job per entry; one rate limiter for every request. Tests drain the
//! queue with `drain_tmdb_queue()` and read the order of the requests from
//! the fake TMDB; the limiter's waits move the fake clock.

mod common;

use common::TestApp;
use common::tmdb::movie;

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

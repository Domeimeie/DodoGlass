//! Admin API: listing Hidden Movies, Shows, Seasons and Episodes, with the ids
//! their `DELETE /admin/...` paths take.

mod common;

use common::TestApp;
use serde_json::{Value, json};

const MATRIX: &str = "movies/The Matrix (1999)/matrix.mkv";
const INCEPTION: &str = "movies/Inception (2010)/inception.mkv";

/// The id of the listed entry called `name` in `GET <list>`.
async fn id_of(app: &TestApp, list: &str, name: &str) -> Value {
    let entries = app.get_json(list).await;
    let entry = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == name);
    entry.unwrap_or_else(|| panic!("{name} in {list}"))["id"].clone()
}

#[tokio::test]
async fn nothing_is_hidden_in_an_empty_catalogue() {
    let app = TestApp::start().await;

    assert_eq!(
        app.get_json("/admin/hidden").await,
        json!({ "movies": [], "shows": [], "seasons": [], "episodes": [] })
    );
}

#[tokio::test]
async fn a_movie_without_a_ready_media_file_is_listed_as_hidden() {
    let app = TestApp::start().await;
    app.finish_transcode(MATRIX).await;
    app.finish_transcode(INCEPTION).await;
    let matrix = id_of(&app, "/movies", "The Matrix").await;

    app.lose_output(MATRIX).await;

    assert_eq!(
        app.get_json("/admin/hidden").await["movies"],
        json!([{ "id": matrix, "name": "The Matrix", "year": 1999 }])
    );
}

const PILOT: &str = "shows/Breaking Bad (2008)/Season 01/S01E01.mkv";
const PILOT_2: &str = "shows/Breaking Bad (2008)/Season 01/S01E02.mkv";
const SEASON_2: &str = "shows/Breaking Bad (2008)/Season 02/S02E01.mkv";
const WIRE: &str = "shows/The Wire (2002)/Season 01/S01E01.mkv";

#[tokio::test]
async fn shows_seasons_and_episodes_without_a_ready_media_file_are_listed_as_hidden() {
    let app = TestApp::start().await;
    for key in [PILOT, PILOT_2, SEASON_2, WIRE] {
        app.finish_transcode(key).await;
    }
    let breaking_bad = id_of(&app, "/shows", "Breaking Bad").await;
    let wire = id_of(&app, "/shows", "The Wire").await;

    for key in [PILOT_2, SEASON_2, WIRE] {
        app.lose_output(key).await;
    }

    let hidden = app.get_json("/admin/hidden").await;
    assert_eq!(hidden["movies"], json!([]));
    assert_eq!(
        hidden["shows"],
        json!([{ "id": wire, "name": "The Wire", "year": 2002 }])
    );
    assert_eq!(
        hidden["seasons"],
        json!([
            { "show": breaking_bad, "show_name": "Breaking Bad", "number": 2, "name": "Season 2" },
            { "show": wire, "show_name": "The Wire", "number": 1, "name": "Season 1" },
        ])
    );
    assert_eq!(
        hidden["episodes"],
        json!([
            { "show": breaking_bad, "show_name": "Breaking Bad", "season": 1, "number": 2, "name": "Episode 2" },
            { "show": breaking_bad, "show_name": "Breaking Bad", "season": 2, "number": 1, "name": "Episode 1" },
            { "show": wire, "show_name": "The Wire", "season": 1, "number": 1, "name": "Episode 1" },
        ])
    );
}

#[tokio::test]
async fn a_listed_hidden_entry_can_be_deleted_by_its_ids() {
    let app = TestApp::start().await;
    app.finish_transcode(PILOT).await;
    app.finish_transcode(SEASON_2).await;
    app.lose_output(SEASON_2).await;

    let season = app.get_json("/admin/hidden").await["seasons"][0].clone();
    let uri = format!(
        "/admin/shows/{}/seasons/{}",
        season["show"], season["number"]
    );
    let (status, _) = app.send_json("DELETE", &uri, Value::Null).await;

    assert_eq!(status, 204);
    assert_eq!(
        app.get_json("/admin/hidden").await,
        json!({ "movies": [], "shows": [], "seasons": [], "episodes": [] })
    );
}

//! The database itself refuses a Media file that belongs to both a Movie and
//! an Episode (a CHECK on `media_file`). The catalogue never writes one, so
//! this goes below the HTTP API: the real migrations, then plain SQL.

use asset_server::db::Db;
use diesel::RunQueryDsl;
use diesel::connection::SimpleConnection;
use diesel::sql_query;

/// A database with the real migrations, one Movie (id 1) and one Episode
/// (id 1).
async fn database_with_a_movie_and_an_episode() -> Db {
    let db = Db::open("file:media-file-owner?mode=memory").unwrap();
    db.run(|conn| {
        conn.batch_execute(
            "INSERT INTO movie (id, folder_name, folder_year, name, year)
                 VALUES (1, 'The Matrix', 1999, 'The Matrix', 1999);
             INSERT INTO show (id, folder_name, folder_year, name, year)
                 VALUES (1, 'Breaking Bad', 2008, 'Breaking Bad', 2008);
             INSERT INTO season (id, show_id, number) VALUES (1, 1, 1);
             INSERT INTO episode (id, season_id, number) VALUES (1, 1, 1);",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    db
}

async fn insert_media_file(db: &Db, id: &str, movie: &str, episode: &str) -> anyhow::Result<()> {
    let insert = format!(
        "INSERT INTO media_file
             (id, source_key, movie_id, episode_id, label, state, state_since_ms, created_ms)
         VALUES ('{id}', '{id}.mkv', {movie}, {episode}, '{id}', 'ready', 0, 0)"
    );
    db.run(move |conn| {
        sql_query(insert).execute(conn)?;
        Ok(())
    })
    .await
}

#[tokio::test]
async fn a_media_file_cannot_belong_to_both_a_movie_and_an_episode() {
    let db = database_with_a_movie_and_an_episode().await;

    let both = insert_media_file(&db, "both", "1", "1").await;

    let error = both.expect_err("refused").to_string();
    assert!(error.contains("CHECK constraint failed"), "{error}");
}

#[tokio::test]
async fn a_media_file_belongs_to_a_movie_an_episode_or_nothing() {
    let db = database_with_a_movie_and_an_episode().await;

    insert_media_file(&db, "movie", "1", "NULL").await.unwrap();
    insert_media_file(&db, "episode", "NULL", "1")
        .await
        .unwrap();
    insert_media_file(&db, "unassigned", "NULL", "NULL")
        .await
        .unwrap();
}

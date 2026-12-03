//! Which entries are Hidden, for the admin: Movies, Shows, Seasons and
//! Episodes without a Ready Media file (below them), with the ids and numbers
//! deleting them takes.

use std::collections::HashSet;

use anyhow::Result;
use diesel::dsl::{exists, not};
use diesel::prelude::*;
use serde::Serialize;
use utoipa::ToSchema;

use super::Catalogue;
use super::media_files::READY;
use super::schema::{episode, media_file, movie, season, show};
use super::show_metadata;
use super::shows::{episode_name, season_name};

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HiddenEntries {
    pub movies: Vec<HiddenTitle>,
    pub shows: Vec<HiddenTitle>,
    pub seasons: Vec<HiddenSeason>,
    pub episodes: Vec<HiddenEpisode>,
}

/// A Hidden Movie or Show.
#[derive(Debug, Clone, Serialize, Queryable, ToSchema)]
pub struct HiddenTitle {
    pub id: i32,
    pub name: String,
    pub year: i32,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HiddenSeason {
    pub show: i32,
    pub show_name: String,
    pub number: i32,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct HiddenEpisode {
    pub show: i32,
    pub show_name: String,
    pub season: i32,
    pub number: i32,
    pub name: String,
}

impl Catalogue {
    /// Every Hidden entry, by name and number.
    pub async fn hidden_entries(&self) -> Result<HiddenEntries> {
        self.db
            .run(|conn| {
                let ready = media_file::table
                    .filter(media_file::movie_id.eq(movie::id.nullable()))
                    .filter(media_file::state.eq(READY));
                let movies = movie::table
                    .filter(not(exists(ready)))
                    .select((movie::id, movie::name, movie::year))
                    .order((movie::name.asc(), movie::year.asc(), movie::id.asc()))
                    .load(conn)?;
                let (shows, seasons, episodes) = hidden_in_shows(conn)?;
                Ok(HiddenEntries {
                    movies,
                    shows,
                    seasons,
                    episodes,
                })
            })
            .await
    }
}

/// The Hidden Shows, Seasons and Episodes, by Show name, then by number: an
/// Episode without a Ready Media file, a Season without an Episode that has
/// one, a Show without such a Season.
fn hidden_in_shows(
    conn: &mut SqliteConnection,
) -> Result<(Vec<HiddenTitle>, Vec<HiddenSeason>, Vec<HiddenEpisode>)> {
    let shows: Vec<HiddenTitle> = show::table
        .select((show::id, show::name, show::year))
        .order((show::name.asc(), show::year.asc(), show::id.asc()))
        .load(conn)?;
    let seasons: Vec<(i32, i32, i32)> = season::table
        .select((season::id, season::show_id, season::number))
        .order(season::number.asc())
        .load(conn)?;
    let episodes: Vec<(i32, i32, i32)> = episode::table
        .select((episode::id, episode::season_id, episode::number))
        .order(episode::number.asc())
        .load(conn)?;
    let ready: HashSet<i32> = media_file::table
        .filter(media_file::state.eq(READY))
        .select(media_file::episode_id)
        .load::<Option<i32>>(conn)?
        .into_iter()
        .flatten()
        .collect();
    let season_ids: Vec<i32> = seasons.iter().map(|(id, ..)| *id).collect();
    let season_names = show_metadata::season_rows(conn, &season_ids)?;
    let episode_ids: Vec<i32> = episodes.iter().map(|(id, ..)| *id).collect();
    let episode_names = show_metadata::episode_rows(conn, &episode_ids)?;

    let (mut hidden_shows, mut hidden_seasons, mut hidden_episodes) = (vec![], vec![], vec![]);
    for show in shows {
        let mut show_visible = false;
        for &(season_id, _, season) in seasons.iter().filter(|(_, s, _)| *s == show.id) {
            let mut season_visible = false;
            for &(episode_id, _, number) in episodes.iter().filter(|(_, s, _)| *s == season_id) {
                if ready.contains(&episode_id) {
                    season_visible = true;
                    continue;
                }
                let name = episode_names
                    .iter()
                    .find(|m| m.episode_id == episode_id)
                    .and_then(|m| m.name.clone());
                hidden_episodes.push(HiddenEpisode {
                    show: show.id,
                    show_name: show.name.clone(),
                    season,
                    number,
                    name: name.unwrap_or_else(|| episode_name(number)),
                });
            }
            if season_visible {
                show_visible = true;
                continue;
            }
            let name = season_names
                .iter()
                .find(|m| m.season_id == season_id)
                .and_then(|m| m.name.clone());
            hidden_seasons.push(HiddenSeason {
                show: show.id,
                show_name: show.name.clone(),
                number: season,
                name: name.unwrap_or_else(|| season_name(season)),
            });
        }
        if !show_visible {
            hidden_shows.push(show);
        }
    }
    Ok((hidden_shows, hidden_seasons, hidden_episodes))
}

//! What the TMDB queue reads from the catalogue: which entries still need a
//! lookup (new ones, and those waiting for a retry), and whether one entry
//! is due now. The catalogue is the source of truth; the queue only orders
//! the work (ADR 0007).
//!
//! A Movie or Show without a metadata row has not been looked up yet (new);
//! one in `retrying` is due again from its `retry_at_ms`. Seasons and
//! Episodes are the same, but only once their Show has a Match: until then
//! they are not looked up at all.

use anyhow::Result;
use diesel::prelude::*;

use super::Catalogue;
use super::match_state::MatchState;
use super::metadata::LookupDue;
use super::schema::{
    episode, episode_metadata, movie, movie_metadata, season, season_metadata, show, show_metadata,
};
use super::show_metadata::{Part, PartLookupDue};

/// A Movie, Show, Season or Episode, by its id: what one TMDB job is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryId {
    Movie(i32),
    Show(i32),
    Season(i32),
    Episode(i32),
}

/// An entry that needs a lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingLookup {
    pub entry: EntryId,
    /// `None`: new, never looked up. Otherwise TMDB was unavailable and it is
    /// looked up again from this time on (ms).
    pub retry_at_ms: Option<i64>,
}

/// `(attempts, retry_at_ms)` of a metadata row, both `None` without one, as
/// [`PendingLookup::retry_at_ms`].
fn retry_at(attempts: Option<i32>, retry_at_ms: Option<i64>) -> Option<i64> {
    attempts.map(|_| retry_at_ms.unwrap_or(0))
}

/// `(id, folder name, folder year, lookup attempts, retry_at_ms)` of a Movie
/// or Show and its metadata row, if any.
type FolderRow = (i32, String, i32, Option<i32>, Option<i64>);

fn is_due(retry_at_ms: Option<i64>, now: i64) -> bool {
    retry_at_ms.is_none_or(|at| at <= now)
}

/// Movies (or the one Movie `only`) that are new or retrying, by id.
fn movies(conn: &mut SqliteConnection, only: Option<i32>) -> Result<Vec<(LookupDue, Option<i64>)>> {
    let mut query = movie::table
        .left_join(movie_metadata::table)
        .filter(
            movie_metadata::movie_id
                .is_null()
                .or(movie_metadata::match_state.eq(MatchState::Retrying)),
        )
        .order(movie::id.asc())
        .select((
            movie::id,
            movie::folder_name,
            movie::folder_year,
            movie_metadata::lookup_attempts.nullable(),
            movie_metadata::retry_at_ms.nullable(),
        ))
        .into_boxed();
    if let Some(id) = only {
        query = query.filter(movie::id.eq(id));
    }
    let rows: Vec<FolderRow> = query.load(conn)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, year, attempts, at)| {
            let due = LookupDue {
                id,
                name,
                year,
                failed_attempts: attempts.unwrap_or(0),
            };
            (due, retry_at(attempts, at))
        })
        .collect())
}

/// As [`movies`], for Shows.
fn shows(conn: &mut SqliteConnection, only: Option<i32>) -> Result<Vec<(LookupDue, Option<i64>)>> {
    let mut query = show::table
        .left_join(show_metadata::table)
        .filter(
            show_metadata::show_id
                .is_null()
                .or(show_metadata::match_state.eq(MatchState::Retrying)),
        )
        .order(show::id.asc())
        .select((
            show::id,
            show::folder_name,
            show::folder_year,
            show_metadata::lookup_attempts.nullable(),
            show_metadata::retry_at_ms.nullable(),
        ))
        .into_boxed();
    if let Some(id) = only {
        query = query.filter(show::id.eq(id));
    }
    let rows: Vec<FolderRow> = query.load(conn)?;
    Ok(rows
        .into_iter()
        .map(|(id, name, year, attempts, at)| {
            let due = LookupDue {
                id,
                name,
                year,
                failed_attempts: attempts.unwrap_or(0),
            };
            (due, retry_at(attempts, at))
        })
        .collect())
}

/// Which Seasons and Episodes to read.
#[derive(Clone, Copy)]
enum Parts {
    All,
    OfShow(i32),
    Season(i32),
    Episode(i32),
}

/// Seasons of matched Shows that are new or retrying, by id.
fn seasons(conn: &mut SqliteConnection, of: Parts) -> Result<Vec<(PartLookupDue, Option<i64>)>> {
    let mut query = season::table
        .inner_join(show::table.inner_join(show_metadata::table))
        .left_join(season_metadata::table)
        .filter(show_metadata::match_state.eq(MatchState::Matched))
        .filter(
            season_metadata::season_id
                .is_null()
                .or(season_metadata::match_state.eq(MatchState::Retrying)),
        )
        .order(season::id.asc())
        .select((
            season::id,
            season::show_id,
            season::number,
            show_metadata::tmdb_id,
            season_metadata::lookup_attempts.nullable(),
            season_metadata::retry_at_ms.nullable(),
        ))
        .into_boxed();
    match of {
        Parts::All => {}
        Parts::OfShow(show_id) => query = query.filter(season::show_id.eq(show_id)),
        Parts::Season(id) => query = query.filter(season::id.eq(id)),
        Parts::Episode(_) => return Ok(Vec::new()),
    }
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i32, i32, i32, Option<i64>, Option<i32>, Option<i64>)> = query.load(conn)?;
    Ok(rows
        .into_iter()
        .filter_map(|(season_id, show_id, number, tmdb, attempts, at)| {
            let due = PartLookupDue {
                part: Part::Season { season_id },
                show_id,
                show_tmdb_id: tmdb?,
                season: number,
                failed_attempts: attempts.unwrap_or(0),
            };
            Some((due, retry_at(attempts, at)))
        })
        .collect())
}

/// As [`seasons`], for Episodes.
fn episodes(conn: &mut SqliteConnection, of: Parts) -> Result<Vec<(PartLookupDue, Option<i64>)>> {
    let mut query = episode::table
        .inner_join(season::table.inner_join(show::table.inner_join(show_metadata::table)))
        .left_join(episode_metadata::table)
        .filter(show_metadata::match_state.eq(MatchState::Matched))
        .filter(
            episode_metadata::episode_id
                .is_null()
                .or(episode_metadata::match_state.eq(MatchState::Retrying)),
        )
        .order(episode::id.asc())
        .select((
            episode::id,
            episode::number,
            season::show_id,
            season::number,
            show_metadata::tmdb_id,
            episode_metadata::lookup_attempts.nullable(),
            episode_metadata::retry_at_ms.nullable(),
        ))
        .into_boxed();
    match of {
        Parts::All => {}
        Parts::OfShow(show_id) => query = query.filter(season::show_id.eq(show_id)),
        Parts::Season(_) => return Ok(Vec::new()),
        Parts::Episode(id) => query = query.filter(episode::id.eq(id)),
    }
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i32, i32, i32, i32, Option<i64>, Option<i32>, Option<i64>)> =
        query.load(conn)?;
    Ok(rows
        .into_iter()
        .filter_map(
            |(episode_id, number, show_id, season, tmdb, attempts, at)| {
                let due = PartLookupDue {
                    part: Part::Episode { episode_id, number },
                    show_id,
                    show_tmdb_id: tmdb?,
                    season,
                    failed_attempts: attempts.unwrap_or(0),
                };
                Some((due, retry_at(attempts, at)))
            },
        )
        .collect())
}

impl Part {
    /// The Season or Episode this is.
    pub fn entry(self) -> EntryId {
        match self {
            Part::Season { season_id } => EntryId::Season(season_id),
            Part::Episode { episode_id, .. } => EntryId::Episode(episode_id),
        }
    }
}

impl Catalogue {
    /// Every entry that needs a lookup, new or waiting for a retry (also one
    /// not due yet): Movies, Shows, then the Seasons and Episodes of matched
    /// Shows, each by id (the order they were created in).
    pub async fn pending_lookups(&self) -> Result<Vec<PendingLookup>> {
        self.db
            .run(|conn| {
                let mut pending = Vec::new();
                for (due, retry_at_ms) in movies(conn, None)? {
                    let entry = EntryId::Movie(due.id);
                    pending.push(PendingLookup { entry, retry_at_ms });
                }
                for (due, retry_at_ms) in shows(conn, None)? {
                    let entry = EntryId::Show(due.id);
                    pending.push(PendingLookup { entry, retry_at_ms });
                }
                let parts = seasons(conn, Parts::All)?
                    .into_iter()
                    .chain(episodes(conn, Parts::All)?);
                for (due, retry_at_ms) in parts {
                    let entry = due.part.entry();
                    pending.push(PendingLookup { entry, retry_at_ms });
                }
                Ok(pending)
            })
            .await
    }

    /// Movie `id`, if it is new or its retry is due.
    pub async fn movie_lookup_due(&self, id: i32) -> Result<Option<LookupDue>> {
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| Ok(due_now(movies(conn, Some(id))?, now).pop()))
            .await
    }

    /// Show `id`, if it is new or its retry is due.
    pub async fn show_lookup_due(&self, id: i32) -> Result<Option<LookupDue>> {
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| Ok(due_now(shows(conn, Some(id))?, now).pop()))
            .await
    }

    /// Season or Episode `entry`, if its Show has a Match and it is new or
    /// its retry is due. `None` for a Movie or Show.
    pub async fn part_lookup_due(&self, entry: EntryId) -> Result<Option<PartLookupDue>> {
        let now = self.clock.now_ms();
        let of = match entry {
            EntryId::Season(id) => Parts::Season(id),
            EntryId::Episode(id) => Parts::Episode(id),
            EntryId::Movie(_) | EntryId::Show(_) => return Ok(None),
        };
        self.db
            .run(move |conn| {
                let mut due = due_now(seasons(conn, of)?, now);
                due.extend(due_now(episodes(conn, of)?, now));
                Ok(due.pop())
            })
            .await
    }

    /// The Seasons and Episodes of Show `show_id` to look up now (it must
    /// have a Match): new ones, and those whose retry is due. Seasons first.
    pub async fn part_lookups_due_of(&self, show_id: i32) -> Result<Vec<PartLookupDue>> {
        let now = self.clock.now_ms();
        let of = Parts::OfShow(show_id);
        self.db
            .run(move |conn| {
                let mut due = due_now(seasons(conn, of)?, now);
                due.extend(due_now(episodes(conn, of)?, now));
                Ok(due)
            })
            .await
    }
}

/// The lookups of `pending` that are due at `now`.
fn due_now<T>(pending: Vec<(T, Option<i64>)>, now: i64) -> Vec<T> {
    pending
        .into_iter()
        .filter(|(_, at)| is_due(*at, now))
        .map(|(due, _)| due)
        .collect()
}

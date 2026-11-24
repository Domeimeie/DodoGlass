//! Fetching a stale Rating again (ADR 0005). Everything else from TMDB is
//! fetched once; a Rating changes all the time, so the rating sweep queues
//! those older than a maximum age, and their jobs come here. A Movie or Show
//! costs one request (its details), the Episodes of a Season one together
//! (the Season's details list every Episode's score).
//!
//! Only the Rating is written: names, descriptions, images and Locked fields
//! stay as they are. TMDB unavailable keeps the Rating with its value and
//! timestamp, so the next sweep queues it again (an hour later by default,
//! as the lookups' longest retry); nothing goes to Needs review. TMDB rate
//! limiting queues it again at once, as a retry. TMDB refusing (it no longer
//! knows the entry) keeps the Rating too, and records the attempt so that
//! the entry waits a maximum age.

use anyhow::Result;
use tracing::{info, warn};

use super::Matcher;
use crate::catalogue::{EntryId, StaleRating};
use crate::ports::tmdb::TmdbError;

impl Matcher {
    /// Fetches the stale Rating `entry` again and stores it.
    pub(super) async fn refresh_rating(&self, stale: StaleRating, job: EntryId) -> Result<()> {
        match self.fetch_rating(&stale).await? {
            Ok(()) => info!(?stale, "rating refreshed"),
            Err(TmdbError::Unavailable(e)) => {
                warn!(?stale, error = %e, "TMDB unavailable, rating kept until the next sweep");
            }
            Err(e @ TmdbError::RateLimited { .. }) => self.rate_limited(job, &e.to_string()),
            Err(TmdbError::Rejected(e)) => {
                warn!(?stale, error = %e, "TMDB refused, keeping the Rating");
                self.catalogue.rating_kept(stale).await?;
            }
        }
        Ok(())
    }

    /// Fetches the Rating of `entry` and stores it; `Err` with what TMDB
    /// answered when it did not give one.
    async fn fetch_rating(&self, entry: &StaleRating) -> Result<Result<(), TmdbError>> {
        match *entry {
            StaleRating::Movie { movie_id, tmdb_id } => match self.tmdb.movie(tmdb_id).await {
                Ok(details) => {
                    let rating = details.rating;
                    self.catalogue
                        .movie_rating_fetched(movie_id, rating)
                        .await?;
                    Ok(Ok(()))
                }
                Err(e) => Ok(Err(e)),
            },
            StaleRating::Show { show_id, tmdb_id } => match self.tmdb.tv(tmdb_id).await {
                Ok(details) => {
                    let rating = details.rating;
                    self.catalogue.show_rating_fetched(show_id, rating).await?;
                    Ok(Ok(()))
                }
                Err(e) => Ok(Err(e)),
            },
            StaleRating::Season {
                season_id,
                show_tmdb_id,
                number,
            } => match self.tmdb.season(show_tmdb_id, number).await {
                Ok(Some(details)) => {
                    self.catalogue
                        .episode_ratings_fetched(season_id, details.episodes)
                        .await?;
                    Ok(Ok(()))
                }
                Ok(None) => Ok(Err(TmdbError::Rejected(format!(
                    "no season {number} of show {show_tmdb_id}"
                )))),
                Err(e) => Ok(Err(e)),
            },
        }
    }
}

//! The matcher: looks new Movies and Shows up in TMDB, once, when they
//! first appear.
//!
//! - **Strict automatic Match:** exactly one search result with the folder's
//!   year (a Show's first-air year) and the same name, ignoring case and
//!   punctuation. Its details and poster are fetched and stored
//!   ([`Catalogue::movie_matched`], [`Catalogue::show_matched`]).
//! - Otherwise **Needs review**, with the top [`CANDIDATES`] results kept.
//! - **TMDB unavailable** (down, failing): retried with backoff
//!   ([`FIRST_RETRY`] doubling up to [`MAX_RETRY`]), then hourly for as long
//!   as the outage lasts: an outage never fills Needs review. The entry keeps
//!   its folder's name and year meanwhile. **Rate limiting** (HTTP 429) is
//!   not an outage: the job goes back into the queue as a retry at once, and
//!   the limiter holds every request back for TMDB's `Retry-After`.
//! - **Seasons and Episodes** of a matched Show are looked up by number, with
//!   no search: TMDB's answer, or nothing when it does not know them (their
//!   number stays their name, they are not in Needs review). Retried with the
//!   same backoff while TMDB is unavailable. One that appears later is looked
//!   up as soon as it is placed, without searching the Show again.
//!
//! - **Ratings** are the exception to "once": the rating sweep queues those
//!   older than a maximum age, and their jobs fetch them again (`ratings.rs`,
//!   ADR 0005).
//!
//! The matcher does the work of one job of the TMDB queue
//! ([`Matcher::run_job`], `jobs.rs`, ADR 0007): one entry, whatever is due
//! for it. A Show that gets a Match queues its Seasons and Episodes. The
//! worker in `crate::queue` decides which job runs when; an admin's lookups
//! (`admin.rs`) run at once, within their HTTP request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use tokio::sync::OnceCell;
use tracing::{info, warn};

mod admin;
mod jobs;
mod ratings;

pub use admin::{AttachNew, Corrected, CorrectionFailed};
use unicode_normalization::UnicodeNormalization;

use crate::catalogue::{
    Candidate, Catalogue, EntryId, EpisodeMatch, LookupDue, MovieMatch, Part, PartLookupDue,
    SeasonMatch, ShowMatch,
};
use crate::ports::tmdb::{MovieSummary, Rating, SeasonDetails, ShowSummary, Tmdb, TmdbError};
use crate::queue::{Priority, Queue};

/// How many search results a Movie in Needs review keeps.
pub const CANDIDATES: usize = 5;

/// The wait after the first failed lookup; it doubles with each one in a row.
pub const FIRST_RETRY: Duration = Duration::from_secs(30);

/// The longest wait between retries: an outage of any length is retried
/// hourly, never sent to Needs review.
pub const MAX_RETRY: Duration = Duration::from_secs(3600);

#[derive(Clone)]
pub struct Matcher {
    catalogue: Catalogue,
    tmdb: Arc<dyn Tmdb>,
    assets: Arc<dyn ObjectStore>,
    /// Where rate-limited jobs go back to, and a matched Show's Seasons and
    /// Episodes go.
    queue: Queue,
}

/// Season details already fetched, by TMDB Show id and number (`None`: TMDB
/// does not know it, or refused): a Season and its Episodes share one
/// request, which also gives the Episodes their Ratings. Shared by jobs
/// running at the same time; one of them fetches, the others wait for it.
#[derive(Clone, Default)]
pub struct Seasons(Arc<Mutex<HashMap<(i64, i32), SeasonCell>>>);

type SeasonCell = Arc<OnceCell<Option<SeasonDetails>>>;

impl Seasons {
    async fn get(
        &self,
        tmdb: &dyn Tmdb,
        show_tmdb_id: i64,
        number: i32,
    ) -> Result<Option<SeasonDetails>, LookupError> {
        let cell = self
            .0
            .lock()
            .unwrap()
            .entry((show_tmdb_id, number))
            .or_default()
            .clone();
        let details = cell
            .get_or_try_init(|| async {
                match tmdb.season(show_tmdb_id, number).await {
                    Ok(details) => Ok(details),
                    Err(TmdbError::Rejected(e)) => {
                        warn!(show_tmdb_id, season = number, error = %e, "season refused");
                        Ok(None)
                    }
                    Err(e) => Err(LookupError::from(e)),
                }
            })
            .await?;
        Ok(details.clone())
    }

    /// Forgets every Season: the next lookup fetches it again.
    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

/// The Rating of Episode `number`, as its Season's details list it.
fn episode_rating(season: Option<&SeasonDetails>, number: i32) -> Option<Rating> {
    season?
        .episodes
        .iter()
        .find(|e| e.number == number)
        .and_then(|e| e.rating)
}

/// What one lookup came to.
enum Outcome<M> {
    Matched(M),
    NeedsReview(Vec<Candidate>),
}

/// How long to wait after `failed` lookups in a row: [`FIRST_RETRY`],
/// doubling, at most [`MAX_RETRY`].
fn retry_delay(failed: i32) -> Duration {
    let doublings = u32::try_from(failed.saturating_sub(1)).unwrap_or(0).min(16);
    (FIRST_RETRY * 2u32.pow(doublings)).min(MAX_RETRY)
}

/// The one search result with exactly this name and year, or the top
/// [`CANDIDATES`] results when there is not exactly one.
fn pick_exact(results: Vec<Candidate>, name: &str, year: i32) -> Result<Candidate, Vec<Candidate>> {
    let mut exact = results
        .iter()
        .filter(|r| r.year == Some(year) && same_name(&r.name, name));
    match (exact.next(), exact.next()) {
        (Some(only), None) => Ok(only.clone()),
        _ => Err(results.into_iter().take(CANDIDATES).collect()),
    }
}

/// Why a lookup did not come to an [`Outcome`].
pub enum LookupError {
    /// Worth trying again later (TMDB or the `assets` bucket unavailable).
    Retry(String),
    /// TMDB rate-limited the request (HTTP 429): queued again at once, the
    /// limiter waits.
    RateLimited(String),
    /// Trying again won't help: an admin has to look.
    Review(String),
}

impl From<TmdbError> for LookupError {
    fn from(e: TmdbError) -> Self {
        match e {
            TmdbError::Unavailable(_) => LookupError::Retry(e.to_string()),
            TmdbError::RateLimited { .. } => LookupError::RateLimited(e.to_string()),
            TmdbError::Rejected(_) => LookupError::Review(e.to_string()),
        }
    }
}

impl Matcher {
    /// `tmdb` should be [`Limited`](crate::queue::Limited): the matcher sends
    /// its requests as they come.
    pub fn new(
        catalogue: Catalogue,
        tmdb: Arc<dyn Tmdb>,
        assets: Arc<dyn ObjectStore>,
        queue: Queue,
    ) -> Self {
        Matcher {
            catalogue,
            tmdb,
            assets,
            queue,
        }
    }

    /// TMDB rate-limited the lookup of `entry`: it goes back into the queue,
    /// as a retry; nothing about it is stored.
    fn rate_limited(&self, entry: EntryId, error: &str) {
        info!(?entry, %error, "rate limited, queued again");
        self.queue.push(entry, Priority::Retry);
    }

    async fn look_up(&self, lookup: LookupDue) -> Result<()> {
        let movie = lookup.id;
        match self.find(&lookup).await {
            Ok(Outcome::Matched(found)) => {
                info!(movie, tmdb_id = found.tmdb_id, name = %found.name, "matched");
                self.catalogue.movie_matched(movie, found).await
            }
            Ok(Outcome::NeedsReview(candidates)) => {
                info!(movie, name = %lookup.name, candidates = candidates.len(), "needs review");
                self.catalogue.movie_needs_review(movie, candidates).await
            }
            Err(LookupError::Retry(e)) => {
                let failed = lookup.failed_attempts + 1;
                let retry_in = retry_delay(failed);
                warn!(movie, error = %e, retry_in_s = retry_in.as_secs(), "lookup failed, retrying");
                self.catalogue
                    .movie_lookup_failed(movie, failed, retry_in)
                    .await
            }
            Err(LookupError::RateLimited(e)) => {
                self.rate_limited(EntryId::Movie(movie), &e);
                Ok(())
            }
            Err(LookupError::Review(e)) => {
                warn!(movie, error = %e, "lookup failed, needs review");
                self.catalogue.movie_needs_review(movie, Vec::new()).await
            }
        }
    }

    async fn find(&self, lookup: &LookupDue) -> Result<Outcome<MovieMatch>, LookupError> {
        let results = self.tmdb.search_movie(&lookup.name, lookup.year).await?;
        let results = results.into_iter().map(movie_candidate).collect();
        match pick_exact(results, &lookup.name, lookup.year) {
            Ok(only) => Ok(Outcome::Matched(
                self.fetch_movie(only.tmdb_id, Some(lookup.year)).await?,
            )),
            Err(candidates) => Ok(Outcome::NeedsReview(candidates)),
        }
    }

    /// The details and poster of TMDB Movie `tmdb_id`. `fallback_year` stands
    /// in when TMDB has no release date; without either, it is refused.
    async fn fetch_movie(
        &self,
        tmdb_id: i64,
        fallback_year: Option<i32>,
    ) -> Result<MovieMatch, LookupError> {
        let details = self.tmdb.movie(tmdb_id).await?;
        let year = details
            .year
            .or(fallback_year)
            .ok_or_else(|| LookupError::Review(format!("TMDB has no year for movie {tmdb_id}")))?;
        let image_key = self.download_opt(details.poster_path.as_deref()).await?;
        Ok(MovieMatch {
            tmdb_id: details.tmdb_id,
            name: details.title,
            year,
            imdb_id: details.imdb_id,
            description: details.overview,
            image_key,
            rating: details.rating,
        })
    }

    async fn look_up_show(&self, lookup: LookupDue) -> Result<()> {
        let show = lookup.id;
        match self.find_show(&lookup).await {
            Ok(Outcome::Matched(found)) => {
                info!(show, tmdb_id = found.tmdb_id, name = %found.name, "show matched");
                self.catalogue.show_matched(show, found).await
            }
            Ok(Outcome::NeedsReview(candidates)) => {
                info!(show, name = %lookup.name, candidates = candidates.len(), "show needs review");
                self.catalogue.show_needs_review(show, candidates).await
            }
            Err(LookupError::Retry(e)) => {
                let failed = lookup.failed_attempts + 1;
                let retry_in = retry_delay(failed);
                warn!(show, error = %e, retry_in_s = retry_in.as_secs(), "show lookup failed, retrying");
                self.catalogue
                    .show_lookup_failed(show, failed, retry_in)
                    .await
            }
            Err(LookupError::RateLimited(e)) => {
                self.rate_limited(EntryId::Show(show), &e);
                Ok(())
            }
            Err(LookupError::Review(e)) => {
                warn!(show, error = %e, "show lookup failed, needs review");
                self.catalogue.show_needs_review(show, Vec::new()).await
            }
        }
    }

    async fn find_show(&self, lookup: &LookupDue) -> Result<Outcome<ShowMatch>, LookupError> {
        let results = self.tmdb.search_tv(&lookup.name, lookup.year).await?;
        let results = results.into_iter().map(show_candidate).collect();
        match pick_exact(results, &lookup.name, lookup.year) {
            Ok(only) => Ok(Outcome::Matched(
                self.fetch_show(only.tmdb_id, Some(lookup.year)).await?,
            )),
            Err(candidates) => Ok(Outcome::NeedsReview(candidates)),
        }
    }

    /// The details and poster of TMDB Show `tmdb_id`, as [`Self::fetch_movie`].
    async fn fetch_show(
        &self,
        tmdb_id: i64,
        fallback_year: Option<i32>,
    ) -> Result<ShowMatch, LookupError> {
        let details = self.tmdb.tv(tmdb_id).await?;
        let year = details
            .year
            .or(fallback_year)
            .ok_or_else(|| LookupError::Review(format!("TMDB has no year for show {tmdb_id}")))?;
        let image_key = self.download_opt(details.poster_path.as_deref()).await?;
        Ok(ShowMatch {
            tmdb_id: details.tmdb_id,
            name: details.name,
            year,
            imdb_id: details.imdb_id,
            description: details.overview,
            image_key,
            rating: details.rating,
        })
    }

    /// Looks a Season or Episode of a matched Show up by number. TMDB not
    /// knowing it, or refusing, leaves its number as its name: it never
    /// goes to Needs review.
    async fn look_up_part(&self, due: PartLookupDue, seasons: &Seasons) -> Result<()> {
        let part = due.part;
        let outcome = match part {
            Part::Season { season_id } => match self.find_season(&due, seasons).await {
                Ok(found) => return self.catalogue.season_looked_up(season_id, found).await,
                Err(e) => e,
            },
            Part::Episode { episode_id, number } => {
                match self.find_episode(&due, number, seasons).await {
                    Ok(found) => return self.catalogue.episode_looked_up(episode_id, found).await,
                    Err(e) => e,
                }
            }
        };
        let refused = match outcome {
            LookupError::Retry(e) => {
                let failed = due.failed_attempts + 1;
                let retry_in = retry_delay(failed);
                warn!(?part, error = %e, retry_in_s = retry_in.as_secs(), "lookup failed, retrying");
                return self
                    .catalogue
                    .part_lookup_failed(part, failed, retry_in)
                    .await;
            }
            LookupError::RateLimited(e) => {
                self.rate_limited(part.entry(), &e);
                return Ok(());
            }
            LookupError::Review(e) => e,
        };
        warn!(?part, error = %refused, "lookup refused, keeping the number as the name");
        match part {
            Part::Season { season_id } => self.catalogue.season_looked_up(season_id, None).await,
            Part::Episode { episode_id, .. } => {
                self.catalogue.episode_looked_up(episode_id, None).await
            }
        }
    }

    async fn find_season(
        &self,
        p: &PartLookupDue,
        seasons: &Seasons,
    ) -> Result<Option<SeasonMatch>, LookupError> {
        let Some(season) = seasons
            .get(self.tmdb.as_ref(), p.show_tmdb_id, p.season)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(SeasonMatch {
            name: season.name,
            description: season.overview,
            image_key: self.download_opt(season.poster_path.as_deref()).await?,
        }))
    }

    /// The Episode's own details, and its Rating from its Season's.
    async fn find_episode(
        &self,
        p: &PartLookupDue,
        number: i32,
        seasons: &Seasons,
    ) -> Result<Option<EpisodeMatch>, LookupError> {
        let Some(episode) = self.tmdb.episode(p.show_tmdb_id, p.season, number).await? else {
            return Ok(None);
        };
        let season = seasons
            .get(self.tmdb.as_ref(), p.show_tmdb_id, p.season)
            .await?;
        let rating = episode_rating(season.as_ref(), number);
        Ok(Some(EpisodeMatch {
            rating,
            tmdb_id: episode.tmdb_id,
            name: episode.name,
            description: episode.overview,
            image_key: self.download_opt(episode.still_path.as_deref()).await?,
            air_date: episode.air_date,
            imdb_id: episode.imdb_id,
        }))
    }

    /// [`Self::download`], when there is an image at all.
    async fn download_opt(&self, path: Option<&str>) -> Result<Option<String>, LookupError> {
        match path {
            Some(path) => self.download(path).await,
            None => Ok(None),
        }
    }

    /// Downloads the image at TMDB `path` (original size) into `assets`;
    /// returns its key there, or `None` when TMDB has no image to give (the
    /// Movie is matched without one rather than held back for it).
    async fn download(&self, path: &str) -> Result<Option<String>, LookupError> {
        let Some(key) = image_key(path) else {
            warn!(path, "TMDB image path is not a plain file name, skipped");
            return Ok(None);
        };
        let bytes = match self.tmdb.image(path).await {
            Ok(bytes) => bytes,
            Err(TmdbError::Rejected(e)) => {
                warn!(path, error = %e, "poster not available, skipped");
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        let location = Path::parse(&key).expect("image keys are plain file names");
        self.assets
            .put(&location, PutPayload::from(bytes))
            .await
            .map_err(|e| LookupError::Retry(format!("cannot store {key}: {e}")))?;
        Ok(Some(key))
    }
}

fn movie_candidate(r: MovieSummary) -> Candidate {
    Candidate {
        tmdb_id: r.tmdb_id,
        name: r.title,
        year: r.year,
        description: r.overview,
        poster_path: r.poster_path,
    }
}

fn show_candidate(r: ShowSummary) -> Candidate {
    Candidate {
        tmdb_id: r.tmdb_id,
        name: r.name,
        year: r.year,
        description: r.overview,
        poster_path: r.poster_path,
    }
}

/// `/abc.jpg` → `posters/abc.jpg`: TMDB's file names are unique.
fn image_key(path: &str) -> Option<String> {
    let file = path.strip_prefix('/')?;
    let ok = !file.is_empty()
        && file
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !file.starts_with('.');
    ok.then(|| format!("posters/{file}"))
}

/// The same name, ignoring case and punctuation: "Spider-Man" = "spider man".
pub fn same_name(a: &str, b: &str) -> bool {
    comparable(a) == comparable(b)
}

/// Lower case, letters and digits only, single spaces between words.
fn comparable(name: &str) -> String {
    let spaced: String = name
        .nfc()
        .flat_map(char::to_lowercase)
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_compare_without_case_and_punctuation() {
        assert!(same_name("Spider-Man", "Spider Man"));
        assert!(same_name("WALL·E", "wall e"));
        assert!(same_name("Amélie", "AMÉLIE"));
        assert!(!same_name("The Matrix", "The Matrix Reloaded"));
    }

    #[test]
    fn retries_wait_longer_each_time_up_to_an_hour() {
        assert_eq!(retry_delay(1), Duration::from_secs(30));
        assert_eq!(retry_delay(2), Duration::from_secs(60));
        assert_eq!(retry_delay(7), Duration::from_secs(32 * 60));
        assert_eq!(retry_delay(8), Duration::from_secs(3600));
        assert_eq!(retry_delay(1000), Duration::from_secs(3600));
    }

    #[test]
    fn image_keys_are_plain_file_names() {
        assert_eq!(image_key("/abc.jpg").as_deref(), Some("posters/abc.jpg"));
        assert_eq!(image_key("/../x.jpg"), None);
        assert_eq!(image_key("abc.jpg"), None);
    }
}

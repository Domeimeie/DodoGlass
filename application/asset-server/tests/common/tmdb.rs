//! An in-memory TMDB: the test adds the Movies, Shows, Seasons, Episodes
//! (and images) it knows, and can make it unreachable. It starts empty, so
//! every search finds nothing.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use asset_server::ports::clock::{Clock, FakeClock};

use asset_server::ports::tmdb::{
    EpisodeDetails, EpisodeRating, MovieDetails, MovieSummary, Rating, SeasonDetails, ShowDetails,
    ShowSummary, Tmdb, TmdbError,
};
use async_trait::async_trait;
use tokio::sync::watch;

pub struct FakeTmdb {
    state: Mutex<State>,
    /// The asset server's clock: each request records when it started.
    clock: Arc<FakeClock>,
    /// While true, requests wait after they started ([`FakeTmdb::hold`]).
    held: watch::Sender<bool>,
}

/// A request that reached the fake: what was asked, and when (ms of the
/// fake clock).
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub what: String,
    pub at_ms: i64,
}

#[derive(Default)]
struct State {
    movies: Vec<MovieDetails>,
    shows: Vec<ShowDetails>,
    seasons: HashMap<(i64, i32), SeasonDetails>,
    episodes: HashMap<(i64, i32, i32), EpisodeDetails>,
    /// The Ratings of Episodes, as their Season's details list them.
    episode_ratings: HashMap<(i64, i32, i32), Rating>,
    images: HashMap<String, Vec<u8>>,
    unreachable: bool,
    calls: usize,
    searches: usize,
    season_calls: usize,
    requests: Vec<Request>,
    in_flight: usize,
    max_in_flight: usize,
    /// The next request answers 429, with this `Retry-After`.
    rate_limit_next: Option<Option<Duration>>,
}

/// A Movie TMDB knows; `poster` is its image path (`/abc.jpg`).
pub fn movie(tmdb_id: i64, title: &str, year: i32) -> MovieDetails {
    MovieDetails {
        tmdb_id,
        title: title.into(),
        year: Some(year),
        imdb_id: Some(format!("tt{tmdb_id:07}")),
        overview: Some(format!("About {title}.")),
        poster_path: None,
        rating: None,
    }
}

/// A Rating: TMDB's score with its number of votes.
pub fn rated(score: f64, votes: i64) -> Option<Rating> {
    Some(Rating { score, votes })
}

/// A Show TMDB knows, first aired in `year`, without a poster.
pub fn show(tmdb_id: i64, name: &str, year: i32) -> ShowDetails {
    ShowDetails {
        tmdb_id,
        name: name.into(),
        year: Some(year),
        imdb_id: Some(format!("tt{tmdb_id:07}")),
        overview: Some(format!("About {name}.")),
        poster_path: None,
        rating: None,
    }
}

/// A Season TMDB knows, without a poster. The fake lists the Ratings of
/// its Episodes (see [`FakeTmdb::rate_episode`]) in its details.
pub fn season(name: &str) -> SeasonDetails {
    SeasonDetails {
        name: Some(name.into()),
        overview: Some(format!("About {name}.")),
        poster_path: None,
        episodes: Vec::new(),
    }
}

/// An Episode TMDB knows, without a still.
pub fn episode(tmdb_id: i64, name: &str, air_date: &str) -> EpisodeDetails {
    EpisodeDetails {
        tmdb_id,
        name: Some(name.into()),
        overview: Some(format!("About {name}.")),
        still_path: None,
        air_date: Some(air_date.into()),
        imdb_id: Some(format!("tt{tmdb_id:07}")),
    }
}

impl FakeTmdb {
    pub fn new(clock: Arc<FakeClock>) -> Self {
        FakeTmdb {
            state: Mutex::default(),
            clock,
            held: watch::Sender::new(false),
        }
    }

    /// From now on, every request starts (and is recorded) but gets no
    /// answer, staying in flight, until [`release`](Self::release).
    pub fn hold(&self) {
        self.held.send_replace(true);
    }

    /// Requests held get their answers, and new ones are answered again.
    pub fn release(&self) {
        self.held.send_replace(false);
    }

    /// Adds a Movie, or replaces the one with the same TMDB id (TMDB's
    /// entry changed).
    pub fn add_movie(&self, movie: MovieDetails) {
        let movies = &mut self.state.lock().unwrap().movies;
        movies.retain(|m| m.tmdb_id != movie.tmdb_id);
        movies.push(movie);
    }

    /// Adds a Show, or replaces the one with the same TMDB id.
    pub fn add_show(&self, show: ShowDetails) {
        let shows = &mut self.state.lock().unwrap().shows;
        shows.retain(|s| s.tmdb_id != show.tmdb_id);
        shows.push(show);
    }

    /// Season `number` of the Show with TMDB id `show` (replacing it if known).
    pub fn add_season(&self, show: i64, number: i32, season: SeasonDetails) {
        let mut state = self.state.lock().unwrap();
        state.seasons.insert((show, number), season);
    }

    /// Episode `number` of Season `season` of the Show with TMDB id `show`
    /// (replacing it if known).
    pub fn add_episode(&self, show: i64, season: i32, number: i32, episode: EpisodeDetails) {
        let mut state = self.state.lock().unwrap();
        state.episodes.insert((show, season, number), episode);
    }

    /// The Rating of Episode `number` of Season `season` of Show `show`, as
    /// the Season's details list it (`None`: no votes yet).
    pub fn rate_episode(&self, show: i64, season: i32, number: i32, rating: Option<Rating>) {
        let ratings = &mut self.state.lock().unwrap().episode_ratings;
        match rating {
            Some(rating) => ratings.insert((show, season, number), rating),
            None => ratings.remove(&(show, season, number)),
        };
    }

    pub fn add_image(&self, path: &str, bytes: &[u8]) {
        let mut state = self.state.lock().unwrap();
        state.images.insert(path.into(), bytes.to_vec());
    }

    /// While unreachable, every call fails as if TMDB were down.
    pub fn set_unreachable(&self, unreachable: bool) {
        self.state.lock().unwrap().unreachable = unreachable;
    }

    /// How many calls reached the fake so far (failed ones included).
    pub fn calls(&self) -> usize {
        self.state.lock().unwrap().calls
    }

    /// How many of them were searches (Movie or TV).
    pub fn searches(&self) -> usize {
        self.state.lock().unwrap().searches
    }

    /// How many of them asked for a Season's details.
    pub fn season_calls(&self) -> usize {
        self.state.lock().unwrap().season_calls
    }

    /// Every request so far, in the order they started: `search_movie The
    /// Matrix`, `movie 603`, `search_tv Breaking Bad`, `tv 1396`, `season
    /// 1396/1`, `episode 1396/1/2`, `image /abc.jpg`.
    pub fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    /// What was asked, in order (see [`Self::requests`]).
    pub fn asked(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.what).collect()
    }

    /// The most requests that were in flight at the same time.
    pub fn max_in_flight(&self) -> usize {
        self.state.lock().unwrap().max_in_flight
    }

    /// The next request is answered with HTTP 429 (rate limiting), with
    /// `Retry-After: retry_after` (`None`: without the header).
    pub fn rate_limit_next(&self, retry_after: Option<Duration>) {
        self.state.lock().unwrap().rate_limit_next = Some(retry_after);
    }

    /// Starts request `what`: records it, and stays in flight for a few turns
    /// of the runtime (as a real request takes a while), so that requests
    /// can overlap.
    async fn request(&self, what: String) -> InFlight<'_> {
        {
            let mut state = self.state.lock().unwrap();
            let at_ms = self.clock.now_ms();
            state.requests.push(Request { what, at_ms });
            state.in_flight += 1;
            state.max_in_flight = state.max_in_flight.max(state.in_flight);
        }
        let in_flight = InFlight(self);
        let _ = self.held.subscribe().wait_for(|held| !held).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        in_flight
    }

    fn call(&self) -> Result<std::sync::MutexGuard<'_, State>, TmdbError> {
        let mut state = self.state.lock().unwrap();
        state.calls += 1;
        if let Some(retry_after) = state.rate_limit_next.take() {
            return Err(TmdbError::RateLimited { retry_after });
        }
        if state.unreachable {
            return Err(TmdbError::Unavailable("connection refused".into()));
        }
        Ok(state)
    }

    fn search(&self) -> Result<std::sync::MutexGuard<'_, State>, TmdbError> {
        self.state.lock().unwrap().searches += 1;
        self.call()
    }
}

/// A request in flight; it ends when dropped.
struct InFlight<'a>(&'a FakeTmdb);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().in_flight -= 1;
    }
}

/// Lower case, letters and digits only: TMDB's search is just as loose.
fn words(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[async_trait]
impl Tmdb for FakeTmdb {
    /// Every Movie whose title contains the query's words, whatever its year:
    /// TMDB's `year` filter is lenient too (any release in that year).
    async fn search_movie(&self, name: &str, _year: i32) -> Result<Vec<MovieSummary>, TmdbError> {
        let _in_flight = self.request(format!("search_movie {name}")).await;
        let state = self.search()?;
        let query = words(name);
        Ok(state
            .movies
            .iter()
            .filter(|m| words(&m.title).contains(&query))
            .map(|m| MovieSummary {
                tmdb_id: m.tmdb_id,
                title: m.title.clone(),
                year: m.year,
                overview: m.overview.clone(),
                poster_path: m.poster_path.clone(),
            })
            .collect())
    }

    async fn movie(&self, tmdb_id: i64) -> Result<MovieDetails, TmdbError> {
        let _in_flight = self.request(format!("movie {tmdb_id}")).await;
        let state = self.call()?;
        state
            .movies
            .iter()
            .find(|m| m.tmdb_id == tmdb_id)
            .cloned()
            .ok_or_else(|| TmdbError::Rejected(format!("no movie {tmdb_id}")))
    }

    /// Every Show whose name contains the query's words, whatever its year.
    async fn search_tv(&self, name: &str, _year: i32) -> Result<Vec<ShowSummary>, TmdbError> {
        let _in_flight = self.request(format!("search_tv {name}")).await;
        let state = self.search()?;
        let query = words(name);
        Ok(state
            .shows
            .iter()
            .filter(|s| words(&s.name).contains(&query))
            .map(|s| ShowSummary {
                tmdb_id: s.tmdb_id,
                name: s.name.clone(),
                year: s.year,
                overview: s.overview.clone(),
                poster_path: s.poster_path.clone(),
            })
            .collect())
    }

    async fn tv(&self, tmdb_id: i64) -> Result<ShowDetails, TmdbError> {
        let _in_flight = self.request(format!("tv {tmdb_id}")).await;
        let state = self.call()?;
        state
            .shows
            .iter()
            .find(|s| s.tmdb_id == tmdb_id)
            .cloned()
            .ok_or_else(|| TmdbError::Rejected(format!("no show {tmdb_id}")))
    }

    /// The Season with the Ratings of the Episodes the fake knows in it.
    async fn season(&self, tv_id: i64, number: i32) -> Result<Option<SeasonDetails>, TmdbError> {
        let _in_flight = self.request(format!("season {tv_id}/{number}")).await;
        self.state.lock().unwrap().season_calls += 1;
        let state = self.call()?;
        let Some(season) = state.seasons.get(&(tv_id, number)) else {
            return Ok(None);
        };
        let mut episodes: Vec<EpisodeRating> = state
            .episodes
            .keys()
            .filter(|(show, s, _)| (*show, *s) == (tv_id, number))
            .map(|key| EpisodeRating {
                number: key.2,
                rating: state.episode_ratings.get(key).copied(),
            })
            .collect();
        episodes.sort_by_key(|e| e.number);
        Ok(Some(SeasonDetails {
            episodes,
            ..season.clone()
        }))
    }

    async fn episode(
        &self,
        tv_id: i64,
        season: i32,
        episode: i32,
    ) -> Result<Option<EpisodeDetails>, TmdbError> {
        let _in_flight = self
            .request(format!("episode {tv_id}/{season}/{episode}"))
            .await;
        let state = self.call()?;
        Ok(state.episodes.get(&(tv_id, season, episode)).cloned())
    }

    async fn image(&self, path: &str) -> Result<Vec<u8>, TmdbError> {
        let _in_flight = self.request(format!("image {path}")).await;
        let state = self.call()?;
        state
            .images
            .get(path)
            .cloned()
            .ok_or_else(|| TmdbError::Rejected(format!("no image {path}")))
    }
}

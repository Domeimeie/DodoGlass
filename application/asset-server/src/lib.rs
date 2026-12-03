//! DodoGlass asset server: the catalogue of Movies and Shows (Seasons,
//! Episodes) and their Media files.
//!
//! - [`catalogue`]: the core, which owns the catalogue and its rules;
//! - [`ports`]: the broker, object storage, the clock and TMDB, replaceable in tests;
//! - [`jobs`]: the job listener (Transcode jobs: uploads, job events, dead
//!   transcoders; Done → Ready) and restarts;
//! - [`reconcile`]: the reconciler (outputs gone from `final` → Missing, back → Ready);
//! - [`matcher`]: TMDB lookups for new Movies and Shows (Match, Needs review,
//!   retries), Seasons and Episodes of matched Shows, and Ratings;
//! - [`queue`]: the one prioritised queue for TMDB jobs, its worker, the
//!   rating sweep and the rate limiter every TMDB request goes through;
//! - [`http`]: the HTTP API;
//! - [`app`]: puts them together, for `main` and for the tests.

pub mod app;
pub mod catalogue;
pub mod db;
pub mod http;
pub mod jobs;
pub mod matcher;
pub mod ports;
pub mod queue;
pub mod reconcile;

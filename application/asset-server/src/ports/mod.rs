//! What the asset server talks to outside itself, behind interfaces that
//! tests replace with in-memory versions:
//!
//! - [`broker`]: uploads, job events and worker registrations in, restarts
//!   out (MQTT in production, [`mqtt_broker`] on top of `mqtt_client`);
//! - [`storage`]: the `ingest`, `final` and `assets` buckets (`object_store`);
//! - [`clock`]: the current time;
//! - [`tmdb`]: TMDB, where descriptive information comes from.

pub mod broker;
pub mod clock;
pub mod mqtt_broker;
mod mqtt_client;
pub mod storage;
pub mod tmdb;

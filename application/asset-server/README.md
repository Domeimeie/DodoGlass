# DodoGlass Asset server

The catalogue of Movies, Shows (Seasons, Episodes) and their Media files. It tracks every upload as
a Transcode job, from `dodoglass/ingest` and the transcoders' job events, restarts the jobs of
transcoders that died, and places the Media file as Ready from its upload path once the job is Done
(ADR 0008, ADR 0003). A periodic reconcile marks Media files whose output is gone from `final`
Missing. New Movies and Shows are matched against
TMDB (a Show's Seasons and Episodes by number), and their images stored in `assets`. Their
Ratings (TMDB's user score) are kept current by a periodic sweep (ADR 0005). The HTTP API serves
the catalogue and the images. Every TMDB request goes through one prioritised queue and one
rate limiter (ADR 0007).

Design: [Asset server architecture page](../../docs/architecture/asset-server.md). Terms:
`GLOSSARY.md` at the repository root.

## Running it

Requirements: Rust (stable, edition 2024) and [go-task](https://taskfile.dev). SQLite is built in.

From the repository root:

```bash
go-task dev                         # infra, then transcoder, asset server (127.0.0.1:8090) and docs;
                                    # Ctrl+C stops the three services, the infra keeps running
go-task infra:upload KEY="movies/The Matrix (1999)/matrix.mkv" -- application/transcoder/sample.mp4
curl -s localhost:8090/admin/jobs   # its Transcode job: queued, running, done
curl -s localhost:8090/movies       # listed once the job is Done
```

To run the asset server alone, e.g. to read only its log: `go-task infra:up`, then
`go-task asset-server:serve` (both from the repository root).

TMDB lookups need an API key (v3 key or v4 read access token). Put it into a `.env` file in this
folder, which git ignores and `go-task asset-server:serve` loads: `ASSETS_TMDB_API_KEY=...`. A value
exported in the shell takes precedence. Without one, Movies and Shows keep the name and year from their folder.

`go-task asset-server:serve -- --help` lists every setting. Each one can also be set with an
`ASSETS_*` environment variable. The database is `assets.db` in this folder by default; migrations
run at startup.

| Flag | Environment variable | Default | |
|---|---|---|---|
| `--mqtt-url` | `ASSETS_MQTT_URL` | `mqtt://localhost:1883` | the broker |
| `--mqtt-ingest-topic`, `--mqtt-jobs-topic`, `--mqtt-workers-topic` | `ASSETS_MQTT_INGEST_TOPIC`, … | `dodoglass/ingest`, `dodoglass/jobs`, `dodoglass/workers` | what it subscribes to |
| `--mqtt-transcode-topic` | `ASSETS_MQTT_TRANSCODE_TOPIC` | `dodoglass/transcode` | where it publishes restarts |
| `--mqtt-group` | `ASSETS_MQTT_GROUP` | `assets` | shared-subscription group |
| `--mqtt-client-id` | `ASSETS_MQTT_CLIENT_ID` | `assets-<hostname>` | names the persistent session: keep it stable |
| `--mqtt-session-expiry` | `ASSETS_MQTT_SESSION_EXPIRY` | `1d` | how long the broker keeps job messages while the asset server is down |
| `--ingest-bucket`, `--final-bucket`, `--assets-bucket` | `ASSETS_INGEST_BUCKET`, … | `ingest`, `final`, `assets` | `ingest` is only checked before a restart |
| `--reconcile-interval` | `ASSETS_RECONCILE_INTERVAL` | `300` | seconds between two checks of the outputs in `final` |

With a TMDB key, every TMDB request (images included) goes through one queue: new entries first,
then retries, then Ratings (ADR 0007). New entries are queued as soon as they are placed, so there is
no lookup interval any more (`ASSETS_TMDB_INTERVAL` and `--tmdb-interval` are gone). One rate
limiter paces every request; admin actions go ahead of queued jobs:

| Flag | Environment variable | Default | |
|---|---|---|---|
| `--tmdb-concurrency` | `ASSETS_TMDB_CONCURRENCY` | `4` | TMDB requests in flight at most |
| `--tmdb-rate` | `ASSETS_TMDB_RATE` | `20` | TMDB requests started per second at most |

On HTTP 429 every request waits for TMDB's `Retry-After` (10 s without one). A rating sweep queues
the Ratings that have become too old:

| Flag | Environment variable | Default | |
|---|---|---|---|
| `--rating-max-age` | `ASSETS_RATING_MAX_AGE` | `7d` | Ratings older than this are queued again |
| `--rating-sweep-interval` | `ASSETS_RATING_SWEEP_INTERVAL` | `1h` | time between two sweeps |

Both take a duration such as `7d`, `36h` or `1h 30m`. A sweep queues every stale Rating, oldest
first, behind new entries and retries; the queue and its limiter pace them.

Other tasks (from this folder): `go-task test`, `go-task lint`, `go-task fmt`, `go-task check`
(fmt, clippy, tests).

## Code layout

| Module | What it does |
|---|---|
| `catalogue/` | The core: placing finished uploads (`placement.rs`), Media file states (Ready, Missing), Labels and the Default media file per owner (`media_files.rs`), Movies and what viewers see, including which Media file is shown as default (`movies.rs`), Shows, Seasons and Episodes (`shows.rs`), Unassigned media files and attaching them (`unassigned.rs`), TMDB outcomes (`match_state.rs`: the `MatchState` of an entry), what the TMDB queue reads: entries still to look up and whether one is due (`lookups.rs`) and Locked fields of Movies (`metadata.rs`) and of Shows, Seasons and Episodes (`show_metadata.rs`), Ratings, which are stale, and what fetching them writes (`ratings.rs`), fields edited by hand (locking them), unlocking, and what a picked Match or refresh applies to (`corrections.rs`), the admin's changes: default, Labels, removing Media files, deleting Hidden entries (`admin.rs`), listing Hidden entries (`hidden.rs`). Everything else goes through it |
| `ports/` | The broker (`broker.rs`: messages in, restarts out; MQTT in `mqtt_broker.rs` on top of `mqtt_client.rs`), buckets (`storage.rs`), the clock (`clock.rs`: the time, and waiting for one, which a fake clock does by moving forward), TMDB (`tmdb.rs`: the `Tmdb` trait and the reqwest client; 429 is `RateLimited` with its `Retry-After`) |
| `jobs/` | The job listener (ADR 0008): uploads, job events and worker registrations → `catalogue/jobs.rs`; `completed` places the Media file and queues its entries for TMDB; restarts (check `ingest`, publish on `dodoglass/transcode`) for it and for `POST /admin/jobs/{id}/restart`; ack after handling |
| `reconcile.rs` | Manifests of every Media file in `final` → Missing, or Ready again; never places. At startup and periodically |
| `queue/` | The TMDB queue (ADR 0007): jobs by priority, one per entry (`mod.rs`); the worker that works it off, fills it from the catalogue at startup and runs the rating sweep (`worker.rs`); the rate limiter every TMDB request goes through, and `Limited`, a `Tmdb` behind it as an admin's or a queued job's (`limiter.rs`) |
| `matcher/` | TMDB lookups for new Movies and Shows (strict Match, Needs review, retries with backoff, 429 queued again), Seasons and Episodes of matched Shows by number, image download (`mod.rs`); one queue job: whatever is due for one entry (`jobs.rs`); fetching a stale Rating (`ratings.rs`); the lookups an admin asks for: picking a Match, refresh, attaching to a new Movie or Show from a TMDB id (`admin.rs`) |
| `http/` | axum routes, one module per part of the API (`index.rs`: the start page, `movies.rs`, `shows.rs`, `images.rs`), merged in `mod.rs`; the API reference (`api_docs.rs`: `/openapi.json`, `/api-docs`). Handlers take `State<Catalogue>`, or `State<Matcher>` for what needs TMDB (both from `ApiState`; that Matcher's requests go ahead of queued jobs). The admin API is `http/admin/` (`media_files.rs`, `hidden.rs`, `jobs.rs`, `review.rs`, `unassigned.rs`, `corrections.rs`: Match, refresh, edit and unlock), nested under `/admin`: add a module there and merge its `routes()` (paths relative to `/admin`) in `admin/mod.rs` |
| `app.rs` | Builds everything (one queue, one limiter, the admin's Matcher and the worker's); used by `main.rs` and by the tests |
| `db.rs`, `migrations/` | SQLite connection, portable-SQL migrations (ADR 0002) |

## Documenting an endpoint

The API reference (`/api-docs`, `/openapi.json`) is generated from the handlers with
[utoipa](https://docs.rs/utoipa). A new endpoint:

1. Annotate the handler with `#[utoipa::path(method, path = "...", tag = "...", params(...),
   request_body = ..., responses(...))]`: every status it answers, errors as `body = ErrorBody`.
   Its doc comment's first line is the summary: one line, in the glossary's terms.
2. Register it with `.routes(routes!(handler))` on the module's `OpenApiRouter`, one `routes!` per
   path (handlers of the same path together). A plain `.route(...)` is served but not documented.
3. Derive `ToSchema` on the types it takes and answers (`#[schema(as = Name)]` for a glossary
   name, `example = json!(...)` on request bodies).

`tests/api_reference.rs` fails for a route missing from the reference (it reads the router's
routes).

## Writing a scenario test

Tests drive the whole asset server in-process through its HTTP API, using `tests/common/mod.rs`.
They describe inputs (uploads, job events, workers going away, outputs disappearing, time
passing) and assert only on HTTP responses: never on database rows or internal structs (the one
exception, `tests/media_file_owner.rs`, tries a CHECK the catalogue never trips with plain SQL on
the real migrations). Nothing runs on a timer.

```rust
mod common;
use common::TestApp;
use serde_json::json;

#[tokio::test]
async fn a_movie_upload_is_listed_once_its_transcode_is_ready() {
    let app = TestApp::start().await;              // empty catalogue, empty buckets

    // Upload, accepted, output in final, completed → job listener.
    app.finish_transcode("movies/The Matrix (1999)/matrix.mkv").await;

    assert_eq!(app.get_json("/movies").await[0]["name"], json!("The Matrix"));
}
```

What `TestApp` offers:

- **Inputs:** `finish_transcode(key)` (upload, `accepted` on `common::WORKER`, output in `final`,
  `completed`), or step by step: `upload(key)` (a new version in `ingest` and its event; returns the
  eTag), `accept(key, worker)`, `complete(key, worker)`, `fail(key, worker, error)`,
  `worker_gone(worker)` (its last will), `remove_upload(key)`; `start_retranscode(key)` (a re-upload
  a transcoder has started on: old output removed), `lose_output(key)` (output deleted, then a
  reconcile: Missing). Raw messages: `send_job_event(json)` (build one with
  `job_event(key, worker, json!({"event": …}))`), `send(Source::Ingest, common::ingest_event(&[(key,
  etag)]))`. `published_tasks()` lists the restarts published on `dodoglass/transcode`.
  `put(&bucket, key, bytes)`, `delete_prefix(&bucket, prefix)` for the buckets (`buckets.ingest`,
  `buckets.final_`, `buckets.assets` are `object_store` in memory).
- **TMDB:** `app.tmdb` is a `FakeTmdb` (`tests/common/tmdb.rs`), empty by default (every search
  finds nothing). `add_movie(common::tmdb::movie(603, "The Matrix", 1999))` (with a Rating:
  `MovieDetails { rating: tmdb::rated(8.2, 26_000), ..tmdb::movie(...) }`, the same for Shows),
  `add_show(tmdb::show(1396, "Breaking Bad", 2008))`, `add_season(1396, 1, tmdb::season("Season
  1"))`, `add_episode(1396, 1, 2, tmdb::episode(62086, "Cat's in the Bag...", "2008-01-27"))`
  (Seasons and Episodes it lacks answer "not found"; adding one again with the same id replaces
  it: "TMDB's entry changed"), `rate_episode(1396, 1, 2, tmdb::rated(8.1, 900))` (an Episode's
  Rating, as its Season's details list it), `add_image(path, bytes)`,
  `set_unreachable(true)`, `rate_limit_next(Some(duration))` (the next request answers 429 with
  that `Retry-After`; `None`: without one), `hold()` / `release()` (requests start but get no
  answer until released: to hold the limiter's slots), `calls()`, `searches()`, `season_calls()`, and what
  happened in order: `asked()` (`"search_movie The Matrix"`, `"movie 603"`, `"season 1396/1"`,
  ...), `requests()` (the same with `at_ms`, when each started by the fake clock),
  `max_in_flight()`. Each fake request stays in flight for a few turns of the runtime, so that
  concurrent ones overlap.
- **Triggers:** `reconcile()`, `drain_tmdb_queue()` (works the TMDB queue off until it is empty:
  the entries placed since, due retries, queued Ratings; nothing runs it otherwise),
  `sweep_ratings()` (one rating sweep: queues every Rating older than the maximum age, oldest first;
  drain to fetch them), `restart()` (same database and buckets, so the startup reconcile runs and
  the queue is filled again from the catalogue: "the asset server was down"), `advance(duration)` to
  move the fake clock (e.g. past the 7-day maximum age before a sweep). The rate limiter waits on
  the same fake clock: a wait moves it forward at once, so `requests()` shows the pacing without
  the test waiting.
- **Background worker:** `spawn_tmdb_worker()` starts the worker `serve` runs, so the queue is
  worked off without `drain_tmdb_queue()`; `until_idle()` waits until it (and every other task)
  waits for the test. The test must be `#[tokio::test(start_paused = true)]`: tokio's clock then
  moves only when nothing runs, so this waits for no real time. A worker that never goes idle
  (e.g. TMDB unreachable, retrying on the fake clock) hangs `until_idle()`: drain instead.
- **Settings:** `TestApp::start_with(|config| config.tmdb_concurrency = 1)` changes the
  `app::Config` (also `tmdb_rate`, `rating_max_age`); `start()` uses the defaults. With one request
  at a time, `asked()` is exactly the order of the jobs.
- **HTTP:** `get(uri)` → `(status, json)`, `get_json(uri)` (asserts 200), `get_bytes(uri)` →
  `(status, content type, body)`, `send_json(method, uri,
  body)`, `request(request)`.

Every input returns once the job listener has acknowledged its messages, so the next line can rely on it being stored. Each `TestApp` has its own in-memory SQLite database with the real
migrations, so tests run in parallel. A new port's fake goes into `tests/common/` (like `tmdb.rs`)
and is passed to `App::start` next to the buckets, the clock, TMDB and the restart publisher (`FakeTmdb::new(clock)`
shares the test's clock).

Put scenarios in a file per topic (`tests/movies.rs`, `tests/media_files.rs`, `tests/shows.rs`, ...), each starting with
`mod common;`.

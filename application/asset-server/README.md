# DodoGlass Asset server

The catalogue of Movies, Shows and their Media files, with metadata from TMDB, served over HTTP.
How it works: the [Asset server architecture page](../../docs/architecture/asset-server.md). Terms:
`GLOSSARY.md`.

## Running it

Requirements: Rust (stable, edition 2024) and [go-task](https://taskfile.dev). SQLite is built in.
From the repository root:

```bash
go-task dev                         # infra, transcoder, asset server (127.0.0.1:8090), docs
go-task infra:upload KEY="movies/The Matrix (1999)/matrix.mkv" -- application/transcoder/sample.mp4
curl -s localhost:8090/admin/jobs   # its Transcode job
curl -s localhost:8090/movies       # listed once the job is Done
```

Alone: `go-task infra:up`, then `go-task asset-server:serve`. TMDB lookups need a v3 API key or v4
read access token in `ASSETS_TMDB_API_KEY`, e.g. in a git-ignored `.env` in this folder, which
`serve` loads; the shell's value takes precedence ([setup](../../docs/architecture/setup.md#6-get-a-tmdb-key-optional)).

`go-task asset-server:serve -- --help` lists every setting; each is also an `ASSETS_*` variable
(`--tmdb-rate` → `ASSETS_TMDB_RATE`). Durations read like `7d`, `36h` or `1h 30m`.

| Flag | Default | |
|---|---|---|
| `--database` | `assets.db` | migrations run at startup |
| `--http-addr` | `127.0.0.1:8090` | |
| `--mqtt-url` | `mqtt://localhost:1883` | |
| `--mqtt-ingest-topic`, `--mqtt-jobs-topic`, `--mqtt-workers-topic` | `dodoglass/ingest`, `/jobs`, `/workers` | subscribed |
| `--mqtt-transcode-topic` | `dodoglass/transcode` | restarts are published here |
| `--mqtt-group` | `assets` | shared-subscription group |
| `--mqtt-client-id` | `assets-<hostname>` | names the persistent session: keep it stable |
| `--mqtt-session-expiry` | `1d` | how long the broker keeps messages while the asset server is down |
| `--s3-endpoint`, `--s3-access-key`, `--s3-secret-key`, `--s3-region` | region `us-east-1` | required, except the region |
| `--ingest-bucket`, `--final-bucket`, `--assets-bucket` | `ingest`, `final`, `assets` | `ingest` is only checked before a restart |
| `--reconcile-interval` | `300` | seconds between two checks of `final` |
| `--job-check-interval` | `1m` | between two checks for stuck Transcode jobs |
| `--tmdb-api-key`, `--tmdb-language` | none, `en-US` | |
| `--tmdb-concurrency`, `--tmdb-rate` | `4`, `20` | TMDB requests in flight, started per second |
| `--rating-max-age`, `--rating-sweep-interval` | `7d`, `1h` | |
| `--log-format` | `text` | or `json` |

Tasks (`go-task <name>` here, `go-task asset-server:<name>` from the root): `test`, `lint`, `fmt`,
`check` (fmt, clippy, tests), `clean` (build and database).

## Code layout

| Module | What it does |
|---|---|
| `catalogue/` | the core; everything else goes through it. Placement (`placement.rs`), Transcode jobs (`jobs.rs`), Media file states, Labels and the default (`media_files.rs`), what viewers see (`movies.rs`, `shows.rs`), Unassigned (`unassigned.rs`), match state and due lookups (`match_state.rs`, `lookups.rs`), Locked fields (`metadata.rs`, `show_metadata.rs`), Ratings (`ratings.rs`), admin edits (`corrections.rs`, `admin.rs`, `hidden.rs`) |
| `ports/` | the broker (`broker.rs`; MQTT in `mqtt_broker.rs`, `mqtt_client.rs`), buckets (`storage.rs`), the clock (`clock.rs`; a fake one moves forward instead of waiting), TMDB (`tmdb.rs`; 429 is `RateLimited`) |
| `jobs/` | the job listener (ADR 0008): messages → `catalogue/jobs.rs`, placing on `completed`, restarts; ack after handling. Stuck jobs (`check.rs`), who is registered (`workers.rs`) |
| `reconcile.rs` | manifests in `final` → Missing or Ready again |
| `queue/` | the TMDB queue (ADR 0007): jobs by priority (`mod.rs`), the worker and the rating sweep (`worker.rs`), the rate limiter (`limiter.rs`) |
| `matcher/` | TMDB lookups and image downloads (`mod.rs`), one queue job (`jobs.rs`), Ratings (`ratings.rs`), the lookups an admin asks for (`admin.rs`) |
| `http/` | axum routes per part of the API, merged in `mod.rs`; the start page (`index.rs`); the API reference (`api_docs.rs`; Scalar's script is embedded, [`vendor/scalar/`](vendor/scalar/README.md)). Handlers take `State<Catalogue>`, or `State<Matcher>` for TMDB (the admin's: ahead of queued jobs). Admin routes in `http/admin/`: add a module and merge its `routes()` in `admin/mod.rs` |
| `app.rs` | builds everything; used by `main.rs` and the tests |
| `db.rs`, `migrations/` | SQLite connection, portable-SQL migrations (ADR 0002) |

## Documenting an endpoint

The API reference (`/api-docs`, `/openapi.json`) is generated from the handlers with
[utoipa](https://docs.rs/utoipa). A new endpoint:

1. Annotate the handler with `#[utoipa::path(method, path = "...", tag = "...", params(...),
   request_body = ..., responses(...))]`: every status it answers, errors as `body = ErrorBody`.
   Its doc comment's first line is the summary: one line, in the glossary's terms.
2. Register it with `.routes(routes!(handler))` on the module's `OpenApiRouter`, one `routes!` per
   path (handlers of the same path together): this adds it to the router and the reference at once.
   Clippy rejects the calls that add only a route, like `.route(...)` (`clippy.toml`). If `routes!`
   cannot express the path, allow the call with a reason and add the spec entry by hand, as
   `http/images.rs` does.
3. Derive `ToSchema` on the types it takes and answers (`#[schema(as = Name)]` for a glossary
   name, `example = json!(...)` on request bodies).

`tests/api_reference.rs` checks the other direction: every path in the reference is served, with
exactly the documented methods (the `Allow` header of a 405).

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
  eTag), `upload_same(key)` (the same file again: same eTag, new event; `advance` first),
  `redeliver_upload(key)` (its event once more), `upload_without_event(key)`, `accept(key, worker)`,
  `complete(key, worker)`, `fail(key, worker, error)`, `worker_gone(worker)` (its last will),
  `remove_upload(key)`; `start_retranscode(key)` (a re-upload a transcoder has started on: old output
  removed), `lose_output(key)` (output deleted, then a reconcile: Missing). Raw messages:
  `send_job_event(json)` (build one with `job_event(key, worker, json!({"event": …}))`),
  `send(Source::Ingest, common::ingest_event(key, etag, at_ms))`. `published_tasks()` lists the
  restarts published on `dodoglass/transcode`. `put(&bucket, key, bytes)`, `delete_prefix(&bucket,
  prefix)` for the buckets (`buckets.ingest`, `buckets.final_`, `buckets.assets`, in memory;
  `ingest`'s eTags depend only on the content, as RustFS's do).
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
- **Transcoders and the job check:** `register(worker, slots)` (again after a reconnect: the same
  process), `kill_silently(worker)` (no last will; registering again is a new process),
  `restart_broker()` (it forgets every registration), `check_jobs()` (one check),
  `check_jobs_for(duration)` (the clock moves on, with a check every minute).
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
  moves only when nothing runs, so this waits for no real time. It fails after 10 s of real time
  (the paused clock stands still while anything runs) if the asset server never goes idle: a task
  keeps waking itself, or TMDB is unreachable and the worker retries on the fake clock (drain
  instead).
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

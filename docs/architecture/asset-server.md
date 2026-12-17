# Asset server

The asset server owns the **catalogue**: which Movies, Shows, Seasons and Episodes exist, their
descriptive information (name, year, imdbID, description, image, Rating) and which Media files
belong to them. It plays both the *Library service* and the *Metadata service* of the
[system architecture](architecture.md); they can be split later if enrichment needs its own scaling.

Terms: `GLOSSARY.md`. Decisions: ADR 0002–0005, 0007, 0008 ([overview](adr/README.md)).

| | |
|---|---|
| Source | `application/asset-server/` (Rust, axum, Diesel); running, settings, code layout and tests in its `README.md` |
| Database | SQLite through Diesel, migrations run at startup; Postgres later (ADR 0002). Until then only **one** instance may run |
| Metadata | [TMDB](https://www.themoviedb.org), one configurable language (default `en-US`); without an API key no lookups run |
| Images | bucket `assets`, original size from TMDB |
| Not built yet | several metadata languages at once, periodic refresh of fields other than the Rating, image resizing, typed attributes of Media files (edition, audio language), authentication |

## Upload layout

Where a video is uploaded in `ingest` decides what it is (ADR 0003). The year is **required**.

```
movies/<Name> (<Year>)/<label>.<ext>
shows/<Name> (<Year>)/Season <n>/S<nn>E<nn>[ anything].<ext>
shows/<Name> (<Year>)/Specials/S00E<nn>[ anything].<ext>
```

| Upload | Becomes |
|---|---|
| `movies/The Matrix (1999)/matrix.mkv` | Movie *The Matrix* (1999), Media file labelled "matrix" |
| `movies/The Matrix (1999)/matrix-directors-cut.mkv` | second Media file of the same Movie |
| `shows/Breaking Bad (2008)/Season 01/S01E02 - Cat's in the Bag.mkv` | Show *Breaking Bad* (2008), Season 1, Episode 2 |
| `shows/Breaking Bad (2008)/Specials/S00E01.mkv` | Season 0 (specials), Episode 1 |
| `movies/The Matrix/matrix.mkv` (no year), `misc/clip.mp4`, `Season 01/S02E01.mkv` | **Unassigned media file**, attached by an admin |

Nothing uploaded is rejected: what does not fit waits for an admin. Name and year should be TMDB's
(case and punctuation don't matter), otherwise the entry lands in Needs review.

## How a Media file gets in

Every upload is a **Transcode job** the asset server tracks (ADR 0008). The transcoders take the
uploads themselves; the asset server only listens and restarts the jobs of transcoders that die.

```mermaid
sequenceDiagram
    autonumber
    participant S as RustFS
    participant T as Transcoder
    participant A as Asset server
    S-)T: dodoglass/ingest
    S-)A: dodoglass/ingest
    Note over A: job Queued
    T-)A: accepted (dodoglass/jobs)
    Note over A: Running
    T->>S: write HLS + DASH to final
    T-)A: completed (dodoglass/jobs)
    T->>S: delete the input
    Note over A: Done: Media file Ready,<br/>TMDB lookup queued
```

- **Steps 1–2:** each subscribes in its own group (`$share/transcoders/…`, `$share/assets/…`), so
  one transcoder takes each upload, and transcoding does not need the asset server.
- **Steps 3 and 5:** the transcoder waits for the broker's confirmation of each job event
  ([Transcoder](transcoder.md#jobs-and-restarts)).
- **One MQTT connection** for uploads, job events and worker registrations (`dodoglass/workers/+`, not
  shared: only then the broker sends the retained registrations on every connect). Its session is
  persistent (`--mqtt-session-expiry`, default 1 day): the broker keeps the messages while the asset
  server is down. Each message is acknowledged once handled; one that could not be handled comes
  again. Every message may arrive twice and changes nothing the second time.

**When a transcoder dies:** its registration on `dodoglass/workers/<worker>` is cleared by its last
will, and its Running jobs are restarted. A `failed` from the transcoder (ffmpeg hung, an upload
failed) is handled the same way.

```mermaid
sequenceDiagram
    participant B as Broker
    participant A as Asset server
    participant T as Other transcoder
    B-)A: w1 is gone<br/>(its last will)
    Note over A: w1's Running jobs:<br/>upload still there?
    A-)T: restart (dodoglass/transcode)
    T-)A: accepted (dodoglass/jobs)
```

### Transcode jobs

```mermaid
stateDiagram-v2
    [*] --> Queued: upload
    Queued --> Running: accepted
    Running --> Done: completed
    Running --> Queued: failed / gone,<br/>attempts left
    Running --> Failed: third attempt
    Queued --> Queued: message lost
    Queued --> Closed: upload gone
    Failed --> Queued: admin restart
```

| Rule | |
|---|---|
| Attempts | 3 per round; a restart is the next attempt. After the third ends without `completed`, the job is **Failed** with its last error |
| Restart | checks that the upload is still in `ingest` with the job's eTag, then publishes `{bucket, key, etag}` on `dodoglass/transcode`; otherwise the job is **Closed**, with the reason |
| Admin restart | `POST /admin/jobs/{id}/restart`: a new round, for a Failed, Closed or Queued job |
| Job check | every `--job-check-interval` (default 1 min), for what no message reports: see below |
| New upload | starts a new round (Queued, attempt 1), also when it is the same file again |
| Duplicates | an upload event counts once: the same or an older `eventTime` than the job's changes nothing (the eTag can't tell, the same file has the same one). A job event changes a job only in the state it expects: `failed` and a last will only end an attempt Running on that worker; `completed` for an older version places nothing |

**The job check** finds two kinds of stuck jobs:

| Job | Stuck when | Then |
|---|---|---|
| Running | its transcoder hasn't been registered for 2 minutes (a reconnect takes about one at most), or a newer process registered under its name | the attempt ended, as with a last will |
| Queued | for 1 minute, while at least one transcoder was registered and none was full | published again; no attempt counted |

- **Full** means as many jobs as the registration has slots. The broker may queue a job for a full
  transcoder while another is idle, so while one is full, a Queued job may just be waiting.
- **No transcoder registered:** nothing is published; the jobs go out a minute or two after one
  registers. **Broker away:** nothing is decided until it is back.

**Job events for an unknown job** (the asset server missed its upload) open it: `accepted` as Running,
`completed` as Done, `failed` as its first attempt, which is then restarted or Closed as usual.

Uploads whose job is not Done are not in the read API; admins see them in `GET /admin/jobs`.

### Placement

The upload key in `completed` decides where the Media file goes (ADR 0003). The Media file's id is
the task id, computed from the key by the crate `dodoglass-ids`, which both services use (ADR 0004).

```mermaid
flowchart LR
    K["upload key"] --> P{"fits the<br/>upload layout?"}
    P -->|"movies/…"| M["Movie<br/>+ Media file"]
    P -->|"shows/…"| E["Show → Season<br/>→ Episode<br/>+ Media file"]
    P -->|"else"| U["Unassigned<br/>media file"]
```

- **Finding the owner:** a Movie or Show by folder name and year (`folder_name`, `folder_year`, kept
  apart from the displayed `name`, `year`), a Season and an Episode by number; missing ones are
  created.
- **Unicode:** the key is read in NFC for placing and for the id, so NFC and NFD spellings are the
  same Media file. It is stored as uploaded (S3 keys are byte-exact; the admin API shows the real
  path); a re-upload under the other spelling stores that spelling.
- **Labels** are the file name without extension, unique per owner: `matrix.mkv` and `matrix.mp4`
  become "matrix" and "matrix (mp4)"; a number is added if that is taken too.
- **A re-upload to the same path** is a new version of the same Media file: it keeps its id, owner,
  Label and default flag and is Ready again with the new output.

### Media file states

```mermaid
stateDiagram-v2
    [*] --> Ready: job Done
    Ready --> Missing: manifest gone
    Missing --> Ready: manifests back
    Ready --> [*]: admin removes it
    Missing --> [*]: admin removes it
```

- **The reconciler** (at startup and every `--reconcile-interval`, default 300 s) checks every Media
  file's manifests in `final`: one gone makes it Missing, all back make it Ready. It never places
  or deletes anything. The catalogue is the only record of what is Ready: back up the database.
- While a re-upload is transcoded, its old output is removed, so a reconcile may find it Missing
  until `completed`.
- **Only an admin removes a Media file**: `final/<id>/` is deleted, then its row.
- **Hidden:** a Movie or Episode without a Ready Media file is Hidden, not deleted, so a re-upload
  brings it back with its metadata and Locked fields. A Season is Hidden without a listed Episode,
  a Show without a listed Season.
- **Default media file:** the first one placed. The stored default moves only when an admin picks
  another or removes it; when it is removed, the oldest remaining Ready one (by first placing) takes
  over, or else the oldest remaining one. While it is Missing, the read API marks the oldest Ready one as default
  without storing that. Labels and the default are kept per owner, so Movies and Episodes share the
  rules.

## Metadata from TMDB

```mermaid
flowchart TB
    New["new Movie or Show<br/>(folder name + year)"] --> Search["TMDB search"]
    Search -->|"exactly one:<br/>same name + year"| Match
    Search -->|"none or several"| Review["Needs review<br/>(top 5 candidates)"]
    Search -->|"TMDB down"| Retry["retry later"] --> Search
    Review -->|"admin picks"| Match
    Match --> Children["Seasons + Episodes<br/>by number"]
```

- **Automatic Match** only when exactly one result has the same year and the same name, ignoring
  case and punctuation (`/search/movie`; `/search/tv` with the first-air year). A wrong automatic
  Match is worse than one waiting for review.
- **A Match fills** every field that is not Locked, and the Rating (never locked). Until then the
  entry shows its folder's name and year, so it can be watched before its metadata is fixed.
- **TMDB unreachable or failing (5xx):** retried after 30 s, doubling up to 1 h, then hourly for as
  long as it lasts; the entry stays `retrying`. An outage never fills Needs review. Rate limiting
  (429) is handled by the [queue](#tmdb-queue).
- **Seasons and Episodes** of a matched Show are looked up by number (`/tv/{id}/season/{n}`,
  `…/episode/{e}`), with no search and no review; also those that appear later. One TMDB does not
  know (404, common for specials) is `not_found` and keeps its number as name ("Season 2",
  "Specials", "Episode 3"). A Show in Needs review leaves them unlooked-up until it has a Match.
- **Fetched once**, when an entry first appears; again only when an admin asks. The Rating is the
  exception ([Ratings](#ratings)).
- **Images** (poster, still) are downloaded once, original size, to `assets/posters/<TMDB file
  name>` and served by `GET /images/<key>`: browsing never calls TMDB. No image on TMDB: none is
  stored; a Season falls back to its Show's poster, an Episode to its Season's. Placeholders are
  the frontend's job.

| Level | Fields from TMDB | Rating |
|---|---|---|
| Movie | name, year, imdbID, TMDB id, description, poster | its details |
| Show | name, first-air year, imdbID, TMDB id, description, poster | its details |
| Season | name, description, poster | none |
| Episode | name, description, still, air date, TMDB id, imdbID | from its Season's details |

Show and Episode imdbIDs come with `append_to_response=external_ids`.

### TMDB queue

Every background TMDB request goes through one in-memory queue, worked off by one worker behind one
rate limiter (ADR 0007): indexing new uploads is never held up by Ratings, and nothing in the asset
server can exceed TMDB's limits on its own.

```mermaid
flowchart LR
    P1["1 · new"] --> W["worker"]
    P2["2 · retry"] --> W
    P3["3 · Rating"] --> W
    W --> L["rate<br/>limiter"]
    Admin["admin<br/>action"] -->|"first"| L
    L --> TMDB(["TMDB"])
```

- **Priorities:** *new* (entries just placed, a matched Show's Seasons and Episodes), *retry*
  (backoff over after an outage, or a 429), *Rating* (the sweep).
- **One job per entry** (Movie, Show, Season, Episode); queuing it again keeps one job at the higher
  priority. First in, first out within a priority, so a large import is indexed in upload order.
- **A job decides at run time**, from the catalogue: look the entry up if it is new or its retry is
  due, else fetch its Rating if stale, else nothing. A Season's details are fetched once and shared
  with its Episodes' jobs (their Ratings); each Episode still costs one request for its details.
- **Rate limiter**, shared by every TMDB request including images: at most `--tmdb-concurrency`
  (default 4) in flight and `--tmdb-rate` (default 20) started per second. On a 429 every request
  waits for `Retry-After` (10 s without one) and the job goes back as *retry*.
- **Admin actions** (pick a Match, refresh, attach from a TMDB id) run within their HTTP request and
  take the limiter ahead of queued jobs.
- **The database stays the source of truth:** at startup the queue is filled again with everything
  due (new entries, due retries, stale Ratings).

### Ratings

A Rating changes all the time, so it is refreshed periodically (ADR 0005); each Movie, Show and
Episode records when it was last fetched.

- **The sweep** runs every `--rating-sweep-interval` (default 1 h) when a TMDB key is set, and
  queues every Rating older than `--rating-max-age` (default 7 days), never-fetched first, then
  oldest first, at the queue's lowest priority. No batch limit: the limiter paces them.
- **One request per Movie, Show or Season** (for all its Episodes) per maximum age. Only the Rating
  changes.
- **Only matched entries** have one; the others have `rating: null`.
- **TMDB unavailable** keeps the Rating and its timestamp, so the next sweep queues it again. TMDB
  refusing (it no longer knows the entry) records the attempt, so the entry waits a maximum age.

## Admin actions

The admin API (`/admin/…`) changes the catalogue; the [API reference](#api) has every endpoint.
The rules behind them:

| Action | Rule |
|---|---|
| Pick a Match | any TMDB id; every field that is not Locked is refilled, the entry leaves Needs review. A Show's Seasons and Episodes lose what they had from the old Match (Locked fields kept) and are looked up again, within the request |
| Refresh | fetch again by the Match (a Show with its Seasons and Episodes), or search again if there is none. A Season or Episode only once its Show has a Match |
| Edit a field | sets it and makes it a **Locked field**; `null` empties it (not a Movie's or Show's name and year). Shows in the read API at once, also before a Match; an entry edited before its first lookup is still looked up |
| Unlock | the next Match or refresh fills it from TMDB again. The Rating can be neither edited nor locked |
| Set the default | a Ready, assigned Media file |
| Rename a Label | not empty, unique within its owner |
| Remove a Media file | deletes `final/<id>/` and the row; the owner stays, Hidden if nothing is Ready, and a new upload brings it back |
| Delete a Hidden entry | for good, with everything below it and its Media files' output. The same folder uploaded again is a new entry, looked up again |
| Attach an Unassigned media file | to an existing Movie or Episode, named by folder names and years. The Label follows the upload rule; it becomes the default only if the owner had none; a re-upload to the same path keeps it attached |
| Attach to a new entry | from a TMDB id: a Movie, or an Episode of a Show, with that Match and TMDB's name and year as folder, so later uploads there join it (an existing entry with that folder is used). Nothing is created if TMDB fails |
| Restart a job | see [Transcode jobs](#transcode-jobs) |

## Data model

```mermaid
erDiagram
    MOVIE ||--o{ MEDIA_FILE : has
    SHOW ||--|{ SEASON : has
    SEASON ||--|{ EPISODE : has
    EPISODE ||--o{ MEDIA_FILE : has
    MOVIE ||--o| MOVIE_METADATA : has
    SHOW ||--o| SHOW_METADATA : has
```

| Table | Holds |
|---|---|
| `movie`, `show` | `folder_name`, `folder_year` (the placement identity), displayed `name`, `year` |
| `season`, `episode` | `number` (Season 0: specials) |
| `media_file` | id (= task id), `source_key`, `movie_id` **or** `episode_id` (a `CHECK`; neither while Unassigned), `label`, `is_default`, `state` (`ready`, `missing`), the manifest keys |
| `movie_metadata`, `show_metadata` | match state, retry backoff, TMDB fields, `locked_fields`, Rating (`rating`, `votes`, `rating_updated_ms`). No row: not looked up yet |
| `season_metadata`, `episode_metadata` | the same for Seasons and Episodes (`matched`, `not_found`, `retrying`); Episodes also a Rating |
| `movie_candidate`, `show_candidate` | the top 5 results of a Needs review |
| `transcode_job` | one per upload: key, eTag, upload time, state, worker and when it accepted, attempt, last error |

- The Default media file is a flag on the Media file, kept to one per owner by a partial unique
  index, so Movies and Episodes share one rule; so are Labels.
- `locked_fields` is a JSON array of field names. Lockable: Movie and Show `name`, `year`,
  `imdb_id`, `description`, `image`; Season `name`, `description`, `image`; Episode those of a
  Season plus `air_date`, `imdb_id`.
- Migrations stay within SQL that SQLite and Postgres both accept (ADR 0002).

## API

**Reference:** `GET /api-docs` (<http://127.0.0.1:8090/api-docs> in development) lists every
endpoint with its parameters, bodies, answers and status codes, and tries them out. It is generated
from the handlers (OpenAPI, also at `GET /openapi.json`); clippy rejects a route
missing from it. The page needs no internet. `GET /` is a start page linking it and the lists.

| Part | Who uses it | What it shows |
|---|---|---|
| Read API (`/movies`, `/shows/…`, `/images/…`) | the frontends, through the [gateway](infrastructure.md#gateway-infragateway) | only entries that are not Hidden, and only Ready Media files: viewers see what plays |
| Admin API (`/admin/…`) | an admin, until the admin frontend exists | everything, Hidden and Missing included, plus Transcode jobs: what needs fixing |

- Per Media file the read API gives the **manifest keys** (`final/<id>/hls/master.m3u8`,
  `final/<id>/dash/manifest.mpd`), not streams: they are paths on the gateway,
  which gets the files straight from storage.
- Media files are ordered by Label. A Hidden or unknown Show or Season answers 404.
- The admin API has **no authentication**: it listens on localhost only, like the development setup
  of MQTT and RustFS. Real authentication comes with the User service.

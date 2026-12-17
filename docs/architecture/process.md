# The whole process, step by step

One video from upload to catalogue: `movies/The Matrix (1999)/matrix.mkv`. Every step says what
happens and where to see it; the linked pages have the details and the reasons.

## Who takes part

| Part | Role |
|---|---|
| **RustFS** | stores every file, in three buckets: `ingest` (uploads), `final` (finished videos), `assets` (posters, stills) |
| **Mosquitto**, the broker | passes messages between the others; stores no videos and decides nothing |
| **Transcoder**, one or more | turns an upload into streamable video; remembers nothing |
| **Asset server**, exactly one | tracks the jobs, keeps the catalogue (SQLite), gets the metadata, serves the API |
| **Gateway** (Traefik) | passes the frontends on to the read API and the finished videos |
| **TMDB**, external | names, descriptions, images, Ratings |

```mermaid
flowchart TB
    A["1 · Upload<br/>(you)"] --> B["2 · Hand out<br/>(RustFS, broker)"]
    B --> C["3 · Transcode<br/>(transcoder)"]
    C --> D["4 · Finish<br/>(transcoder)"]
    D --> E["5 · Place in the catalogue<br/>(asset server)"]
    E --> F["6 · Metadata<br/>(asset server, TMDB)"]
    F --> G["7 · Serve<br/>(asset server, gateway)"]
    G --> H["8 · Upkeep<br/>(asset server)"]
```

## 0. Before the first upload

`go-task dev` starts everything, the infrastructure first:

- RustFS and Mosquitto start in Docker. The setup job creates the buckets and tells RustFS to
  announce new videos in `ingest`.
- The asset server creates or updates its database, checks the videos it knows, queues due TMDB
  lookups, and signs up at the broker for uploads, job events and transcoders.
- The transcoder registers at the broker with its name and its slots (4 by default: that many
  videos at once), and leaves a **last will**: a message the broker sends if the transcoder
  disappears.

## 1. Upload

1. You put the file into `ingest`. **The path says what it is:** a Movie called *The Matrix* from
   1999, with a version labelled "matrix" ([upload layout](asset-server.md#upload-layout)).
2. RustFS waits until the upload is complete, then publishes an event on `dodoglass/ingest`. Only
   `.mp4`, `.mov` and `.mkv` in lowercase are announced; anything else just lies there.

## 2. Hand out

The broker delivers the event twice:

3. **To the asset server**, which opens a [Transcode job](asset-server.md#transcode-jobs): **Queued**.
4. **To one transcoder**, even if several run. Each takes as many as it has slots; the rest wait in
   the broker.

Both compute the same id from the path, `movies_The_Matrix__1999__matrix-48c3476c`. It names the job,
the output folder and the catalogue entry, so they always mean the same video
([Task ids](transcoder.md#task-ids)).

*See it:* <http://127.0.0.1:8090/admin/jobs>, or `go-task infra:watch` for every message.

## 3. Transcode

5. The transcoder publishes **`accepted`** on `dodoglass/jobs` and waits for the broker to confirm it.
   **No message, no work:** without the confirmation it doesn't start and hands the upload back.
6. The asset server sets the job to **Running** and notes which transcoder has it.
7. ffprobe reads the resolution, frame rate, length and audio track.
8. ffmpeg transcodes twice, first to **HLS**, then to **DASH**, the two common streaming formats.
   Each gets five quality levels, from 360p to 1080p, cut into 4-second segments, so a player can
   switch with the connection. A **manifest** lists them: `hls/master.m3u8`, `dash/manifest.mpd`.
9. Nothing is stored on the transcoder's disk: ffmpeg reads the original straight from `ingest`, and
   every finished file goes straight to `final/<id>/` ([Efficiency](efficiency.md)).

*See it:* the `[transcoder:serve-s3]` lines in the terminal. 30 seconds of 1080p take about 30
seconds here.

## 4. Finish

A video counts as finished only when all of this holds, for both formats:

10. ffmpeg ended without an error;
11. every file it produced is stored in `final`, and none failed;
12. the manifest really is in `final`.

Then, in this order:

13. The transcoder publishes **`completed`** with the paths of both manifests and waits for the
    broker's confirmation.
14. Only then it deletes the original from `ingest`, and only if it wasn't replaced meanwhile.
15. It acknowledges the upload to the broker, which frees the slot.

So until the result is safely announced, the original is still there and the work can be repeated
([Jobs and restarts](transcoder.md#jobs-and-restarts)).

## 5. Place in the catalogue

16. The asset server receives `completed` and sets the job to **Done**.
17. It reads the path again and [places the video](asset-server.md#placement):

    | Path | Result |
    |---|---|
    | `movies/<Name> (<Year>)/…` | Movie |
    | `shows/<Name> (<Year>)/Season <n>/S<nn>E<nn>…` | Show → Season → Episode |
    | anything else | **Unassigned**, until an admin attaches it |

18. Missing entries are created. The video becomes a **Media file** of the Movie or Episode; the first
    one is the default.
19. The Media file is **Ready**. From here on the Movie is in the read API, under its folder's name and
    year until the metadata arrives.

*See it:* <http://127.0.0.1:8090/movies>, `/shows`, or `/admin/unassigned-media-files`.

## 6. Metadata

20. New entries join the [TMDB queue](asset-server.md#tmdb-queue), ahead of retries and Ratings. At
    most 4 requests run at once and 20 start per second.
21. The asset server searches TMDB for the name and year.

    | TMDB finds | Result |
    |---|---|
    | exactly one entry with this name and year | **Match** |
    | none, or several | **Needs review**: an admin picks one of up to 5 candidates |
    | nothing, because it can't be reached | tried again later; nobody has to do anything |

22. A Match fills in the name, year, description, imdbID and Rating, and downloads the poster to
    `assets`.
23. For a Show, its Seasons and Episodes follow by number, with their own names, descriptions and
    images.

*See it:* `/movies` again, or `/admin/needs-review`.

## 7. Serve

24. The **read API** (`/movies`, `/shows`, `/images`) lists what can be played: metadata, versions, and
    where each manifest is.
25. The **admin API** (`/admin/…`) shows everything else and corrects it: pick a Match, edit a field
    (it is then **Locked** and never overwritten), attach, rename, delete, restart a job
    ([Admin actions](asset-server.md#admin-actions)).

Every endpoint can be tried at <http://127.0.0.1:8090/api-docs>.

26. The **gateway** is the frontends' one address: the read API under `/api/…`, and each manifest under
    its path, `/final/…`. A player opens the manifest and fetches segment after segment, straight from
    RustFS ([Gateway](infrastructure.md#gateway-infragateway)).

*See it:* <http://localhost:8088/api/movies>. User accounts and the frontends are
[planned](architecture.md).

## 8. Upkeep

| When | What |
|---|---|
| every 5 minutes, and at startup | check that the manifests of every Media file still exist. One gone: **Missing**, and not listed until it is back |
| every minute | check that every open job is still backed: a Running one by a registered transcoder, a Queued one by a message on its way ([job check](asset-server.md#transcode-jobs)) |
| every hour | queue Ratings older than 7 days for a refresh |
| only when an admin asks | fetch any other metadata again |

## When something goes wrong

| What | Noticed by | Then |
|---|---|---|
| The file is broken, or an upload to `final` fails | the transcoder | `failed`, the job is restarted |
| ffmpeg hangs | the transcoder: no progress for 5 minutes | `failed`, the job is restarted |
| The transcoder crashes | the broker: connection gone, it sends the last will | the job is restarted |
| Its machine or network vanishes | the broker: no sign of life for about 45 seconds | the same |
| The broker goes down together with the transcoder | the asset server's check: the transcoder isn't registered for 2 minutes | the same |
| No transcoder runs, or one dies before `accepted` | the asset server's check: Queued for a minute although no transcoder is full | the upload is published again, once one runs; no failed attempt |
| The broker can't confirm a message | the transcoder, after three tries | the upload is handed back, the original kept |
| The asset server is down | nobody has to | transcoding goes on; the broker keeps its messages for a day |
| TMDB is down | the asset server | lookups are retried; videos play without metadata |

**Restarting** means: the asset server checks that the original is still in `ingest` and publishes it
on `dodoglass/transcode`; any transcoder takes it and starts from the beginning. After **three failed
attempts** the job is **Failed** and waits for an admin. If the original is gone, it is **Closed**.
Uploading again, even the same file, always starts over with three new attempts.

## The states at a glance

| Of | States |
|---|---|
| a Transcode job | Queued → Running → **Done**, or Failed, or Closed |
| a Media file | **Ready** ↔ Missing |
| a Movie's or Show's metadata | not looked up → **matched**, Needs review, or retrying |

All terms: `GLOSSARY.md` in the repository.

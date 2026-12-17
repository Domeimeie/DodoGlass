# Transcoder

A Rust program that wraps **ffmpeg**: it turns a video, or a folder of `.mp4`, `.mov` and `.mkv`
files, into **HLS** and **DASH**, each with several quality levels ("renditions") in one manifest.
Several videos run in parallel. It is the Transcoder of the [system architecture](architecture.md).

| Mode | Started with | For |
|---|---|---|
| Interactive | `transcoder samples/` | a full-screen progress view (TUI) |
| Headless | the same, `--headless` or without a terminal | scripts and CI |
| Service | `transcoder --service` | the platform: an unattended, stateless worker that takes tasks from PubSub; on MQTT and S3 it never stores the video on its own disk ([Efficiency](efficiency.md)) |

Source: `application/transcoder/`; how to run it, every option and the ladder config are in its
`README.md`.

## Structure

`main.rs` reads the command line and wires the modules together; ffprobe and ffmpeg do the media
work.

```mermaid
flowchart TB
    Main["main.rs"] --> Modes["tui.rs · headless.rs<br/>service.rs"]
    Main --> Core["config.rs · probe.rs<br/>ffmpeg.rs · runner.rs"]
    Modes --> Core
    Modes -->|service| IO["pubsub/ · storage.rs<br/>upload.rs"]
    Core -->|runs| Bins[["ffprobe, ffmpeg × N"]]
    IO <--> Ext[("broker, buckets<br/>or mock-pubsub/, out/")]
```

| Module | Responsibility |
|---|---|
| `main.rs` | CLI and environment variables (clap), picks the mode; in interactive and headless mode finds and probes the inputs and builds the jobs |
| `config.rs` | loads and validates `ladder.toml` (or the built-in copy) |
| `probe.rs` | runs `ffprobe`: duration, resolution, frame rate, audio or not |
| `ffmpeg.rs` | data model, and config + source info → ffmpeg arguments |
| `runner.rs` | runs ffmpeg jobs on tokio and reports progress as events (`run_all`, `run_job`) |
| `tui.rs`, `headless.rs` | the two front ends (ratatui; plain text) |
| `service.rs` | service mode: tasks, job events, status, hang watchdog, shutdown; the `ObjectStorage` trait |
| `pubsub/mod.rs` | the `PubSub` and `Publisher` traits, message types, and `Ack` |
| `pubsub/mock.rs`, `pubsub/mqtt.rs` | the file-based and the MQTT 5 backend |
| `pubsub/confirmed.rs` | job events with the broker's confirmation, on a connection of their own |
| `pubsub/s3_event.rs` | an S3 bucket notification (as RustFS sends it) → bucket, key, eTag |
| `storage.rs` | S3 (`object_store`): presigned read URLs, uploads, looking up manifests, deleting old output and inputs |
| `upload.rs` | HTTP endpoint on 127.0.0.1 that ffmpeg PUTs its output to; passes each file on to the bucket |

| Type | What it is |
|---|---|
| `Video` | one input: what ffmpeg opens (a path, or a presigned URL plus the eTag to pin), name, output, and the ffprobe result or why probing failed |
| `OutDir` | where a job writes: a folder, or an HTTP upload target (`url` for ffmpeg, `shown` = `s3://…` for logs) |
| `Job` | one ffmpeg run: **one video in one format**. 6 videos in HLS + DASH are 12 jobs |
| `Task` / `Input` | service mode: one unit of work; its input is a file or a bucket object (bucket, key, eTag). Carries the `Ack` |
| `Event` | a message from the runner to the front end |
| `Outcome` | how a job ended: done, failed (with the reason) or cancelled |

## Runtime (interactive and headless)

Jobs run on a **tokio** runtime with N worker threads (`--threads`, default 4). A **semaphore** with
N permits starts them in list order, at most N ffmpeg processes at a time. The front end runs on the
main thread and only receives events, so the transcoding logic does not know which front end is
active.

```mermaid
sequenceDiagram
    participant UI as tui.rs / headless.rs
    participant Run as runner.rs
    participant FF as ffmpeg × N
    Run-->>UI: JobStarted (got a permit)
    Run->>FF: start
    loop while it runs
        FF->>Run: -progress lines (stdout)
        Run-->>UI: Progress
        FF->>Run: log lines (stderr)
        Run-->>UI: Log
    end
    FF->>Run: exit status
    Run-->>UI: JobFinished, permit released
    Run-->>UI: AllDone (after the last job)
```

- **Progress** comes from `-progress pipe:1` (about twice a second): a job's percentage is
  `out_time_us` over the ffprobe duration, the overall one the average over all jobs.
- **Failures:** an unreadable file is reported and skipped (for a single-file input: an error); a
  failing job does not stop the others.
- **Cancel** (`q` in the TUI) sets a shared flag: running jobs kill their ffmpeg at the next
  progress line, queued jobs end cancelled without starting.
- **Exit code** is non-zero if any input was unreadable or any job failed or was cancelled.
- **CPU:** each ffmpeg already uses every core, so N parallel jobs share the CPU. More mainly helps
  short videos and the decoding and muxing steps; the TUI's speed graph shows what suits a machine.

## Service mode

No TUI, no input argument: tasks arrive over PubSub, job events and status go back, logs go to
stdout. It keeps no state: the asset server tracks the jobs and restarts them (ADR 0008).

```mermaid
sequenceDiagram
    participant Bus as PubSub
    participant Svc as service.rs
    participant Run as ffmpeg
    Svc->>Bus: register worker
    loop while running
        Bus-->>Svc: task (when a slot is free)
        Svc->>Bus: accepted (confirmed)
        loop each format
            Svc->>Run: run_job
            Note over Svc: wait for uploads,<br/>check manifest
            Svc-)Bus: status (best-effort)
        end
        Svc->>Bus: completed / failed (confirmed)
        Note over Svc: delete input,<br/>acknowledge task
    end
    Svc->>Bus: unregister worker
```

### Channels

| Mock channel | MQTT topic | Direction |
|---|---|---|
| `transcode.tasks/` | `$share/transcoders/dodoglass/ingest` | uploads → worker |
| `transcode.tasks/` | `$share/transcoders/dodoglass/transcode` | restarts `{bucket, key, etag}` from the asset server, uploads handed back by a worker → worker |
| `transcode.jobs.jsonl` | `dodoglass/jobs` | job events → asset server, each confirmed |
| `transcode.status.jsonl` | `dodoglass/status` | status → anyone, best-effort |
| `workers/<id>.json` | `dodoglass/workers/<id>` (retained) | registration; removed on exit, over MQTT also by the last will |

Who else uses these topics: [Infrastructure](infrastructure.md#data-flow).

A **task**, as the mock takes it (over MQTT it is made from the
[S3 event](infrastructure.md#the-event-message), its id from the key):

```json
{"id": "holiday-2024", "input": "/data/in/holiday.mp4", "formats": ["hls", "dash"]}
```

| Field | Required | Meaning |
|---|---|---|
| `id` | no (mock: file name) | task name and output folder `<out>/<id>`. Letters, digits, `-`, `_`, `.` |
| `input` | yes | a path **the service** can read, or `{"bucket", "key", "etag"}`. Ends in `.mp4`, `.mov` or `.mkv`, any case |
| `formats` | no | `hls`, `dash` or both; default: `--format` |

### Jobs and restarts

**No message, no work** (ADR 0008). The order of one task:

| Step | Without the broker's confirmation (tried twice more, after 5 s and 20 s) |
|---|---|
| 1. publish `accepted` on `dodoglass/jobs` | not started, the upload is handed back |
| 2. each format: transcode, wait until its output is stored, check that its manifest is there | |
| 3. publish `completed` (or `failed`) | the input stays, the upload is handed back |
| 4. delete the input, acknowledge the upload message | |

```json
{"event": "accepted", "task": "sample-de8f39c7", "worker": "host-42",
 "input": {"bucket": "ingest", "key": "sample.mp4", "etag": "…"}, "time_ms": 1793128170038}
{"event": "completed", …, "manifests": {"hls": "sample-de8f39c7/hls/master.m3u8", "dash": "…"}}
{"event": "failed", …, "error": "no progress from ffmpeg for 300 s"}
```

- **Confirmation:** job events use a second MQTT connection (`<worker>-jobs`) on which they are the
  only QoS 1 messages, one at a time, so the next PUBACK is theirs (rumqttc does not say which
  publish a PUBACK answers). No PUBACK within 10 s, or a lost connection, and that connection is
  replaced before the next event. Hand-backs use a third one (`<worker>-handback`). The schema
  (`JobMessage`) is in `dodoglass-ids`, shared with the asset server.
- **Hang watchdog:** if ffmpeg's position does not move for `--stall-timeout` seconds (default
  300), ffmpeg is killed and the task ends `failed`, like any other failure (unreadable input,
  failed upload).
- **Waiting for the output:** ffmpeg exits before its last files are stored, some not even accepted
  by `upload.rs` yet. `settle` accepts those, then waits until every file of this task and format is
  stored, skipped as outdated, or failed. No file finished for `--stall-timeout` seconds: `failed`.
- **Manifest check:** `hls/master.m3u8` or `dash/manifest.mpd` must be in the output (bucket or
  folder), or the task ends `failed`. A lookup without an answer is tried 3 times, 3 s apart. The
  segments a manifest lists are not checked.
- **Giving up:** an attempt that fails or is cancelled first aborts its uploads (`abort`), so that
  no late file lands among those of the next attempt, on any worker. Files not yet on their way to
  the bucket are dropped, the others get 5 s to finish: the storage might still carry out a request
  that was cut off. Uploads of other tasks and formats go on.
- **Restarts** from `dodoglass/transcode` come in the same subscription group as the uploads and
  are handled exactly like them.
- **The worker id** is the same in the job events and in `dodoglass/workers/<worker>`, whose last
  will tells the asset server the worker is gone.
- A task cancelled by a second shutdown signal publishes no job event; the asset server restarts it.

### Task ids

A task from an S3 event gets its id from the object key with `task_id_from_key` from
`application/dodoglass-ids` (ADR 0004). The asset server uses the same crate, so both derive the
same id, and the same `final/<id>/` folder.

```
<readable prefix>-<first 8 hex digits of SHA-256 over the key in Unicode NFC>
```

| Key | Task id |
|---|---|
| `sample.mp4` | `sample-de8f39c7` |
| `movies/The Matrix (1999)/matrix.mkv` | `movies_The_Matrix__1999__matrix-48c3476c` |
| `movies/The Matrix (1999)/matrix.mp4` | `movies_The_Matrix__1999__matrix-a8bb2d22` |
| `movies/Amélie (2001)/amelie.mkv` | `movies_Am_lie__2001__amelie-7657ef7e` |
| `movies/Am lie (2001)/amelie.mkv` | `movies_Am_lie__2001__amelie-a60c1094` |

- **The prefix** keeps `final/` browsable: the key without its extension, every character other
  than ASCII letters, digits, `-`, `_` and `.` replaced by `_`, leading dots trimmed, `video` if
  nothing is left. On its own it is not unique.
- **The hash** covers the whole key, so `matrix.mkv` and `matrix.mp4`, or `Amélie` and `Am lie`,
  get separate outputs.
- **NFC:** an `é` typed as one character or as `e` plus an accent (NFD, as in many macOS file names)
  gives the same id.
- The same key always gives the same id: a re-upload replaces the earlier output.
- **Changing the format moves every output.** There is no migration: empty the `final` bucket and
  upload the videos again.

### Status messages

```json
{"time_ms": 1793128170038, "worker": "worker-1", "task": "holiday-2024", "event": "job_done",
 "format": "HLS", "manifest": "/data/out/holiday-2024/hls/master.m3u8"}
```

| `event` | Sent when | Extra fields |
|---|---|---|
| `accepted` | the worker took the task | |
| `rejected` | the message was not a valid task | `error` |
| `job_started` | a format starts | `format` |
| `progress` | a format passes 25 / 50 / 75 % | `format`, `percent` |
| `job_done` | a format finished | `format`, `manifest` |
| `job_failed` | a format failed | `format`, `error` |
| `completed` | every format succeeded | |
| `failed` | the task did not complete | `error`, maybe `format` |

### Slots

`--threads` is how many **tasks** a worker runs at once; a task holds its slot to the end and runs
its formats one after another. A worker only takes a task when a slot is free, so the rest stay
available to other workers; scaling out is starting more workers. Over MQTT the broker pushes, so
the worker connects with **Receive Maximum = slots** and acknowledges a message only when its task
is finished: waiting messages stay in the broker.

### The mock PubSub

`--pubsub mock` (the default) uses a folder (`--mock-dir`, default `mock-pubsub/`), polled every
500 ms:

```
mock-pubsub/
├── transcode.tasks/          ← a <name>.json here is a published task
│   ├── claimed/              ← tasks a worker took: <name>.json.<worker>
│   └── rejected/             ← messages that were not valid tasks
├── transcode.status.jsonl    ← status messages, one per line
├── transcode.jobs.jsonl      ← job events, one per line
└── workers/<worker>.json     ← registered workers
```

A worker claims a task by **renaming** it into `claimed/`; renaming is atomic, so of several workers
only one gets each task. `scripts/publish_task.py` writes tasks under a temporary name first, so a
worker never reads a half-written file.

### The MQTT backend

`--pubsub mqtt` (`pubsub/mqtt.rs`, rumqttc, MQTT 5):

```mermaid
flowchart LR
    Broker{{Mosquitto}} -->|"uploads,<br/>restarts"| Loop["event loop<br/>(own task)"]
    Loop -->|"Tasks"| Service[service.rs]
    Service -->|"status,<br/>job events"| Broker
    Service -.->|"task dropped:<br/>PUBACK"| Broker
```

- **The event loop runs in its own task**, so a worker busy for minutes still sends its keep-alive
  pings.
- **Shared subscription** `$share/<group>/<topic>`: the broker gives each message to one member.
- **Acknowledge when done** (`manual_acks`): when the last copy of a task's `Ack` is dropped, its
  message is acknowledged, exactly once; a message with several S3 records once all its tasks are
  done. Invalid messages are acknowledged at once.
- **Hand-back:** the upload is published on `dodoglass/transcode`, for any worker, this one included,
  and its own message acknowledged only once a subscriber got it; tried every 5 s until then, keeping
  the slot. Ending the session instead would lose it: Mosquitto drops a shared subscription's
  unacknowledged messages with the session.
- **Reconnects** subscribe again and republish the registration. Packet ids restart with every
  connection, so a message from an earlier connection is never acknowledged on a new one.
- **Status never blocks** (`try_publish`): with the broker away and rumqttc's queue (64) full, a
  status update is dropped and logged rather than stalling ffmpeg.
- **Registration** is retained, cleared on exit, and by the last will on a crash.
- The first connection is awaited at startup (10 s), so a wrong broker address fails at once.

**Tested with two workers**, one unable to get its job events confirmed. To repeat: give a throwaway
Mosquitto `per_listener_settings true` and a second listener with an `acl_file` of `topic readwrite #`
and `topic deny dodoglass/jobs`, and point one worker at it (`SIGHUP` reloads the ACL). Mosquitto
picks group members in turn, so a message may wait for a busy worker while another is idle.
**Not yet tested:** reconnects, and a worker crashing mid-task (`clean_start`: its session ends with
the connection; the asset server restarts the job after the last will).

### Inputs and outputs in buckets

With `--s3-endpoint` inputs can be bucket objects; with `--output-bucket` results go to that bucket
instead of `--out`. Why this never touches the disk: [Efficiency](efficiency.md).

- **Input:** a **presigned URL** (valid 12 h, ffmpeg uses it to the end) given to ffprobe and
  ffmpeg, which read with range requests and reconnect where they were (`-reconnect`). They send
  `If-Match` with the eTag, so an input replaced or gone during the transcode fails cleanly
  (`412` / `404`).
- **Output:** ffmpeg PUTs every file (`-method PUT`) to `upload.rs` on `127.0.0.1`, which stores it
  in the bucket, signed, before answering. A random token in the path keeps other local programs
  out. A job with a failed upload fails, even if ffmpeg carried on.
- **One connection per file** (`-http_persistent 0`): ffmpeg never waits for a PUT's answer, so on
  a kept-alive connection it closes before its last files arrive. The endpoint (`half_close`)
  finishes storing a file after ffmpeg has hung up.
- **Slow storage holds ffmpeg back** through a limited buffer
  ([Efficiency](efficiency.md#output-streaming-not-caching)). Of a file ffmpeg rewrites
  (`manifest.mpd`), versions outdated before their turn are skipped; the latest is stored last.
- **Object keys are used unchanged**, spaces and brackets included: `storage.rs` uses
  `Path::parse`, because `Path::from` percent-encodes `[ ] { } # ~ …` a second time and RustFS
  answers 404.
- **Signed URLs are secrets** until they expire: command lines and ffmpeg logs go through
  `redact()` (`?<signature redacted>`).

### Duplicates and replacing

The **key is the identity of a video**: uploading `sample.mp4` again is a new version, and
`final/sample-de8f39c7/` is replaced; `sample.mkv` is a different video.

| Upload | Result |
|---|---|
| any upload, also the same content again | transcoded |
| the same key, different content | transcoded, the old result replaced |
| the same key while it is being transcoded | waits (keeping its slot), then transcoded |

- **Old output** (`<id>/hls/`, `<id>/dash/`) is deleted before each format starts.
- **The input is consumed** once `completed` is confirmed: a `DELETE` with `If-Match: "<eTag>"`, so
  a newer upload under the same key is kept for its own task. `object_store` has no conditional
  delete, so `storage.rs` signs the URL and sends the header itself. `--keep-input` turns this off;
  files on disk are never deleted. A failed task keeps its input for a restart.
- Two *different* videos under the same key overwrite each other's result. Per-version folders
  (`final/<id>/<eTag>/` plus a pointer to the current one) would avoid it; not needed here.

### Logging, shutdown, containers

- **Logs:** one line per event on stdout (`tracing`), text or `--log-format json`, every line with
  its task id; level from `RUST_LOG` (default `info`). ffmpeg's output is logged at `debug`, and
  its last lines when a job fails. `RUST_LOG=info,transcoder::upload=debug` logs every upload and
  delete: use it if an input vanishes from `ingest` mid-transcode again (seen once, never
  reproduced; ffmpeg sent no DELETE).
- **Shutdown:** the first SIGTERM or Ctrl+C stops taking tasks and lets running ones finish; a
  second cancels them (ffmpeg killed, no job event, restarted by the asset server). ffmpeg runs in
  its own process group, so Ctrl+C reaches only the service.
- **Containers:** every option has an environment variable, logs go to stdout, `docker stop`'s
  SIGTERM shuts down gracefully (give it a longer stop timeout than 10 s), no terminal is needed,
  the worker id defaults to `<hostname>-<pid>` (the container ID). Task paths are inside the
  container (mount them, point `TRANSCODER_OUT` at the output). With buckets no mount is needed;
  `TRANSCODER_S3_ENDPOINT` must be reachable from the container (`http://rustfs:9000` in Compose),
  because ffmpeg's presigned URLs point at it.

## The ffmpeg pipeline

Each job is **one** ffmpeg run that decodes the input once and encodes every rendition from it. HLS
and DASH are separate jobs with the same encoding and a different muxer.

```mermaid
flowchart LR
    In[/"video"/] --> Split{{"split=N"}}
    Split --> E0["scale 1080<br/>x264 5000k"]
    Split --> E1["scale 720<br/>x264 2800k"]
    Split --> E2["… one per<br/>rendition"]
    In --> A["aac 128k"]
    E0 & E1 & E2 & A --> Mux["HLS or<br/>DASH muxer"]
```

| Config | ffmpeg | Why |
|---|---|---|
| one `[[rendition]]` each | `split=N`, one `scale=-2:<height>` and `-map` each | decode once |
| `height` | `scale=-2:<height>` | width follows the aspect ratio, rounded to even |
| `fps` (global or per rendition) | `,fps=<fps>` after the scale | without it the source's is kept |
| `bitrate_kbps`, `maxrate_kbps`, `bufsize_kbps` | `-b:v:N`, `-maxrate:v:N`, `-bufsize:v:N` | average plus a cap on peaks |
| `segment_duration` | `-force_key_frames expr:gte(t,n_forced*S)`, `-sc_threshold 0`, `-hls_time S` / `-seg_duration S` | a keyframe at every boundary in every rendition, so players can switch quality |
| `preset` | `-preset` | x264 speed vs. compression |
| `audio_bitrate_kbps` | `-c:a aac -ac 2 -b:a` | stereo AAC, left out without source audio |

Keyframes are forced by **time**, so renditions with different frame rates still share segment
boundaries.

| | HLS | DASH |
|---|---|---|
| Manifest | `master.m3u8` plus one `index.m3u8` per rendition | one `manifest.mpd` |
| Audio | once per rendition (`-var_stream_map v:N,a:N`) | once, shared (`-adaptation_sets`) |
| Segments | MPEG-TS (`.ts`) | fragmented MP4 (`.m4s`) |

- DASH needs one aspect ratio per adaptation set: rounded widths (480p is 854, not 853.3) get a
  slightly non-square pixel shape, so the scale must not be followed by `setsar=1`.
- Heights are literal, also for portrait video: "1080p" of 1080×1920 is 608×1080.

## Output layout

```
<out or final>/<video name or task id>/
├── hls/
│   ├── master.m3u8          ← player opens this
│   └── <rendition>/index.m3u8, seg_000.ts …
└── dash/
    ├── manifest.mpd         ← player opens this
    └── init-stream0.m4s, chunk-stream0-00001.m4s …
```

- On disk the folder is the file name without extension; two inputs differing only in case
  (`a.mp4`, `a.MP4`) would share it and are rejected. In a bucket it is the task id.
- Every job deletes and recreates its `hls/` or `dash/` first, so an earlier ladder never mixes in.
- Whether an output is complete is in the catalogue (`completed`), not in the bucket.

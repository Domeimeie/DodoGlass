# Setup

From a fresh **Fedora** machine (tested on 44) to a development environment: RustFS, Mosquitto
and the gateway in Docker, the transcoder and the asset server native. What the parts are:
[Infrastructure](infrastructure.md).

## Quick start (once set up)

From the repository root:

```bash
go-task dev
```

- Starts the infrastructure in Docker in the background, then the transcoder, the asset server and
  the docs in this terminal, their log lines prefixed (`[transcoder:serve-s3] …`). Addresses:
  [Home](index.md#while-go-task-dev-runs).
- **Ctrl+C** stops the three services (the closing `task: Failed … exit status 130` lines only say
  so). The infrastructure keeps running, so the next start takes seconds; `go-task dev:down` stops
  it too.
- After changing code, Ctrl+C and `go-task dev` again: cargo rebuilds what changed. After the
  infrastructure restarted under running services (`infra:up` recreating a container,
  `infra:reset`), restart them too.

Steps 3 to 7 below start each part on its own, to see one part's output alone.

## 1. Install the tools

```bash
# Docker (Fedora's packages) and Compose
sudo dnf install moby-engine docker-compose
sudo systemctl enable --now docker
sudo usermod -aG docker $USER        # then log out and in again, so docker works without sudo

# Rust (with formatter and linter for `go-task check`), go-task, MQTT command-line clients
sudo dnf install rust cargo rustfmt clippy go-task mosquitto
```

**ffmpeg with libx264.** Fedora's own `ffmpeg-free` does not include the H.264 encoder the
transcoder needs. Install the full ffmpeg from [RPM Fusion](https://rpmfusion.org/Configuration):

```bash
sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
sudo dnf swap ffmpeg-free ffmpeg --allowerasing
ffmpeg -hide_banner -encoders | grep libx264      # must print a line
```

The `mosquitto` package is only needed for its clients `mosquitto_pub` and `mosquitto_sub`; the
broker itself runs in Docker. Do **not** start the native broker (`mosquitto` or
`systemctl start mosquitto`): it would block port 1883.

## 2. Get the code

```bash
git clone git@github.com:Domeimeie/DodoGlass.git
cd DodoGlass
```

## 3. Start the infrastructure

```bash
go-task infra:up
```

RustFS, Mosquitto and the gateway start in the background, then the one-shot `init` container sets up buckets and
event rules and makes `final` readable ([init.sh](infrastructure.md#setup-as-code-infrainitsh)). The first start downloads the
images. The end of the output:

```
waiting for RustFS at http://rustfs:9000 ...
bucket ingest: created
bucket final: created
bucket assets: created
folder ingest/movies/: created
folder ingest/shows/: created
event rule on ingest: set (.mp4 .mov .mkv -> MQTT topic dodoglass/ingest)
event rule on final: none
policy on final: anyone may read
init-1 exited with code 0
```

Later starts say `exists`. If `compose.yml` changed, `infra:up` recreates the containers first;
bucket contents are kept.

## 4. Check that it works

**Web console:** open <http://localhost:9001>, log in with `rustfsadmin` / `rustfsadmin`. The buckets
`ingest`, `final` and `assets` are listed; `ingest` contains the empty folders `movies/` and `shows/`
to upload into (step 7).

**Events:** in one terminal, print every MQTT message:

```bash
go-task infra:watch          # or: mosquitto_sub -t 'dodoglass/#' -v
```

In a second terminal, create a test video and upload it in the web console (bucket `ingest` →
Upload):

```bash
cd application/transcoder
go-task sample               # creates sample.mp4
```

A JSON message on `dodoglass/ingest` appears in the first terminal; a `.txt` file produces none.
`go-task infra:upload -- application/transcoder/sample.mp4` uploads from the command line (through
the `init` container, no AWS CLI needed).

## 5. Run the transcoder on it

In a third terminal:

```bash
go-task transcoder:serve-s3 -- -t 2
```

It connects to Mosquitto and RustFS (development credentials from `Taskfile.yml`), registers and
waits. Upload a video to `ingest`: the log shows `task accepted`, progress, `job done` for HLS and
DASH and `task completed`; the first terminal shows `accepted` and `completed` on `dodoglass/jobs`
and progress on `dodoglass/status`. Then:

```bash
go-task infra:ls -- final        # sample-de8f39c7/hls/…, …/dash/…
```

The folder is the [task id](transcoder.md#task-ids). `sample.mp4` is gone from `ingest`: a
transcoded input is consumed. Ctrl+C stops the transcoder once running tasks finish.

## 6. Get a TMDB key (optional)

The asset server fills in metadata from [TMDB](https://www.themoviedb.org). Without a key everything
else works; Movies and Shows keep the name and year from their folder.

1. Create an account on themoviedb.org, then **Settings → API → Request an API key**, type
   *Developer*, personal / non-commercial use. As *Application URL* the repository URL is fine.
2. Either value it shows works: the **API key (v3)** or the **API Read Access Token (v4)**.
3. Put it into a git-ignored `.env` next to the asset server, without it ending up in your shell
   history:

```bash
cd application/asset-server
read -rsp 'TMDB key: ' k && printf 'ASSETS_TMDB_API_KEY=%s\n' "$k" > .env && chmod 600 .env && unset k
cd ../..
```

`go-task asset-server:serve` loads this file; a value exported in the shell takes precedence.

## 7. Run the asset server

In another terminal, **from the repository root**:

```bash
go-task asset-server:serve
```

It connects to Mosquitto and RustFS, creates its database (`application/asset-server/assets.db`),
checks the outputs it knows in `final` and listens on `http://127.0.0.1:8090`. The log shows
`HTTP API listening` and, with a key, a `matched` line per Movie or Show.

Upload by path ([upload layout](asset-server.md#upload-layout)); a file at the top level, like
`sample.mp4` in step 4, becomes Unassigned:

```bash
go-task infra:upload KEY="movies/The Matrix (1999)/matrix.mkv" -- application/transcoder/sample.mp4
go-task infra:upload KEY="shows/Breaking Bad (2008)/Season 01/S01E02.mkv" -- application/transcoder/sample.mp4
```

The start page <http://127.0.0.1:8090/> links the lists (Movies, Shows, Needs review, Unassigned,
Missing, Hidden, Transcode jobs) and the API reference, where every endpoint can be tried out. A
video is listed once its Transcode job is Done; until then it is in `/admin/jobs`. Kill a
transcoder (`kill -9`) while it works to see its job restarted on another.
`go-task asset-server:clean` deletes the database, for a fresh catalogue.

## 8. Use the gateway

The frontends use one address for everything, the [gateway](infrastructure.md#gateway-infragateway), and
need the asset server running:

| From | Address |
|---|---|
| this computer | <http://localhost:8088/api/movies> |
| the home network | `http://<this computer's address>:8088` (`hostname -I` prints it) |
| the Android emulator | `http://10.0.2.2:8088` |

A manifest key from the read API is a path on it: `http://localhost:8088/final/…/hls/master.m3u8` plays
in VLC. `go-task infra:check-gateway` checks what the gateway lets through and refuses.

**Only this computer** (the emulator still works): put `GATEWAY_LISTEN=127.0.0.1:8088` into
`infra/.env` (git-ignored) and run `go-task infra:up`.

**Docker Engine** (the packages of step 1) instead of Docker Desktop: the asset server needs
[another address](infrastructure.md#networking).

## Everyday use

All from the repository root:

| Command | What it does |
|---|---|
| `go-task dev` | **Start everything** ([Quick start](#quick-start-once-set-up)) |
| `go-task dev:down` | Stop the infrastructure too |
| `go-task infra:up` | Start only the infrastructure; set up buckets, folders and the event rules |
| `go-task infra:down` | Stop everything; bucket contents are kept |
| `go-task infra:reset` | Stop and **delete all bucket contents**, then start fresh (asks first) |
| `go-task infra:check-gateway` | Check what the gateway lets through and refuses (needs a Movie with a video) |
| `go-task infra:watch` | Print every MQTT message |
| `go-task infra:upload -- <file>` | Upload a video to `ingest` (top level: becomes Unassigned) |
| `go-task infra:upload KEY="movies/<Name> (<Year>)/<label>.mkv" -- <file>` | Upload under a catalogue path |
| `go-task infra:ls [-- <bucket>]` | List the buckets |
| `go-task transcoder:serve-s3` | Run the transcoder on MQTT + RustFS |
| `go-task asset-server:serve` | Run the asset server, API on `127.0.0.1:8090` |
| `go-task asset-server:clean` | Delete the asset server's database (and build) |
| `go-task docs:serve` | Serve these docs with live reload |
| `go-task infra:logs` | Follow the logs of RustFS, Mosquitto and the gateway |
| `go-task infra:ps` | Show the containers |

## Troubleshooting

| Problem | Cause and fix |
|---|---|
| `permission denied ... docker.sock` | You are not in the `docker` group yet: `sudo usermod -aG docker $USER`, then log out and in |
| `port is already allocated` for 1883 | A native Mosquitto is running: stop it (Ctrl+C, or `sudo systemctl stop mosquitto`) |
| Mosquitto: `Error opening config file` / permission denied | SELinux; the `:Z` on the volume in `compose.yml` must be there |
| `init` ends with `RustFS did not answer within 60 s` | RustFS failed to start: `go-task infra:logs` and look for errors |
| Upload works, but no MQTT message | Check the file ends in lowercase `.mp4`, `.mov` or `.mkv` (case-sensitive). Check the RustFS log for `mqtt` errors. Run `go-task infra:up` again to reset the rules |
| A job stays Queued | No transcoder is running, or they are all busy. Once one has room, a job whose upload got lost is published again within about two minutes ([job check](asset-server.md#transcode-jobs)) |
| A job is Failed | `last_error` says why (e.g. `no progress from ffmpeg for 300 s`, `--stall-timeout`; `manifest … is not in final`); fix it, then `POST /admin/jobs/<id>/restart` |
| A job is Closed | Its upload was gone from `ingest` (or replaced) when it was to be restarted; upload it again |
| ffmpeg: `Unknown encoder 'libx264'` | `ffmpeg-free` is installed instead of RPM Fusion's ffmpeg, see step 1 |
| `cargo fmt` / `cargo clippy`: `no such command` | `sudo dnf install rustfmt clippy` |
| Transcoder: `cannot connect to the MQTT broker` / `cannot access bucket final` | Infrastructure not running: `go-task infra:up` |
| A task fails with `412 Precondition Failed` | The video was replaced in `ingest` while it was being transcoded; the new upload has its own task |
| `Task "asset-server:serve" does not exist` | Run it from the repository root, or `go-task serve` inside `application/asset-server/` |
| Asset server: `cannot listen on 127.0.0.1:8090` | Another asset server is already running, or another program uses the port: stop it, or `--http-addr 127.0.0.1:8091` |
| `http://127.0.0.1:8090` does not answer | The asset server is not running: `go-task dev` (or `go-task asset-server:serve`) |
| Gateway: 502 | The service behind it is down: the asset server for `/api/…`, RustFS for `/final/…`. With Docker Engine, see [Networking](infrastructure.md#networking) |
| Gateway: `404 page not found` | Not on its [allowlist](infrastructure.md#gateway-infragateway). Other 404s come from the service behind it |
| `port is already allocated` for 8088 | Another program uses it: `GATEWAY_LISTEN=8089` in `infra/.env`, then `go-task infra:up` |
| Gateway not reachable from another device | `GATEWAY_LISTEN` is set to `127.0.0.1`, or the firewall blocks port 8088 |
| A Movie or Show has no description or poster | No `ASSETS_TMDB_API_KEY` (see step 6), or it is in `/admin/needs-review`: name or year differ from TMDB's |
| `rating` is `null` | No Match yet (as above), or nobody has voted on TMDB yet |
| A video does not appear at all | Its job is not Done: `/admin/jobs`. Or its path did not fit: `/admin/unassigned-media-files` |
| A video disappeared after uploading it again | It is being transcoded again: its old output is removed first, so a reconcile may find it Missing until `completed`. Its Label stays; another Ready version is shown as default meanwhile |

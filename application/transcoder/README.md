# DodoGlass Transcoder

Turns videos into **HLS** and **DASH** with several quality levels: interactively, headless, or as
the platform's unattended service. How it works: the
[Transcoder architecture page](../../docs/architecture/transcoder.md).

## Requirements

- Rust (stable, edition 2024)
- `ffmpeg` and `ffprobe` on the `PATH`, with `libx264` and `aac`
- Python 3 for `scripts/publish_task.py` (standard library only)
- [go-task](https://taskfile.dev) (on Fedora the command is `go-task`)

## Quick start

From this folder:

```bash
go-task sample                 # one 30 s test video (sample.mp4); `go-task samples` makes a folder
cargo run -- sample.mp4        # or a folder: cargo run -- samples
vlc out/sample/hls/master.m3u8 # or out/sample/dash/manifest.mpd
```

## Usage

```
cargo run -- [OPTIONS] <INPUT>
```

| Option | Meaning |
|---|---|
| `<INPUT>` | a video file, or a folder: every `.mp4`, `.mov` and `.mkv` directly inside it (no subfolders) |
| `-c, --config <FILE>` | ladder config (TOML); default: the built-in `ladder.toml` |
| `-o, --out <DIR>` | output folder, one subfolder per video; default `out` |
| `-f, --format <hls\|dash\|both>` | default `both` |
| `-t, --threads <N>` | transcodes (service: tasks) at once; default `4` |
| `--headless` | plain text instead of the interface; automatic without a terminal |
| `--dry-run` | print the ffmpeg commands without running them |
| `--print-config` | print the built-in config |
| `--service` | run as a service ([below](#service-mode)) |

```bash
cargo run -- samples -t 2 --headless            # a folder, 2 at a time, for scripts
cargo run -- movie.mp4 -f hls -o /tmp/videos    # HLS only, into /tmp/videos/movie/
```

**The interface** shows overall progress, one row per video (HLS and DASH bars; `↑`/`↓` or
`j`/`k` scroll), the ladder, the total speed and the ffmpeg log. `q` (or `Esc`, `Ctrl+C`) cancels;
once everything is finished, `q` exits. Errors and exit codes:
[Failures](../../docs/architecture/transcoder.md#runtime-interactive-and-headless).

## Service mode

```bash
go-task serve                  # mock PubSub in mock-pubsub/ (cargo run -- --service)
go-task serve-s3 -- -t 2       # MQTT + RustFS; first `go-task infra:up` from the repository root
```

On MQTT and RustFS each upload to `ingest` becomes a task, see the
[setup guide](../../docs/architecture/setup.md#5-run-the-transcoder-on-it). On the mock, publish
tasks from a second terminal:

```bash
go-task publish -- samples --follow             # every video in samples/, then follow the status
scripts/publish_task.py movie.mp4 --id movie-1 --formats hls
go-task status                                  # follow the whole status channel
```

Every option has an environment variable (`--help` shows them all):

| Service option | Environment variable | Default |
|---|---|---|
| `--pubsub mock\|mqtt` | `TRANSCODER_PUBSUB` | `mock` |
| `--mock-dir` | `TRANSCODER_MOCK_DIR` | `mock-pubsub` |
| `--mqtt-url` | `TRANSCODER_MQTT_URL` | `mqtt://localhost:1883` |
| `--mqtt-topic`, `--mqtt-group` | `TRANSCODER_MQTT_TOPIC`, `_GROUP` | `dodoglass/ingest`, `transcoders` |
| `--mqtt-status-topic`, `--mqtt-workers-topic` | `TRANSCODER_MQTT_STATUS_TOPIC`, `_WORKERS_TOPIC` | `dodoglass/status`, `dodoglass/workers` |
| `--mqtt-jobs-topic`, `--mqtt-transcode-topic` | `TRANSCODER_MQTT_JOBS_TOPIC`, `_TRANSCODE_TOPIC` | `dodoglass/jobs`, `dodoglass/transcode` |
| `--stall-timeout` | `TRANSCODER_STALL_TIMEOUT` | `300` s without progress from ffmpeg, or in storing its last files |
| `--s3-endpoint`, `--s3-access-key`, `--s3-secret-key` | `TRANSCODER_S3_*` (prefer it for the secret: arguments show in `ps`) | none: no S3 |
| `--s3-region` | `TRANSCODER_S3_REGION` | `us-east-1` |
| `--output-bucket` | `TRANSCODER_OUTPUT_BUCKET` | none: write to `--out` |
| `--upload-buffer` | `TRANSCODER_UPLOAD_BUFFER` | `64` MiB of output in memory on its way to the bucket ([how](../../docs/architecture/efficiency.md#output-streaming-not-caching)) |
| `--keep-input` | `TRANSCODER_KEEP_INPUT` | off: inputs are deleted after a confirmed `completed` |
| `--worker-id` | `TRANSCODER_WORKER_ID` | `<hostname>-<pid>` |
| `--log-format text\|json` | `TRANSCODER_LOG_FORMAT` | `text` |
| `--service`, `-t`, `-o`, `-f`, `-c` | `TRANSCODER_SERVICE`, `_THREADS`, `_OUT`, `_FORMAT`, `_CONFIG` | as above |
| log level | `RUST_LOG` (`debug` shows ffmpeg's output) | `info` |

The first Ctrl+C or SIGTERM lets running tasks finish; a second cancels them. Messages, the mock's
layout and containers: [Service mode](../../docs/architecture/transcoder.md#service-mode).

## Config

`ladder.toml` is the built-in default; `cargo run -- --print-config > my-ladder.toml` copies it.

```toml
segment_duration = 4        # segment length in seconds
preset = "veryfast"         # x264 speed vs. compression
audio_bitrate_kbps = 128    # AAC stereo
# fps = 30                  # optional frame rate for all renditions (default: keep the source's)

[[rendition]]               # one block per quality version
name = "1080p"              # folder name, must be unique
height = 1080               # picture height in pixels, must be even
bitrate_kbps = 5000         # average video bitrate
# maxrate_kbps = 5350       # optional peak cap   (default: bitrate + 7 %)
# bufsize_kbps = 7500       # optional rate buffer (default: 1.5 × bitrate)
# fps = 15                  # optional frame rate for this rendition only
```

Renditions may share a resolution under different names (`1080p_high`, `1080p_low`). The program
warns when a rendition is taller or has a higher frame rate than the source. How it maps onto
ffmpeg, and the output layout: [architecture page](../../docs/architecture/transcoder.md#the-ffmpeg-pipeline).

## Test videos

`go-task samples` creates `samples/`:

| File | Tests |
|---|---|
| `bars_1080p24.mp4` | standard 1080p, 24 fps |
| `mandelbrot_720p30.mp4` | constant fine detail, hard to compress |
| `motion_1080p60.mp4` | 60 fps source |
| `life_480p25_noaudio.mp4` | no audio track, upscaling |
| `portrait_1080x1920.mp4` | vertical video |
| `gradients_1440p24.mp4` | larger than 1080p, smooth gradients (banding) |

## Tasks

`go-task <name>` here, or `go-task transcoder:<name>` from the repository root; `go-task --list`
describes them all. Besides those above: `build`, `release`, `run -- <args>`, `test`, `lint`
(clippy, warnings as errors), `fmt`, `check` (format check, lint and tests: run before committing),
`install` (to `~/.cargo/bin`), `clean` (build, `out/`, `mock-pubsub/`).

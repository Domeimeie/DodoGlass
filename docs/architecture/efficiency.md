# Efficiency

> Wie könnt ihr verhindern, dass die ganzen 3 GB nicht erst ins Memory oder die Harddisk von eurem
> Transcoder geladen werden? … zeigt auf, wie ihr den Service so bauen konntet, dass er HOCH EFFIZIENT
> ist und keine unnötigen Ressourcen frisst.

Short answer: **the video is never copied to the transcoder.** ffmpeg reads it directly from the
storage over HTTP, only the parts it needs, while it needs them, and sends every finished segment
straight back. The transcoder's own disk is never touched, and its memory does not depend on the size
of the video. All numbers on this page are measured (see [How it was measured](#how-it-was-measured)).

## Results

A 3.0 GB video (5 min, 1080p, 80 Mbit/s, index at the end of the file) uploaded to `ingest`, compared
with the 21 MB `sample.mp4` (30 s). Transcoder on MQTT + RustFS, 5 renditions, HLS and DASH.

| | 21 MB video | **3 GB video** |
|---|---|---|
| Written to the transcoder's disk (transcoder + ffprobe + ffmpeg) | 0 B | **0 B** |
| Read from disk by ffmpeg | 276 KB (its own libraries) | **0 B** of video |
| Peak memory, transcoder service | 42 MB | **42 MB** |
| Peak memory, per ffmpeg run | 2.0 GB | **1.9 GB** |
| ffprobe: analyse the input | | **164 ms** (index read from the end of the file with a range request) |
| Transcode time (HLS + DASH) | 12.5 s | 176 s (3.4× real time) |
| Output uploaded to `final` | 79 MB, 100 files | 834 MB, 905 files |
| Sent by RustFS to the transcoder | | 6.0 GB = the input twice (see [What still costs](#what-still-costs)) |
| Transcoder while idle | | 0 CPU ticks in 10 s, 3 threads, 41 MB |

What the numbers show:

- **Nothing on disk.** 0 bytes written for a 3 GB input and 834 MB of output.
- **Memory does not grow with the file.** The 3 GB video needs the same memory as the 21 MB one.
  The ~2 GB of ffmpeg is the *encoder* (five x264 encoders at once, two of them 1080p, with lookahead
  and threads for 16 cores), not the video. The transcoder itself stays at ~42 MB.
- **Idle costs nothing.** Waiting for work is waiting on a socket: no polling, no CPU.

## The data path

```mermaid
flowchart TB
    Ingest[("ingest: movie.mp4, 3 GB")]
    subgraph Host["transcoder host: no video on disk"]
        Svc["transcoder, 42 MB"] -->|"presigned URL"| FF["ffmpeg"]
        FF ==>|"PUT each segment"| Up["upload endpoint<br/>127.0.0.1"]
    end
    Ingest -.->|"MQTT event:<br/>bucket, key, eTag"| Svc
    Ingest ==>|"range requests,<br/>while encoding"| FF
    Up ==>|"signed PUT"| Final[("final: hls/, dash/")]
```

## Input: streaming, not downloading

The transcoder gives ffprobe and ffmpeg a **presigned URL** instead of the file. ffmpeg's HTTP
reader asks for the byte ranges the demuxer needs next; data flows from the socket through a small
read buffer into the decoder, and nothing accumulates. An MP4 without `+faststart` has its index at
the *end*: ffmpeg reads the last bytes first, then seeks back (the test video was made this way;
ffprobe needed 164 ms).

| Approach | Disk | Memory | Index at the end |
|---|---|---|---|
| Download, then transcode | 3 GB | small | works |
| Load into memory | 0 | 3 GB | works |
| Pipe (`-i pipe:0`) | 0 | small | **fails**: a pipe cannot seek |
| **Presigned URL + range requests** | **0** | **small** | **works** |

Reconnects, the URL's lifetime, `If-Match` and redaction:
[Transcoder](transcoder.md#inputs-and-outputs-in-buckets). RustFS honours `If-Match` on presigned
GETs with ranges (tested).

## Output: streaming, not caching

ffmpeg PUTs each file to the transcoder's endpoint on `127.0.0.1`, which signs it into `final`
(S3 requires signed requests; ffmpeg cannot sign).

- **Bounded memory:** files on their way to the bucket take up at most `--upload-buffer` (default
  64 MiB, all tasks together), plus up to 64 KB per file that waits. While it is full, the endpoint
  does not read new files: their socket buffers are small (about 50 KB), so ffmpeg's writes block
  and encoding waits for the bucket. It exceeds the limit only if nothing is being stored and the
  unfinished files fill it, because waiting would then never end.
- **No temporary files** to write, upload and delete.
- **Available earlier:** segments are in the bucket seconds after ffmpeg made them.
- **No half-written files:** an S3 object appears only once its upload is complete.

## No unnecessary work

- **`ingest` does not grow:** a transcoded input is deleted, conditionally on its eTag
  ([details](transcoder.md#duplicates-and-replacing)).
- **One task per video at a time:** a second upload of the same key waits instead of transcoding in
  parallel.
- **Filtering at the source:** the event rule fires only for `.mp4`, `.mov` and `.mkv`; nothing
  wakes up for other uploads. The transcoder checks again, case-insensitively.
- **One decode for all renditions** (`split` filter).
- **Push, not polling:** over MQTT the transcoder waits on its socket (0 CPU ticks in 10 s idle);
  only the mock polls a folder.
- **The broker holds the queue,** not the worker ([Slots](transcoder.md#slots)); scaling out is
  starting another transcoder in the shared subscription (measured with one worker only, see
  [the MQTT backend](transcoder.md#the-mqtt-backend)).
- **Parse only what is needed:** of a ~2 KB S3 event, serde reads bucket, key, size and eTag and
  skips the rest.
- **Status in steps, never blocking:** at 25 / 50 / 75 %, with `try_publish`.
- **Rust orchestrates, ffmpeg works:** the service starts processes, moves segments and talks MQTT
  on a few tokio threads: 42 MB, 3 threads idle, a 15 MB binary.

## What still costs

| Cost | Why | Improvement |
|---|---|---|
| **The input is read twice** (6.0 GB sent for a 3 GB file) and decoded twice | HLS and DASH are two ffmpeg runs | One run that writes **CMAF** (fragmented MP4) segments once, with an HLS playlist and a DASH manifest pointing at the same files (`-f dash -hls_playlist 1`). This halves reads, decoding, encoding *and* storage. Players need fMP4 HLS support (all current ones have it) |
| ~2 GB memory per ffmpeg run | Five x264 encoders with lookahead, many threads | Fewer threads per run (`-threads`), a shorter lookahead, or fewer parallel tasks (`-t`). It does not grow with file size, so it can be planned for |
| An identical file uploaded with another tool is transcoded again | The multipart eTag depends on the part size | Store a content checksum (e.g. `x-amz-checksum-sha256`) and compare that |

## How it was measured

On a separate, throwaway RustFS + Mosquitto stack (so no other transcoder took the job), release
build, from the repository root:

```bash
# test video: 5 min 1080p, 80 Mbit/s, no +faststart (index at the end)
cd application/transcoder && ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=24:duration=300,noise=alls=30:allf=t" \
       -f lavfi -i "sine=frequency=440:duration=300" \
       -c:v libx264 -preset ultrafast -pix_fmt yuv420p -b:v 80M -minrate 80M -maxrate 80M \
       -bufsize 80M -x264-params nal-hrd=cbr -c:a aac -shortest samples/big_3gb.mp4 && cd ../..

go-task transcoder:serve-s3 -- -t 2                     # terminal 1
application/transcoder/scripts/measure.py $(pgrep -x transcoder)   # terminal 2: memory, disk I/O
go-task infra:upload -- application/transcoder/samples/big_3gb.mp4
docker stats --no-stream infra-rustfs-1                 # network: NET I/O of the storage
```

- `scripts/measure.py` samples the transcoder and every child process (ffprobe, ffmpeg) every
  0.25 s from `/proc`: peak RSS, and `read_bytes` / `write_bytes` (what actually reached a disk).
  Network traffic is not per process in `/proc`, so it was taken from RustFS's container.
- The transcoder's own "disk read" of 27 MB is its lifetime total, mostly its binary and libraries
  being loaded at startup.
- Machine: 16 cores, 32 GB RAM, Fedora 44, ffmpeg 8.1.3, RustFS 1.0.4, everything on one host.

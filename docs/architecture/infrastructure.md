# Infrastructure

The services need **object storage** for the videos and an **MQTT broker** that passes the messages
between them; the frontends need a **gateway**. For development these run in Docker; the transcoder
and the asset server run natively, so code changes can be tried in seconds.

Setting it up: [Setup](setup.md). Files: `infra/`.

## Components

| Component | Program | Role | Port |
|---|---|---|---|
| Object storage | [RustFS](https://github.com/rustfs/rustfs) 1.0.4 | Stores the videos in buckets; S3-compatible API. Plays the **Media storage** of the [system architecture](architecture.md) | `9000` S3 API, `9001` web console |
| MQTT broker | [Eclipse Mosquitto](https://mosquitto.org) 2.1.2 | Passes messages from publishers to subscribers by topic | `1883` |
| Gateway | [Traefik](https://traefik.io/traefik/) 3.8.2 | The frontends' one address: read API and finished videos ([routes](#gateway-infragateway)) | `8088` |
| Setup job | AWS CLI 2.39.5 | Runs once on start ([`init.sh`](#setup-as-code-infrainitsh)), then exits. Also used by `go-task infra:upload` / `infra:ls` | – |

### Terms

- **MQTT** is a publish/subscribe protocol; **Mosquitto** is one *broker* for it, as nginx is one
  HTTP server. The clients only speak MQTT and would work with any broker.
- **Object storage** keeps whole files ("objects") under a key, grouped into **buckets**, served
  over HTTP. Objects are not edited in place, but parts can be read with range requests. RustFS
  implements Amazon's S3 API, so any S3 client works with it.
- **Bucket notifications** are messages the storage sends when something happens in a bucket.
  RustFS sends them straight to the MQTT broker, with no bridge program.

## Data flow

```mermaid
flowchart TB
    User([upload]) -->|S3 PUT| Ingest[("ingest")]
    Ingest -.->|"event: .mp4 .mov .mkv"| Broker{{Mosquitto}}
    Broker <-->|"uploads, restarts,<br/>job events"| T[Transcoder]
    Broker <-->|"uploads, job events,<br/>restarts"| A[Asset server]
    Ingest -->|video| T
    T -->|"HLS + DASH"| Final[("final")]
```

Every topic the system uses:

| Topic | From | To |
|---|---|---|
| `dodoglass/ingest` | RustFS: a complete upload of `.mp4`, `.mov`, `.mkv` to `ingest` | transcoders (`$share/transcoders`), asset server (`$share/assets`) |
| `dodoglass/jobs` | transcoder: `accepted`, `completed`, `failed`, each confirmed (QoS 1) | asset server |
| `dodoglass/transcode` | asset server: restart `{bucket, key, etag}`; a transcoder handing an upload back | transcoders (`$share/transcoders`) |
| `dodoglass/workers/<worker>` | transcoder: registration (retained); empty from its last will | asset server |
| `dodoglass/status` | transcoder: progress, best-effort | anyone watching |

The event comes only once an upload is **complete**. `final` has no event rule: the catalogue
learns of output from `completed`. The whole sequence: [Asset server](asset-server.md#how-a-media-file-gets-in).
The bucket `assets` holds the asset server's images.

## Networking

```
 developer machine
 ┌──────────────────────────────────────────────────────┐
 │  docker compose (network infra_default)              │
 │  ┌───────────┐  mqtt://mosquitto:1883  ┌───────────┐ │
 │  │  rustfs   │ ──────────────────────► │ mosquitto │ │
 │  └───────────┘                         └───────────┘ │
 │     :9000 :9001                            :1883     │
 └───────▲────────────────────────────────────▲─────────┘
         │ localhost:9000                     │ localhost:1883
         └──── transcoder, asset server ──────┘
```

Inside a container, `localhost` is the container itself, so containers reach each other by service
name (`mosquitto`, `rustfs`); the ports are published to the host for the native services.

The gateway goes the other way, from a container to a native service:

```mermaid
flowchart TB
    App["Frontend"] -->|":8088"| G["Gateway<br/>(Docker)"]
    G -->|"rustfs:9000"| R[("RustFS<br/>(Docker)")]
    G -->|"host.docker.internal:8090"| A["Asset server<br/>(native)"]
```

With Docker Desktop, `host.docker.internal` reaches the asset server on `127.0.0.1`. With **Docker
Engine** it is the host's address on Docker's bridge, where nothing listens by default: start the asset
server with `--http-addr 172.17.0.1:8090` (the address `ip -4 addr show docker0` prints). Its own pages
are then at that address too. (Not tried yet.) Don't use `0.0.0.0`: it opens the admin API to the network.

## Configuration

### `infra/compose.yml`

- **Fixed image versions** instead of `latest`, so every machine runs the same software.
- **`rustfs-data`** is a named Docker volume: bucket contents survive restarts, stay out of git, and
  there are no file permission issues with the container's user.
- **`:Z`** on the mounted config files lets the containers read them under SELinux (Fedora).
- The **`init`** service runs `infra/init.sh` and exits (see below).

### `infra/mosquitto.conf`

```conf
listener 1883
allow_anonymous true
```

Without a config file, Mosquitto 2.x only accepts connections from its own container. These lines
open it to the other containers and the host, without login. **Development only.**

### Gateway: `infra/gateway/`

`traefik.yml` holds the start-up settings (no dashboard), `routes/gateway.yml` what is let through. A
changed route applies at once; after changing `traefik.yml`, `docker compose restart gateway` in
`infra/`.

| Path, `GET` and `HEAD` only | Goes to |
|---|---|
| `/api/movies…`, `/api/shows…`, `/api/images…` | asset server, without `/api` |
| `/final/<file>` | RustFS: a manifest key of the read API is a path here |
| anything else | 404 |

- Path segments hold only letters, digits, `.`, `_` and `-`, and don't start with a dot: why, and what a
  login will need, is in [ADR 0010](adr/0010-traefik-gateway-videos-straight-from-storage.md).
- A service that is down gives 502 until it is back.
- `go-task infra:check-gateway` checks what is let through and what is refused.

| Variable (shell or `infra/.env`) | Default | Meaning |
|---|---|---|
| `GATEWAY_LISTEN` | `8088`: the whole network | `127.0.0.1:8088`: only this computer |
| `GATEWAY_ASSET_SERVER_URL` | `http://host.docker.internal:8090` | where the asset server is |

### RustFS event targets (environment variables)

One MQTT target, `primary`, for `dodoglass/ingest`.

| Variable | Value | Meaning |
|---|---|---|
| `RUSTFS_NOTIFY_ENABLE` | `true` | Turn on the notification module (off by default) |
| `RUSTFS_NOTIFY_MQTT_ENABLE_PRIMARY` | `on` | Create an MQTT target; the `_PRIMARY` suffix names it `primary` |
| `RUSTFS_NOTIFY_MQTT_BROKER_PRIMARY` | `mqtt://mosquitto:1883` | The broker, by its Compose service name |
| `RUSTFS_NOTIFY_MQTT_TOPIC_PRIMARY` | `dodoglass/ingest` | Topic the events are published to |
| `RUSTFS_NOTIFY_MQTT_QOS_PRIMARY` | `1` | *At least once*: the broker acknowledges each message. With QoS 0 an event can be lost silently |

- An event rule names a target by its ARN, `arn:rustfs:sqs:<region>:<target name>:<type>`:
  `arn:rustfs:sqs:us-east-1:primary:mqtt`.
- Changing these variables recreates the `rustfs` container on the next `go-task infra:up`; bucket
  contents stay in the volume.
- The RustFS docs name only two of them; the full list is in the RustFS source,
  `crates/config/src/notify/mqtt.rs`.

### Event rule: `infra/ingest-notification.json`

Three rules on the bucket `ingest`, one per file type, because a rule can have only one suffix
filter:

```json
{
  "Id": "ingest-mkv",
  "QueueArn": "arn:rustfs:sqs:us-east-1:primary:mqtt",
  "Events": ["s3:ObjectCreated:*"],
  "Filter": { "Key": { "FilterRules": [{ "Name": "suffix", "Value": ".mkv" }] } }
}
```

Suffix matching is **case-sensitive**: `MOVIE.MKV` triggers no event.

### Setup as code: `infra/init.sh`

Buckets, event rules and the policy live in RustFS's volume, not in git; clicked together in the web console
they could not be reviewed or repeated. `init.sh` sets them on every `docker compose up`:

1. wait until RustFS answers,
2. create `ingest`, `final` and `assets` unless they exist,
   and the empty folders `movies/` and `shows/` in `ingest` (marker objects: S3 has no real folders,
   so without them a folder vanishes once its last upload is consumed; not videos, so no event),
3. set the event rule of `ingest` from `ingest-notification.json`, and an empty one on `final`.
   Each call *replaces* the bucket's whole notification config, so the file is the single source
   of truth.
4. set the read policy of `final` from `final-read-policy.json`: anyone may read a file whose key they
   know; listing and writing stay forbidden.

It is **idempotent**: running it again changes nothing.

## The event message

What RustFS publishes for an upload of `sample.mp4` through the web console (shortened):

```json
{
  "EventName": "s3:ObjectCreated:CompleteMultipartUpload",
  "Key": "ingest/sample.mp4",
  "Records": [{
    "object_name": "sample.mp4",
    "bucket_name": "ingest",
    "data": {
      "eventVersion": "2.1",
      "eventSource": "rustfs:s3",
      "eventTime": "2026-11-09T18:22:46.253Z",
      "eventName": "s3:ObjectCreated:CompleteMultipartUpload",
      "s3": {
        "bucket": { "name": "ingest", "arn": "arn:aws:s3:::ingest" },
        "object": {
          "key": "sample.mp4",
          "size": 20966549,
          "eTag": "748965504cce42abd1c302a2971f98c7-2",
          "contentType": "video/mp4"
        }
      }
    }
  }]
}
```

RustFS wraps the **standard S3 event format** (`Records[].data`, the same as Amazon S3 and MinIO)
in an envelope of its own (`EventName`, `Key`, `object_name`, `bucket_name`).

| Observation | Consequence |
|---|---|
| `data.s3.bucket.name` + `data.s3.object.key` identify the video | Read those from the standard part, not the RustFS envelope, so the code also works with other S3 storage |
| `Records` is a list | One message can carry several events; handle every entry |
| The key is URL-encoded in the S3 format (`my movie.mp4` → `my+movie.mp4`) | Decode it before use |
| `CompleteMultipartUpload`, eTag ending in `-2`: the browser uploaded in 2 parts | The event only comes once the **whole** upload is done, so a half-uploaded file is never transcoded. Large files are always uploaded in parts |
| The same file uploaded again has the same eTag but a later `eventTime` (and `sequencer`, the modification time in hex nanoseconds); a message delivered twice is identical | The asset server tells the two apart by `eventTime` |
| `size` is included | Known before reading a byte, e.g. for logging or limits |
| No task id, no formats | Derive the id from the key; use the service's default formats |
| `requestParameters` contains request headers, with secrets redacted | Not needed; don't log it in full |

## Open points

- **No login** at the gateway, and RustFS's port is open next to it ([ADR 0010](adr/0010-traefik-gateway-videos-straight-from-storage.md)).
- **Credentials.** `rustfsadmin`/`rustfsadmin` are RustFS's public defaults, and Mosquitto allows
  anonymous clients. Fine on a developer machine; a real deployment would use secrets from the
  environment and a broker with login and TLS.
- **Lost events.** If the broker is down when a video is uploaded, the event can be lost. RustFS can
  buffer events on disk (`RUSTFS_NOTIFY_MQTT_QUEUE_DIR_PRIMARY`); not configured yet. Everything
  else recovers: the [job check](asset-server.md#transcode-jobs) publishes uploads again that no
  transcoder received, and job events are confirmed and kept for the asset server while it is down.

# Gateway

The frontends' one address. [Traefik](https://traefik.io/traefik/) passes their requests on to the
service that can answer them and refuses everything else. Why it is built this way:
[ADR 0010](adr/0010-traefik-gateway-videos-straight-from-storage.md).

```mermaid
flowchart TB
    App["Frontend<br/>(Android app, VLC, …)"] -->|":8088"| G["Gateway<br/>(Docker)"]
    G -->|"/api/…"| A["Asset server<br/>(native)"]
    G -->|"/final/…"| R[("RustFS<br/>(Docker)")]
```

## What passes

| Path, `GET` and `HEAD` only | Goes to | Gives |
|---|---|---|
| `/api/movies…`, `/api/shows…` | asset server, without `/api` | the catalogue: the [read API](asset-server.md#api) |
| `/api/images/…` | asset server, without `/api` | posters and stills |
| `/final/…` | RustFS, bucket `final` | finished videos: manifests and segments |
| anything else | nowhere: `404 page not found` | |

- **It is an allowlist.** The admin API, the API reference, `ingest`, `assets` and the RustFS console
  are not on it, and nothing can be changed through it. A new part of the read API is unreachable
  until it is added.
- **Path segments** hold only letters, digits, `.`, `_` and `-` and don't start with a dot. All ids and
  TMDB's image names fit; encoded characters are refused, because the services read them differently.
- **A service that is down** gives `502` until it is back; the other one keeps working.

## Playing a video

1. The frontend asks for `/api/movies`. Each Media file names its manifests, e.g.
   `final/<id>/…/hls/master.m3u8`.
2. That key is a path on the gateway: `http://<gateway>/final/<id>/…/hls/master.m3u8`.
3. The player reads the manifest and fetches the segments, whose paths are relative to it, through the
   gateway as well.

The videos come straight from RustFS, with no service in between. A read policy on `final`
(`infra/final-read-policy.json`) allows reading a file whose key is known; listing and writing stay
forbidden.

## Addresses

| From | Address |
|---|---|
| this computer | <http://localhost:8088/api/movies> |
| the home network | `http://<this computer's address>:8088` (`hostname -I` prints it) |
| the Android emulator | `http://10.0.2.2:8088` |

It starts with `go-task dev` (or `go-task infra:up`). To try a video, open its manifest's address in VLC.

## Settings

In the shell or in `infra/.env` (git-ignored), then `go-task infra:up`:

| Variable | Default | Meaning |
|---|---|---|
| `GATEWAY_LISTEN` | `8088`: the whole home network | `127.0.0.1:8088`: only this computer; the emulator still works |
| `GATEWAY_ASSET_SERVER_URL` | `http://host.docker.internal:8090` | where the asset server is |

With Docker Desktop, `host.docker.internal` reaches the asset server on `127.0.0.1`. With **Docker
Engine** it is the host's address on Docker's bridge, where nothing listens by default: start the asset
server with `--http-addr 172.17.0.1:8090` (the address `ip -4 addr show docker0` prints). Its own pages
are then at that address too. (Not tried yet.) Don't use `0.0.0.0`: it opens the admin API to the
network.

## Changing it

| File in `infra/` | Holds | Takes effect |
|---|---|---|
| `gateway/routes/gateway.yml` | what is let through and where it goes | at once |
| `gateway/traefik.yml` | port, dashboard (off) | after `docker compose restart gateway` in `infra/` |

Then run **`go-task infra:check-gateway`**. It compares what must pass with the services' own answers and
tries what must be refused: the admin API, other buckets, other methods, and path tricks such as `..`,
`//` and encoded characters. It only reads, and needs a Movie with a video in the catalogue.

## Security

There is none yet: no login and no encryption, and everyone in the home network can watch. Next to the
gateway, RustFS (9000, 9001) and Mosquitto (1883) are open to the network too, with the default password
or none, so someone there could also change or delete videos. **Only run this in a network you trust.**

A login goes in front of each route group (`catalogue`, `videos`) as a middleware, without touching the
services. What else has to change then is listed in
[ADR 0010](adr/0010-traefik-gateway-videos-straight-from-storage.md#consequences).

Green parts are built; the rest is planned.

**Requests:** what the frontends reach, through the API gateway.

```mermaid
flowchart TB
    Clients["Web, Mobile"] --> API["API gateway"]
    API -->|login| User[User service]
    API -->|catalogue| Asset["Asset server"]
    API -->|videos| Final[("Media storage<br/>final")]
    API --> Play[Playback service]
    User --> UserDB[(user db)]
    Asset --> CatDB[(catalogue db)]
    Play -->|on demand| Cache[(transcode<br/>cache)]

    classDef built fill:#d8f0d8,stroke:#2e7d32,color:#1b3d1b
    class API,Asset,CatDB,Final built
```

**Media:** how a video gets in, and where its metadata comes from.

```mermaid
flowchart TB
    Storage[("Media storage<br/>ingest, final, assets")] -.->|upload events| Broker{{"MQTT broker"}}
    Broker <--> Trans[Transcoder]
    Broker <--> Asset["Asset server"]
    Trans -->|"read ingest,<br/>write final"| Storage
    Asset -->|"images,<br/>reconcile"| Storage
    Asset -->|match| TMDB([TMDB])
    Play[Playback service] -->|read| Storage
    Sched[Scheduler] -.->|"refresh,<br/>MusicBrainz"| Asset

    classDef built fill:#d8f0d8,stroke:#2e7d32,color:#1b3d1b
    class Asset,Trans,Storage,Broker,TMDB built
```

The **API gateway** (Traefik) is the frontends' one address; finished videos come straight from storage,
with no login yet ([ADR 0010](adr/0010-traefik-gateway-videos-straight-from-storage.md),
[routes](infrastructure.md#gateway-infragateway)). Planned: a **User service** the gateway asks for the
login, and a **Playback service** for transcoding on demand.

The **Asset server** combines the planned Library and Metadata services. Planned: a **Scheduler**
with its own task store for background jobs, fetching through an **API manager** (MusicBrainz).

**Media storage** is S3-compatible object storage (RustFS); uploads, job events and restarts travel
over an MQTT broker (Mosquitto): [Infrastructure](infrastructure.md). How an upload becomes a Media
file: [Asset server](asset-server.md#how-a-media-file-gets-in).

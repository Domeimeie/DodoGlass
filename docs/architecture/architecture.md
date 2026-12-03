Green parts are built; the rest is planned.

**Requests:** what the frontends reach, through the API backend.

```mermaid
flowchart TB
    Clients["Web, Mobile"] --> API[API backend]
    API --> User[User service]
    API --> Asset["Asset server"]
    API -->|play| Play[Playback service]
    User --> UserDB[(user db)]
    Asset --> CatDB[(catalogue db)]
    Play -->|on demand| Cache[(transcode<br/>cache)]

    classDef built fill:#d8f0d8,stroke:#2e7d32,color:#1b3d1b
    class Asset,CatDB built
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
    Play[Playback service] -->|stream| Storage
    Sched[Scheduler] -.->|"refresh,<br/>MusicBrainz"| Asset

    classDef built fill:#d8f0d8,stroke:#2e7d32,color:#1b3d1b
    class Asset,Trans,Storage,Broker,TMDB built
```

The **Asset server** combines the planned Library and Metadata services. Planned: a **Scheduler**
with its own task store for background jobs, fetching through an **API manager** (MusicBrainz).

**Media storage** is S3-compatible object storage (RustFS); uploads, job events and restarts travel
over an MQTT broker (Mosquitto): [Infrastructure](infrastructure.md). How an upload becomes a Media
file: [Asset server](asset-server.md#how-a-media-file-gets-in).

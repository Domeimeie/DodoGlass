# DodoGlass

A self-hosted media platform: videos are uploaded, transcoded for streaming and listed in a catalogue
of Movies and Shows with metadata from TMDB.

## Start here

| Page | For |
|---|---|
| [Setup](setup.md) | A new machine, and the **quick start** (`go-task dev`) |
| [The whole process](process.md) | One video from upload to catalogue, step by step |
| [Architecture](architecture.md) | How the parts fit together; what is built and what is planned |
| [Asset server](asset-server.md) | The catalogue: upload layout, how a video gets in, metadata, API |
| [Transcoder](transcoder.md) | From upload to HLS and DASH |
| [Gateway](gateway.md) | The frontends' one address: what passes, settings, security |
| [Infrastructure](infrastructure.md) | RustFS, Mosquitto, buckets, topics and event rules |
| [Efficiency](efficiency.md) | Why the transcoder never stores a video on its own disk |

## While `go-task dev` runs

| Address | What |
|---|---|
| <http://127.0.0.1:8090/> | the asset server's start page |
| <http://127.0.0.1:8090/api-docs> | the asset server's API reference |
| <http://localhost:8088/api/movies> | the gateway for the frontends: read API and videos |
| <http://127.0.0.1:8001/> | this documentation |
| <http://localhost:9001> | the RustFS web console (`rustfsadmin` / `rustfsadmin`) |

Why things are the way they are: [Decisions](adr/README.md). The project's vocabulary is in
`GLOSSARY.md` (in the repository, not on this site).

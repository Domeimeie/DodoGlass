# Decisions

An **ADR** (Architecture Decision Record) is a short note on one decision: what was decided, why, and
which options were rejected. Read one before changing what it covers. A decision that no longer holds
is not deleted but marked as superseded by the ADR that replaced it.

## In force

| ADR | Decision | Why |
|---|---|---|
| [0002](0002-diesel-on-sqlite-first.md) | Diesel on SQLite first, Postgres later | simple to start with; one asset server is enough for now |
| [0003](0003-upload-path-places-media-in-the-catalogue.md) | The upload path places a video in the catalogue | uploading needs no form; the year tells same-named titles apart |
| [0004](0004-task-ids-carry-a-hash-of-the-key.md) | Task ids carry a hash of the full upload path | two uploads never overwrite each other's output |
| [0005](0005-ratings-are-refreshed-periodically.md) | Ratings are refreshed periodically, everything else once | Ratings change all the time, names and descriptions hardly ever |
| [0007](0007-one-prioritised-queue-for-tmdb-requests.md) | One prioritised queue for all TMDB requests | new uploads go first, and TMDB's limits hold for everything together |
| [0008](0008-asset-server-tracks-transcode-jobs.md) | The asset server tracks transcode jobs and restarts those of dead transcoders | a crash no longer goes unnoticed; the transcoder stays stateless |
| [0010](0010-traefik-gateway-videos-straight-from-storage.md) | A Traefik gateway for the frontends; videos straight from storage | one address, only what viewers need; a login can be added by configuration |

## Superseded

| ADR | Decision | Replaced by |
|---|---|---|
| [0001](0001-transcoder-output-is-the-source-of-truth.md) | The output marker `source.json` decides when a video is Ready | [0008](0008-asset-server-tracks-transcode-jobs.md) |
| [0006](0006-catalogue-learns-of-media-files-from-final.md) | The catalogue learns of a video only from new markers in `final` | [0008](0008-asset-server-tracks-transcode-jobs.md) |

## Adding one

Write an ADR when a decision is hard to reverse, surprising without its context, and had real
alternatives. Take the next number, `docs/adr/NNNN-short-title.md`, and add it to the table above and to
`nav` in `docs/mkdocs.yml`.

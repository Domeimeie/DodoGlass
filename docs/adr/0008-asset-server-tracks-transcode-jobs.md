# The asset server tracks transcode jobs and restarts the ones whose transcoder died

**Status:** accepted. Supersedes ADR 0001 (the output marker decides Ready) and ADR 0006 (the
catalogue learns of a Media file only from new markers in `final`).

A transcoder that dies in the middle of a transcode used to leave no trace: its upload stayed in
`ingest`, nobody started it again, and the catalogue never heard of it. Now the asset server keeps a
**Transcode job** for every upload and restarts the jobs of transcoders that died, while the
transcoder stays completely stateless.

1. **Upload:** the asset server subscribes to `dodoglass/ingest` as its own group and opens a job,
   **Queued**. The transcoders keep taking uploads from the same topic themselves, so transcoding
   does not depend on the asset server.
2. **No message, no work:** before it starts, a transcoder publishes `accepted` (with its worker id)
   on `dodoglass/jobs` and waits for the broker's confirmation. Without it (after two retries), it
   does not start and hands the upload back: it publishes it on `dodoglass/transcode` and, once that
   is confirmed, acknowledges the upload. Merely leaving it unacknowledged would lose it: Mosquitto
   drops a shared subscription's message with the session that held it. The job becomes **Running** on
   that worker.
3. **Finish:** with the output complete (every file stored, the manifests looked up in `final`), the
   transcoder publishes `completed` (input key and eTag, manifests) on `dodoglass/jobs` and waits
   for the confirmation; only then does it delete the input and acknowledge the upload (without it,
   also after two retries, it hands the upload back). The job becomes **Done**, the Media file
   **Ready**, and the asset server goes on as before (placement, TMDB queue).
4. **Crash:** each transcoder registers with a last will. When a transcoder dies or loses its
   connection, the broker publishes the will, and the asset server restarts every job Running on that
   worker by publishing a task on `dodoglass/transcode`, which the transcoders also take. A job whose
   input is no longer in `ingest` is closed instead.
5. **Hang:** the transcoder watches its own transcode; when ffmpeg makes no progress for a while it
   stops it and publishes `failed` on `dodoglass/jobs`.
6. **Three attempts:** a job whose attempt ended without `completed` (its transcoder sent `failed`,
   or died) is restarted, up to **3 attempts** in all. After the third, the job is **Failed** and
   waits for an admin in the admin API, with the last error; an admin can restart it by hand, which
   starts a new round of attempts.
7. **The job check:** every minute the asset server checks that its open jobs are still backed by
   something, for the two cases no message reports. A job **Running** on a transcoder that has not
   been registered for 2 minutes (the broker went down with it, so no last will came) is an ended
   attempt. A job **Queued** for a minute during which a transcoder was registered and none was full
   has lost its message (nobody was connected, or the transcoder died before `accepted`); it is
   published again, which is not an attempt. Mosquitto may queue a job for a busy transcoder while
   another is idle, so as long as one is full, nothing counts as lost.

`dodoglass/jobs` is delivered reliably (QoS 1, the publisher waits for the confirmation);
`dodoglass/status` (progress) stays best-effort. The asset server uses a persistent MQTT session, so
the broker keeps job messages for it while it is down. Every job message may arrive twice and is
handled idempotently. Jobs are visible in the admin API only; viewers still see only Ready Media files.

## Considered Options

- **Keep `source.json`** as the completion record and its event on `dodoglass/final` as the trigger
  (ADR 0006): reliable, but it cannot tell a running transcode from a dead one.
- **Heartbeats** from the transcoder with a timeout in the asset server: covers hangs too, but needs
  a message from every running transcode; the last will, the transcoder's own watchdog and the job
  check (which uses the registrations that exist anyway) cover the same cases.
- **The asset server orchestrates every transcode** (only it reads `ingest`): makes it a single point
  of failure for the whole pipeline.
- **A persistent session or startup scan in the transcoder** to resume its own work: would give the
  transcoder state.
- **Restarting without a limit**: a file that can never be transcoded would keep the transcoders busy
  forever. **Never restarting after `failed`**: a transient failure (such as a dropped upload) would
  need an admin every time.

## Consequences

- `source.json` and the event rule on `final` are removed. The catalogue (SQLite) is the only record
  of what is Ready; it can no longer be rebuilt from `final`, so a database backup matters. The
  reconcile only checks that a Ready Media file's manifests still exist (otherwise Missing).
- The transcoder no longer skips an identical re-upload (same eTag): it is transcoded again.
- The job check adds the only timing rules on jobs to the asset server. They are generous: too early
  would transcode twice, too late only delays a rare recovery.
- When the broker is unreachable, transcoders pause instead of working unseen.
- A job whose transcoder died between writing its output and confirming `completed` is transcoded
  again: wasteful, never lost.

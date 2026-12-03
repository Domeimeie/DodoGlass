# DodoGlass

A self-hosted media platform: videos are uploaded, transcoded for streaming and listed in a catalogue
with their descriptive information.

## Catalogue

**Asset server**:
The service that owns the catalogue: which Movies, Shows, Seasons and Episodes exist, their
descriptive information, and which Media files belong to them.
_Avoid_: Library service, metadata service (as separate things)

**Movie**:
A single film in the catalogue, identified by its name and release year. Has one or more Media files.
_Avoid_: Film, title

**Show**:
A series in the catalogue, identified by its name and first-air year, made of Seasons. Has no Media
files of its own.
_Avoid_: Series, TV show

**Season**:
A numbered part of a Show, made of Episodes. Season 0 holds the Show's specials.

**Episode**:
A numbered part of a Season. Has one or more Media files.

**Media file**:
One uploaded video, transcoded for streaming and belonging to a Movie or an Episode. Identified by
its full upload path: uploading to the same path again is a new version of the same Media file.
_Avoid_: Asset, file, video (when the catalogue entry is meant)

**Label**:
The short name that tells the Media files of one Movie or Episode apart, taken from the upload's file
name (e.g. "matrix-directors-cut").
_Avoid_: Edition, version

**Default media file**:
The Media file of a Movie or Episode that plays unless the viewer picks another one. It only moves
when an admin picks another or removes it; while it is Missing, the oldest Ready Media file plays
instead.
_Avoid_: Main file, primary

**Unassigned media file**:
A Media file whose upload path does not follow the upload layout (missing year, unknown folder,
mismatching season), waiting for an admin to attach it to a Movie or Episode.

**Match**:
The link between a Movie, Show, Season or Episode and its entry in TMDB, from which its descriptive
information is filled in.

**Needs review**:
The state of a catalogue entry for which no Match could be made with certainty, waiting for an admin to
pick one.
_Avoid_: Unmatched, pending

**Rating**:
TMDB's user score of a Movie, Show or Episode (0–10) with its number of votes. Never a Locked field:
it is refreshed periodically, while all other descriptive information is fetched once.
_Avoid_: Score, vote, age rating (an age rating is a certification, not a Rating)

**Locked field**:
A descriptive field an admin has edited by hand; it is never overwritten by a new Match or a refresh.

### Media file states

A Media file exists in the catalogue once its transcode is complete; before that only its Transcode
job exists.

**Ready**:
A Media file whose transcoded output is complete and can be played.
_Avoid_: Done, finished, available, processing

**Missing**:
A Media file the catalogue knows whose transcoded output is gone from storage or incomplete: deleted,
or being replaced by a re-upload to the same path.
_Avoid_: Deleted, removed, failed

### Transcode jobs

**Transcode job**:
One upload's way through the transcoder, tracked by the asset server from the upload until its Media
file is Ready. Visible to admins only.
_Avoid_: Task (the transcoder's own word for one run), processing

**Queued**:
A Transcode job whose upload no transcoder has accepted yet, or whose transcoder died and which waits
to be restarted.
_Avoid_: Pending, waiting

**Running**:
A Transcode job a transcoder has accepted and is working on.
_Avoid_: Processing, transcoding, in progress

**Done**:
A Transcode job whose transcoder confirmed the output complete; its Media file is Ready.
_Avoid_: Completed, finished

**Failed**:
A Transcode job that ended without its output three times (its transcoder reported a failure or
died); it is not restarted again and waits for an admin.
_Avoid_: Error, broken, dead

**Closed**:
A Transcode job that was to be restarted, but whose upload was no longer in `ingest` (or had been
replaced); the reason is recorded on the job.
_Avoid_: Cancelled, aborted

**Restart**:
Starting a Transcode job again because its last attempt ended without output; the upload is
transcoded from the start. At most three attempts are made before the job is Failed.
_Avoid_: Retry (a retry is a repeated TMDB lookup), resume

### Visibility

**Hidden**:
A Movie, Show, Season or Episode kept in the catalogue, with its descriptive information and Locked
fields, but not shown to viewers because none of its Media files is Ready.
_Avoid_: Deleted, archived

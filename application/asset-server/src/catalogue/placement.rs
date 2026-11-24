//! Placing a finished upload, from the input key its output marker records:
//! its path says which Movie or Episode it belongs to and gives it
//! its Label (ADR 0003); its key gives the Media file id (ADR 0004).

use anyhow::Result;
use diesel::Connection;
use dodoglass_ids::{Placement, place_upload, task_id_from_key};
use unicode_normalization::UnicodeNormalization;

use super::media_files::{Manifests, Owner, Placed};
use super::{Catalogue, EntryId, media_files, movies, shows};

impl Catalogue {
    /// An output marker in `final` for a Media file the catalogue does not
    /// know: the Media file for input `key` is placed in the Movie or Episode
    /// its path names (an Unassigned media file if the path doesn't fit), and
    /// is Ready with `manifests`. Placing the same key again is idempotent.
    ///
    /// Returns the entries the Media file was placed in, outermost first (a
    /// Movie; or a Show, Season and Episode), whether they are new or not:
    /// the TMDB queue looks up those that have no metadata yet.
    pub async fn output_seen(&self, key: &str, manifests: Manifests) -> Result<Vec<EntryId>> {
        // The raw key is what `ingest` holds (S3 keys are byte-exact), so it is
        // stored for every bucket call and shown as is. Only placing reads its
        // NFC form, so that a name typed on a Mac and on Linux is the same Movie
        // or Show; the id is NFC-based already (ADR 0004).
        let key = key.to_string();
        let nfc: String = key.nfc().collect();
        let id = task_id_from_key(&key);
        let now = self.clock.now_ms();
        self.db
            .run(move |conn| {
                conn.transaction(|conn| {
                    let (owner, stem, entries) = match place_upload(&nfc) {
                        Placement::Movie { name, year, label } => {
                            let movie = movies::find_or_create(conn, &name, year)?;
                            (
                                Some(Owner::Movie(movie)),
                                label,
                                vec![EntryId::Movie(movie)],
                            )
                        }
                        Placement::Episode {
                            show,
                            year,
                            season,
                            episode: number,
                            label,
                        } => {
                            let place = shows::EpisodePlace {
                                show: &show,
                                year,
                                season,
                                episode: number,
                            };
                            let ids = shows::find_or_create_ids(conn, place)?;
                            let entries = vec![
                                EntryId::Show(ids.show),
                                EntryId::Season(ids.season),
                                EntryId::Episode(ids.episode),
                            ];
                            (Some(Owner::Episode(ids.episode)), label, entries)
                        }
                        Placement::Unassigned(_) => (None, file_stem(&nfc).to_string(), vec![]),
                    };
                    let placed = Placed {
                        id: &id,
                        key: &key,
                        owner,
                        stem: &stem,
                    };
                    media_files::place_ready(conn, placed, manifests, now)?;
                    Ok(entries)
                })
            })
            .await
    }
}

/// `misc/clip.mp4` → `clip`.
fn file_stem(key: &str) -> &str {
    let name = key.rsplit('/').next().unwrap_or(key);
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem,
        _ => name,
    }
}

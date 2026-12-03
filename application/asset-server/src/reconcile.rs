//! The reconciler: checks that the output of every Media file is still in
//! `final`. A Media file is placed only when its job is Done (ADR 0008); the
//! reconcile never places one, it only notices outputs that went or came back:
//!
//! - a manifest gone from a Ready Media file: Missing;
//! - all manifests back for a Missing one: Ready again.
//!
//! It runs at startup and periodically.

use std::sync::Arc;

use anyhow::Result;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use tracing::{info, warn};

use crate::catalogue::{Catalogue, MediaFileState, TrackedMediaFile};

#[derive(Clone)]
pub struct Reconciler {
    catalogue: Catalogue,
    final_: Arc<dyn ObjectStore>,
    /// The `final` bucket's name, the first part of the stored manifest keys.
    final_bucket: String,
}

impl Reconciler {
    pub fn new(catalogue: Catalogue, final_: Arc<dyn ObjectStore>, final_bucket: &str) -> Self {
        Reconciler {
            catalogue,
            final_,
            final_bucket: final_bucket.into(),
        }
    }

    /// One pass over every Media file.
    pub async fn run_once(&self) -> Result<()> {
        for file in self.catalogue.tracked_media_files().await? {
            // One unreachable output must not hold up the others.
            if let Err(e) = self.check(&file).await {
                warn!(media_file = %file.id, error = format!("{e:#}"), "could not reconcile");
            }
        }
        Ok(())
    }

    async fn check(&self, file: &TrackedMediaFile) -> Result<()> {
        let keys = [&file.manifests.hls, &file.manifests.dash];
        let mut complete = keys.iter().any(|k| k.is_some());
        for key in keys.into_iter().flatten() {
            if !self.exists(key).await? {
                complete = false;
            }
        }
        match (complete, file.state) {
            (true, MediaFileState::Missing) => {
                self.catalogue
                    .output_found(&file.id, file.manifests.clone())
                    .await?;
                info!(media_file = %file.id, "output back in final: ready");
            }
            (false, MediaFileState::Ready) => {
                self.catalogue.output_lost(&file.id).await?;
                warn!(media_file = %file.id, "output gone from final: missing");
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether manifest `key` (`<final bucket>/<id>/...`) is in `final`.
    async fn exists(&self, key: &str) -> Result<bool> {
        let key = key
            .strip_prefix(&self.final_bucket)
            .and_then(|k| k.strip_prefix('/'))
            .unwrap_or(key);
        match self.final_.head(&Path::parse(key)?).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

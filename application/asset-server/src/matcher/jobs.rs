//! One job of the TMDB queue (ADR 0007): whatever is due for one entry, read
//! from the catalogue when the job runs. Its lookup, if it is new or its
//! retry is due; else its Rating, if that is stale; else nothing (it was
//! queued twice, or a refresh did it meanwhile). So a job queued at a
//! Rating's priority and again as new runs once, and a lookup always brings
//! the Rating along.

use std::time::Duration;

use anyhow::Result;

use super::{Matcher, Seasons};
use crate::catalogue::EntryId;
use crate::queue::Priority;

impl Matcher {
    /// Runs the job for `entry`: Ratings older than `rating_max_age` are
    /// stale. A Show that is matched by it queues its Seasons and Episodes
    /// as new.
    pub async fn run_job(
        &self,
        entry: EntryId,
        rating_max_age: Duration,
        seasons: &Seasons,
    ) -> Result<()> {
        match entry {
            EntryId::Movie(id) => {
                if let Some(due) = self.catalogue.movie_lookup_due(id).await? {
                    return self.look_up(due).await;
                }
            }
            EntryId::Show(id) => {
                if let Some(due) = self.catalogue.show_lookup_due(id).await? {
                    self.look_up_show(due).await?;
                    let parts = self.catalogue.part_lookups_due_of(id).await?;
                    self.queue
                        .push_all(parts.into_iter().map(|due| due.part.entry()), Priority::New);
                    return Ok(());
                }
            }
            EntryId::Season(_) | EntryId::Episode(_) => {
                if let Some(due) = self.catalogue.part_lookup_due(entry).await? {
                    self.look_up_part(due, seasons).await?;
                }
            }
        }
        if let Some(stale) = self.catalogue.stale_rating(entry, rating_max_age).await? {
            self.refresh_rating(stale, entry).await?;
        }
        Ok(())
    }
}

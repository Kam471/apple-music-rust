//! Local play starts, recent songs and Clear History. A play shouldn't have
//! to reload the listener's playlists or decide which favourites are current.

use std::sync::Arc;

use am_core::Track;
use am_db::{Db, StartedPlay};
use tokio::sync::{oneshot, Mutex};

use super::{remember, resolve, KIND};
use crate::{Message, Task};

#[derive(Default)]
pub(crate) struct History {
    request: u64,
    // A clear retires this group of writers. The lock is only held during
    // a local write, never by the UI or an audio callback.
    retired: Arc<Mutex<bool>>,
}

impl History {
    pub fn record(
        &self,
        db: Db,
        track: Track,
        receipt: Option<oneshot::Sender<StartedPlay>>,
    ) -> Task<Message> {
        let group = self.retired.clone();
        Task::perform(
            async move {
                let retired = group.lock().await;
                if !*retired {
                    remember(&db, &track).await?;
                    let row = db
                        .begin_play(KIND, &track.id.0)
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(receipt) = receipt {
                        let _ = receipt.send(row);
                    }
                }
                Ok(())
            },
            Message::PlayRecorded,
        )
    }

    pub fn clear(&mut self, db: Db) -> Task<Message> {
        self.request = self.request.wrapping_add(1);
        let old = std::mem::take(&mut self.retired);
        // Reserve the fresh group now, before the task can be delayed. Songs
        // started after Clear must wait until the delete has committed.
        let hold = self.retired.clone().try_lock_owned().expect("fresh group");
        Task::perform(
            async move {
                // A write already in progress finishes before the delete.
                // Any older task that starts late sees a retired group.
                *old.lock().await = true;
                let result = db.clear_history().await.map_err(|e| e.to_string());
                drop(hold);
                result
            },
            Message::HistoryCleared,
        )
    }

    /// A read requested after Clear must wait for the same boundary.
    pub fn ready(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let group = self.retired.clone();
        async move { drop(group.lock().await) }
    }

    pub fn read(&mut self, db: Db) -> Task<Message> {
        self.request = self.request.wrapping_add(1);
        let request = self.request;
        let ready = self.ready();
        Task::perform(
            async move {
                ready.await;
                recent(&db).await
            },
            move |result| Message::RecentLoaded { request, result },
        )
    }

    pub fn current(&self, request: u64) -> bool {
        request == self.request
    }
}

pub(super) async fn recent(db: &Db) -> Result<Vec<Track>, String> {
    let ids = db.recent_ids(KIND, 100).await.map_err(|e| e.to_string())?;
    resolve(db, ids).await
}

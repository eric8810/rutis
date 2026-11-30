//! One reload or removal per row. A caller's budget covers the time its
//! remote copies spend waiting for unload replies and ordered events.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::{Loader, ReconcileReport};
use crate::edit::Edit;
use crate::{LoaderError, UnloadStage};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    Reload,
    Remove,
}

type Outcome = Result<ReconcileReport, LoaderError>;

#[derive(Default)]
struct Progress {
    result: Option<Outcome>,
    // Copies in instances can unload concurrently. Count overlapping waits once.
    copies: BTreeMap<String, UnloadStage>,
    since: Option<Instant>,
    elapsed: Duration,
}

impl Progress {
    fn elapsed(&self) -> Duration {
        self.elapsed + self.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

struct Operation {
    action: Action,
    progress: watch::Sender<Progress>,
}

#[derive(Default)]
pub(super) struct Operations(Mutex<HashMap<String, Arc<Operation>>>);

// Remove the registration even when an unlimited caller drops its future.
struct Owner {
    loader: Loader,
    row: String,
    result: Option<Outcome>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        // Registering a retry and publishing completion are serialized. A
        // cancelled foreground owner has no result and its waiters may retry.
        let mut active = self.loader.inner.operations.0.lock().unwrap();
        if let Some(op) = active.get(&self.row) {
            if let Some(result) = self.result.take() {
                op.progress.send_modify(|p| p.result = Some(result));
            }
        }
        active.remove(&self.row);
    }
}

impl Owner {
    async fn run(mut self, action: Action) -> Outcome {
        let result = rutis::internal::catch_panic(async {
            match action {
                Action::Reload => self.loader.resolve_again(&self.row, false).await,
                Action::Remove => self
                    .loader
                    .inner
                    .edit(Edit::Remove {
                        id: self.row.clone(),
                    })
                    .await
                    .map(|()| ReconcileReport::default()),
            }
        })
        .await
        .unwrap_or_else(|error| {
            Err(LoaderError::RowOperationPanicked {
                id: self.row.clone(),
                message: error.to_string(),
            })
        });
        self.result = Some(result.clone());
        result
    }
}

impl Loader {
    pub(super) async fn row_operation(
        &self,
        id: &str,
        action: Action,
        mut budget: Option<Duration>,
    ) -> Outcome {
        loop {
            let (operation, owner) = {
                let mut active = self.inner.operations.0.lock().unwrap();
                match active.get(id) {
                    Some(op) => (op.clone(), None),
                    None => {
                        let op = Arc::new(Operation {
                            action,
                            progress: watch::channel(Progress::default()).0,
                        });
                        active.insert(id.to_owned(), op.clone());
                        (
                            op,
                            Some(Owner {
                                loader: self.clone(),
                                row: id.to_owned(),
                                result: None,
                            }),
                        )
                    }
                }
            };
            let same_action = operation.action == action;
            let progress = operation.progress.subscribe();
            let before = progress.borrow().elapsed();
            drop(operation);
            if let Some(owner) = owner {
                if budget.is_none() {
                    drop(progress);
                    return owner.run(action).await;
                }
                tokio::spawn(owner.run(action));
            }
            if let Some(result) = wait_for_operation(progress, before, id, &mut budget).await? {
                if same_action {
                    return result;
                }
            }
        }
    }

    #[cfg(feature = "runtimes")]
    pub(crate) fn unloading(&self, row: &str, key: &str) -> Option<RemoteUnload> {
        let op = self.inner.operations.0.lock().unwrap().get(row)?.clone();
        let registered = op.progress.send_if_modified(|p| {
            if p.copies.contains_key(key) {
                return false;
            }
            p.copies.insert(key.to_owned(), UnloadStage::Reply);
            p.since.get_or_insert_with(Instant::now);
            true
        });
        registered.then(|| RemoteUnload {
            op: Arc::downgrade(&op),
            key: key.to_owned(),
        })
    }
}

/// Wait for this owner to finish. A dropped foreground owner closes its
/// watch; the caller then retries registration. Different actions on one row
/// run in order and share the requesting caller's remaining budget.
async fn wait_for_operation(
    mut progress: watch::Receiver<Progress>,
    before: Duration,
    id: &str,
    budget: &mut Option<Duration>,
) -> Result<Option<Outcome>, LoaderError> {
    loop {
        let remaining = {
            let p = progress.borrow_and_update();
            let spent = p.elapsed().saturating_sub(before);
            if let Some(result) = &p.result {
                *budget = budget.map(|b| b.saturating_sub(spent));
                return Ok(Some(result.clone()));
            }
            match (*budget, p.copies.values().next()) {
                (Some(limit), Some(&stage)) if spent >= limit => {
                    return Err(LoaderError::UnloadTimedOut {
                        id: id.to_owned(),
                        stage,
                    });
                }
                (Some(limit), Some(_)) => Some(limit - spent),
                _ => None,
            }
        };
        // At the deadline re-read the state used to publish completion.
        let changed = match remaining {
            Some(time) => match tokio::time::timeout(time, progress.changed()).await {
                Ok(changed) => changed,
                Err(_) => continue,
            },
            None => progress.changed().await,
        };
        if changed.is_err() {
            return Ok(None);
        }
    }
}

#[cfg(feature = "runtimes")]
pub(crate) struct RemoteUnload {
    op: std::sync::Weak<Operation>,
    key: String,
}

#[cfg(feature = "runtimes")]
impl RemoteUnload {
    pub(crate) fn answered(&self) {
        let Some(op) = self.op.upgrade() else { return };
        op.progress.send_modify(|p| {
            if let Some(stage) = p.copies.get_mut(&self.key) {
                *stage = UnloadStage::Events;
            }
        });
    }
}

#[cfg(feature = "runtimes")]
impl Drop for RemoteUnload {
    fn drop(&mut self) {
        let Some(op) = self.op.upgrade() else { return };
        op.progress.send_modify(|p| {
            if p.copies.remove(&self.key).is_some() && p.copies.is_empty() {
                if let Some(since) = p.since.take() {
                    p.elapsed += since.elapsed();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reply_and_events_spend_one_callers_budget() {
        let (op, progress) = watch::channel(Progress {
            copies: BTreeMap::from([("1.0".into(), UnloadStage::Reply)]),
            since: Some(Instant::now()),
            ..Default::default()
        });
        let result = tokio::spawn(async move {
            wait_for_operation(
                progress,
                Duration::ZERO,
                "weather",
                &mut Some(Duration::from_secs(10)),
            )
            .await
        });
        tokio::time::advance(Duration::from_secs(7)).await;
        op.send_modify(|p| *p.copies.get_mut("1.0").unwrap() = UnloadStage::Events);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(!result.is_finished());
        tokio::time::advance(Duration::from_secs(1)).await;
        let expired_at = Instant::now();
        assert!(
            matches!(result.await.unwrap(), Err(LoaderError::UnloadTimedOut {
            id, stage: UnloadStage::Events
        }) if id == "weather")
        );
        assert_eq!(
            Instant::now(),
            expired_at,
            "the reply did not restart the clock"
        );
    }
}

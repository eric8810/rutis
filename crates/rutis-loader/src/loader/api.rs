//! The public `Loader` methods.

use std::collections::BTreeMap;
use std::sync::Arc;

use rutis::host::FiberView;
use serde_json::Value;

use crate::edit::Edit;
use crate::patch::Layer;
use crate::LoaderError;

use super::row_operation::Action;
use std::time::Duration;

use super::{
    Editable, EntryInfo, Failing, Inner, Isolate, Loader, LoaderChanged, NewEntry,
    PendingEditDropped, ReconcileReport, Restore, RowInfo, Slot,
};

pub(super) fn generate_id(taken: impl Fn(&str) -> bool) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    loop {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mixed =
            (seed ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let id = format!("{:08x}", (mixed >> 32) as u32);
        if !taken(&id) {
            return id;
        }
    }
}

impl Loader {
    /// Write a row's extra config keys (keys its plugin's schema does not
    /// name, where it allows them) with `warnings` instead of on standard
    /// error: once per row and config value (config schema design §3.2).
    /// It is called while the loader works on its rows: it must not call
    /// the loader.
    pub fn on_config_warning(&self, warnings: super::ConfigWarnings) {
        *self.inner.config_warnings.lock().unwrap() = warnings;
    }

    /// Replace the layers and bring the running tree to them. Queued,
    /// unsaved edits are replayed on the new editable layer and saved.
    pub async fn reconcile(
        &self,
        layers: Vec<Layer>,
        editable: Option<Editable>,
    ) -> Result<ReconcileReport, LoaderError> {
        let inner = &self.inner;
        let _op = inner.op.lock().await;
        inner.check_open()?;
        let (replay, mut restore) = {
            let mut state = inner.state.lock().unwrap();
            let index = match &editable {
                None => None,
                Some(e) => Some(layers.iter().position(|l| l.name == e.layer).ok_or_else(
                    || LoaderError::InvalidEntry(format!("no layer named {:?}", e.layer)),
                )?),
            };
            let replay = if index.is_some() {
                state.pending.clone()
            } else {
                Vec::new()
            };
            // The queue is rebuilt as the edits are committed below; put the
            // old layers and queue back if this future is dropped first
            // (#1229).
            let restore = (!replay.is_empty()).then(|| Restore::new(inner, &state));
            state.layers = layers;
            state.editable = index;
            if let Some(e) = editable {
                state.version = e.version;
            }
            if index.is_some() {
                state.pending.clear();
            }
            (replay, restore)
        };
        let mut report = inner.reconcile_inner().await;
        if !replay.is_empty() {
            // Reported once the replayed queue is kept: a future dropped
            // before that leaves the queue, and the edits, as they were.
            let mut dropped = Vec::new();
            for edit in replay {
                if let Err(error) = inner.commit(&edit).await {
                    dropped.push((edit, error));
                }
            }
            if let Some(restore) = &mut restore {
                restore.disarm();
            }
            for (edit, error) in dropped {
                inner.emit(PendingEditDropped { edit, error });
            }
            let _ = inner.persist_queue(None).await;
            let state = inner.state.lock().unwrap();
            report.failures = Failing::public(Inner::failures(&state).iter());
        }
        inner.emit(LoaderChanged::Reconciled);
        Ok(report)
    }

    /// The application's layers, as last given to `reconcile`.
    pub fn layers(&self) -> Vec<Layer> {
        self.inner.state.lock().unwrap().layers.clone()
    }

    /// The editable layer and the stored version the loader holds for it.
    pub fn editable(&self) -> Option<Editable> {
        let state = self.inner.state.lock().unwrap();
        state
            .editable
            .map(|i| Editable::new(state.layers[i].name.clone(), state.version.clone()))
    }

    /// Edits applied but not yet persisted.
    pub fn pending(&self) -> Vec<Edit> {
        self.inner.state.lock().unwrap().pending.clone()
    }

    /// Retry persisting the pending queue.
    pub async fn flush(&self) -> Result<(), LoaderError> {
        let _op = self.inner.op.lock().await;
        self.inner.check_open()?;
        self.inner.persist_queue(None).await
    }

    /// Every row in tree order. A row inside instanced groups is listed
    /// itself, then once per instance it runs in
    /// ([`EntryInfo::instance`]).
    pub fn entries(&self) -> Vec<EntryInfo> {
        let state = self.inner.state.lock().unwrap();
        let mut out = Vec::new();
        for row in &state.desired.rows {
            out.push(Inner::info(&state, row, None));
            if state.desired.instanced_group(row).is_some() {
                for scope in Inner::scopes(&state, row) {
                    out.push(Inner::info(&state, row, scope));
                }
            }
        }
        out
    }

    /// The row `id` itself (for a row inside instanced groups, without a
    /// copy's state; see [`Loader::entries`]).
    pub fn get(&self, id: &str) -> Option<EntryInfo> {
        let state = self.inner.state.lock().unwrap();
        state
            .desired
            .row(id)
            .map(|row| Inner::info(&state, row, None))
    }

    /// The row whose fiber has `instance` (the plugin's `ctx.instance()`).
    /// Answers from inside `apply`: the loader records a fiber before its
    /// first load runs.
    pub fn row(&self, instance: rutis::host::InstanceId) -> Option<RowInfo> {
        let state = self.inner.state.lock().unwrap();
        let (slot, _) = state
            .running
            .iter()
            .find(|(_, r)| r.view.instance() == instance)?;
        let row = state.desired.row(&slot.row)?;
        Some(RowInfo {
            id: slot.row.clone(),
            isolate: row
                .raw_scope
                .isolate
                .iter()
                .map(|(name, label)| (name.clone(), super::desired::copy_label(label, slot.scope)))
                .collect(),
            inject: row.raw_scope.inject.clone(),
        })
    }

    /// The live rows inside the instance whose group fiber has `instance`
    /// (`view.instance()` of the [`Instance`](super::Instance) that
    /// `create_instance` returned): each row id
    /// with its fiber, including the rows of instances nested in it, in
    /// configuration order, then instance creation order. The instance's
    /// own group fiber is not listed. An unknown or removed instance has
    /// none. Each call reads the current state, so rows and nested
    /// instances created or removed since the last call are reflected; it
    /// builds no row configuration or schemas, and its cost is the rows of
    /// this instance and of the instances inside it, not those of the
    /// instances beside them (#1076).
    pub fn instance_rows(&self, instance: rutis::host::InstanceId) -> Vec<(String, FiberView)> {
        let state = self.inner.state.lock().unwrap();
        let Some(root) = state.instance_of_kernel(instance) else {
            return Vec::new();
        };
        // The instance and those created inside it, then the rows running
        // in each: the query reads what the instance holds, not what the
        // process holds (#1076).
        let mut rows = Vec::new();
        for scope in state.instance_tree(root) {
            let Some(ids) = state.running_rows.get(&Some(scope)) else {
                continue;
            };
            for id in ids {
                let Some(&index) = state.desired.by_id.get(id) else {
                    continue;
                };
                let slot = Slot {
                    row: id.clone(),
                    scope: Some(scope),
                };
                if let Some(running) = state.running.get(&slot) {
                    if running.view.instance() != instance {
                        rows.push((index, scope, id.clone(), running.view.clone()));
                    }
                }
            }
        }
        // Configuration order, then instance creation order: the order a
        // scan of the desired rows and the instance's scopes gave.
        rows.sort_unstable_by_key(|(index, scope, _, _)| (*index, *scope));
        rows.into_iter()
            .map(|(_, _, id, view)| (id, view))
            .collect()
    }

    /// Resolve a module name with this loader's resolvers, as a row naming
    /// it would be (a host serving its peer looks plugins up this way).
    pub async fn resolve(
        &self,
        name: &str,
    ) -> Result<std::sync::Arc<crate::resolver::Resolved>, LoaderError> {
        self.inner.resolver.resolve(name).await
    }

    /// The config a row's plugin runs with (read-only). For a running row
    /// this is what the kernel holds, which differs from the desired config
    /// when the last update was rejected (see [`EntryInfo::rejected`]).
    pub fn evaluated(&self, id: &str) -> Option<Result<Value, LoaderError>> {
        let state = self.inner.state.lock().unwrap();
        let row = state.desired.row(id)?;
        if let Some(running) = state.running.get(&Slot::global(id)) {
            if !running.group {
                return Some(Ok(running.config.clone()));
            }
        }
        let base = state
            .groups
            .get(&row.parent.clone().map(Slot::global))
            .or(state.groups.get(&None))
            .map(|g| match &row.scope {
                Ok(scope) => match scope.bind(&crate::resolver::Build::default()) {
                    Ok(scope) => scope.context(&g.ctx, None),
                    Err(_) => g.ctx.clone(),
                },
                Err(_) => g.ctx.clone(),
            });
        Some(self.inner.eval().value(&row.config, base.as_ref()))
    }

    /// Add a row to the editable layer. Waits until the tree settles; a
    /// row waiting for dependencies (`Pending`) counts as settled.
    pub async fn create(
        &self,
        entry: NewEntry,
        parent: Option<&str>,
        position: Option<usize>,
    ) -> Result<(String, Option<FiberView>), LoaderError> {
        let id = match entry.id {
            Some(id) => id,
            None => {
                let state = self.inner.state.lock().unwrap();
                generate_id(|id| state.desired.by_id.contains_key(id))
            }
        };
        let mut object = serde_json::Map::new();
        object.insert("id".into(), Value::String(id.clone()));
        object.insert("name".into(), Value::String(entry.name));
        if entry.group {
            object.insert("group".into(), Value::Bool(true));
        }
        if entry.instanced {
            object.insert("instanced".into(), Value::Bool(true));
        }
        if entry.disabled {
            object.insert("disabled".into(), Value::Bool(true));
        }
        if !entry.inject.is_empty() {
            object.insert(
                "inject".into(),
                Value::Array(entry.inject.into_iter().map(Value::String).collect()),
            );
        }
        if !entry.isolate.is_empty() {
            object.insert("isolate".into(), isolate_value(&entry.isolate));
        }
        if !entry.config.is_null() || entry.group {
            let config = if entry.group && entry.config.is_null() {
                Value::Array(Vec::new())
            } else {
                entry.config
            };
            object.insert("config".into(), config);
        }
        self.inner
            .edit(Edit::Create {
                entry: Value::Object(object),
                parent: parent.map(str::to_owned),
                position,
            })
            .await?;
        let view = self
            .inner
            .state
            .lock()
            .unwrap()
            .running
            .get(&Slot::global(&id))
            .map(|r| r.view.clone());
        Ok((id, view))
    }

    pub async fn update(&self, id: &str, config: Value) -> Result<(), LoaderError> {
        self.inner
            .edit(Edit::Update {
                id: id.to_owned(),
                config,
            })
            .await
    }

    pub async fn set_disabled(&self, id: &str, disabled: bool) -> Result<(), LoaderError> {
        self.inner
            .edit(Edit::SetDisabled {
                id: id.to_owned(),
                disabled,
            })
            .await
    }

    /// Replace the row's `inject`; an empty list removes it.
    pub async fn set_inject(&self, id: &str, inject: Vec<String>) -> Result<(), LoaderError> {
        self.inner
            .edit(Edit::SetInject {
                id: id.to_owned(),
                inject: (!inject.is_empty()).then_some(inject),
            })
            .await
    }

    /// Replace the row's `isolate`; an empty map removes it.
    pub async fn set_isolate(
        &self,
        id: &str,
        isolate: BTreeMap<String, Isolate>,
    ) -> Result<(), LoaderError> {
        let value = isolate_value(&isolate);
        self.inner
            .edit(Edit::SetIsolate {
                id: id.to_owned(),
                isolate: (!isolate.is_empty()).then(|| value.as_object().unwrap().clone()),
            })
            .await
    }

    pub async fn rename_module(&self, id: &str, name: &str) -> Result<(), LoaderError> {
        self.inner
            .edit(Edit::Rename {
                id: id.to_owned(),
                name: name.to_owned(),
            })
            .await
    }

    pub async fn move_to(
        &self,
        id: &str,
        parent: Option<&str>,
        position: Option<usize>,
    ) -> Result<(), LoaderError> {
        self.inner
            .edit(Edit::Move {
                id: id.to_owned(),
                parent: parent.map(str::to_owned),
                position,
            })
            .await
    }

    pub async fn remove(&self, id: &str) -> Result<(), LoaderError> {
        self.row_operation(id, Action::Remove, None)
            .await
            .map(|_| ())
    }

    /// Remove the row, bounding this caller's wait for remote unload replies
    /// and ordered events. The edit continues after a timeout.
    pub async fn remove_with_timeout(&self, id: &str, wait: Duration) -> Result<(), LoaderError> {
        self.row_operation(id, Action::Remove, Some(wait))
            .await
            .map(|_| ())
    }

    /// Resolve a row's module again (a dylib upgrade, say) and apply it.
    /// Changes no layer and persists nothing.
    ///
    /// If the new module does not resolve or its dry run fails (a syntax
    /// or import error), the previous module stays and keeps running, and
    /// the error is returned. If rows newly fail with it in `apply`, the
    /// previous resolution is put back and the rows reconciled again, and
    /// the error is returned: a module a runtime loads from its file when
    /// the row starts (Python, Node) is the new code then, so the row
    /// fails with it until the code is fixed and reloaded.
    pub async fn reload(&self, id: &str) -> Result<ReconcileReport, LoaderError> {
        self.row_operation(id, Action::Reload, None).await
    }

    /// Reload as usual, with one caller budget across both remote unload
    /// stages. A retry joins the same operation while it is in progress.
    pub async fn reload_with_timeout(
        &self,
        id: &str,
        wait: Duration,
    ) -> Result<ReconcileReport, LoaderError> {
        self.row_operation(id, Action::Reload, Some(wait)).await
    }

    /// Resolve a row whose resolution was provisional (made while what can
    /// describe it was unreachable) again: as [`Loader::reload`], except that
    /// a failure replaces the provisional resolution, so the row shows it
    /// (`Unresolved`) instead of starting on the placeholder.
    #[cfg(feature = "runtimes")]
    pub(crate) async fn refresh(&self, id: &str) -> Result<ReconcileReport, LoaderError> {
        self.resolve_again(id, true).await
    }

    /// What rebuilds, in the background, the copies whose keys are no
    /// longer the ones they were built with: a name a marked Rust service
    /// claims in an instance is that instance's own from when it is
    /// claimed, so the copies there that gate on it, built with the global
    /// key, are rebuilt with the instance's.
    /// A reconcile of the current layers, under the operation lock, which
    /// replaces only the copies whose keys changed; nothing once the loader
    /// is gone. One at a time is waiting: names announced before it reads
    /// the keys are rebuilt by it (many claims at once
    /// queue one reconcile, not one each).
    #[cfg(feature = "runtimes")]
    pub(crate) fn rekeying(&self) -> Arc<dyn Fn() + Send + Sync> {
        use std::sync::atomic::Ordering;
        let inner = Arc::downgrade(&self.inner);
        Arc::new(move || {
            let Some(inner) = inner.upgrade() else {
                return;
            };
            let Ok(tasks) = tokio::runtime::Handle::try_current() else {
                return;
            };
            if inner.rekey_pending.swap(true, Ordering::AcqRel) {
                return;
            }
            tasks.spawn(async move {
                let _op = inner.op.lock().await;
                // Before reading the keys: a name announced from now on
                // spawns another.
                inner.rekey_pending.swap(false, Ordering::AcqRel);
                if inner.check_open().is_ok() {
                    inner.reconcile_inner().await;
                }
            });
        })
    }

    pub(super) async fn resolve_again(
        &self,
        id: &str,
        provisional: bool,
    ) -> Result<ReconcileReport, LoaderError> {
        let inner = &self.inner;
        let _op = inner.op.lock().await;
        inner.check_open()?;
        let (name, previous, layers, before) = {
            let state = inner.state.lock().unwrap();
            let row = state
                .desired
                .row(id)
                .ok_or_else(|| LoaderError::UnknownEntry(id.to_owned()))?;
            let name = row.name.clone().unwrap_or_default();
            (
                name.clone(),
                state.resolved.get(&name).cloned(),
                state.layers.clone(),
                Inner::failures(&state),
            )
        };
        let fresh = inner.resolver.resolve(&name).await;
        let resolved = match fresh {
            Ok(resolved) => resolved,
            Err(error) => {
                // A row that never resolved shows the new reason; a running
                // module stays, unless it was only a placeholder.
                if provisional || !matches!(previous, Some(Ok(_))) {
                    inner
                        .state
                        .lock()
                        .unwrap()
                        .resolved
                        .insert(name, Err(error.clone()));
                    inner.reconcile_inner().await;
                }
                return Err(error);
            }
        };
        if let Some(Ok(previous)) = &previous {
            if Arc::ptr_eq(previous, &resolved) {
                return Ok(inner.reconcile_inner().await);
            }
        }
        if let Err(error) = inner.dry_run(&layers, id, Some(resolved.clone())).await {
            // A placeholder is replaced all the same, and the copies
            // waiting on it are dropped (an update would be refused and
            // leave them on it): the row then starts again and fails with
            // what its dry run found (a config its schema, known only now,
            // rejects) instead of starting on the placeholder.
            if provisional {
                let disposals: Vec<_> = {
                    let mut state = inner.state.lock().unwrap();
                    state.resolved.insert(name, Ok(resolved));
                    let copies: Vec<_> = state
                        .running
                        .iter()
                        .filter(|(slot, running)| slot.row == id && !running.group)
                        .map(|(slot, _)| slot.clone())
                        .collect();
                    copies
                        .into_iter()
                        .filter_map(|slot| state.remove_running(&slot))
                        .map(|running| running.view.dispose())
                        .collect()
                };
                for disposal in disposals {
                    let _ = disposal.await;
                }
                inner.reconcile_inner().await;
            }
            return Err(error);
        }
        inner
            .state
            .lock()
            .unwrap()
            .resolved
            .insert(name.clone(), Ok(resolved));
        let report = inner.reconcile_inner().await;
        if !report.new_failures.is_empty() {
            {
                let mut state = inner.state.lock().unwrap();
                match previous {
                    Some(previous) => state.resolved.insert(name, previous),
                    None => state.resolved.remove(&name),
                };
            }
            inner.reconcile_inner().await;
            let lingering: Vec<crate::error::Failure> = {
                let state = inner.state.lock().unwrap();
                Failing::public(
                    Inner::failures(&state)
                        .iter()
                        .filter(|f| !before.contains(f)),
                )
            };
            return Err(if lingering.is_empty() {
                LoaderError::ApplyFailed {
                    failures: report.new_failures,
                }
            } else {
                LoaderError::RollbackFailed {
                    apply: report.new_failures,
                    rollback: lingering,
                }
            });
        }
        inner.emit(LoaderChanged::Reloaded(id.to_owned()));
        Ok(report)
    }

    /// Restart a row's fiber, or every copy of a row inside instances.
    /// Changes no layer and persists nothing.
    pub async fn restart(&self, id: &str) -> Result<(), LoaderError> {
        let views: Vec<_> = {
            let state = self.inner.state.lock().unwrap();
            let mut views: Vec<_> = state
                .running
                .iter()
                .filter(|(slot, _)| slot.row == id)
                .map(|(slot, r)| (slot.clone(), r.view.clone()))
                .collect();
            views.sort_by(|a, b| a.0.cmp(&b.0));
            views.into_iter().map(|(_, view)| view).collect()
        };
        if views.is_empty() {
            return Err(LoaderError::UnknownEntry(id.to_owned()));
        }
        let mut first_error = None;
        for view in views {
            if let Err(error) = view.restart().await {
                first_error.get_or_insert(LoaderError::Rejected {
                    id: id.to_owned(),
                    error,
                });
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Wait until no row is in transition.
    pub async fn settled(&self) {
        self.inner.wait_settled(None, false).await
    }
}

fn isolate_value(isolate: &BTreeMap<String, Isolate>) -> Value {
    Value::Object(
        isolate
            .iter()
            .map(|(name, iso)| (name.clone(), iso.to_value()))
            .collect(),
    )
}

#[cfg(all(test, feature = "runtimes"))]
mod tests {
    use std::sync::atomic::Ordering;

    use crate::{Chain, LoaderOptions, LoaderPlugin};

    /// Names announced while a rekeying reconcile waits for the operation
    /// lock queue no other: it reads the keys once it runs. One announced
    /// after it started spawns the next.
    #[tokio::test(flavor = "current_thread")]
    async fn announcements_while_a_rekeying_waits_queue_no_other() {
        let loader = LoaderPlugin::new(Chain::new(), LoaderOptions::default()).handle();
        let rekey = loader.rekeying();
        let metrics = tokio::runtime::Handle::current().metrics();
        let before = metrics.num_alive_tasks();
        let op = loader.inner.op.lock().await;
        for _ in 0..100 {
            rekey();
        }
        assert_eq!(metrics.num_alive_tasks(), before + 1);
        drop(op);
        while metrics.num_alive_tasks() > before {
            tokio::task::yield_now().await;
        }
        assert!(!loader.inner.rekey_pending.load(Ordering::Acquire));
        rekey();
        assert_eq!(metrics.num_alive_tasks(), before + 1);
    }
}

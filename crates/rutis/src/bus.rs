//! The event bus: one listener table, five dispatch modes (protocol spec
//! §4–§7, §12.1).

use crate::host::CtxHost;
use crate::internal::CtxInternal;
pub(crate) mod run;
pub(crate) mod table;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use run::{
    filter_any, filter_each, filter_sync, first_poll, report_listener, run_bail, run_parallel,
    run_serial, AsyncNext, ErasedSyncTerminal, ErasedTerminal, FilterSpec, Inv, NoTerminal,
    OwnedInv, RawTerm, Started, SyncNext,
};
use table::{Body, DispatchFlight, Entry, Selected, Table};

use crate::ctx::Ctx;
use crate::error::{Error, ErrorKind};
use crate::events::catalog::{EventModeCatalog, EventModePolicy};
use crate::events::{
    Dispatch, EntryCall, Event, EventOptions, JsonTranscoder, ListenerInfo, ListenerKind, Mode,
    Payload, PayloadRef, RemoteEntry, RemoteListener, TableChange, TableEntry, Transcoder, Value,
    RESERVED_PREFIX,
};
use crate::fiber::PluginId;
use crate::key::EventKey;
#[cfg(feature = "observability")]
use crate::observability::{
    outcome_of, OperationId, Phase, SITE_EVENT_ADMISSION, SITE_EVENT_SELECTION,
};
use crate::{BoxFuture, Disposer, Effect};

type Watcher = Arc<dyn Fn(&TableChange) + Send + Sync>;

#[cfg(feature = "observability")]
fn remote_site() -> u32 {
    crate::observability::SITE_REMOTE_LISTENER
}

#[cfg(not(feature = "observability"))]
fn remote_site() -> u32 {
    0
}

/// A test hook called after a dispatch selected its listeners (feature
/// `testing`).
#[cfg(feature = "testing")]
type SelectedHook = Arc<dyn Fn(&str, &(dyn std::any::Any + Send + Sync)) + Send + Sync>;

/// A current registration, without its callback or fiber.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EventSubscription {
    pub id: u64,
    /// The name, or the prefix of a prefix entry.
    pub name: String,
    pub prefix: bool,
    /// The fiber that registered it; `None` once it is gone.
    pub owner: Option<PluginId>,
    pub kind: ListenerKind,
    pub remote: bool,
    pub once: bool,
    pub prepend: bool,
    pub global: bool,
    /// Calls started so far.
    pub calls: u64,
}

/// The `emit` chain of one name: each emit starts its calls after the one
/// before it did (§5.5).
struct Tail {
    generation: u64,
    task: crate::sync::Task<()>,
}

#[derive(Default)]
struct BusState {
    table: Table,
    #[cfg(feature = "testing")]
    selected: Vec<SelectedHook>,
    watchers: Vec<(u64, Watcher)>,
    next_watcher: u64,
    tails: HashMap<Arc<str>, Tail>,
    /// Accepted emits whose calls have not all finished, by name.
    backlog: HashMap<Arc<str>, BTreeMap<u64, Instant>>,
    next_emit: u64,
}

/// Maximum distinct `(emitter, event, actual, expected)` mismatch warnings
/// remembered while a catalog stays unchanged, preventing unbounded growth
/// under dynamically named plugins.
const MAX_WARNED_MISMATCHES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MismatchKey {
    emitter: String,
    name: String,
    actual: Mode,
    expected: Mode,
}

#[derive(Default)]
struct CatalogSlot {
    epoch: u64,
    catalog: EventModeCatalog,
}

#[derive(Default)]
struct WarnedMismatches {
    epoch: u64,
    seen: HashSet<MismatchKey>,
    order: VecDeque<MismatchKey>,
}

impl WarnedMismatches {
    fn record(&mut self, epoch: u64, key: MismatchKey) -> bool {
        if self.epoch != epoch {
            return false;
        }
        if !self.seen.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key);
        if self.order.len() > MAX_WARNED_MISMATCHES {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }

    fn reset(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.seen.clear();
        self.order.clear();
    }
}

struct BusCore {
    state: Mutex<BusState>,
    /// Taken while `state` is held, never the other way round.
    notices: Mutex<Notices>,
    delivered: std::sync::Condvar,
    /// `crate::sync`: a shuttle rwlock in the shuttle models (#622 item 1).
    transcoder: crate::sync::RwLock<Arc<dyn Transcoder>>,
    /// Fast path: false when the installed mode catalog is empty. Updated only
    /// while holding `catalog.write()`.
    has_catalog: AtomicBool,
    /// Lock order: `catalog` -> `warned`. Never acquire `catalog` while holding
    /// `warned`, and never hold either while calling `ctx.error_sink()`.
    catalog: RwLock<CatalogSlot>,
    warned: Mutex<WarnedMismatches>,
    next_dispatch: AtomicU64,
}

/// The event bus of one root: one listener table for every mode.
///
/// Listeners are found by name. A Rust listener is called with the context
/// that registered it, so `ctx.cancelled()` is its own unload signal.
#[derive(Clone)]
pub struct EventBus {
    core: Arc<BusCore>,
}

/// Holds an emit in its name's backlog until every call of it finished.
pub(crate) struct EmitTicket {
    bus: EventBus,
    name: Arc<str>,
    seq: u64,
}

std::thread_local! {
    /// This thread holds the bus state while it spawns an emit's task: a
    /// runtime shutting down drops the task's future inside `spawn`, and its
    /// guards must not take the state again (a deadlock). They say so in
    /// [`DROPPED_INLINE`]; the spawner, still holding the state, cleans up.
    static SPAWNING_EMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The emit task's future was dropped inside `spawn`.
    static DROPPED_INLINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Drop for EmitTicket {
    fn drop(&mut self) {
        if SPAWNING_EMIT.with(std::cell::Cell::get) {
            return;
        }
        let mut state = self.bus.core.state.lock().unwrap();
        if let Some(list) = state.backlog.get_mut(&self.name) {
            list.remove(&self.seq);
            if list.is_empty() {
                state.backlog.remove(&self.name);
            }
        }
    }
}

struct TailCleanup {
    bus: EventBus,
    name: Arc<str>,
    generation: u64,
}

impl Drop for TailCleanup {
    fn drop(&mut self) {
        if SPAWNING_EMIT.with(std::cell::Cell::get) {
            DROPPED_INLINE.with(|dropped| dropped.set(true));
            return;
        }
        let mut state = self.bus.core.state.lock().unwrap();
        if state
            .tails
            .get(&self.name)
            .is_some_and(|tail| tail.generation == self.generation)
        {
            state.tails.remove(&self.name);
            if state.tails.capacity() > 64 && state.tails.len() * 4 < state.tails.capacity() {
                state.tails.shrink_to_fit();
            }
        }
    }
}

/// Options of one dispatch, beyond its name, mode and event.
#[derive(Default)]
pub(crate) struct Opts {
    pub filter: Option<FilterSpec>,
    pub origin: Option<u64>,
    pub emitter: Option<String>,
    pub framework: bool,
}

thread_local! {
    /// The buses whose table changes this thread is delivering: a change a
    /// watcher makes is delivered after the one it is hearing, by the same
    /// delivery, so it does not wait for itself.
    static DELIVERING: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Table changes not yet heard by their watchers, in the order they were
/// made (protocol spec §4.4): one delivery at a time, so a watcher never
/// hears a removal before the addition it follows.
#[derive(Default)]
struct Notices {
    queue: std::collections::VecDeque<(u64, Vec<Watcher>, Vec<TableChange>)>,
    /// The sequence number of the last change queued.
    queued: u64,
    /// The sequence number of the last change delivered.
    delivered: u64,
    delivering: bool,
}

impl EventBus {
    pub(crate) fn new() -> Self {
        Self {
            core: Arc::new(BusCore {
                state: Mutex::new(BusState::default()),
                notices: Mutex::default(),
                delivered: std::sync::Condvar::new(),
                transcoder: crate::sync::RwLock::new(Arc::new(JsonTranscoder)),
                has_catalog: AtomicBool::new(false),
                catalog: RwLock::new(CatalogSlot::default()),
                warned: Mutex::default(),
                next_dispatch: AtomicU64::new(1),
            }),
        }
    }

    fn ensure_bus(&self, ctx: &Ctx) -> Result<(), Error> {
        if Arc::ptr_eq(&self.core, &ctx.events().core) {
            Ok(())
        } else {
            Err(ErrorKind::Validation {
                issues: vec!["the context belongs to another event bus".into()],
            }
            .into())
        }
    }

    /// The transcoder that converts between event and value types.
    pub fn transcoder(&self) -> Arc<dyn Transcoder> {
        self.core.transcoder.read().unwrap().clone()
    }

    /// Replace the transcoder (the default is [`JsonTranscoder`]).
    pub fn set_transcoder(&self, transcoder: Arc<dyn Transcoder>) {
        *self.core.transcoder.write().unwrap() = transcoder;
    }

    /// Install an optional [`EventModeCatalog`], replacing any previous
    /// catalog and clearing remembered `Warn` deduplication keys.
    pub fn set_event_mode_catalog(&self, catalog: EventModeCatalog) -> Result<(), Error> {
        catalog.validate()?;
        let non_empty = !catalog.is_empty();
        let mut slot = self.core.catalog.write().unwrap();
        slot.epoch += 1;
        let epoch = slot.epoch;
        slot.catalog = catalog;
        // Reset warned and update `has_catalog` while holding `catalog.write()`
        // (fixed lock order: `catalog` -> `warned`) so concurrent swaps stay
        // consistent and readers never see a new epoch before `warned` resets.
        self.core.warned.lock().unwrap().reset(epoch);
        self.core.has_catalog.store(non_empty, Ordering::Release);
        drop(slot);
        Ok(())
    }

    /// A clone of the currently installed [`EventModeCatalog`].
    pub fn event_mode_catalog(&self) -> EventModeCatalog {
        self.core.catalog.read().unwrap().catalog.clone()
    }

    /// Check `name` against the installed [`EventModeCatalog`] for a dispatch
    /// using `actual`. Under [`EventModePolicy::Warn`], reports once per
    /// `(emitter, name, actual, expected)` through `ctx.error_sink()` and
    /// returns `Ok(())`; under [`EventModePolicy::Error`], returns
    /// `Err(ErrorKind::EventModeMismatch)`.
    /// Checked by the session bridge before an `emit` reaches its queue, so
    /// an `error` policy rejects it before any listener runs
    /// (`docs/design-event-mode-catalog-2026-11-20.md` §3.3).
    pub fn check_mode(
        &self,
        ctx: &Ctx,
        name: &str,
        actual: Mode,
        emitter: Option<&str>,
    ) -> Result<(), Error> {
        if !self.core.has_catalog.load(Ordering::Acquire) {
            return Ok(());
        }
        let (epoch, expected, policy) = {
            let slot = self.core.catalog.read().unwrap();
            let Some((expected, policy)) = slot.catalog.get(name) else {
                return Ok(());
            };
            (slot.epoch, expected, policy)
        };
        if expected == actual {
            return Ok(());
        }
        let emitter = match emitter {
            Some(label) => label.to_owned(),
            None => ctx.emitter_label(),
        };
        let report = ErrorKind::EventModeMismatch {
            name: name.to_owned(),
            actual,
            expected,
            emitter: emitter.clone(),
        };
        match policy {
            EventModePolicy::Error => Err(report.into()),
            EventModePolicy::Warn => {
                let fresh = self.core.warned.lock().unwrap().record(
                    epoch,
                    MismatchKey {
                        emitter,
                        name: name.to_owned(),
                        actual,
                        expected,
                    },
                );
                if fresh {
                    let sink = ctx.error_sink();
                    let _ = catch_unwind(AssertUnwindSafe(|| sink(Arc::new(report))));
                }
                Ok(())
            }
        }
    }

    // ── registration ─────────────────────────────────────────────

    /// Change the table under its lock; the watchers hear the changes after,
    /// in the order the changes were made, before this returns.
    fn change<R>(&self, f: impl FnOnce(&mut Table) -> (R, Vec<TableChange>)) -> R {
        let (out, seq) = {
            let mut state = self.core.state.lock().unwrap();
            let (out, changes) = f(&mut state.table);
            let seq = self.enqueue(&state, changes);
            (out, seq)
        };
        if let Some(seq) = seq {
            self.deliver(seq);
        }
        out
    }

    /// Queue `changes` for the current watchers, under the state's lock
    /// (`state`), so their order is the table's. `None` for no changes.
    fn enqueue(&self, state: &BusState, changes: Vec<TableChange>) -> Option<u64> {
        if changes.is_empty() {
            return None;
        }
        let watchers: Vec<Watcher> = state.watchers.iter().map(|(_, w)| w.clone()).collect();
        let mut notices = self.core.notices.lock().unwrap();
        notices.queued += 1;
        let seq = notices.queued;
        notices.queue.push_back((seq, watchers, changes));
        Some(seq)
    }

    /// Return once change `seq` and those before it were heard: delivered
    /// here, one at a time and in order, or by the thread delivering now. A
    /// change made by a watcher while it hears one is delivered right after
    /// by the same delivery.
    fn deliver(&self, seq: u64) {
        let identity = Arc::as_ptr(&self.core) as usize;
        if DELIVERING.with(|buses| buses.borrow().contains(&identity)) {
            return;
        }
        let mut notices = self.core.notices.lock().unwrap();
        loop {
            if !notices.delivering {
                let Some((at, watchers, changes)) = notices.queue.pop_front() else {
                    return;
                };
                notices.delivering = true;
                drop(notices);
                DELIVERING.with(|buses| buses.borrow_mut().push(identity));
                notify(&watchers, &changes);
                DELIVERING.with(|buses| {
                    buses.borrow_mut().retain(|bus| *bus != identity);
                });
                notices = self.core.notices.lock().unwrap();
                notices.delivered = at;
                notices.delivering = false;
                self.core.delivered.notify_all();
                continue;
            }
            if notices.delivered >= seq {
                return;
            }
            notices = self.core.delivered.wait(notices).unwrap();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        ctx: &Ctx,
        name: Arc<str>,
        prefix: bool,
        body: Body,
        opts: EventOptions,
        remote: Option<(ListenerInfo, u64)>,
        label: &str,
        code_site: u32,
    ) -> Result<Disposer, Error> {
        #[cfg(not(feature = "observability"))]
        let _ = code_site;
        ctx.registration_preflight()?;
        if !Arc::ptr_eq(&self.core, &ctx.events().core) {
            return Err(ErrorKind::Validation {
                issues: vec!["listener belongs to another event bus".into()],
            }
            .into());
        }
        let (info, origin) = match remote {
            Some((mut info, origin)) => {
                info.name = name.to_string();
                info.prefix = prefix;
                info.global = opts.global;
                (info, Some(origin))
            }
            None => (
                ListenerInfo {
                    name: name.to_string(),
                    prefix,
                    plugin: ctx.plugin_name(),
                    row: ctx.row(),
                    runtime: None,
                    node: None,
                    scope: ctx.scope(),
                    global: opts.global,
                },
                None,
            ),
        };
        let info = Arc::new(info);
        let label = format!("{label}: {}{name}", if prefix { "prefix " } else { "" });
        let bus = self.clone();
        let owner_ctx = ctx.clone();
        let mut added: Option<u64> = None;
        let pending = &mut added;
        let mut placed: Option<Arc<Entry>> = None;
        let entry_out = &mut placed;
        let registered =
            ctx.register_internal_effect_named(label, move |fiber, generation, _| {
                let mut state = bus.core.state.lock().unwrap();
                let id = state.table.next_id();
                let position = state.table.position(opts.prepend);
                let entry = Arc::new(Entry {
                    id,
                    position,
                    name,
                    prefix,
                    once: opts.once,
                    prepend: opts.prepend,
                    info,
                    origin,
                    body,
                    ctx: owner_ctx,
                    owner: fiber.owner.clone(),
                    generation,
                    withdrawn: Default::default(),
                    claimed: Default::default(),
                    calls: AtomicU64::new(0),
                    #[cfg(feature = "observability")]
                    code_site,
                });
                state.table.insert(entry.clone());
                *pending = bus.enqueue(&state, vec![TableChange::Added(entry.table_entry())]);
                drop(state);
                let bus = bus.clone();
                *entry_out = Some(entry.clone());
                Ok(Effect::Disposer(Box::new(move || {
                    withdraw(&bus, &entry);
                    Ok(())
                })))
            })?;
        // The entry is in the table; its watchers hear it before `on` returns.
        if let Some(seq) = added {
            self.deliver(seq);
        }
        // A committed registration inserted its entry; its disposer takes it
        // out on the disposing thread, before the cleanup it starts (#1318),
        // so a dispatch after the disposal selects nothing of it.
        let entry = placed.expect("a committed registration inserted its entry");
        let bus = self.clone();
        Ok(registered.withdrawing(move || withdraw(&bus, &entry)))
    }

    /// Register a remote entry: its calls go to `listener` (protocol spec
    /// §4). Owned by `ctx`'s fiber like any listener; its disposer
    /// withdraws it.
    pub fn on_remote(
        &self,
        ctx: &Ctx,
        entry: RemoteEntry,
        listener: Arc<dyn RemoteListener>,
    ) -> Result<Disposer, Error> {
        let RemoteEntry {
            name,
            prefix,
            info,
            options,
            origin,
        } = entry;
        self.register(
            ctx,
            Arc::from(name),
            prefix,
            Body::Remote(listener),
            options,
            Some((info, origin)),
            "remote event listener",
            remote_site(),
        )
    }

    /// The current table, and every later change, to `watcher`. Changes
    /// made before this returns are in the snapshot; later ones reach the
    /// watcher (a Rust registration before its `on` returns).
    pub fn watch_table(
        &self,
        owner: &Ctx,
        watcher: impl Fn(&TableChange) + Send + Sync + 'static,
    ) -> Result<(Vec<TableEntry>, Disposer), Error> {
        let bus = self.clone();
        let watcher: Watcher = Arc::new(watcher);
        let mut snapshot = Vec::new();
        let out = &mut snapshot;
        let disposer = owner.register_internal_effect_named(
            "event table watcher".into(),
            move |_, _, _| {
                let mut state = bus.core.state.lock().unwrap();
                *out = state
                    .table
                    .entries()
                    .iter()
                    .map(|e| e.table_entry())
                    .collect();
                state.next_watcher += 1;
                let id = state.next_watcher;
                state.watchers.push((id, watcher));
                drop(state);
                Ok(Effect::Disposer(Box::new(move || {
                    bus.core
                        .state
                        .lock()
                        .unwrap()
                        .watchers
                        .retain(|(watcher, _)| *watcher != id);
                    Ok(())
                })))
            },
        )?;
        Ok((snapshot, disposer))
    }

    /// Current registrations, in registration order.
    pub fn subscriptions(&self) -> Vec<EventSubscription> {
        let state = self.core.state.lock().unwrap();
        state
            .table
            .entries()
            .iter()
            .map(|entry| EventSubscription {
                id: entry.id,
                name: entry.name.to_string(),
                prefix: entry.prefix,
                owner: entry.ctx.weak_fiber().upgrade().map(|fiber| fiber.id),
                kind: entry.kind(),
                remote: matches!(entry.body, Body::Remote(_)),
                once: entry.once,
                prepend: entry.prepend,
                global: entry.info.global,
                calls: entry.calls.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// (entries, exact names, emit chains).
    #[cfg(test)]
    pub(crate) fn table_counts(&self) -> (usize, usize, usize) {
        let state = self.core.state.lock().unwrap();
        (state.table.len(), state.table.names(), state.tails.len())
    }

    /// Allocated slots: (exact names, entries by id, emit chains).
    #[cfg(test)]
    pub(crate) fn table_capacities(&self) -> (usize, usize, usize) {
        let state = self.core.state.lock().unwrap();
        let (names, ids) = state.table.capacities();
        (names, ids, state.tails.capacity())
    }

    #[cfg(test)]
    pub(crate) fn max_list_capacity(&self) -> usize {
        self.core.state.lock().unwrap().table.max_list_capacity()
    }

    /// Accepted `emit`s whose calls have not all finished, per name.
    pub(crate) fn backlogs(&self) -> Vec<crate::EventBacklog> {
        let now = Instant::now();
        let state = self.core.state.lock().unwrap();
        let mut backlogs: Vec<_> = state
            .backlog
            .iter()
            .filter_map(|(name, list)| {
                let oldest = list.values().min()?;
                Some(crate::EventBacklog {
                    name: name.to_string(),
                    pending: list.len(),
                    oldest: now.saturating_duration_since(*oldest),
                })
            })
            .collect();
        backlogs.sort_by_key(|backlog| std::cmp::Reverse(backlog.oldest));
        backlogs
    }

    // ── dispatch ─────────────────────────────────────────────────

    /// §5.1 step 1, after the reserved-name and mode-catalog checks.
    fn snapshot(
        &self,
        ctx: &Ctx,
        name: &str,
        mode: Mode,
        event: &(dyn std::any::Any + Send + Sync),
        opts: &mut Opts,
    ) -> Result<Vec<Arc<Entry>>, Error> {
        self.snapshot_with(ctx, name, mode, event, opts, |table| table.select(name))
    }

    /// [`snapshot`](Self::snapshot), selecting with `select`.
    fn snapshot_with<T>(
        &self,
        ctx: &Ctx,
        name: &str,
        mode: Mode,
        event: &(dyn std::any::Any + Send + Sync),
        opts: &mut Opts,
        select: impl FnOnce(&mut Table) -> T,
    ) -> Result<T, Error> {
        #[cfg(feature = "observability")]
        let sample = ctx.shared().metrics().map(|metrics| {
            metrics.start(
                OperationId::EventDispatch,
                Phase::Selection,
                SITE_EVENT_SELECTION,
            )
        });
        let result = self.snapshot_with_inner(ctx, name, mode, event, opts, select);
        #[cfg(feature = "observability")]
        if let Some(sample) = sample {
            sample.finish(outcome_of(result.is_ok()));
        }
        result
    }

    #[cfg_attr(not(feature = "testing"), allow(unused_variables))]
    fn snapshot_with_inner<T>(
        &self,
        ctx: &Ctx,
        name: &str,
        mode: Mode,
        event: &(dyn std::any::Any + Send + Sync),
        opts: &mut Opts,
        select: impl FnOnce(&mut Table) -> T,
    ) -> Result<T, Error> {
        self.ensure_bus(ctx)?;
        if !opts.framework && name.starts_with(RESERVED_PREFIX) {
            return Err(ErrorKind::ReservedEvent {
                name: name.to_owned(),
            }
            .into());
        }
        if !opts.framework {
            self.check_mode(ctx, name, mode, opts.emitter.as_deref())?;
        }
        let mut state = self.core.state.lock().unwrap();
        let entries = select(&mut state.table);
        #[cfg(feature = "testing")]
        let hooks = state.selected.clone();
        drop(state);
        #[cfg(feature = "testing")]
        for hook in hooks {
            hook(name, event);
        }
        Ok(entries)
    }

    /// Test hook (feature `testing`): call `hook` with the name and event
    /// of every dispatch on this bus, right after it selected its
    /// listeners. A listener registered after the hook ran for a dispatch
    /// is not in that dispatch. The hook stays as long as the bus.
    /// Test hook (feature `testing`): how many listeners the selection paths
    /// have asked whether they are live so far. Registering a listener
    /// appends it to the list the emits of its name share, which asks nobody
    /// (#980).
    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn selection_checks_for_testing(&self) -> u64 {
        table::SELECTION_CHECKS.load(Ordering::Relaxed)
    }

    #[cfg(feature = "testing")]
    #[doc(hidden)]
    pub fn on_selected_for_testing(
        &self,
        hook: impl Fn(&str, &(dyn std::any::Any + Send + Sync)) + Send + Sync + 'static,
    ) {
        self.core
            .state
            .lock()
            .unwrap()
            .selected
            .push(Arc::new(hook));
    }

    /// Begin a call of `entry` in a dispatch (§5.1 step 3): `false` skips it,
    /// and nothing is counted for it. The dispatch counts its owners once
    /// ([`DispatchFlight`], #1125). A `once` entry is claimed here, by the
    /// first call that starts, not when a dispatch selects it: one a filter
    /// dropped, or a `serial` / `bail` ended before, stays for the next
    /// dispatch.
    pub(crate) fn start<'a>(&self, entry: &'a Arc<Entry>, flight: &mut DispatchFlight<'a>) -> bool {
        flight.admit(entry) && self.claimed(entry)
    }

    /// Begin a call of `entry` that runs on its own, counted on its own (an
    /// `emit` listener's task, `parallel`, a remote entry's invocation).
    pub(crate) fn start_alone(&self, entry: &Arc<Entry>) -> Option<table::CallFlight> {
        let flight = entry.start()?;
        self.claimed(entry).then_some(flight)
    }

    /// The rest of [`start`](Self::start): a `once` entry leaves the table
    /// with its first call, and the count a subscription reports moves on.
    /// `false` when another call claimed the `once` entry first: it is
    /// skipped, as a withdrawn entry is.
    fn claimed(&self, entry: &Arc<Entry>) -> bool {
        if entry.once {
            if entry.claimed.swap(true, Ordering::SeqCst) {
                return false;
            }
            entry.withdrawn.store(true, Ordering::SeqCst);
            self.change(|table| {
                let changes = match table.remove(entry) {
                    true => vec![TableChange::Removed(entry.table_entry())],
                    false => Vec::new(),
                };
                ((), changes)
            });
        }
        entry.calls.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn dispatch_id(&self) -> u64 {
        self.core.next_dispatch.fetch_add(1, Ordering::Relaxed)
    }

    /// `emit`: every call starts in registration order, after the calls of
    /// the name's previous emit started; nothing waits for them. The
    /// receiver fires once every call started.
    pub(crate) fn emit_erased(
        &self,
        ctx: &Ctx,
        name: Arc<str>,
        payload: Payload,
        opts: Opts,
    ) -> Result<tokio::sync::oneshot::Receiver<()>, Error> {
        #[cfg(feature = "observability")]
        let sample = ctx.shared().metrics().map(|metrics| {
            metrics.start(
                OperationId::EventDispatch,
                Phase::Admission,
                SITE_EVENT_ADMISSION,
            )
        });
        let result = self.emit_erased_inner(ctx, name, payload, opts);
        #[cfg(feature = "observability")]
        if let Some(sample) = sample {
            sample.finish(outcome_of(result.is_ok()));
        }
        result
    }

    fn emit_erased_inner(
        &self,
        ctx: &Ctx,
        name: Arc<str>,
        payload: Payload,
        mut opts: Opts,
    ) -> Result<tokio::sync::oneshot::Receiver<()>, Error> {
        let (started, receiver) = tokio::sync::oneshot::channel();
        let mut batch = None;
        let entries: Selected = if opts.filter.is_none() {
            // The emits of a name share one list (#977), and the listeners
            // registered since it was built are added to it (#980). A copy
            // per emit made a mass shutdown hold one copy per queued status
            // change, each as long as the listeners.
            let shared = self.snapshot_with(
                ctx,
                &name,
                Mode::Emit,
                &**payload.arc(),
                &mut opts,
                |table| table.shared(&name),
            )?;
            match shared {
                Some(entries) => entries,
                None => {
                    let _ = started.send(());
                    return Ok(receiver);
                }
            }
        } else {
            let mut entries = self.snapshot(ctx, &name, Mode::Emit, &**payload.arc(), &mut opts)?;
            match opts.filter.take() {
                Some(FilterSpec::Each(keep)) => match filter_each(entries, &*keep) {
                    Ok(kept) => entries = kept,
                    Err(error) => {
                        report_filter(ctx, &name, error);
                        let _ = started.send(());
                        return Ok(receiver);
                    }
                },
                Some(batch_filter) => batch = Some(batch_filter),
                None => {}
            }
            if entries.is_empty() {
                let _ = started.send(());
                return Ok(receiver);
            }
            Selected::from_vec(entries)
        };
        let owned = Arc::new(OwnedInv {
            bus: self.clone(),
            emitter: ctx.clone(),
            name: name.clone(),
            mode: Mode::Emit,
            payload,
            dispatch: self.dispatch_id(),
            origin: opts.origin,
            #[cfg(feature = "observability")]
            metrics: ctx.shared().metrics_arc(),
        });
        let handle = ctx.handle().clone();
        let mut state = self.core.state.lock().unwrap();
        state.next_emit += 1;
        let seq = state.next_emit;
        state
            .backlog
            .entry(name.clone())
            .or_default()
            .insert(seq, Instant::now());
        let ticket = Arc::new(EmitTicket {
            bus: self.clone(),
            name: name.clone(),
            seq,
        });
        let (generation, prev) = match state.tails.remove(&name) {
            Some(tail) => (tail.generation + 1, Some(tail.task)),
            None => (0, None),
        };
        let cleanup = TailCleanup {
            bus: self.clone(),
            name: name.clone(),
            generation,
        };
        let spawn_handle = handle.clone();
        SPAWNING_EMIT.with(|spawning| spawning.set(true));
        let task = crate::sync::spawn(&handle, async move {
            let _cleanup = cleanup;
            if let Some(prev) = prev {
                let _ = prev.join().await;
            }
            let entries = if batch.is_some() {
                match filter_any(&owned.name, entries.to_vec(), batch).await {
                    Ok(entries) => Selected::from_vec(entries),
                    Err(error) => {
                        report_filter(&owned.emitter, &owned.name, error);
                        let _ = started.send(());
                        return;
                    }
                }
            } else {
                entries
            };
            // The chains are turned into lists here, when the dispatch starts:
            // a copy made when the emit was queued would hold the listeners of
            // that moment, and N queued emits would hold them N times over.
            let (before, after) = entries.chains();
            // One count per owner for the synchronous calls here (#1125): it
            // ends with the dispatch, no earlier than the calls it covers.
            let listeners = before.len() + entries.base().len() + after.len();
            let mut flight = DispatchFlight::new(owned.dispatch, listeners);
            for entry in before.iter().chain(entries.base()).chain(after.iter()) {
                // A synchronous listener runs here instead of through a future
                // the emit polls to completion at once: building and polling
                // that future was a fifth of what one call cost (#980).
                if let Body::Sync(listener) = &entry.body {
                    if !owned.bus.start(entry, &mut flight) {
                        continue;
                    }
                    let inv = owned.inv();
                    if let Err(error) = run::call_sync_listener(entry, &**listener, &inv) {
                        run::report_listener(&owned.emitter, &owned.name, entry, error);
                    }
                    continue;
                }
                // A listener whose call may outlive this dispatch counts its
                // own call, in the task it runs in.
                let Some(call_flight) = owned.bus.start_alone(entry) else {
                    continue;
                };
                let call = run::emit_call(
                    owned.clone(),
                    entry.clone(),
                    call_flight,
                    Some(ticket.clone()),
                );
                if let Started::Pending(rest) = first_poll(call).await {
                    crate::sync::spawn(&spawn_handle, rest);
                }
            }
            drop(flight);
            drop(ticket);
            let _ = started.send(());
        });
        SPAWNING_EMIT.with(|spawning| spawning.set(false));
        if DROPPED_INLINE.with(|dropped| dropped.replace(false)) {
            // The runtime is shutting down: the task never runs. Its
            // guards left the backlog record and the chain to this frame.
            if let Some(list) = state.backlog.get_mut(&name) {
                list.remove(&seq);
                if list.is_empty() {
                    state.backlog.remove(&name);
                }
            }
            return Ok(receiver);
        }
        state.tails.insert(name, Tail { generation, task });
        Ok(receiver)
    }

    pub(crate) fn parallel_erased<'a>(
        &self,
        ctx: &'a Ctx,
        name: Arc<str>,
        payload: Payload,
        mut opts: Opts,
    ) -> BoxFuture<'a, Result<(), Error>> {
        let bus = self.clone();
        Box::pin(async move {
            let entries = bus.snapshot(ctx, &name, Mode::Parallel, &**payload.arc(), &mut opts)?;
            let entries = filter_any(&name, entries, opts.filter.take()).await?;
            if entries.is_empty() {
                return Ok(());
            }
            let owned = Arc::new(OwnedInv {
                bus: bus.clone(),
                emitter: ctx.clone(),
                name,
                mode: Mode::Parallel,
                payload,
                dispatch: bus.dispatch_id(),
                origin: opts.origin,
                #[cfg(feature = "observability")]
                metrics: ctx.shared().metrics_arc(),
            });
            run_parallel(owned, entries, ctx.handle()).await
        })
    }

    pub(crate) fn serial_erased<'a>(
        &self,
        ctx: &'a Ctx,
        name: Arc<str>,
        payload: Payload,
        mut opts: Opts,
    ) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        let bus = self.clone();
        Box::pin(async move {
            let entries = bus.snapshot(ctx, &name, Mode::Serial, &**payload.arc(), &mut opts)?;
            let entries = filter_any(&name, entries, opts.filter.take()).await?;
            let inv = Inv {
                bus: &bus,
                emitter: ctx,
                name: &name,
                mode: Mode::Serial,
                event: payload.as_ref(),
                dispatch: bus.dispatch_id(),
                origin: opts.origin,
                #[cfg(feature = "observability")]
                metrics: ctx.shared().metrics(),
            };
            run_serial(&inv, &entries).await
        })
    }

    pub(crate) fn waterfall_erased<'a>(
        &self,
        ctx: &'a Ctx,
        name: Arc<str>,
        payload: Payload,
        terminal: Box<dyn ErasedTerminal + Send>,
        mut opts: Opts,
    ) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        let bus = self.clone();
        Box::pin(async move {
            let entries = bus.snapshot(
                ctx,
                &name,
                Mode::Waterfall,
                payload.as_ref().as_any(),
                &mut opts,
            )?;
            let entries = filter_any(&name, entries, opts.filter.take()).await?;
            let dispatch = bus.dispatch_id();
            if entries.is_empty() {
                // No listener: the terminal alone, with no chain to share.
                let inv = Inv {
                    bus: &bus,
                    emitter: ctx,
                    name: &name,
                    mode: Mode::Waterfall,
                    event: payload.as_ref(),
                    dispatch,
                    origin: opts.origin,
                    #[cfg(feature = "observability")]
                    metrics: ctx.shared().metrics(),
                };
                return terminal.call(&inv).await;
            }
            let inv = OwnedInv {
                bus,
                emitter: ctx.clone(),
                name,
                mode: Mode::Waterfall,
                payload,
                dispatch,
                origin: opts.origin,
                #[cfg(feature = "observability")]
                metrics: ctx.shared().metrics_arc(),
            };
            AsyncNext::start(inv, entries, terminal).invoke().await
        })
    }

    pub(crate) fn bail_erased(
        &self,
        ctx: &Ctx,
        name: Arc<str>,
        event: PayloadRef<'_>,
        mut opts: Opts,
    ) -> Result<Option<Value>, Error> {
        ctx.registration_preflight()?;
        let entries = self.snapshot(ctx, &name, Mode::Bail, event.as_any(), &mut opts)?;
        let entries = filter_sync(&name, entries, opts.filter.take())?;
        let inv = Inv {
            bus: self,
            emitter: ctx,
            name: &name,
            mode: Mode::Bail,
            event,
            dispatch: self.dispatch_id(),
            origin: opts.origin,
            #[cfg(feature = "observability")]
            metrics: ctx.shared().metrics(),
        };
        run_bail(&inv, &entries)
    }

    /// `waterfall`, synchronously (`waterfall(event).sync(terminal)`): the
    /// whole chain inline, each listener's `next` synchronous.
    pub(crate) fn waterfall_sync_erased(
        &self,
        ctx: &Ctx,
        name: Arc<str>,
        event: PayloadRef<'_>,
        terminal: &dyn ErasedSyncTerminal,
        mut opts: Opts,
    ) -> Result<Option<Value>, Error> {
        ctx.registration_preflight()?;
        let entries = self.snapshot(ctx, &name, Mode::Waterfall, event.as_any(), &mut opts)?;
        let entries = filter_sync(&name, entries, opts.filter.take())?;
        let inv = Inv {
            bus: self,
            emitter: ctx,
            name: &name,
            mode: Mode::Waterfall,
            event,
            dispatch: self.dispatch_id(),
            origin: opts.origin,
            #[cfg(feature = "observability")]
            metrics: ctx.shared().metrics(),
        };
        SyncNext {
            inv: &inv,
            chain: &entries,
            terminal,
        }
        .invoke()
    }

    // ── typed dispatch ───────────────────────────────────────────

    /// `emit` of a framework event: only rutis emits `rutis/*`.
    pub fn emit_framework<E: Event>(
        &self,
        ctx: &Ctx,
        key: &EventKey<E>,
        event: Arc<E>,
    ) -> Result<(), Error> {
        let opts = Opts {
            framework: true,
            ..Opts::default()
        };
        self.emit_erased(ctx, key.checked_name()?, Payload::new(event), opts)
            .map(drop)
    }

    // ── raw dispatch ─────────────────────────────────────────────

    fn raw_opts(d: &mut Dispatch) -> Opts {
        Opts {
            filter: d.filter.take().map(FilterSpec::Batch),
            origin: d.origin,
            emitter: d.emitter.take(),
            framework: d.framework,
        }
    }

    /// Dispatch an erased event (`emit`, `parallel`, `serial`,
    /// `waterfall`). For `emit` it resolves once every call started; its
    /// failures are reported, the result is `Ok(None)`.
    pub fn dispatch<'a>(
        &self,
        ctx: &'a Ctx,
        mut d: Dispatch,
    ) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        let opts = Self::raw_opts(&mut d);
        let name: Arc<str> = Arc::from(d.name.as_str());
        match d.mode {
            Mode::Emit => match self.emit_erased(ctx, name, d.payload, opts) {
                Ok(started) => Box::pin(async move {
                    let _ = started.await;
                    Ok(None)
                }),
                Err(error) => Box::pin(std::future::ready(Err(error))),
            },
            Mode::Parallel => {
                let run = self.parallel_erased(ctx, name, d.payload, opts);
                Box::pin(async move { run.await.map(|()| None) })
            }
            Mode::Serial => self.serial_erased(ctx, name, d.payload, opts),
            Mode::Waterfall => {
                let bus = self.clone();
                let terminal = d.terminal.take();
                let payload = d.payload;
                Box::pin(async move {
                    let terminal: Box<dyn ErasedTerminal + Send> = match terminal {
                        Some(terminal) => Box::new(RawTerm(Mutex::new(Some(terminal)))),
                        None => Box::new(NoTerminal),
                    };
                    bus.waterfall_erased(ctx, name, payload, terminal, opts)
                        .await
                })
            }
            Mode::Bail => Box::pin(std::future::ready(Err(Error::from(
                ErrorKind::Validation {
                    issues: vec!["bail is synchronous: use dispatch_sync".to_owned()],
                },
            )))),
        }
    }

    /// Dispatch an erased event synchronously (`bail`).
    pub fn dispatch_sync(&self, ctx: &Ctx, mut d: Dispatch) -> Result<Option<Value>, Error> {
        let opts = Self::raw_opts(&mut d);
        let name: Arc<str> = Arc::from(d.name.as_str());
        match d.mode {
            Mode::Bail => self.bail_erased(ctx, name, d.payload.as_ref(), opts),
            mode => Err(ErrorKind::Validation {
                issues: vec![format!("{mode} is asynchronous: use dispatch")],
            }
            .into()),
        }
    }

    fn live_entry(&self, id: u64, name: &str) -> Result<Arc<Entry>, Error> {
        let entry = self.core.state.lock().unwrap().table.get(id);
        // An id the far end kept from before (its link restarted, this
        // entry's id reused) must not reach an entry of another name.
        let named = |e: &Arc<Entry>| match e.prefix {
            true => name.starts_with(&*e.name),
            false => *e.name == *name,
        };
        entry.filter(|e| named(e) && e.live()).ok_or_else(|| {
            Error::from(ErrorKind::ListenerWithdrawn {
                id,
                name: name.to_owned(),
            })
        })
    }

    /// Call one entry, outside a dispatch, as `call.mode` would (a node
    /// running a call the other node sent, protocol spec §9). Returns its
    /// result as it is; in `emit` a failure is reported and the result is
    /// `Ok(None)`. A withdrawn or unknown id: `ListenerWithdrawn`.
    pub fn invoke_entry<'a>(
        &self,
        ctx: &'a Ctx,
        id: u64,
        call: EntryCall,
    ) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        let bus = self.clone();
        Box::pin(async move {
            let entry = bus.live_entry(id, &call.name)?;
            let Some(flight) = bus.start_alone(&entry) else {
                return Err(Error::from(ErrorKind::ListenerWithdrawn {
                    id,
                    name: call.name,
                }));
            };
            let name: Arc<str> = Arc::from(call.name.as_str());
            let inv = Inv {
                bus: &bus,
                emitter: ctx,
                name: &name,
                mode: call.mode,
                event: call.payload.as_ref(),
                dispatch: call.dispatch,
                origin: call.origin,
                #[cfg(feature = "observability")]
                metrics: ctx.shared().metrics(),
            };
            let out = match call.mode {
                Mode::Waterfall => {
                    let terminal: Box<dyn ErasedTerminal + Send> = match call.next {
                        Some(next) => Box::new(RawTerm(Mutex::new(Some(next)))),
                        None => Box::new(NoTerminal),
                    };
                    // The rest of the far end's chain is its `next`: the
                    // terminal of a chain of no entries here.
                    let rest = OwnedInv {
                        bus: bus.clone(),
                        emitter: ctx.clone(),
                        name: name.clone(),
                        mode: call.mode,
                        payload: call.payload.clone(),
                        dispatch: call.dispatch,
                        origin: call.origin,
                        #[cfg(feature = "observability")]
                        metrics: ctx.shared().metrics_arc(),
                    };
                    let next = AsyncNext::start(rest, Vec::new(), terminal);
                    run::call_async(&entry, &inv, Some(next)).await
                }
                Mode::Bail => Err(Error::from(ErrorKind::Validation {
                    issues: vec!["bail is synchronous: use invoke_entry_sync".to_owned()],
                })),
                _ => run::call_async(&entry, &inv, None).await,
            };
            drop(flight);
            match (call.mode, out) {
                (Mode::Emit, Err(error)) => {
                    report_listener(ctx, &call.name, &entry, error);
                    Ok(None)
                }
                (_, out) => out,
            }
        })
    }

    /// [`EventBus::invoke_entry`] for `bail`.
    pub fn invoke_entry_sync(
        &self,
        ctx: &Ctx,
        id: u64,
        call: EntryCall,
    ) -> Result<Option<Value>, Error> {
        let entry = self.live_entry(id, &call.name)?;
        let Some(flight) = self.start_alone(&entry) else {
            return Err(ErrorKind::ListenerWithdrawn {
                id,
                name: call.name,
            }
            .into());
        };
        let name: Arc<str> = Arc::from(call.name.as_str());
        let inv = Inv {
            bus: self,
            emitter: ctx,
            name: &name,
            mode: call.mode,
            event: call.payload.as_ref(),
            dispatch: call.dispatch,
            origin: call.origin,
            #[cfg(feature = "observability")]
            metrics: ctx.shared().metrics(),
        };
        let out = match call.mode {
            Mode::Bail => run::call_sync(&entry, &inv, None),
            mode => Err(Error::from(ErrorKind::Validation {
                issues: vec![format!("{mode} is asynchronous: use invoke_entry")],
            })),
        };
        drop(flight);
        out
    }
}

/// Take `entry` out of the table now, on the calling thread, and tell its
/// watchers: what a disposer does before the cleanup it starts, so a
/// dispatch after `dispose` returns selects nothing of it (#1318). The
/// fiber's unload runs the same cleanup later; the second call finds the
/// entry gone and changes nothing.
fn withdraw(bus: &EventBus, entry: &Arc<Entry>) {
    entry.withdrawn.store(true, Ordering::SeqCst);
    bus.change(|table| {
        let removed = table.remove(entry);
        let changes = if removed {
            vec![TableChange::Removed(entry.table_entry())]
        } else {
            Vec::new()
        };
        ((), changes)
    });
}

fn notify(watchers: &[Watcher], changes: &[TableChange]) {
    for change in changes {
        for watcher in watchers {
            let _ = catch_unwind(AssertUnwindSafe(|| watcher(change)));
        }
    }
}

fn report_filter(ctx: &Ctx, name: &str, error: Error) {
    let emitter = match ctx.row() {
        Some(row) => format!("row {row}"),
        None => format!("plugin {}", ctx.plugin_name()),
    };
    let sink = ctx.error_sink();
    let report = ErrorKind::FilterFailed {
        name: name.to_owned(),
        emitter,
        error: error.shared(),
    };
    let _ = catch_unwind(AssertUnwindSafe(|| sink(Arc::new(report))));
}

#[cfg(test)]
mod catalog_sync_tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn concurrent_catalog_swaps_keep_has_catalog_and_epoch_in_sync() {
        let bus = EventBus::new();
        let non_empty = EventModeCatalog::new()
            .with_policy(EventModePolicy::Error)
            .expect("message", Mode::Bail);
        let empty = EventModeCatalog::new();

        for _ in 0..50 {
            let barrier = Arc::new(Barrier::new(4));
            std::thread::scope(|scope| {
                for tid in 0..4 {
                    let bus = bus.clone();
                    let barrier = barrier.clone();
                    let non_empty = non_empty.clone();
                    let empty = empty.clone();
                    scope.spawn(move || {
                        barrier.wait();
                        for iter in 0..200 {
                            let catalog = if (tid + iter) % 2 == 0 {
                                non_empty.clone()
                            } else {
                                empty.clone()
                            };
                            bus.set_event_mode_catalog(catalog).unwrap();
                        }
                    });
                }
            });

            let slot = bus.core.catalog.read().unwrap();
            let warned = bus.core.warned.lock().unwrap();
            assert_eq!(
                bus.core.has_catalog.load(Ordering::Acquire),
                !slot.catalog.is_empty(),
                "has_catalog drifted from installed catalog"
            );
            assert_eq!(
                warned.epoch, slot.epoch,
                "warned epoch drifted from catalog epoch"
            );
        }
    }

    #[test]
    fn stale_epoch_warning_does_not_pollute_newer_epoch() {
        let mut warned = WarnedMismatches::default();
        warned.reset(2);
        let key = MismatchKey {
            emitter: "chat".into(),
            name: "message".into(),
            actual: Mode::Emit,
            expected: Mode::Bail,
        };
        assert!(
            !warned.record(1, key.clone()),
            "stale epoch must be ignored"
        );
        assert!(
            warned.record(2, key.clone()),
            "current epoch must still record once"
        );
        assert!(
            !warned.record(2, key),
            "same epoch duplicate must be suppressed"
        );
    }
}

#[cfg(test)]
mod prop_tests;
#[cfg(test)]
mod transient_tests;

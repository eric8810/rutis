//! The dispatch algorithm (protocol spec §5.1, §5.4): snapshot, filter,
//! then the mode, the same for every entry wherever it lives.

use crate::host::CtxHost;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use super::table::{Body, CallFlight, DispatchFlight, Entry};
use super::EventBus;
use crate::ctx::Ctx;
use crate::error::{panic_error, Error, ErrorKind};
use crate::events::{
    Candidate, CatchUnwind, FilterAnswer, ListenerInfo, ListenerKind, Mode, Payload, PayloadRef,
    RawTerminal, RemoteCall, RemoteNext, RemoteSyncCall, Value,
};
#[cfg(feature = "observability")]
use crate::observability::{outcome_of, CallSample, CodeSiteId};
use crate::BoxFuture;

/// One call's view of its dispatch.
pub(crate) struct Inv<'a> {
    pub bus: &'a EventBus,
    pub emitter: &'a Ctx,
    pub name: &'a Arc<str>,
    pub mode: Mode,
    pub event: PayloadRef<'a>,
    pub dispatch: u64,
    pub origin: Option<u64>,
    /// `None` when this root collects nothing; then no call site reads a clock.
    #[cfg(feature = "observability")]
    pub metrics: Option<&'a crate::observability::Metrics>,
}

/// An [`Inv`] that owns what it refers to, for calls that outlive the
/// emitting call (`emit`, `parallel`).
pub(crate) struct OwnedInv {
    pub bus: EventBus,
    pub emitter: Ctx,
    pub name: Arc<str>,
    pub mode: Mode,
    pub payload: Payload,
    pub dispatch: u64,
    pub origin: Option<u64>,
    #[cfg(feature = "observability")]
    pub metrics: Option<Arc<crate::observability::Metrics>>,
}

impl OwnedInv {
    pub fn inv(&self) -> Inv<'_> {
        Inv {
            bus: &self.bus,
            emitter: &self.emitter,
            name: &self.name,
            mode: self.mode,
            event: self.payload.as_ref(),
            dispatch: self.dispatch,
            origin: self.origin,
            #[cfg(feature = "observability")]
            metrics: self.metrics.as_deref(),
        }
    }
}

// ── filters ───────────────────────────────────────────────────────

pub(crate) enum FilterSpec {
    /// A predicate in this process, called once per non-global candidate;
    /// its error is the dispatch's.
    Each(Arc<Keep>),
    Batch(crate::events::BatchFilter),
}

/// A filter predicate of this process.
pub(crate) type Keep = dyn Fn(&ListenerInfo) -> Result<bool, Error> + Send + Sync;

pub(crate) fn filter_each(entries: Vec<Arc<Entry>>, keep: &Keep) -> Result<Vec<Arc<Entry>>, Error> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.info.global {
            out.push(entry);
            continue;
        }
        match catch_unwind(AssertUnwindSafe(|| keep(&entry.info))) {
            Ok(Ok(true)) => out.push(entry),
            Ok(Ok(false)) => {}
            Ok(Err(error)) => return Err(error),
            Err(panic) => return Err(panic_error(panic)),
        }
    }
    Ok(out)
}

fn candidates(entries: &[Arc<Entry>]) -> Vec<Candidate> {
    entries
        .iter()
        .filter(|e| !e.info.global)
        .map(|e| Candidate {
            info: (*e.info).clone(),
            origin: e.origin,
            id: match &e.body {
                Body::Remote(remote) => remote.id().map(str::to_owned),
                _ => None,
            },
        })
        .collect()
}

fn apply_answers(
    name: &str,
    entries: Vec<Arc<Entry>>,
    answers: Vec<bool>,
) -> Result<Vec<Arc<Entry>>, Error> {
    let asked = entries.iter().filter(|e| !e.info.global).count();
    if answers.len() != asked {
        return Err(ErrorKind::Validation {
            issues: vec![format!(
                "filter of {name} returned {} answers for {asked} listeners",
                answers.len()
            )],
        }
        .into());
    }
    let mut answers = answers.into_iter();
    Ok(entries
        .into_iter()
        .filter(|e| e.info.global || answers.next().unwrap_or(false))
        .collect())
}

pub(crate) async fn filter_any(
    name: &str,
    entries: Vec<Arc<Entry>>,
    filter: Option<FilterSpec>,
) -> Result<Vec<Arc<Entry>>, Error> {
    match filter {
        None => Ok(entries),
        Some(FilterSpec::Each(keep)) => filter_each(entries, &*keep),
        Some(FilterSpec::Batch(batch)) => {
            let asked = candidates(&entries);
            let answers = match catch_unwind(AssertUnwindSafe(|| batch(asked))) {
                Ok(FilterAnswer::Ready(answers)) => answers?,
                Ok(FilterAnswer::Pending(answers)) => answers.await?,
                Err(panic) => return Err(panic_error(panic)),
            };
            apply_answers(name, entries, answers)
        }
    }
}

pub(crate) fn filter_sync(
    name: &str,
    entries: Vec<Arc<Entry>>,
    filter: Option<FilterSpec>,
) -> Result<Vec<Arc<Entry>>, Error> {
    match filter {
        None => Ok(entries),
        Some(FilterSpec::Each(keep)) => filter_each(entries, &*keep),
        Some(FilterSpec::Batch(batch)) => {
            let asked = candidates(&entries);
            let answers = match catch_unwind(AssertUnwindSafe(|| batch(asked))) {
                Ok(FilterAnswer::Ready(answers)) => answers?,
                Ok(FilterAnswer::Pending(_)) => {
                    return Err(ErrorKind::Validation {
                        issues: vec![format!(
                            "the filter of the synchronous dispatch of {name} must answer synchronously"
                        )],
                    }.into())
                }
                Err(panic) => return Err(panic_error(panic)),
            };
            apply_answers(name, entries, answers)
        }
    }
}

// ── starting a call ──────────────────────────────────────────────

pub(crate) enum Started<F: Future> {
    Done(F::Output),
    Pending(Pin<Box<F>>),
}

/// Poll `fut` once in the caller's task: a call "starts" in this order
/// (§5.5), then the rest of it may run elsewhere.
pub(crate) async fn first_poll<F: Future>(fut: F) -> Started<F> {
    let mut fut = Some(Box::pin(fut));
    std::future::poll_fn(move |cx| {
        let mut f = fut.take().expect("polled once");
        Poll::Ready(match f.as_mut().poll(cx) {
            Poll::Ready(out) => Started::Done(out),
            Poll::Pending => Started::Pending(f),
        })
    })
    .await
}

fn caught<T>(out: Result<Result<T, Error>, Box<dyn std::any::Any + Send>>) -> Result<T, Error> {
    out.unwrap_or_else(|panic| Err(panic_error(panic)))
}

// ── async calls ──────────────────────────────────────────────────

pub(crate) trait ErasedTerminal: Sync {
    fn call<'a>(&'a self, inv: &'a Inv<'a>) -> BoxFuture<'a, Result<Option<Value>, Error>>;
}

pub(crate) struct NoTerminal;

impl ErasedTerminal for NoTerminal {
    fn call<'a>(&'a self, _: &'a Inv<'a>) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        Box::pin(std::future::ready(Ok(None)))
    }
}

/// A raw terminal (or a far end's `next`), called at most once.
pub(crate) struct RawTerm(pub Mutex<Option<RawTerminal>>);

impl ErasedTerminal for RawTerm {
    fn call<'a>(&'a self, inv: &'a Inv<'a>) -> BoxFuture<'a, Result<Option<Value>, Error>> {
        match self.0.lock().unwrap().take() {
            Some(RawTerminal::Async(f)) => {
                let fut = f(inv.event);
                Box::pin(async move { caught(CatchUnwind::new(fut).await) })
            }
            Some(RawTerminal::Sync(f)) => Box::pin(std::future::ready(
                catch_unwind(AssertUnwindSafe(|| f(inv.event)))
                    .unwrap_or_else(|panic| Err(panic_error(panic))),
            )),
            None => Box::pin(std::future::ready(Ok(None))),
        }
    }
}

/// An async waterfall, owned: what the rest of it needs after any entry,
/// shared by every entry's `next`, so a listener's owned `Call` holds its
/// `next` itself and runs the rest of the chain from there.
pub(crate) struct Chain {
    inv: OwnedInv,
    entries: Vec<Arc<Entry>>,
    terminal: Box<dyn ErasedTerminal + Send>,
    /// Slot `i`: the call that holds the `next` starting at entry `i` has
    /// ended, so that `next` is `Ended` (as when its waterfall was over).
    ended: Ended,
}

/// The ended slots of a [`Chain`]: bits of one word up to 64 slots (no
/// allocation), a table beyond.
enum Ended {
    Few(AtomicU64),
    Many(Box<[AtomicBool]>),
}

impl Ended {
    fn new(slots: usize) -> Self {
        if slots <= 64 {
            Ended::Few(AtomicU64::new(0))
        } else {
            Ended::Many((0..slots).map(|_| AtomicBool::new(false)).collect())
        }
    }

    fn set(&self, slot: usize) {
        match self {
            Ended::Few(bits) => {
                bits.fetch_or(1 << slot, Ordering::SeqCst);
            }
            Ended::Many(slots) => slots[slot].store(true, Ordering::SeqCst),
        }
    }

    fn get(&self, slot: usize) -> bool {
        match self {
            Ended::Few(bits) => bits.load(Ordering::SeqCst) & (1 << slot) != 0,
            Ended::Many(slots) => slots[slot].load(Ordering::SeqCst),
        }
    }
}

/// The rest of an async waterfall from entry `from` on.
pub(crate) struct AsyncNext {
    chain: Arc<Chain>,
    from: usize,
}

impl AsyncNext {
    /// The whole chain: `entries`, then `terminal`.
    pub fn start(
        inv: OwnedInv,
        entries: Vec<Arc<Entry>>,
        terminal: Box<dyn ErasedTerminal + Send>,
    ) -> Self {
        let ended = Ended::new(entries.len() + 1);
        AsyncNext {
            chain: Arc::new(Chain {
                inv,
                entries,
                terminal,
                ended,
            }),
            from: 0,
        }
    }

    /// The call holding it has ended.
    pub fn ended(&self) -> bool {
        self.chain.ended.get(self.from)
    }

    /// Marks it ended when dropped: held by the call it belongs to.
    pub fn end_on_drop(&self) -> EndOnDrop {
        EndOnDrop(self.chain.clone(), self.from)
    }

    pub fn invoke(self) -> BoxFuture<'static, Result<Option<Value>, Error>> {
        Box::pin(async move { run_from(&self.chain, self.from).await })
    }

    /// [`invoke`](Self::invoke), its value as a `V` (a listener's `next`).
    pub fn invoke_typed<V>(self) -> BoxFuture<'static, Result<Option<V>, Error>>
    where
        V: serde::Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        Box::pin(async move {
            let value = run_from(&self.chain, self.from).await?;
            crate::events::into_typed::<V>(&self.chain.inv.inv(), value)
        })
    }
}

/// The rest of `chain` from entry `from` on: the first entry still there,
/// with the rest after it as its `next`; the terminal when none is left.
async fn run_from(chain: &Arc<Chain>, from: usize) -> Result<Option<Value>, Error> {
    let inv = chain.inv.inv();
    // The rest of the chain: this call reaches the first entry that admits it
    // and hands the rest to that entry's `next`, so one owner at most.
    let mut flight = DispatchFlight::new(inv.dispatch, 1);
    for index in from..chain.entries.len() {
        let entry = &chain.entries[index];
        // Withdrawn since the snapshot: skipped, as if never selected.
        if !inv.bus.start(entry, &mut flight) {
            continue;
        }
        let next = AsyncNext {
            chain: chain.clone(),
            from: index + 1,
        };
        let out = call_async(entry, &inv, Some(next)).await;
        drop(flight);
        return out;
    }
    chain.terminal.call(&inv).await
}

/// See [`AsyncNext::end_on_drop`].
pub(crate) struct EndOnDrop(Arc<Chain>, usize);

impl Drop for EndOnDrop {
    fn drop(&mut self) {
        self.0.ended.set(self.1);
    }
}

/// Call one entry in an async mode. `next` only in a waterfall.
pub(crate) fn call_async<'a>(
    entry: &'a Entry,
    inv: &'a Inv<'a>,
    next: Option<AsyncNext>,
) -> BoxFuture<'a, Result<Option<Value>, Error>> {
    #[cfg(feature = "observability")]
    let sample = listener_sample(inv, entry);
    match &entry.body {
        Body::Async(listener) => {
            #[cfg(feature = "observability")]
            let sample = sample;
            Box::pin(async move {
                let out = caught(
                    CatchUnwind::new(async move { listener.call(&entry.ctx, inv, next).await })
                        .await,
                );
                #[cfg(feature = "observability")]
                if let Some(sample) = sample {
                    sample.finish(outcome_of(out.is_ok()));
                }
                out
            })
        }
        Body::Sync(listener) => {
            let out = catch_unwind(AssertUnwindSafe(|| listener.call(&entry.ctx, inv, None)))
                .unwrap_or_else(|panic| Err(panic_error(panic)));
            #[cfg(feature = "observability")]
            if let Some(sample) = sample {
                sample.finish(outcome_of(out.is_ok()));
            }
            Box::pin(std::future::ready(out))
        }
        Body::Remote(remote) => match next {
            None => {
                #[cfg(feature = "observability")]
                let sample = sample;
                Box::pin(async move {
                    let out = caught(
                        CatchUnwind::new(async move {
                            remote.call(RemoteCall { inv, next: None }).await
                        })
                        .await,
                    );
                    #[cfg(feature = "observability")]
                    if let Some(sample) = sample {
                        sample.finish(outcome_of(out.is_ok()));
                    }
                    out
                })
            }
            Some(next) => {
                #[cfg(feature = "observability")]
                if let Some(sample) = sample {
                    let out = remote_waterfall(&**remote, inv, next);
                    return Box::pin(async move {
                        let result = out.await;
                        sample.finish(outcome_of(result.is_ok()));
                        result
                    });
                }
                remote_waterfall(&**remote, inv, next)
            }
        },
    }
}

type NextReply = tokio::sync::oneshot::Sender<Result<Option<Value>, Error>>;

/// A remote entry in an async waterfall: its `next` is a `'static` handle;
/// a request from it runs the rest of the chain here, beside the entry's
/// call. Once the call ends, the handle answers "ended".
fn remote_waterfall<'a>(
    remote: &'a dyn crate::events::RemoteListener,
    inv: &'a Inv<'a>,
    next: AsyncNext,
) -> BoxFuture<'a, Result<Option<Value>, Error>> {
    Box::pin(async move {
        let (requests, mut rx) = tokio::sync::mpsc::unbounded_channel::<NextReply>();
        let handle = RemoteNext {
            name: inv.name.clone(),
            called: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            requests,
        };
        let mut call = CatchUnwind::new(async move {
            remote
                .call(RemoteCall {
                    inv,
                    next: Some(handle),
                })
                .await
        });
        let mut next = Some(next);
        let mut rest: Option<BoxFuture<'a, Result<Option<Value>, Error>>> = None;
        let mut reply: Option<NextReply> = None;
        let out = std::future::poll_fn(|cx| loop {
            if let Poll::Ready(out) = Pin::new(&mut call).poll(cx) {
                return Poll::Ready(out);
            }
            if let Some(running) = rest.as_mut() {
                if let Poll::Ready(value) = running.as_mut().poll(cx) {
                    rest = None;
                    if let Some(reply) = reply.take() {
                        let _ = reply.send(value);
                    }
                    continue;
                }
            }
            if next.is_some() {
                if let Poll::Ready(Some(request)) = rx.poll_recv(cx) {
                    rest = Some(next.take().expect("checked").invoke());
                    reply = Some(request);
                    continue;
                }
            }
            return Poll::Pending;
        })
        .await;
        caught(out)
    })
}

// ── sync calls ───────────────────────────────────────────────────

pub(crate) fn user_call<T>(ctx: &Ctx, call: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(result) => result,
        Err(panic) => {
            let error = panic_error(panic).shared();
            let _ = catch_unwind(AssertUnwindSafe(|| ctx.error_sink()(error.clone())));
            Err(ErrorKind::SyncEventPanicked(error).into())
        }
    }
}

fn async_listener(entry: &Entry, inv: &Inv<'_>) -> Error {
    ErrorKind::AsyncListener {
        name: inv.name.to_string(),
        listener: entry.info.describe(),
        mode: inv.mode,
    }
    .into()
}

/// The end of a synchronous waterfall: what the last listener's `next`
/// returns. `Sync`, so that a listener's `SyncCall`, which borrows it, is
/// `Send` and `Sync`.
pub(crate) trait ErasedSyncTerminal: Sync {
    fn call(&self, inv: &Inv<'_>) -> Result<Option<Value>, Error>;
}

/// The rest of a synchronous waterfall (`waterfall(event).sync(terminal)`),
/// run inline on the dispatching thread: the entries left, then the
/// terminal.
pub(crate) struct SyncNext<'a> {
    pub inv: &'a Inv<'a>,
    pub chain: &'a [Arc<Entry>],
    pub terminal: &'a (dyn ErasedSyncTerminal + 'a),
}

impl SyncNext<'_> {
    pub fn invoke(self) -> Result<Option<Value>, Error> {
        // One owner at most: the first entry that admits this call ends the
        // walk, and its `next` starts the rest.
        let mut flight = DispatchFlight::new(self.inv.dispatch, 1);
        for (index, entry) in self.chain.iter().enumerate() {
            if !self.inv.bus.start(entry, &mut flight) {
                continue;
            }
            let next = SyncNext {
                inv: self.inv,
                chain: &self.chain[index + 1..],
                terminal: self.terminal,
            };
            let out = call_sync(entry, self.inv, Some(next));
            return out;
        }
        user_call(self.inv.emitter, || self.terminal.call(self.inv))
    }
}

/// Call one entry synchronously: in `bail` (`next` is `None`) or in a
/// synchronous waterfall (`next` is the rest of its chain).
pub(crate) fn call_sync(
    entry: &Entry,
    inv: &Inv<'_>,
    next: Option<SyncNext<'_>>,
) -> Result<Option<Value>, Error> {
    #[cfg(feature = "observability")]
    let sample = listener_sample(inv, entry);
    let out = match &entry.body {
        Body::Sync(listener) => user_call(&entry.ctx, || listener.call(&entry.ctx, inv, next)),
        Body::Async(_) => Err(async_listener(entry, inv)),
        Body::Remote(remote) => {
            if remote.kind() == ListenerKind::Async {
                Err(async_listener(entry, inv))
            } else if next.is_some() {
                // The protocol has no synchronous `next` to hand a listener
                // in another process (events protocol §5.4): for a
                // synchronous waterfall it can only be called asynchronously.
                Err(ErrorKind::AsyncListener {
                    name: inv.name.to_string(),
                    listener: format!("{}, in another process,", entry.info.describe()),
                    mode: inv.mode,
                }
                .into())
            } else {
                user_call(&entry.ctx, || remote.call_sync(RemoteSyncCall { inv }))
            }
        }
    };
    #[cfg(feature = "observability")]
    if let Some(sample) = sample {
        sample.finish(outcome_of(out.is_ok()));
    }
    out
}

// ── modes ────────────────────────────────────────────────────────

/// Collect `parallel`'s results: errors in registration order.
pub(crate) async fn run_parallel(
    owned: Arc<OwnedInv>,
    entries: Vec<Arc<Entry>>,
    handle: &tokio::runtime::Handle,
) -> Result<(), Error> {
    let mut results: Vec<(usize, Result<Option<Value>, Error>)> = Vec::new();
    let mut set = crate::sync::TaskSet::new();
    for (index, entry) in entries.into_iter().enumerate() {
        let Some(flight) = owned.bus.start_alone(&entry) else {
            continue;
        };
        let owned = owned.clone();
        let call = async move {
            let _flight: CallFlight = flight;
            let inv = owned.inv();
            (index, call_async(&entry, &inv, None).await)
        };
        match first_poll(call).await {
            Started::Done(result) => results.push(result),
            Started::Pending(rest) => {
                set.spawn_on(rest, handle);
            }
        }
    }
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(result) => results.push(result),
            Err(error) => results.push((usize::MAX, Err(error))),
        }
    }
    results.sort_by_key(|(index, _)| *index);
    let errors: Vec<Arc<ErrorKind>> = results
        .into_iter()
        .filter_map(|(_, result)| result.err().map(Error::shared))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ErrorKind::ListenersFailed {
            name: owned.name.to_string(),
            errors,
        }
        .into())
    }
}

pub(crate) async fn run_serial(
    inv: &Inv<'_>,
    entries: &[Arc<Entry>],
) -> Result<Option<Value>, Error> {
    let mut flight = DispatchFlight::new(inv.dispatch, entries.len());
    for entry in entries {
        if !inv.bus.start(entry, &mut flight) {
            continue;
        }
        let out = call_async(entry, inv, None).await;
        match out? {
            Some(value) if !value.is_no_result() => return Ok(Some(value)),
            _ => {}
        }
    }
    Ok(None)
}

pub(crate) fn run_bail(inv: &Inv<'_>, entries: &[Arc<Entry>]) -> Result<Option<Value>, Error> {
    let mut flight = DispatchFlight::new(inv.dispatch, entries.len());
    for entry in entries {
        if !inv.bus.start(entry, &mut flight) {
            continue;
        }
        let out = call_sync(entry, inv, None);
        match out? {
            Some(value) if !value.is_no_result() => return Ok(Some(value)),
            _ => {}
        }
    }
    Ok(None)
}

/// One `emit` call, in its own task when it does not finish at once; its
/// failure is reported, never returned (§5.6).
pub(crate) async fn emit_call(
    owned: Arc<OwnedInv>,
    entry: Arc<Entry>,
    flight: CallFlight,
    ticket: Option<Arc<super::EmitTicket>>,
) {
    let _flight = flight;
    let _ticket = ticket;
    let inv = owned.inv();
    if let Err(error) = call_async(&entry, &inv, None).await {
        report_listener(&owned.emitter, &owned.name, &entry, error);
    }
}

/// [`call_async`] for a synchronous listener, without the future an `emit`
/// would poll to completion at once: one boxing per call was a large part of
/// what a status change to many listeners cost (#980).
pub(crate) fn call_sync_listener(
    entry: &Entry,
    listener: &dyn crate::events::ErasedSync,
    inv: &Inv<'_>,
) -> Result<Option<Value>, Error> {
    #[cfg(feature = "observability")]
    let sample = listener_sample(inv, entry);
    let out = catch_unwind(AssertUnwindSafe(|| listener.call(&entry.ctx, inv, None)))
        .unwrap_or_else(|panic| Err(panic_error(panic)));
    #[cfg(feature = "observability")]
    if let Some(sample) = sample {
        sample.finish(outcome_of(out.is_ok()));
    }
    out
}

#[cfg(feature = "observability")]
fn listener_sample<'a>(inv: &'a Inv<'a>, entry: &Entry) -> Option<CallSample<'a>> {
    inv.metrics
        .map(|metrics| metrics.start_listener(CodeSiteId::from_raw(entry.code_site)))
}

pub(crate) fn report_listener(ctx: &Ctx, name: &str, entry: &Entry, error: Error) {
    let report = ErrorKind::ListenerFailed {
        name: name.to_owned(),
        listener: entry.info.describe(),
        error: error.shared(),
    };
    let sink = ctx.error_sink();
    let _ = catch_unwind(AssertUnwindSafe(|| sink(Arc::new(report))));
}

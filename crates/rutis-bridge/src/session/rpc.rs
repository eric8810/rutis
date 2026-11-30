//! One ordered, bidirectional connection for invocation, await and owned references.
//! Socket readers admit frames and pin references; they never execute plugin code.
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};

/// The locks the shuttle models interleave (#628): a call's table, the
/// reference tables, the outbound queue, a future's state and a session's
/// ordered event operations. A plain build is std's.
#[cfg(rutis_shuttle)]
use crate::sync::{Condvar as SeamCondvar, Mutex as SeamMutex};
#[cfg(not(rutis_shuttle))]
use std::sync::{Condvar as SeamCondvar, Mutex as SeamMutex};
use std::task::{Context, Poll, Waker};
use std::thread::ThreadId;

use crate::channel::{Channel, ChannelError, Close, Closer, Sender};
use rutis::host::BoxFuture;
use serde_json::Value as Json;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{oneshot, watch, Notify};

use crate::channel::PeerId;
use crate::session::chunks::{self, Chunk};
pub use crate::session::protocol::Implementation;
use crate::session::protocol::{Frame, Kind, WireValue};
use crate::session::values::{
    base64_decode, base64_encode, check_keys, holds_beyond_safe, BigInt, Date, DateTime, Decimal,
    Instant, TimeOfDay, Uuid,
};
use crate::session::{Error, Handshake};

pub type Reply = Result<Value, Error>;
type Callback = dyn Fn(Value) -> Reply + Send + Sync;

/// A value crossing a session: JSON data, references to functions, objects
/// and async results, and the tagged values beyond JSON (points in time,
/// local dates and times, binary data, maps, sets, big integers, decimals,
/// UUIDs; see [`values`](crate::session::values)). `invoke` returns a
/// Future reference; only `wait`/`wait_async` await it.
///
/// A tagged value is sent only to a far end that declared its capability
/// `value-<tag>`; to any other, the call carrying it fails, naming the
/// value and the capability, and the session goes on. More kinds of value
/// may be added: match with a `_` arm.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Value {
    Undefined,
    Data(Json),
    List(Vec<Value>),
    /// A plain object whose fields contain references or tagged values.
    Record(std::collections::BTreeMap<String, Value>),
    Reference(Reference),
    /// As an argument: an AbortSignal the callee receives, aborted when this
    /// call is cancelled (its future dropped). Received by Rust, it only
    /// marks the call as cancellable: a Rust callee is cancelled by the
    /// future it returned being dropped.
    Signal,
    /// A point in time (tag `instant`): JS `Date`, Python `datetime` with a
    /// time zone, Go `time.Time`.
    Instant(Instant),
    /// A local date and time without a time zone (tag `datetime`).
    DateTime(DateTime),
    /// A calendar date (tag `date`).
    Date(Date),
    /// A time of day without a time zone (tag `time`).
    Time(TimeOfDay),
    /// Binary data (tag `bytes`): JS `Uint8Array`, Python `bytes`, Go
    /// `[]byte`.
    Bytes(Vec<u8>),
    /// A map (tag `map`), its entries in order. Keys are strings, finite
    /// numbers, booleans, or bigint, datetime, date, time, decimal and uuid
    /// values, no two equal; a value `Undefined` is sent as null.
    Map(Vec<(Value, Value)>),
    /// A set (tag `set`), its elements in order, of the kinds a map key
    /// may be, no two equal.
    Set(Vec<Value>),
    /// An integer of any size (tag `bigint`). An integer in `Data` beyond
    /// ±(2^53−1) is sent as one too (design V6), and the arrays and
    /// objects holding it as lists and records.
    BigInt(BigInt),
    /// A decimal number, its text kept (tag `decimal`).
    Decimal(Decimal),
    /// A UUID (tag `uuid`).
    Uuid(Uuid),
}
impl Value {
    /// The tag of a value beyond JSON data (`instant`, `map`, ...), whose
    /// capability is `value-<tag>`; `None` for data, lists, records,
    /// references and signals.
    pub fn tag(&self) -> Option<&'static str> {
        Some(match self {
            Self::Instant(_) => "instant",
            Self::DateTime(_) => "datetime",
            Self::Date(_) => "date",
            Self::Time(_) => "time",
            Self::Bytes(_) => "bytes",
            Self::Map(_) => "map",
            Self::Set(_) => "set",
            Self::BigInt(_) => "bigint",
            Self::Decimal(_) => "decimal",
            Self::Uuid(_) => "uuid",
            _ => return None,
        })
    }
    pub fn list(self) -> Result<Vec<Value>, Error> {
        match self {
            Self::List(values) => Ok(values),
            Self::Data(Json::Array(values)) => Ok(values.into_iter().map(Self::Data).collect()),
            _ => Err(Error::value("expected argument array")),
        }
    }
    /// The value as JSON data: lists and records as arrays and objects,
    /// a bigint that fits an `i64` or `u64` as the number. Any other
    /// tagged value, a reference or a signal is an error.
    pub fn json(self) -> Result<Json, Error> {
        match self {
            Self::Undefined => Ok(Json::Null),
            Self::Data(value) => Ok(value),
            Self::List(values) => values
                .into_iter()
                .map(Self::json)
                .collect::<Result<Vec<_>, _>>()
                .map(Json::Array),
            Self::Record(fields) => fields
                .into_iter()
                .map(|(key, value)| value.json().map(|value| (key, value)))
                .collect::<Result<serde_json::Map<_, _>, _>>()
                .map(Json::Object),
            Self::Reference(_) => Err(Error::value("expected data, received a reference")),
            Self::Signal => Err(Error::value("expected data, received a signal")),
            // An integer beyond ±(2^53−1) sent as data comes back a bigint
            // (design V6): as data, it is the number again.
            Self::BigInt(value) => value
                .to_json_number()
                .map(Json::Number)
                .ok_or_else(|| Error::value("expected data, received a bigint beyond 64 bits")),
            // Not JSON: as text it would be a string the receiver takes for
            // one (decode it with `decode_value` into its type instead).
            other => Err(Error::value(format!(
                "expected data, received {}",
                crate::session::values::describe(&other)
            ))),
        }
    }
    pub fn reference(self) -> Result<Reference, Error> {
        match self {
            Self::Reference(value) => Ok(value),
            _ => Err(Error::value("expected a reference")),
        }
    }
    pub fn future(future: impl Future<Output = Reply> + Send + 'static) -> Self {
        Self::future_inner(future, true)
    }
    /// [`Value::future`] that stops (is dropped) when every wait for it
    /// is given up before it finished: a far end that cancels its `await`
    /// cancels the work, not only its wait for it.
    pub fn cancellable_future(future: impl Future<Output = Reply> + Send + 'static) -> Self {
        let value = Self::future_inner(future, true);
        if let Self::Reference(Reference(ReferenceInner::Local(object))) = &value {
            if let Body::Future(state) = &object.body {
                state.future.lock().unwrap().cancellable = true;
            }
        }
        value
    }
    fn future_inner(future: impl Future<Output = Reply> + Send + 'static, business: bool) -> Self {
        // Made while a session's call is dispatched: what it calls in other
        // sessions, however long after, is on that session's behalf, with
        // the chain of the call that made it (not of whoever awaits it:
        // that one only waits for it).
        match caller() {
            Some(source) => {
                Self::future_on(with_caller(source, future), business, Executor::current())
            }
            None => Self::future_on(future, business, Executor::current()),
        }
    }
    fn future_on(
        future: impl Future<Output = Reply> + Send + 'static,
        business: bool,
        executor: Executor,
    ) -> Self {
        Self::Reference(Reference(ReferenceInner::Local(Arc::new(Object {
            executor,
            business,
            origin: current_path(),
            chain: caller().map(|source| source.tag().to_owned()),
            body: Body::Future(AsyncResult {
                future: SeamMutex::new(FutureState {
                    pending: Some(Box::pin(future)),
                    task: None,
                    cancellable: false,
                    waiters: 0,
                    abandoned: false,
                }),
                result: watch::channel(None).0,
                call: std::sync::OnceLock::new(),
            }),
        }))))
    }
    /// The closure runs on its captured runtime, or on the originating sync
    /// caller's thread when that caller is pumping this invocation chain.
    pub fn callback(callback: impl Fn(Value) -> Reply + Send + Sync + 'static) -> Self {
        Self::Reference(Reference(ReferenceInner::Local(Arc::new(Object {
            executor: Executor::current(),
            business: true,
            origin: current_path(),
            chain: caller().map(|source| source.tag().to_owned()),
            body: Body::Function(Arc::new(callback)),
        }))))
    }
}
impl From<Json> for Value {
    fn from(value: Json) -> Self {
        Self::Data(value)
    }
}

#[derive(Clone)]
pub struct Reference(ReferenceInner);
impl std::fmt::Debug for Reference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reference")
            .field("future", &self.is_future())
            .finish_non_exhaustive()
    }
}
/// Identity: the same exported object, or the same import of a remote one
/// (repeated grants of one remote object share their import).
impl PartialEq for Reference {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (ReferenceInner::Local(a), ReferenceInner::Local(b)) => Arc::ptr_eq(a, b),
            (ReferenceInner::Remote(a), ReferenceInner::Remote(b)) => Arc::ptr_eq(a, b),
            (ReferenceInner::Home(a), ReferenceInner::Home(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}
#[derive(Clone)]
enum ReferenceInner {
    Local(Arc<Object>),
    Remote(Arc<Import>),
    /// An import that may only go back to its own session: a plugin
    /// definition, never relayed to another runtime.
    Home(Arc<Import>),
}
impl Reference {
    /// A plugin definition the far end defined (`plugin` kind).
    pub fn is_plugin(&self) -> bool {
        match &self.0 {
            ReferenceInner::Remote(import) | ReferenceInner::Home(import) => {
                import.kind == Kind::Plugin
            }
            ReferenceInner::Local(_) => false,
        }
    }
    /// This reference as one that may only go back to the session it came
    /// from (a plugin definition): `None` for one this side owns.
    pub(crate) fn home_only(&self) -> Option<Reference> {
        match &self.0 {
            ReferenceInner::Remote(import) | ReferenceInner::Home(import) => {
                Some(Reference(ReferenceInner::Home(import.clone())))
            }
            ReferenceInner::Local(_) => None,
        }
    }
    /// Whether the far end of `connection` owns this reference.
    pub(crate) fn is_from(&self, connection: &Connection) -> bool {
        match &self.0 {
            ReferenceInner::Remote(import) | ReferenceInner::Home(import) => {
                Weak::ptr_eq(&import.peer, &Arc::downgrade(&connection.0))
            }
            ReferenceInner::Local(_) => false,
        }
    }
    /// The identity of the remote object: one per object the far end
    /// exported, however often it was sent.
    pub(crate) fn identity(&self) -> Option<usize> {
        match &self.0 {
            ReferenceInner::Remote(import) | ReferenceInner::Home(import) => {
                Some(Arc::as_ptr(import) as usize)
            }
            ReferenceInner::Local(_) => None,
        }
    }
    pub fn is_future(&self) -> bool {
        match &self.0 {
            ReferenceInner::Local(object) => object.kind() == Kind::Future,
            ReferenceInner::Remote(import) => import.kind == Kind::Future,
            ReferenceInner::Home(_) => false,
        }
    }
    pub fn is_function(&self) -> bool {
        match &self.0 {
            ReferenceInner::Local(object) => object.kind() == Kind::Function,
            ReferenceInner::Remote(import) => import.kind == Kind::Function,
            ReferenceInner::Home(_) => false,
        }
    }
    pub fn is_object(&self) -> bool {
        matches!(&self.0, ReferenceInner::Remote(import) if import.kind == Kind::Object)
    }
    pub fn call(&self, args: Value) -> Reply {
        match &self.0 {
            ReferenceInner::Local(object) => object.call(args),
            ReferenceInner::Remote(import) => {
                let connection = import.connection()?;
                forwarded(&connection, || {
                    connection.request_sync(Operation::Call(import.id, None, args))
                })
            }
            ReferenceInner::Home(_) => Err(not_callable()),
        }
    }
    pub async fn call_async(&self, args: Value) -> Reply {
        match &self.0 {
            ReferenceInner::Local(object) => object.call(args),
            ReferenceInner::Remote(import) => {
                let connection = import.connection()?;
                forwarded_async(
                    &connection,
                    connection.request_async(Operation::Call(import.id, None, args)),
                )
                .await
            }
            ReferenceInner::Home(_) => Err(not_callable()),
        }
    }
    /// For an object with methods from another session: the far end it
    /// came from, as messages name it (#687).
    pub(crate) fn object_source(&self) -> Option<&str> {
        self.remote_object()
            .ok()
            .map(|import| import.source.as_str())
    }
    fn remote_object(&self) -> Result<&Arc<Import>, Error> {
        match &self.0 {
            ReferenceInner::Remote(import) if import.kind == Kind::Object => Ok(import),
            _ => Err(Error::value("reference is not a remote object")),
        }
    }
    /// Call a method of a remote object and wait for it to return.
    pub fn call_method(&self, method: &str, args: Value) -> Reply {
        let import = self.remote_object()?;
        import
            .connection()
            .and_then(|connection| {
                forwarded(&connection, || {
                    connection.request_sync(Operation::Call(import.id, Some(method.into()), args))
                })
            })
            .map_err(|error| import.gone(error))
    }
    /// Call a method of a remote object without blocking the caller.
    pub async fn call_method_async(&self, method: &str, args: Value) -> Reply {
        let import = self.remote_object()?;
        let connection = import.connection().map_err(|error| import.gone(error))?;
        forwarded_async(
            &connection,
            connection.request_async(Operation::Call(import.id, Some(method.into()), args)),
        )
        .await
        .map_err(|error| import.gone(error))
    }
    /// Read a property of a remote object; every read is live.
    pub fn get(&self, property: &str) -> Reply {
        let import = self.remote_object()?;
        let connection = import.connection()?;
        forwarded(&connection, || {
            connection.request_sync(Operation::Get(import.id, property.into()))
        })
    }
    pub async fn wait_async(&self) -> Reply {
        match &self.0 {
            ReferenceInner::Local(object) => object.wait(false, current_path(), caller()).await,
            ReferenceInner::Remote(import) => {
                let connection = import.connection()?;
                forwarded_async(
                    &connection,
                    connection.request_async(Operation::Await(import.id, import.origin.clone())),
                )
                .await
            }
            ReferenceInner::Home(_) => Err(not_callable()),
        }
    }
    pub fn wait(&self) -> Reply {
        match &self.0 {
            ReferenceInner::Remote(import) => {
                let connection = import.connection()?;
                forwarded(&connection, || {
                    connection.request_sync(Operation::Await(import.id, import.origin.clone()))
                })
            }
            ReferenceInner::Local(_) => {
                Err(Error::refused(
                "the result is not ready yet and cannot be waited for synchronously: await it instead".into(),
            ))
            }
            ReferenceInner::Home(_) => Err(not_callable()),
        }
    }
}

/// A plugin definition held to be loaded is not called.
fn not_callable() -> Error {
    Error::value("a plugin definition is loaded, not called")
}

/// What sending a plugin definition anywhere but home fails with.
pub(crate) fn not_home() -> Error {
    Error::value("a plugin definition can only go back to the runtime that defined it")
}

#[derive(Clone)]
struct Executor {
    handle: Handle,
    /// The thread the runtime runs on, when it was this thread's own
    /// runtime; `None` for a session's runtime lent to a thread that has
    /// none ([`LentRuntime`]): that thread never blocks it.
    thread: Option<ThreadId>,
}
impl Executor {
    fn current() -> Self {
        Self {
            handle: Handle::current(),
            thread: (!LentRuntime::active()).then(|| std::thread::current().id()),
        }
    }
    fn blocked_here(&self) -> bool {
        self.handle.runtime_flavor() == RuntimeFlavor::CurrentThread
            && self.thread == Some(std::thread::current().id())
    }
}
/// Lazily started once per connection. Closing drops the stop sender; the
/// runtime cancels its tasks without blocking the caller or joining itself.
struct Background {
    executor: Executor,
    _stop: oneshot::Sender<()>,
}
impl Background {
    fn start() -> Result<Self, Error> {
        let (ready, started) = mpsc::sync_channel(1);
        let (stop, stopped) = oneshot::channel();
        std::thread::Builder::new()
            .name("rutis-async".into())
            .spawn(move || {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let _ = ready.send(Ok(Executor {
                            handle: runtime.handle().clone(),
                            thread: Some(std::thread::current().id()),
                        }));
                        runtime.block_on(async {
                            let _ = stopped.await;
                        });
                        runtime.shutdown_background();
                    }
                    Err(error) => {
                        let _ = ready.send(Err(transport(error)));
                    }
                }
            })
            .map_err(transport)?;
        Ok(Self {
            executor: started.recv().map_err(transport)??,
            _stop: stop,
        })
    }
}
struct Object {
    executor: Executor,
    body: Body,
    business: bool,
    origin: Vec<String>,
    /// The session whose terms `origin` is in (its [`Connection::tag`]):
    /// the one whose call was handled when this was made. Sent to another
    /// session, the origin is rebased to that one's terms.
    chain: Option<String>,
}
// Shuttle's mutex, which a model's `FutureState` is held in, is larger than
// std's; the variant is not this size in a plain build.
#[cfg_attr(rutis_shuttle, allow(clippy::large_enum_variant))]
enum Body {
    Function(Arc<Callback>),
    Future(AsyncResult),
    /// Stands in for a reference imported on another session: calls, reads
    /// and awaits are forwarded to it. Holding the import keeps the original
    /// alive; dropping the relay releases it on its own session.
    Relay(Arc<Import>),
}
struct AsyncResult {
    future: SeamMutex<FutureState>,
    result: watch::Sender<Option<Reply>>,
    /// The call this is the result of (`service.method`), once a far end's
    /// invocation returned it: a result that cannot be sent names it.
    call: std::sync::OnceLock<String>,
}
struct FutureState {
    pending: Option<BoxFuture<'static, Reply>>,
    task: Option<tokio::task::AbortHandle>,
    /// Aborted when its last waiter gives up ([`Value::cancellable_future`]).
    cancellable: bool,
    /// The waits under way.
    waiters: usize,
    /// The last waiter gave up after the future was taken to be started but
    /// before its task was recorded, so there was no handle to abort: the one
    /// that records it aborts instead (#1250).
    abandoned: bool,
}

/// One wait for a future: when the last one is given up before the result,
/// a cancellable future's task is aborted.
struct Waiter<'a>(&'a AsyncResult);
impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        // Another thread's panic must not turn this drop into a second one
        // (a panic in a drop aborts the process).
        let mut state = self
            .0
            .future
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.waiters -= 1;
        if state.waiters == 0 && state.cancellable && self.0.result.borrow().is_none() {
            match state.task.take() {
                Some(task) => task.abort(),
                // Taken to be started, its task not recorded yet: a poll runs
                // without the lock, so the future is between the two (the
                // sync await, #1250). The abort cannot be given here; the
                // one recording the handle aborts it.
                None if state.pending.is_none() => state.abandoned = true,
                // Not started: nothing runs, and a new wait starts it.
                None => {}
            }
        }
    }
}
impl Drop for AsyncResult {
    fn drop(&mut self) {
        // A panic elsewhere must not turn this drop into a second one.
        let state = self
            .future
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(task) = state.task.take() {
            task.abort();
        }
    }
}
fn poll_future(future: &mut BoxFuture<'static, Reply>, cx: &mut Context<'_>) -> Poll<Reply> {
    catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx)))
        .unwrap_or_else(|panic| Poll::Ready(Err(panic_error(panic))))
}
impl Object {
    /// The call this future is the result of, once one returned it.
    fn result_of(&self) -> Option<String> {
        match &self.body {
            Body::Future(state) => state.call.get().cloned(),
            _ => None,
        }
    }
    fn kind(&self) -> Kind {
        match &self.body {
            Body::Function(_) => Kind::Function,
            Body::Future(_) => Kind::Future,
            Body::Relay(import) => import.kind,
        }
    }
    fn call(&self, args: Value) -> Reply {
        match &self.body {
            Body::Function(callback) => protected(|| callback(args)),
            _ => Err(Error::value("reference is not callable")),
        }
    }
    /// The wait a blocked executor allows: the future is started here, its
    /// first poll running on this thread and the rest as a task, and the
    /// caller's own wait is refused ([`Error::SyncWaitCycle`]). The poll runs
    /// without the state's lock (a poll may reach back into this state), so
    /// the task it started is recorded afterwards, under the lock, and
    /// aborted instead when every wait for it was given up meanwhile
    /// (#1250).
    fn ready_on_blocked_executor(&self) -> Reply {
        let Body::Future(state) = &self.body else {
            return Err(Error::value("reference is not awaitable"));
        };
        if let Some(result) = state.result.borrow().clone() {
            return result;
        }
        let pending = state.future.lock().unwrap().pending.take();
        if let Some(mut future) = pending {
            let _entered = self.executor.handle.enter();
            let waker = Waker::noop();
            match poll_future(&mut future, &mut Context::from_waker(waker)) {
                Poll::Ready(result) => {
                    state.result.send_replace(Some(result.clone()));
                    return result;
                }
                Poll::Pending => {
                    let result = state.result.clone();
                    let source = caller();
                    let task =
                        self.executor
                            .handle
                            .spawn(ASYNC_PATH.scope(current_path(), async move {
                                let reply = calling(
                                    source,
                                    std::future::poll_fn(|cx| poll_future(&mut future, cx)),
                                )
                                .await;
                                result.send_replace(Some(reply));
                            }));
                    // The handle is recorded under the lock a waiter takes,
                    // and only while one is left waiting: with the last one
                    // gone there is nobody to abort it later, so the task is
                    // aborted here instead — once, since nothing records it.
                    let mut recorded = state.future.lock().unwrap();
                    if recorded.abandoned
                        && recorded.waiters == 0
                        && state.result.borrow().is_none()
                    {
                        task.abort();
                    } else {
                        recorded.abandoned = false;
                        recorded.task = Some(task.abort_handle());
                    }
                }
            }
        }
        Err(Error::SyncWaitCycle(
            "this result would wait on itself: it is awaited inside the synchronous call that \
             produces it (synchronous calls)"
                .into(),
        ))
    }
    /// Wait for this future, run (if it is not yet) with `path` as its
    /// chain and `source` as its [`caller`]: the session that awaits it
    /// first, on whose behalf it calls other sessions.
    async fn wait(
        self: &Arc<Self>,
        _sync: bool,
        path: Vec<String>,
        source: Option<Connection>,
    ) -> Reply {
        let Body::Future(state) = &self.body else {
            return Err(Error::value("reference is not awaitable"));
        };
        {
            let mut pending = state.future.lock().unwrap();
            if let Some(mut future) = pending.pending.take() {
                let result = state.result.clone();
                let task = self
                    .executor
                    .handle
                    .spawn(ASYNC_PATH.scope(path, async move {
                        let reply = calling(
                            source,
                            std::future::poll_fn(|cx| poll_future(&mut future, cx)),
                        )
                        .await;
                        result.send_replace(Some(reply));
                    }));
                pending.task = Some(task.abort_handle());
            }
            pending.waiters += 1;
        }
        let _waiter = Waiter(state);
        let mut result = state.result.subscribe();
        loop {
            if let Some(result) = result.borrow().clone() {
                return result;
            }
            result
                .changed()
                .await
                .map_err(|_| Error::Transport("future executor stopped".into()))?;
        }
    }
}

/// Wait for a returned Promise / Future reference; other values pass through.
pub async fn settle(value: Value) -> Reply {
    match value {
        Value::Reference(reference) if reference.is_future() => reference.wait_async().await,
        value => Ok(value),
    }
}

fn protected(call: impl FnOnce() -> Reply) -> Reply {
    catch_unwind(AssertUnwindSafe(call)).unwrap_or_else(|panic| Err(panic_error(panic)))
}
pub(crate) fn panic_error(panic: Box<dyn std::any::Any + Send>) -> Error {
    match panic.downcast::<Error>() {
        Ok(error) => *error,
        Err(panic) => crate::session::native_error(
            panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_else(|| "native callback panicked".into()),
        ),
    }
}
tokio::task_local! { static ASYNC_PATH: Vec<String>; }
thread_local! { static SYNC_PATH: RefCell<Option<Vec<String>>> = const { RefCell::new(None) }; }
thread_local! { static CALLER: RefCell<Option<Connection>> = const { RefCell::new(None) }; }
thread_local! {
    /// The invocation this thread runs: its session's tag and its sequence.
    static INVOKING: RefCell<Option<(String, u64)>> = const { RefCell::new(None) };
}
thread_local! {
    /// Whether the call this thread runs waits for its result: what an
    /// asynchronous call made on its behalf says on its frame (SESS-83).
    /// No call context means yes, the conservative reading.
    static AWAITED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Whether the call this thread runs waits for its result (SESS-83): true
/// outside a call too, the conservative reading.
pub(crate) fn current_awaited() -> bool {
    AWAITED.with(std::cell::Cell::get)
}

/// [`current_awaited`] is `awaited` until this drops, even by a panic.
struct AwaitedGuard(bool);
impl AwaitedGuard {
    fn enter(awaited: bool) -> Self {
        Self(AWAITED.with(|current| current.replace(awaited)))
    }
}
impl Drop for AwaitedGuard {
    fn drop(&mut self) {
        AWAITED.with(|current| current.set(self.0));
    }
}

/// The invocation of a host service this thread is running, as its
/// session's tag and its sequence in that session: invocations of one
/// session were sent in sequence order, whatever order they run in.
#[cfg_attr(not(feature = "testing"), allow(dead_code))]
pub(crate) fn invocation() -> Option<(String, u64)> {
    INVOKING.with(|invoking| invoking.borrow().clone())
}
/// The session whose call (an `invoke`, or a call of a function this side
/// exported) is being dispatched on this thread, if any. Code that calls
/// another session on its behalf passes it to [`Connection::forward`].
pub fn caller() -> Option<Connection> {
    CALLER.with(|caller| caller.borrow().clone())
}
/// Run `call` outside any invocation chain: what it sends is not part of
/// the call being handled here (a notification another session's call
/// happens to trigger), so it carries no chain of that session.
pub(crate) fn unchained<R>(call: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            UNCHAINED.with(|flag| flag.set(self.0));
        }
    }
    let _restore = Restore(UNCHAINED.with(|flag| flag.replace(true)));
    let _path = PathGuard::enter(Vec::new());
    call()
}

/// Whether this thread is in [`unchained`]: what it sends is a
/// notification nobody waits for, and is left out of the wait graph.
pub(crate) fn unchained_now() -> bool {
    UNCHAINED.with(|flag| flag.get())
}
/// Run `call`, a call into `connection`, forwarded from the session whose
/// dispatch it serves when that is another one ([`caller`]): a reference of
/// one session called while another's call is handled, as a host service
/// does with a function or an object it is given (#687).
fn forwarded<R>(connection: &Connection, call: impl FnOnce() -> R) -> R {
    match caller().filter(|source| source.tag() != connection.tag()) {
        Some(source) => connection.forward(&source, call),
        None => call(),
    }
}
/// The async form of [`forwarded`]: the caller is the one when it is first
/// polled.
async fn forwarded_async<F: Future>(connection: &Connection, future: F) -> F::Output {
    match caller().filter(|source| source.tag() != connection.tag()) {
        Some(source) => connection.forward_async(&source, future).await,
        None => future.await,
    }
}
/// Poll `future` with `source` as the [`caller`]: what it calls in other
/// sessions on that session's behalf is forwarded from it (its chain
/// rebased), however long after the call it runs.
pub(crate) fn with_caller<F: Future>(
    source: Connection,
    future: F,
) -> impl Future<Output = F::Output> {
    let path = current_path();
    async move {
        let mut future = std::pin::pin!(future);
        with_path(
            path,
            std::future::poll_fn(|cx| {
                let _caller = CallerGuard::enter(source.clone());
                future.as_mut().poll(cx)
            }),
        )
        .await
    }
}
/// Poll `future` with `source`, when there is one, as the [`caller`]. The
/// chain is left as it is (the surrounding `ASYNC_PATH`): unlike
/// [`with_caller`], which also fixes it.
async fn calling<F: Future>(source: Option<Connection>, future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let _caller = source.clone().map(CallerGuard::enter);
        future.as_mut().poll(cx)
    })
    .await
}
thread_local! { static UNCHAINED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
thread_local! { static PUMPING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
/// Marks a thread that runs an invocation pumped by its own synchronous
/// wait (`request_sync`), so code that relies on running there can check it.
struct Pumping;
impl Pumping {
    fn enter() -> Self {
        PUMPING.with(|depth| depth.set(depth.get() + 1));
        Self
    }
    fn active() -> bool {
        PUMPING.with(|depth| depth.get() > 0)
    }
}
impl Drop for Pumping {
    fn drop(&mut self) {
        PUMPING.with(|depth| depth.set(depth.get() - 1));
    }
}
thread_local! { static LENT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
/// A session's runtime entered on a thread that has none, for the calls
/// that thread runs while it pumps a synchronous wait (an application
/// thread calling a service): they create futures, callbacks and tasks as
/// a call the session runs on its own runtime does (#567).
struct LentRuntime<'a>(Option<tokio::runtime::EnterGuard<'a>>);
impl<'a> LentRuntime<'a> {
    /// Enter `handle` when this thread is in no runtime; otherwise nothing.
    fn enter(handle: &'a Handle) -> Self {
        if Handle::try_current().is_ok() {
            return Self(None);
        }
        LENT.with(|depth| depth.set(depth.get() + 1));
        Self(Some(handle.enter()))
    }
}
impl LentRuntime<'_> {
    fn active() -> bool {
        LENT.with(|depth| depth.get() > 0)
    }
}
impl Drop for LentRuntime<'_> {
    fn drop(&mut self) {
        if let Some(entered) = self.0.take() {
            drop(entered);
            LENT.with(|depth| depth.set(depth.get() - 1));
        }
    }
}
/// The invocation chain of this thread or task: what a call made here
/// carries.
pub(crate) fn chain() -> Vec<String> {
    current_path()
}
/// Run `call` with `path` as the invocation chain (one [`chain`] gave), on
/// whatever thread: a call it makes is one the session waiting along that
/// chain recognises.
pub(crate) fn on_chain<R>(path: Vec<String>, call: impl FnOnce() -> R) -> R {
    let _path = PathGuard::enter(path);
    call()
}
fn current_path() -> Vec<String> {
    SYNC_PATH
        .with(|p| p.borrow().clone())
        .or_else(|| ASYNC_PATH.try_with(Clone::clone).ok())
        .unwrap_or_default()
}
/// [`caller`] is `connection` until this drops, even by a panic.
struct CallerGuard(Option<Connection>);
impl CallerGuard {
    fn enter(connection: Connection) -> Self {
        Self(CALLER.with(|caller| caller.replace(Some(connection))))
    }
}
impl Drop for CallerGuard {
    fn drop(&mut self) {
        CALLER.with(|caller| caller.replace(self.0.take()));
    }
}
struct PathGuard(Option<Vec<String>>);
impl PathGuard {
    fn enter(path: Vec<String>) -> Self {
        Self(SYNC_PATH.with(|p| p.replace(Some(path))))
    }
}
impl Drop for PathGuard {
    fn drop(&mut self) {
        SYNC_PATH.with(|p| p.replace(self.0.take()));
    }
}
/// Poll `future` with `path` as the current invocation chain. The path is
/// entered on every poll, so it wins over whatever chain the polling thread
/// or task carries.
pub async fn with_path<F: Future>(path: Vec<String>, future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let _path = PathGuard::enter(path.clone());
        future.as_mut().poll(cx)
    })
    .await
}

/// Rewrite an invocation chain from session `from` for a call sent to
/// session `to` (both are [`Connection::tag`]s). Call ids are unique only
/// within a session, so entries of other sessions carry their session's tag
/// (`"s1/node:3"`): untagged entries belong to `from` and get its tag;
/// entries tagged `to` return to their original ids, so `to` recognises the
/// calls it is synchronously waiting for; entries of third sessions pass
/// through. A tagged entry never equals a native `node:`/`rust:` id, so no
/// session mistakes it for one of its own calls.
///
/// Chains cross links to other processes unchanged, and may come back, so
/// a tag names its session among all the processes a chain passes, not
/// only in this one: each process tags with a random nonce of its own
/// (#325).
pub fn rebase(path: &[String], from: &str, to: &str) -> Vec<String> {
    let home = format!("{to}/");
    path.iter()
        .map(|entry| match entry.strip_prefix(&home) {
            Some(native) => native.to_owned(),
            None if entry.contains('/') => entry.clone(),
            None => format!("{from}/{entry}"),
        })
        .collect()
}

/// Whether `entry` is a call id a reference's `origin` may name: this
/// side's call or another session's, as `s<digits>/<endpoint>:<n>`
/// (#325). Every runtime checks each origin entry this way when it takes
/// a reference (#637); a nested tag, a bad endpoint or a wrong number is
/// a protocol error.
fn origin_entry(entry: &str) -> bool {
    let id = match entry.split_once('/') {
        Some((tag, id)) => {
            let digits = tag.strip_prefix('s').unwrap_or("");
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            id
        }
        None => entry,
    };
    let Some((endpoint, number)) = id.split_once(':') else {
        return false;
    };
    !endpoint.is_empty()
        && endpoint
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !number.is_empty()
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit())
}
static NEXT_TAG: AtomicU64 = AtomicU64::new(1);

/// A new session tag: `s`, this process's nonce (15 random decimal digits)
/// and a counter. Only the process whose tag an entry carries restores it;
/// with a counter alone, another process's `s1` was taken for this one's
/// `s1` (#325). Two processes' tags meet only if their nonces are equal
/// (one chance in 10^15 per pair), and never meet the shorter tags of an
/// older rutis. Digits only: runtimes accept an origin entry as
/// `s[0-9]+/<id>`, so nothing on the wire changes.
fn next_tag() -> String {
    static NONCE: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        let mut bytes = [0u8; 8];
        if getrandom::getrandom(&mut bytes).is_err() {
            // No system randomness: the standard library's hash keys, the
            // process id and the time still differ between processes.
            use std::hash::{BuildHasher, Hasher};
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u32(std::process::id());
            if let Ok(now) = std::time::UNIX_EPOCH.elapsed() {
                hasher.write_u128(now.as_nanos());
            }
            bytes = hasher.finish().to_le_bytes();
        }
        u64::from_le_bytes(bytes) % 1_000_000_000_000_000
    });
    format!(
        "s{:015}{}",
        *NONCE,
        NEXT_TAG.fetch_add(1, Ordering::Relaxed)
    )
}

/// The capabilities of the tagged values, `value-<tag>` (#308): a side
/// declaring one takes values of that tag.
const VALUE_CAPABILITIES: [&str; 10] = [
    "value-instant",
    "value-datetime",
    "value-date",
    "value-time",
    "value-bytes",
    "value-map",
    "value-set",
    "value-bigint",
    "value-decimal",
    "value-uuid",
];
/// Plugin definitions as values (`plugin` references,
/// `docs/design-plugin-values-2026-10-25.md` §5): a side declaring it takes
/// them. Rust declares it; the runtimes send one only to a
/// far end that did.
pub const PLUGINS_CAPABILITY: &str = "plugins";

struct Import {
    peer: Weak<SessionState>,
    id: u64,
    kind: Kind,
    grants: SeamMutex<u64>,
    origin: Vec<String>,
    /// The far end it came from, for messages ([`Connection::far_name`]),
    /// and why that session ended, once it did: kept here, as the session
    /// may be gone by the time a call fails.
    source: String,
    end: Arc<std::sync::OnceLock<String>>,
}
impl Import {
    fn connection(&self) -> Result<Connection, Error> {
        self.peer
            .upgrade()
            .map(Connection)
            .ok_or_else(|| Error::Transport("the connection closed".into()))
    }

    /// A call on this object that failed because its session ended
    /// (`error` a transport error): `a call on an object from py failed:
    /// runtime py exited` (code `peer-gone`, data `{runtime, reason}`), as
    /// only the host can say where an object came from. Any
    /// other error, or a reference of another kind, as it is.
    fn gone(&self, error: Error) -> Error {
        let Error::Transport(reason) = &error else {
            return error;
        };
        if self.kind != Kind::Object {
            return error;
        }
        let how = match self.end.get() {
            Some(how) => how.clone(),
            None => ending(reason),
        };
        Error::binding(
            crate::session::code::PEER_GONE,
            format!(
                "a call on an object from {source} failed: runtime {source} {how}",
                source = self.source
            ),
            Some(serde_json::json!({ "runtime": self.source, "reason": reason })),
        )
    }
}

/// `values`, each undefined one null: what sits inside a value.
fn nulls(values: Vec<Value>) -> Vec<Value> {
    values
        .into_iter()
        .map(|value| match value {
            Value::Undefined => Value::Data(Json::Null),
            value => value,
        })
        .collect()
}

/// How a session ended, as messages say it of its runtime, from what ended
/// it: `exited` when its process did (the local transport's `the process
/// …`, read as a row's call in progress reads it, `runtime/rows.rs`), else
/// `disconnected`.
fn ending(reason: &str) -> String {
    match reason.starts_with("the process ") {
        true => "exited".into(),
        false => "disconnected".into(),
    }
}
impl Drop for Import {
    fn drop(&mut self) {
        if let Some(peer) = self.peer.upgrade() {
            {
                let mut imports = peer.imports.lock().unwrap();
                if imports
                    .get(&self.id)
                    .is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
                {
                    imports.remove(&self.id);
                }
            }
            let _ = Connection(peer).write(Frame::Release {
                reference: self.id,
                count: *self.grants.get_mut().unwrap(),
            });
        }
    }
}
struct Export {
    object: Arc<Object>,
    grants: u64,
}
#[derive(Default)]
struct Exports {
    next: u64,
    entries: HashMap<u64, Export>,
    identities: HashMap<usize, u64>,
    /// Relays by the import they forward to, so forwarding one import twice
    /// grants the same reference again.
    relays: HashMap<usize, u64>,
}
impl Exports {
    fn remove(&mut self, id: u64) -> Option<Export> {
        let entry = self.entries.remove(&id)?;
        self.identities
            .remove(&(Arc::as_ptr(&entry.object) as usize));
        if let Body::Relay(import) = &entry.object.body {
            self.relays.remove(&(Arc::as_ptr(import) as usize));
        }
        Some(entry)
    }
}
enum Waiting {
    Sync {
        sender: mpsc::Sender<Message>,
        origins: Vec<String>,
    },
    /// An asynchronous call, and whether its caller will wait for the
    /// result before the call that made it finishes (SESS-83).
    Async {
        sender: oneshot::Sender<Reply>,
        awaited: bool,
    },
}
enum Message {
    Reply(Reply),
    Invoke(Incoming),
}
enum Operation {
    Invoke(String, String, Value),
    Call(u64, Option<String>, Value),
    Get(u64, String),
    Await(u64, Vec<String>),
}
enum Accepted {
    Invoke(String, String, Value),
    Call(Arc<Object>, Value),
    Await(Arc<Object>),
    /// Method calls and property reads reach relays of remote objects only.
    Method(Arc<Object>, String, Value),
    Get(Arc<Object>, String),
}
struct Awaiting {
    object: Arc<Object>,
    path: Vec<String>,
    _cancel: oneshot::Sender<()>,
}
struct Incoming {
    id: String,
    path: Vec<String>,
    call: Accepted,
    /// The caller says it will wait for this call's result (SESS-83):
    /// absent on the frame means true.
    awaited: bool,
    _flight: Option<Flight>,
}
impl Incoming {
    /// Whether this is an `emit` dispatch: once admitted, it keeps its turn
    /// when its caller gives up (events protocol §5.7).
    fn is_emit(&self) -> bool {
        matches!(&self.call, Accepted::Invoke(target, method, args)
            if target.is_empty() && method.as_str() == "events.dispatch"
                && inline_event_op(method, args))
    }
}
#[derive(Default)]
struct Calls {
    next: u64,
    waiting: HashMap<String, Waiting>,
    incoming: HashMap<String, Incoming>,
    awaiting: HashMap<String, Awaiting>,
    /// Calls this side cancelled and whose resolution (a reply or an `ack`)
    /// has not arrived yet. A reply or an `ack` takes the id out; the set is
    /// empty once every cancel is resolved (#1099).
    cancelled: std::collections::HashSet<String>,
    /// Calls of the far end this side admitted and is running (not queued,
    /// not an `await`): a cancel for one of them drops the reply it would
    /// write. Queued calls are in `incoming`, awaits in `awaiting`.
    running: std::collections::HashSet<String>,
    /// Running calls a cancel named: their result is dropped instead of
    /// written, and the cancel is acknowledged.
    suppressed: std::collections::HashSet<String>,
    /// Late replies discarded after a cancellation.
    orphans: u64,
    /// The far end's last call id, without its prefix.
    received: u64,
    closed: Option<Error>,
}
impl Calls {
    /// Take the far end's call `sequence` (its id without the far end's
    /// prefix): ids only grow, so one already taken, by a call answered,
    /// running or refused, is not a new call and closes the session.
    fn admit(&mut self, sequence: Option<&str>) -> Result<(), Error> {
        self.received = sequence
            .and_then(|n| n.parse::<u64>().ok())
            .filter(|n| *n > self.received && *n <= 9_007_199_254_740_991)
            .ok_or_else(|| transport("invalid or repeated invocation identity"))?;
        Ok(())
    }
}

/// A call recorded in the wait graph ([`waits::forward`]) that leaves it
/// unless it was queued for the far end.
struct Unsent(Option<(String, String)>);
impl Unsent {
    fn sent(mut self) {
        self.0 = None;
    }
}
impl Drop for Unsent {
    fn drop(&mut self) {
        if let Some((session, id)) = self.0.take() {
            waits::returned(&session, &id);
        }
    }
}

/// Cancels an async call whose future is dropped before it completes.
struct CancelOnDrop {
    peer: Weak<SessionState>,
    id: String,
    done: bool,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Some(peer) = self.peer.upgrade() {
            Connection(peer).cancel(&self.id);
        }
    }
}
struct Activity {
    count: Mutex<usize>,
    changed: Notify,
}
struct Flight(Arc<Activity>);
impl Drop for Flight {
    fn drop(&mut self) {
        *self.0.count.lock().unwrap() -= 1;
        self.0.changed.notify_waiters();
    }
}

pub trait Dispatch: Send + Sync + 'static {
    fn invoke(&self, peer: &Connection, target: &str, method: &str, args: Value) -> Reply;
}
/// This side of a session: each side names itself in the handshake and
/// calls as `<endpoint id>:<n>`.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub local: PeerId,
    /// The far end this side expects; the session fails if the handshake
    /// names another.
    pub expected: Option<PeerId>,
    pub implementation: Implementation,
    /// What this side supports: `reentrant-sync` (and, for a runtime with
    /// one thread and one stack, `sync-stack`), `plugins`, `chunked` (frames
    /// over the transport's limit split across `chunk` frames, #1361), and
    /// `value-<tag>` for each tagged value it takes. Capabilities grant no
    /// permission.
    pub capabilities: Vec<String>,
}

impl Endpoint {
    /// This implementation (rutis-bridge), as `local`, with what it
    /// supports.
    pub fn rust(local: PeerId) -> Self {
        Self {
            local,
            expected: None,
            implementation: Implementation {
                name: "rutis-bridge".into(),
                version: env!("CARGO_PKG_VERSION").into(),
            },
            capabilities: ["reentrant-sync", PLUGINS_CAPABILITY, chunks::CHUNKED]
                .into_iter()
                .chain(VALUE_CAPABILITIES)
                .map(String::from)
                .collect(),
        }
    }

    /// The greeting this endpoint sends, encoded: the first frame of its
    /// sessions. `sessions.open` checks a channel limit against it before
    /// mounting, and `Connection::open_with` refuses a channel whose limit
    /// it exceeds (#1411).
    pub(crate) fn hello_bytes(&self) -> Vec<u8> {
        let hello = Frame::Hello {
            version: crate::session::ENDPOINT_PROTOCOL,
            endpoint: Some(self.local.to_string()),
            implementation: Some(self.implementation.clone()),
            capabilities: Some(self.capabilities.clone()),
        };
        serde_json::to_vec(&hello).expect("a greeting is JSON")
    }

    pub fn expect(mut self, peer: PeerId) -> Self {
        self.expected = Some(peer);
        self
    }
}

/// What a session allows beyond the protocol, for the host that makes it:
/// the limits it turns on (#694 rule 3). A session limits nothing by
/// default.
///
/// Sending never waits for the far end whatever this says (#1005): a peer
/// that has not taken what was sent (a suspended process, a slow link)
/// holds neither the thread that made the frame nor the other sessions of
/// the process. What it has not taken yet waits for it, in the session's
/// queue, in this process's memory.
#[derive(Clone, Debug)]
pub struct SessionOptions {
    /// The most a far end may fall behind before its session ends: bytes of
    /// frames made for it, queued for the session's writer thread and not
    /// yet written. `None`, the default, is no bound: what waits for a far
    /// end that stopped reading is written when it reads again, or goes
    /// with the session when the far end is gone. A host that would rather
    /// not keep that backlog ends such a session at `Some(bytes)`: it
    /// closes with `the far end is not reading: <n> messages, <bytes> bytes
    /// waited for it` (a
    /// [`Error::Transport`](crate::session::Error::Transport), code
    /// `peer-gone`), and what is queued goes with it.
    ///
    /// Two edges: an empty queue takes one frame whatever the limit, `0`
    /// included (a frame may be as large as the channel takes), and the
    /// frame the writer thread already holds, waiting in a `send` the far
    /// end does not read, is not counted. What is bounded is the queue
    /// behind that one.
    pub outbound_limit: Option<usize>,
    /// The most one encoded frame may be on this session, in bytes (#1361).
    /// It bounds what this side sends (a larger call fails with
    /// `bad-value` and this number as its `limit`) and what one chunked
    /// transfer may reassemble to here. Between two ends that declared
    /// `chunked`, a frame over the channel's message limit is carried in
    /// `chunk` frames up to this many bytes; below it, the channel's own
    /// limit applies. The default is [`DEFAULT_MAX_TRANSFER`](crate::session::DEFAULT_MAX_TRANSFER) (256 MiB), or
    /// `RUTIS_MAX_TRANSFER` when [`SessionOptions::from_environment`] reads
    /// it; a host raises or lowers it per session, and a host that starts a
    /// runtime process passes it on in that variable. Never unlimited: a
    /// session with `0` refuses every non-empty frame.
    pub max_transfer: usize,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            outbound_limit: None,
            max_transfer: chunks::DEFAULT_MAX_TRANSFER,
        }
    }
}

/// The variable that sets [`SessionOptions::max_transfer`] for a host that
/// reads its configuration from the environment; a host passes it on to the
/// runtime processes it starts.
pub const MAX_TRANSFER_ENV: &str = "RUTIS_MAX_TRANSFER";

impl SessionOptions {
    /// [`Default`] with `max_transfer` from [`MAX_TRANSFER_ENV`] when it is
    /// set (#1361): one deployment-wide knob for the host and the runtimes it
    /// starts. An invalid value ends the host's startup, naming the variable
    /// and what it expected.
    pub fn from_environment() -> Self {
        let mut options = Self::default();
        if let Some(value) = std::env::var_os(MAX_TRANSFER_ENV) {
            let text = value.to_string_lossy();
            match text.parse::<usize>() {
                Ok(bytes) if bytes > 0 => options.max_transfer = bytes,
                _ => panic!("{MAX_TRANSFER_ENV} {text:?}: expected a positive number of bytes"),
            }
        }
        options
    }

    /// This session's largest frame, in bytes:
    /// [`DEFAULT_MAX_TRANSFER`](crate::session::DEFAULT_MAX_TRANSFER) unless
    /// set here or in [`MAX_TRANSFER_ENV`] (#1361).
    pub fn max_transfer(mut self, bytes: usize) -> Self {
        self.max_transfer = bytes;
        self
    }
}

/// What the far end said of itself in its handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Greeting {
    pub endpoint: PeerId,
    pub implementation: Option<Implementation>,
    pub capabilities: Vec<String>,
}

/// Why a far end's protocol version is refused, saying which end to upgrade
/// (standard Q6.2.4): this side when the far end is newer, naming what to
/// upgrade here; the far end when it is older, naming its implementation
/// when its handshake said.
fn version_mismatch(far: u32, local: u32, implementation: Option<&Implementation>) -> String {
    let mismatch = format!("the far end speaks protocol {far}, this side {local}");
    if far > local {
        format!("{mismatch}: upgrade this side (Rust crates rutis-host / rutis-bridge)")
    } else if far < local {
        match implementation {
            Some(Implementation { name, version }) => {
                format!("{mismatch}: upgrade the far end ({name} {version})")
            }
            None => format!("{mismatch}: upgrade the far end"),
        }
    } else {
        mismatch
    }
}

/// Whether the control operation `method` takes its turn in the session's
/// ordered stream (events protocol §4.1, §5.5, §7.1): every `events.*`
/// operation, and `rows.ended`, which changes the same table.
fn is_ordered_op(method: &str) -> bool {
    method.starts_with("events.") || method == "rows.ended"
}

/// Whether the ordered control operation `method` runs in its turn, before
/// the next one starts (events protocol §4.1, §5.5, §7.1): the table
/// changes (`events.on`, `events.off`, `rows.ended`),
/// and the `emit` dispatches and invocations, which start in arrival order.
fn inline_event_op(method: &str, args: &Value) -> bool {
    match method {
        "events.on" | "events.off" | "rows.ended" => true,
        "events.dispatch" | "events.call" => {
            let first = match args {
                Value::List(items) => items.first(),
                _ => None,
            };
            let mode = match first {
                Some(Value::Record(fields)) => match fields.get("mode") {
                    Some(Value::Data(Json::String(mode))) => Some(mode.as_str()),
                    _ => None,
                },
                Some(Value::Data(Json::Object(fields))) => {
                    fields.get("mode").and_then(Json::as_str)
                }
                _ => match args {
                    Value::Data(Json::Array(items)) => items
                        .first()
                        .and_then(|first| first.get("mode"))
                        .and_then(Json::as_str),
                    _ => None,
                },
            };
            mode == Some("emit")
        }
        _ => false,
    }
}

/// One session's state. The session is reached through [`Connection`];
/// the channel underneath is any [`Channel`].
struct SessionState {
    /// Unique among processes ([`next_tag`]); marks this session's call
    /// ids in chains forwarded to other sessions (see [`rebase`]).
    tag: String,
    endpoint: Endpoint,
    /// How the far end went, once this side knows ([`Connection::ending`],
    /// or what closed the session): shared with the imports, whose calls
    /// say it after the session is gone.
    end: Arc<std::sync::OnceLock<String>>,
    /// This side's call ids: `<endpoint>:`.
    local_prefix: String,
    /// The far end's: `<endpoint>:` once it greeted.
    remote_prefix: std::sync::OnceLock<String>,
    greeting: std::sync::OnceLock<Greeting>,
    /// Frames waiting for the writer thread, in send order, and their
    /// bound ([`Outbound`]).
    outbound: Arc<Outbound>,
    /// The channel's message limit, if it has one (#675).
    max_message: Option<usize>,
    /// The frame a chunked transfer is rebuilding, if one is in progress
    /// (#1361). One at a time.
    reassembly: SeamMutex<chunks::Reassembly>,
    /// The most one frame may be on this session (#1361, `SessionOptions`).
    max_transfer: usize,
    /// This side's transfers: the id of each chunked frame (#1361).
    transfers: AtomicU64,
    closer: Arc<dyn Closer>,
    calls: SeamMutex<Calls>,
    exports: SeamMutex<Exports>,
    imports: SeamMutex<HashMap<u64, Weak<Import>>>,
    executor: Handle,
    background: Mutex<Option<Background>>,
    dispatch: Arc<dyn Dispatch>,
    ready: watch::Sender<Option<Result<(), Error>>>,
    ended: watch::Sender<bool>,
    activity: Arc<Activity>,
    /// The far end's `events.*` operations, run one after another in
    /// arrival order by one task, never on the reader ([`Ordered`]).
    ordered: SeamMutex<Ordered>,
}

/// The event operations of a session waiting for their turn (events
/// protocol §4.1, §5.5): each is the id of an admitted call, and whether it
/// runs in its turn (table changes, `emit`) or only starts there, as a task
/// of its own (the other modes, which wait for results).
#[derive(Default)]
struct Ordered {
    busy: bool,
    queue: std::collections::VecDeque<(String, bool)>,
    /// Those waiting for the queue to be empty: the operations received so
    /// far took their turn ([`Connection::settled`]). The queue changes and
    /// these are taken under one lock, so none is left waiting.
    watchers: Vec<tokio::sync::oneshot::Sender<()>>,
}
impl Drop for SessionState {
    fn drop(&mut self) {
        self.closer.close(crate::channel::Close::Done);
        // The writer thread ends with the session, waking from its wait.
        let mut queued = self
            .outbound
            .queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queued.closed = true;
        queued.frames.clear();
        self.outbound.ready.notify_all();
    }
}

/// Answers every call with nothing, for the shuttle models (#628).
#[cfg(all(test, rutis_shuttle))]
struct Quiet;

#[cfg(all(test, rutis_shuttle))]
impl Dispatch for Quiet {
    fn invoke(&self, _: &Connection, _: &str, _: &str, _: Value) -> Reply {
        Ok(Value::Undefined)
    }
}

/// A channel that closes nothing, for the shuttle models (#628).
#[cfg(all(test, rutis_shuttle))]
struct NoCloser;

#[cfg(all(test, rutis_shuttle))]
impl Closer for NoCloser {
    fn close(&self, _: crate::channel::Close) {}
}

/// Frames on their way to the far end, in the order they were made, and
/// the thread that writes them (#1005).
///
/// A send never waits for the far end: a peer that stopped reading (a
/// suspended process, a slow link) holds neither the thread that made the
/// frame nor the other sessions sharing this process, which is what
/// happened before when the frame was written on the caller's thread. What
/// it does not read waits for it here; a host that bounds that backlog
/// ends such a session instead ([`SessionOptions::outbound_limit`]).
struct Outbound {
    queued: SeamMutex<Queued>,
    /// The writer thread waits here for a frame, or for the end.
    ready: SeamCondvar,
    /// What may wait for the far end before the session ends; `None` is no
    /// bound.
    limit: Option<usize>,
}

impl Outbound {
    fn new(limit: Option<usize>) -> Self {
        Self {
            queued: SeamMutex::new(Queued::default()),
            ready: SeamCondvar::new(),
            limit,
        }
    }
}

#[derive(Default)]
struct Queued {
    frames: std::collections::VecDeque<Outgoing>,
    /// The bytes `frames` hold.
    bytes: usize,
    /// The session ended: the writer thread stops, and sending fails.
    closed: bool,
}

/// One message on its way to the far end: a frame's bytes, or a frame over
/// the channel's limit that the writer cuts into `chunk` frames (#1361).
/// The chunks of one transfer go out together, with no other frame between
/// them: the writer finishes an entry before taking the next.
enum Outgoing {
    Frame(Vec<u8>),
    Chunked {
        bytes: Vec<u8>,
        transfer: String,
        /// The transport's message limit: each chunk frame fits it.
        limit: usize,
    },
}

impl Outgoing {
    fn len(&self) -> usize {
        match self {
            Self::Frame(bytes) => bytes.len(),
            Self::Chunked { bytes, .. } => bytes.len(),
        }
    }
}

impl Outbound {
    /// Queue `outgoing` to go, in order, under the lock that orders frames
    /// and serializes encoding with the session's teardown. Over the limit a
    /// host set, the session ends instead; one frame waits however large it
    /// is, and without a limit so does everything else.
    fn push(&self, queued: &mut Queued, outgoing: Outgoing) -> Result<(), Error> {
        if queued.closed {
            return Err(transport("the session ended"));
        }
        if let Some(limit) = self.limit {
            if !queued.frames.is_empty() && queued.bytes + outgoing.len() > limit {
                return Err(transport(format!(
                    "the far end is not reading: {} messages, {} bytes waited for it",
                    queued.frames.len(),
                    queued.bytes
                )));
            }
        }
        queued.bytes += outgoing.len();
        queued.frames.push_back(outgoing);
        self.ready.notify_all();
        Ok(())
    }
}

/// Write what is queued, in order, until the session ends. A send blocked
/// on a far end that stopped reading ends when the channel does (its
/// closer wakes it, `pipe::lines`); the thread is let go of then, never
/// waited for.
fn write_frames(outbound: Arc<Outbound>, mut sender: Box<dyn Sender>, channel: Weak<SessionState>) {
    loop {
        let outgoing = {
            let mut queued = outbound
                .queued
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if queued.closed {
                    return;
                }
                if let Some(outgoing) = queued.frames.pop_front() {
                    queued.bytes -= outgoing.len();
                    break outgoing;
                }
                queued = outbound
                    .ready
                    .wait(queued)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        // A failure closes the session, whatever the message.
        let result = match outgoing {
            Outgoing::Frame(bytes) => sender.send(&bytes),
            Outgoing::Chunked {
                bytes,
                transfer,
                limit,
            } => {
                let mut result = Ok(());
                for chunk in Chunk::frames(&bytes, limit, &transfer) {
                    match serde_json::to_vec(&chunk) {
                        Ok(encoded) if encoded.len() <= limit => result = sender.send(&encoded),
                        Ok(encoded) => {
                            result = Err(ChannelError::Closed {
                                reason: format!(
                                    "a chunk frame would be {} bytes, over the channel's limit of {limit} bytes",
                                    encoded.len()
                                ),
                            });
                        }
                        Err(error) => {
                            result = Err(ChannelError::Closed {
                                reason: error.to_string(),
                            });
                        }
                    }
                    if result.is_err() {
                        break;
                    }
                }
                result
            }
        };
        if let Err(error) = result {
            if let Some(channel) = channel.upgrade() {
                Connection(channel).close(ended(error));
            }
            return;
        }
    }
}

#[derive(Clone)]
pub struct Connection(Arc<SessionState>);

/// A [`Connection`] that does not keep its session alive: for what the
/// session's own dispatch holds (a cycle otherwise).
#[derive(Clone)]
pub struct WeakConnection(Weak<SessionState>);
impl WeakConnection {
    /// The session, while something else keeps it.
    pub fn upgrade(&self) -> Option<Connection> {
        self.0.upgrade().map(Connection)
    }
}

impl Connection {
    /// This session, held weakly.
    pub fn downgrade(&self) -> WeakConnection {
        WeakConnection(Arc::downgrade(&self.0))
    }

    /// A session with no channel under it, for the shuttle models (#628):
    /// ready, greeted by a generated far end, with no reader, writer or
    /// executor task. Its tables, `send`, `receive`, `cancel`, `close`,
    /// `encode` and `decode` are the production ones; a frame the models
    /// hand it is what a reader would.
    #[cfg(all(test, rutis_shuttle))]
    pub(crate) fn inert(executor: Handle) -> Connection {
        Self::inert_tagged(Arc::new(Quiet), executor, next_tag(), next_tag())
    }

    /// [`Connection::inert`], the far end answering with `dispatch`; the two
    /// sides greet each other, so each one's call ids are the other's remote
    /// prefix.
    #[cfg(all(test, rutis_shuttle))]
    pub(crate) fn inert_pair_with(
        dispatch: Arc<dyn Dispatch>,
        executor: Handle,
    ) -> (Connection, Connection) {
        let (first, second) = (next_tag(), next_tag());
        (
            Self::inert_tagged(
                Arc::new(Quiet),
                executor.clone(),
                first.clone(),
                second.clone(),
            ),
            Self::inert_tagged(dispatch, executor, second, first),
        )
    }

    #[cfg(all(test, rutis_shuttle))]
    fn inert_tagged(
        dispatch: Arc<dyn Dispatch>,
        executor: Handle,
        tag: String,
        remote: String,
    ) -> Connection {
        let endpoint =
            Endpoint::rust(PeerId::new(tag.clone()).expect("a generated tag is a peer id"));
        Connection(Arc::new(SessionState {
            tag: tag.clone(),
            endpoint,
            end: Arc::default(),
            local_prefix: format!("{tag}:"),
            remote_prefix: std::sync::OnceLock::from(format!("{remote}:")),
            greeting: std::sync::OnceLock::from(Greeting {
                endpoint: PeerId::new(remote).expect("a generated tag is a peer id"),
                implementation: None,
                capabilities: Vec::new(),
            }),
            outbound: Arc::new(Outbound::new(None)),
            max_message: None,
            reassembly: SeamMutex::new(chunks::Reassembly::new(chunks::DEFAULT_MAX_TRANSFER)),
            max_transfer: chunks::DEFAULT_MAX_TRANSFER,
            transfers: AtomicU64::new(0),
            closer: Arc::new(NoCloser),
            calls: SeamMutex::new(Calls::default()),
            exports: SeamMutex::new(Exports::default()),
            imports: SeamMutex::new(HashMap::new()),
            executor,
            background: Mutex::new(None),
            dispatch,
            ready: watch::channel(Some(Ok(()))).0,
            ended: watch::channel(false).0,
            activity: Arc::new(Activity {
                count: Mutex::new(0),
                changed: Notify::new(),
            }),
            ordered: SeamMutex::default(),
        }))
    }
    /// The runtime the session was opened on, which runs its tasks.
    pub(crate) fn executor(&self) -> Handle {
        self.0.executor.clone()
    }
    /// Start a session on `channel` as `endpoint`: sends `hello` and reads
    /// and writes frames on threads of its own. The session is ready only
    /// once the far end greeted with the endpoint this side expects (if it
    /// expects one); otherwise [`Connection::ready`] fails with
    /// [`Error::Handshake`]. When the channel ends, the session closes with
    /// `peer disconnected` (a normal end) or the channel's reason.
    ///
    /// A session with no [`SessionOptions`], as this one: nothing waits for
    /// a far end beyond what it reads.
    pub fn open(
        channel: Channel,
        dispatch: Arc<dyn Dispatch>,
        endpoint: Endpoint,
    ) -> Result<Self, Error> {
        Self::open_with(channel, dispatch, endpoint, SessionOptions::default())
    }
    /// [`Connection::open`], with the limits the host turns on.
    pub(crate) fn open_with(
        channel: Channel,
        dispatch: Arc<dyn Dispatch>,
        endpoint: Endpoint,
        options: SessionOptions,
    ) -> Result<Self, Error> {
        let Channel {
            mut sender,
            mut receiver,
            closer,
        } = channel;
        let max_message = sender.max_message();
        let local_prefix = format!("{}:", endpoint.local);
        let hello = endpoint.hello_bytes();
        if let Some(limit) = max_message {
            if hello.len() > limit {
                closer.close(Close::Done);
                return Err(transport(format!(
                    "the greeting would be {} bytes, over the channel's limit of {limit} bytes",
                    hello.len()
                )));
            }
        }
        let peer = Self(Arc::new(SessionState {
            tag: next_tag(),
            endpoint,
            end: Arc::default(),
            local_prefix,
            remote_prefix: std::sync::OnceLock::new(),
            greeting: std::sync::OnceLock::new(),
            outbound: Arc::new(Outbound::new(options.outbound_limit)),
            max_message,
            reassembly: SeamMutex::new(chunks::Reassembly::new(options.max_transfer)),
            max_transfer: options.max_transfer,
            transfers: AtomicU64::new(0),
            closer,
            calls: SeamMutex::new(Calls::default()),
            exports: SeamMutex::new(Exports::default()),
            imports: SeamMutex::new(HashMap::new()),
            executor: Handle::current(),
            background: Mutex::new(None),
            dispatch,
            ready: watch::channel(None).0,
            ended: watch::channel(false).0,
            activity: Arc::new(Activity {
                count: Mutex::new(0),
                changed: Notify::new(),
            }),
            ordered: SeamMutex::default(),
        }));
        // Greet before reading (#239). A side that finds the far end's
        // greeting incompatible closes the channel; had it not greeted yet,
        // the far end would see only the channel end, not which protocol
        // this side speaks. Greeting first, the far end always reads this
        // side's greeting, which the channel delivers before its end.
        //
        // A far end that does not greet first may have greeted and closed
        // before this side greets. Its greeting is still on the channel, so
        // a failed greeting does not end the session here: the reader reads
        // what the far end sent, and `ready` reports its greeting as
        // incompatible, or else the channel end.
        //
        // Written here, before the writer thread takes the channel, so the
        // greeting is on it before anything else, as it is before the reader
        // starts.
        let _ = sender.send(&hello);
        let outbound = Arc::clone(&peer.0.outbound);
        std::thread::Builder::new()
            .name("rutis-writer".into())
            .spawn({
                let channel = Arc::downgrade(&peer.0);
                move || write_frames(outbound, sender, channel)
            })
            .map_err(transport)?;
        let weak = Arc::downgrade(&peer.0);
        std::thread::Builder::new()
            .name("rutis-reader".into())
            // Set, not left to RUST_MIN_STACK: a frame within
            // MAX_FRAME_DEPTH takes about 640 KiB to parse in a debug build.
            .stack_size(READER_STACK)
            .spawn(move || {
                let result: Result<(), Error> = (|| loop {
                    let mut message = match receiver.recv() {
                        Ok(Some(message)) => message,
                        Ok(None) => return Err(Error::Transport("peer disconnected".into())),
                        Err(error) => return Err(ended(error)),
                    };
                    let Some(peer) = weak.upgrade().map(Self) else {
                        return Ok(());
                    };
                    // A chunked frame is the frame its chunks join (#1361):
                    // the bytes go on through the same depth check and
                    // parsing as a message that arrived whole.
                    let mut reassembled = false;
                    loop {
                        if deeper_than(&message, MAX_FRAME_DEPTH) {
                            peer.too_deep(&message)?;
                            break;
                        }
                        let value = parse_json(&message)?;
                        let Some(chunk) = Chunk::of(&value)? else {
                            let parsed = frame_from(&message, &value)?;
                            if peer.reject_unknown_fields(&parsed.frame, &parsed.ignored)? {
                                break;
                            }
                            peer.receive(parsed.frame)?;
                            break;
                        };
                        // A chunk is a wrapper around one frame's bytes, not
                        // a frame that may itself be chunked.
                        if reassembled {
                            return Err(transport("chunk frame inside a chunked transfer"));
                        }
                        match peer.accept_chunk(chunk)? {
                            Some(complete) => {
                                message = complete;
                                reassembled = true;
                            }
                            None => break,
                        }
                    }
                })();
                if let (Err(error), Some(peer)) = (result, weak.upgrade()) {
                    Self(peer).close(error);
                }
            })
            .map_err(transport)?;
        Ok(peer)
    }

    /// What ended the session, once it ended.
    pub fn close_reason(&self) -> Option<Error> {
        self.0.calls.lock().unwrap().closed.clone()
    }

    /// What the far end said of itself, once it greeted.
    pub fn greeting(&self) -> Option<&Greeting> {
        self.0.greeting.get()
    }

    /// Whether the far end declared `capability` (nothing before it greeted).
    pub fn supports(&self, capability: &str) -> bool {
        self.greeting()
            .is_some_and(|greeting| greeting.capabilities.iter().any(|c| c == capability))
    }
    /// Whether this side declared `capability` in its handshake.
    fn declares(&self, capability: &str) -> bool {
        self.0.endpoint.capabilities.iter().any(|c| c == capability)
    }
    /// After the handshake: what the far end does while it waits
    /// synchronously, for the wait-cycle check ([`waits`]).
    fn record_profile(&self) {
        waits::profile(
            &self.0.tag,
            waits::Profile {
                // One thread, one stack: declared, not inferred (a Rust far
                // end marks its waits but runs each call on its own thread).
                stacked: self.supports("sync-stack"),
                // Not declared: taken as non-reentrant (#228).
                reentrant: self.supports("reentrant-sync"),
            },
        );
    }
    pub async fn ready(&self) -> Result<(), Error> {
        let mut ready = self.0.ready.subscribe();
        loop {
            if let Some(result) = ready.borrow().clone() {
                return result;
            }
            ready.changed().await.map_err(transport)?;
        }
    }
    pub async fn closed(&self) {
        let mut ended = self.0.ended.subscribe();
        while !*ended.borrow() {
            if ended.changed().await.is_err() {
                break;
            }
        }
    }
    /// The `events.*` operations the far end sent have taken their turn:
    /// every one received so far ran, or started, in arrival order (events
    /// protocol §4.1, §5.5).
    ///
    /// Frames arrive in order, but an event operation waits in
    /// [`Ordered`] for its turn on a task, while a reply reaches the call
    /// waiting for it at once. A reply that ends what those operations
    /// speak of — a row, its entries — waits here first, so what the far
    /// end sent before it still finds its place: an emission a row's unload
    /// stack makes is dispatched before the row ends (§7.1 step 5). An
    /// operation that only starts in its turn counts as taken: what it
    /// then does is its own.
    ///
    /// Waits are short by construction: an operation in its turn is a table
    /// change or an `emit`'s start, which starts the calls and returns
    /// without running plugin code on this task.
    pub async fn settled(&self) {
        let received = {
            let mut ordered = self.0.ordered.lock().unwrap();
            if !ordered.busy && ordered.queue.is_empty() {
                None
            } else {
                let (send, received) = tokio::sync::oneshot::channel();
                ordered.watchers.push(send);
                Some(received)
            }
        };
        if let Some(received) = received {
            // A session that ends drops the senders (`close` drops them too):
            // nothing is left to wait for.
            let _ = received.await;
        }
    }
    pub fn close(&self, error: Error) {
        // Why it ended, before closing the channel: that wakes the reader,
        // which sees the channel end and closes the session too (#965).
        {
            let mut calls = self.0.calls.lock().unwrap();
            if calls.closed.is_some() {
                return;
            }
            calls.closed = Some(error.clone());
            if let Error::Transport(reason) = &error {
                let _ = self.0.end.set(ending(reason));
            }
        }
        // Nothing the far end sent is run now: those waiting for its event
        // operations ([`Connection::settled`]) go on, instead of holding a
        // row's unload past the session.
        drop(std::mem::take(&mut self.0.ordered.lock().unwrap().watchers));
        // Interrupt a blocked write before taking the queue. Serialize table
        // teardown with encoding/sending so no export can be added after
        // teardown and no partial encoding rollback races the cleared table.
        self.0.closer.close(crate::channel::Close::Done);
        let mut queued = self.0.outbound.queued.lock().unwrap();
        // What was not written goes with the session, and the writer thread
        // ends: a far end that stopped reading is not written to any more.
        queued.closed = true;
        queued.frames.clear();
        queued.bytes = 0;
        self.0.outbound.ready.notify_all();
        let (waiting, incoming, awaiting) = {
            let mut calls = self.0.calls.lock().unwrap();
            waits::ended(&self.0.tag);
            calls.cancelled.clear();
            calls.running.clear();
            calls.suppressed.clear();
            (
                std::mem::take(&mut calls.waiting),
                std::mem::take(&mut calls.incoming),
                std::mem::take(&mut calls.awaiting),
            )
        };
        let exports = std::mem::take(&mut *self.0.exports.lock().unwrap());
        self.0.imports.lock().unwrap().clear();
        drop(queued);
        self.0.ready.send_if_modified(|ready| {
            if ready.is_none() {
                *ready = Some(Err(error.clone()));
                true
            } else {
                false
            }
        });
        self.0.ended.send_replace(true);
        for call in waiting.into_values() {
            finish(call, Err(error.clone()));
        }
        drop(exports);
        drop(incoming);
        drop(awaiting);
        self.0.background.lock().unwrap().take();
    }
    fn background(&self) -> Result<Executor, Error> {
        let mut background = self.0.background.lock().unwrap();
        if let Some(error) = &self.0.calls.lock().unwrap().closed {
            return Err(error.clone());
        }
        if background.is_none() {
            *background = Some(Background::start()?);
        }
        Ok(background.as_ref().unwrap().executor.clone())
    }
    /// This session's tag, unique among the processes a call chain crosses
    /// (`s`, a 15-digit random nonce of the process and a counter; see
    /// [`rebase`]).
    pub fn tag(&self) -> &str {
        &self.0.tag
    }
    /// Run `call`, which calls into this session on behalf of a call that
    /// arrived on `source`, with the current invocation chain rebased from
    /// `source` to this session. Without it the ids of the two sessions mix,
    /// and a reverse call can be routed to the wrong waiting thread.
    pub fn forward<R>(&self, source: &Connection, call: impl FnOnce() -> R) -> R {
        let _path = PathGuard::enter(rebase(&current_path(), source.tag(), self.tag()));
        // The chain is this session's now: what `call` sends here is not
        // rebased again.
        let _caller = CallerGuard::enter(self.clone());
        call()
    }
    /// The async form of [`Connection::forward`]: the chain is taken when
    /// this is called and is current whenever `future` is polled.
    pub fn forward_async<F: Future>(
        &self,
        source: &Connection,
        future: F,
    ) -> impl Future<Output = F::Output> {
        let path = rebase(&current_path(), source.tag(), self.tag());
        let this = self.clone();
        async move {
            let mut future = std::pin::pin!(future);
            std::future::poll_fn(|cx| {
                let _path = PathGuard::enter(path.clone());
                let _caller = CallerGuard::enter(this.clone());
                future.as_mut().poll(cx)
            })
            .await
        }
    }
    /// Invoke `method` of `target` on the far end. Called while another
    /// session's call is handled ([`caller`]), it is forwarded from that
    /// session, its chain rebased, as calls on references are: untagged,
    /// that session's ids would name this session's own calls, even the one
    /// being sent (#813).
    pub fn invoke(&self, target: &str, method: &str, args: Value) -> Reply {
        forwarded(self, || {
            self.request_sync(Operation::Invoke(target.into(), method.into(), args))
        })
    }
    pub async fn invoke_async(&self, target: &str, method: &str, args: Value) -> Reply {
        self.invoke_async_awaited(target, method, args, true).await
    }
    /// [`Connection::invoke_async`] on behalf of a caller whose wait does or
    /// does not continue through this call (`awaited`, SESS-83): a host
    /// forwarding a call it was given says what that call's caller said.
    pub(crate) async fn invoke_async_awaited(
        &self,
        target: &str,
        method: &str,
        args: Value,
        awaited: bool,
    ) -> Reply {
        forwarded_async(
            self,
            self.request_async_awaited(
                Operation::Invoke(target.into(), method.into(), args),
                awaited,
            ),
        )
        .await
    }
    /// [`Connection::invoke_async`] whose frame is queued before this
    /// returns: calls started one after another reach the far end in that
    /// order, whenever their replies are awaited. The frame is queued, not
    /// written: the session's writer thread writes it in its turn, after
    /// whatever was made before it, without waiting for the far end
    /// (#1005). A frame still queued when the session ends goes with it,
    /// and a write that fails ends the session, failing the call with why.
    /// Dropping the returned future cancels the call (`cancel`), as
    /// dropping `invoke_async`'s does.
    pub fn invoke_started(
        &self,
        target: &str,
        method: &str,
        args: Value,
    ) -> Result<impl Future<Output = Reply> + Send + 'static, Error> {
        let (sender, receiver) = oneshot::channel();
        let id = forwarded(self, || {
            self.send(
                Operation::Invoke(target.into(), method.into(), args),
                Waiting::Async {
                    sender,
                    awaited: current_awaited(),
                },
            )
        })?;
        let guard = CancelOnDrop {
            peer: Arc::downgrade(&self.0),
            id,
            done: false,
        };
        Ok(async move {
            let mut guard = guard;
            let result = receiver.await.map_err(transport);
            guard.done = true;
            result?
        })
    }
    /// [`Connection::invoke_started`], settled: a future the far end answers
    /// with is awaited too. Queued as `invoke_started`'s frame is. Dropped
    /// before that, the call is cancelled, also after the far end answered
    /// with its future (it is still running it).
    pub fn invoke_settled(
        &self,
        target: &str,
        method: &str,
        args: Value,
    ) -> Result<impl Future<Output = Reply> + Send + 'static, Error> {
        let (sender, receiver) = oneshot::channel();
        let id = forwarded(self, || {
            self.send(
                Operation::Invoke(target.into(), method.into(), args),
                Waiting::Async {
                    sender,
                    awaited: current_awaited(),
                },
            )
        })?;
        let guard = CancelOnDrop {
            peer: Arc::downgrade(&self.0),
            id,
            done: false,
        };
        Ok(async move {
            let mut guard = guard;
            let settled = match receiver.await.map_err(transport) {
                Ok(Ok(value)) => settle(value).await,
                Ok(Err(error)) | Err(error) => Err(error),
            };
            guard.done = true;
            settled
        })
    }
    pub async fn drain(&self) {
        loop {
            let changed = self.0.activity.changed.notified();
            if *self.0.activity.count.lock().unwrap() == 0 {
                return;
            }
            changed.await;
        }
    }
    fn write(&self, frame: Frame) -> Result<(), Error> {
        let result = {
            let mut queued = self.0.outbound.queued.lock().unwrap();
            self.write_locked(&mut queued, frame)
        };
        if let Err(error) = &result {
            self.close(error.clone());
        }
        result
    }
    fn write_locked(&self, queued: &mut Queued, frame: Frame) -> Result<(), Error> {
        let bytes = serde_json::to_vec(&frame).map_err(transport)?;
        self.write_bytes_locked(queued, bytes)
    }
    /// Queue `bytes` for the far end, under the queue's lock: frames go out
    /// in the order they are made, and what is encoded here is not torn down
    /// under it.
    fn write_bytes_locked(&self, queued: &mut Queued, bytes: Vec<u8>) -> Result<(), Error> {
        if let Some(error) = &self.0.calls.lock().unwrap().closed {
            return Err(error.clone());
        }
        let outgoing = self.outgoing(bytes)?;
        self.0.outbound.push(queued, outgoing)
    }
    /// What to queue for `bytes`: the frame itself, or its chunks when it is
    /// over the channel's limit and both ends declared `chunked` (#1361).
    /// A frame that is over the limit and cannot be chunked is not handed to
    /// the channel: it ends the session instead.
    fn outgoing(&self, bytes: Vec<u8>) -> Result<Outgoing, Error> {
        let Some(limit) = self.0.max_message else {
            return Ok(Outgoing::Frame(bytes));
        };
        if bytes.len() <= limit {
            return Ok(Outgoing::Frame(bytes));
        }
        if !self.chunks() {
            return Err(transport(format!(
                "the frame would be {} bytes, over the channel's limit of {limit} bytes",
                bytes.len()
            )));
        }
        let n = self.0.transfers.fetch_add(1, Ordering::Relaxed) + 1;
        Ok(Outgoing::Chunked {
            bytes,
            transfer: format!("{}{n}", self.0.local_prefix),
            limit,
        })
    }
    /// Whether this side and the far end declared `chunked`, and the
    /// channel's limit leaves room for a chunk frame (#1361).
    fn chunks(&self) -> bool {
        self.supports(chunks::CHUNKED)
            && self.declares(chunks::CHUNKED)
            && self.0.max_message.is_some_and(|limit| {
                chunks::slice_size(limit, &format!("{}1", self.0.local_prefix)) > 0
            })
    }
    /// The largest frame this side may send: the channel's limit, or the
    /// reassembly cap when the far end takes chunks (#1361, SESS-88).
    fn send_limit(&self) -> Option<usize> {
        let cap = self.0.max_transfer;
        match self.0.max_message {
            // Chunks lift the channel's per-message limit; the session's own
            // cap still bounds the whole frame (#1361).
            Some(_) if self.chunks() => Some(cap),
            // Without chunks the channel's limit binds, and so does the
            // session's cap.
            Some(limit) => Some(limit.min(cap)),
            // A channel with no limit is still bounded by the session's cap:
            // no session is unlimited.
            None => Some(cap),
        }
    }
    fn send(&self, call: Operation, mut waiting: Waiting) -> Result<String, Error> {
        let mut queued = self.0.outbound.queued.lock().unwrap();
        if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
            return Err(Error::Transport("protocol handshake incomplete".into()));
        }
        let id = {
            let mut calls = self.0.calls.lock().unwrap();
            if let Some(error) = &calls.closed {
                return Err(error.clone());
            }
            calls.next = calls
                .next
                .checked_add(1)
                .ok_or_else(|| transport("call identifiers exhausted"))?;
            (format!("{}{}", self.0.local_prefix, calls.next), calls.next)
        };
        let (id, sequence) = id;
        let mut path = current_path();
        let (synchronous, awaited) = match &waiting {
            Waiting::Sync { .. } => (true, true),
            Waiting::Async { awaited, .. } => (false, *awaited),
        };
        // A call forwarded for a caller that waits for it: refused, not
        // sent, if it would close a cycle of synchronous waits (#228,
        // SESS-83). A call its caller will not wait for is an entry: it is
        // no edge in the wait graph, though what is made under it is.
        // The host's own synchronous `invoke` has no chain to begin with; it
        // is a hop all the same (#537).
        let hop = waits::forward(&self.0.tag, &id, sequence, &path, synchronous, awaited).map_err(
            |cycle| {
                // The call the developer wrote, and the rows it went through
                // when rows made every call of the cycle (#677).
                let rows = cycle
                    .rows
                    .map(|rows| format!(": {}", rows.join(" → ")))
                    .unwrap_or_default();
                Error::SyncWaitCycle(format!(
                    "{} would wait on itself{rows} (synchronous calls)",
                    call.describe()
                ))
            },
        )?;
        // Leaves the wait graph if the call is not sent after all.
        let unsent = Unsent(hop.then(|| (self.0.tag.clone(), id.clone())));
        if let Operation::Await(_, origin) = &call {
            if let Waiting::Sync { origins, .. } = &mut waiting {
                *origins = origin.clone();
            }
            for ancestor in origin {
                if !path.contains(ancestor) {
                    path.push(ancestor.clone());
                }
            }
        }
        // What cannot be sent (a value the far end does not take, a message
        // over the channel's limit) fails only this call, here (#675).
        let described = || call.describe();
        let (frame, grants) = match &call {
            Operation::Invoke(target, method, args) => {
                let (args, grants) = self.encode_args(args, &described)?;
                let frame = Frame::Invoke {
                    id: id.clone(),
                    path,
                    target: target.clone(),
                    method: method.clone(),
                    args,
                    sync: synchronous,
                    awaited,
                };
                (frame, grants)
            }
            Operation::Call(reference, method, args) => {
                let (args, grants) = self.encode_args(args, &described)?;
                let frame = Frame::Call {
                    id: id.clone(),
                    path,
                    reference: *reference,
                    method: method.clone(),
                    args,
                    sync: synchronous,
                    awaited,
                };
                (frame, grants)
            }
            Operation::Get(reference, property) => (
                Frame::Get {
                    id: id.clone(),
                    path,
                    reference: *reference,
                    property: property.clone(),
                    sync: synchronous,
                    awaited,
                },
                Vec::new(),
            ),
            Operation::Await(reference, _) => (
                Frame::Await {
                    id: id.clone(),
                    path,
                    reference: *reference,
                    sync: synchronous,
                    awaited,
                },
                Vec::new(),
            ),
        };
        let bytes = match self.serialized(&frame, self.send_limit(), &described) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.ungrant(grants);
                return Err(error);
            }
        };
        drop(frame);
        let mut blocked = Vec::new();
        {
            let mut calls = self.0.calls.lock().unwrap();
            if let Waiting::Sync { sender, origins } = &waiting {
                for (id, awaiting) in &calls.awaiting {
                    // Forwarded relay calls run on the background executor
                    // and never wait on this one.
                    if matches!(awaiting.object.body, Body::Future(_))
                        && awaiting.object.executor.blocked_here()
                        && origins.iter().any(|origin| awaiting.path.contains(origin))
                    {
                        blocked.push((id.clone(), awaiting.object.clone(), awaiting.path.clone()));
                    }
                }
                // Claim queued work atomically with registering this waiter.
                // A runtime task may already be scheduled, but has not begun.
                let mut related: Vec<_> = calls
                    .incoming
                    .iter()
                    .filter(|(_, incoming)| {
                        incoming.path.contains(&id)
                            || origins.iter().any(|origin| incoming.path.contains(origin))
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                let remote = self.remote_prefix();
                related.sort_by_key(|id| id.strip_prefix(remote).unwrap().parse::<u64>().unwrap());
                for id in related {
                    let incoming = calls.incoming.remove(&id).unwrap();
                    sender.send(Message::Invoke(incoming)).map_err(transport)?;
                }
            }
            calls.waiting.insert(id.clone(), waiting);
        }
        let result = self.write_bytes_locked(&mut queued, bytes);
        drop(queued);
        if let Err(error) = result {
            self.close(error.clone());
            return Err(error);
        }
        unsent.sent();
        for (id, object, path) in blocked {
            // Awaited by this session: run on its behalf, with its chain.
            let result = {
                let _path = PathGuard::enter(path);
                let _caller = CallerGuard::enter(self.clone());
                object.ready_on_blocked_executor()
            };
            self.finish_await(id, result);
        }
        Ok(id)
    }
    fn request_sync(&self, call: Operation) -> Reply {
        let (sender, receiver) = mpsc::channel();
        self.send(
            call,
            Waiting::Sync {
                sender,
                origins: Vec::new(),
            },
        )?;
        loop {
            match receiver.recv().map_err(transport)? {
                Message::Reply(result) => return result,
                Message::Invoke(incoming) => {
                    let _pumping = Pumping::enter();
                    let _runtime = LentRuntime::enter(&self.0.executor);
                    self.execute(incoming, true)
                }
            }
        }
    }
    async fn request_async(&self, call: Operation) -> Reply {
        self.request_async_awaited(call, true).await
    }
    /// [`Connection::request_async`], with what the call says of its
    /// result (`awaited`, SESS-83): a forward made on behalf of a caller
    /// that will not wait for it says `false`.
    async fn request_async_awaited(&self, call: Operation, awaited: bool) -> Reply {
        let (sender, receiver) = oneshot::channel();
        let id = self.send(call, Waiting::Async { sender, awaited })?;
        let mut guard = CancelOnDrop {
            peer: Arc::downgrade(&self.0),
            id,
            done: false,
        };
        let result = receiver.await.map_err(transport);
        guard.done = true;
        result?
    }
    /// Give up on an outstanding call: the callee's AbortSignal (if any) is
    /// aborted, the call is recorded until the callee resolves the cancel
    /// (a late reply is discarded, an `ack` clears the entry), and the
    /// cancel goes out.
    fn cancel(&self, id: &str) {
        {
            let mut calls = self.0.calls.lock().unwrap();
            if calls.closed.is_some() {
                return;
            }
            // Still waiting: a reply or an `ack` will resolve it. Already
            // answered but not consumed (e.g. a returned Promise the caller
            // has not yet awaited): the callee may still be running it, so
            // cancel anyway; the entry is only a claim for a call still in
            // the waiting table.
            if calls.waiting.remove(id).is_some() {
                calls.cancelled.insert(id.to_owned());
            }
        }
        waits::returned(&self.0.tag, id);
        let _ = self.write(Frame::Cancel { id: id.to_owned() });
    }
    /// Late replies discarded after cancellations.
    pub fn orphans(&self) -> u64 {
        self.0.calls.lock().unwrap().orphans
    }
    /// Cancelled calls whose resolution has not arrived yet: the table's
    /// size (zero once every cancel is resolved, #1099).
    pub fn cancelled(&self) -> usize {
        self.0.calls.lock().unwrap().cancelled.len()
    }
    /// How many references this side exports (granted and not yet released
    /// by the far end) and imports (received and not yet released), for the
    /// release-count invariant (risk P4).
    #[cfg(feature = "testing")]
    pub fn references(&self) -> (usize, usize) {
        let exports = self.0.exports.lock().unwrap().entries.len();
        let imports = self.0.imports.lock().unwrap().len();
        (exports, imports)
    }
    /// Encode `value`, nested at most `levels` deep: [`MAX_DEPTH`] for a
    /// result, one more for an argument list (the list is not a level).
    fn encode(&self, value: &Value, levels: usize) -> Result<WireValue, Error> {
        self.encode_granting(value, levels).map(|(wire, _)| wire)
    }
    /// [`Connection::encode`], with the references it granted: given back
    /// on failure, and by the caller if the value is not sent after all.
    fn encode_granting(
        &self,
        value: &Value,
        levels: usize,
    ) -> Result<(WireValue, Vec<u64>), Error> {
        let mut grants = Vec::new();
        match self.encode_inner(value, levels, &mut grants) {
            Ok(wire) => Ok((wire, grants)),
            Err(error) => {
                self.ungrant(grants);
                Err(error)
            }
        }
    }
    /// Give back the references granted for a value that was not sent.
    fn ungrant(&self, grants: Vec<u64>) {
        if grants.is_empty() {
            return;
        }
        let mut exports = self.0.exports.lock().unwrap();
        for id in grants {
            let Some(entry) = exports.entries.get_mut(&id) else {
                continue;
            };
            entry.grants -= 1;
            if entry.grants == 0 {
                // The value being encoded still holds the import of a
                // dropped relay, so no release is written under the lock.
                exports.remove(id);
            }
        }
    }
    fn encode_inner(
        &self,
        value: &Value,
        levels: usize,
        grants: &mut Vec<u64>,
    ) -> Result<WireValue, Error> {
        if matches!(
            value,
            Value::List(_) | Value::Record(_) | Value::Map(_) | Value::Set(_)
        ) && levels == 0
        {
            return Err(too_deep());
        }
        if let Some(tag) = value.tag() {
            self.sendable(tag, || crate::session::values::describe(value).to_owned())?;
        }
        Ok(match value {
            Value::Instant(value) => WireValue::Instant(value.to_string()),
            Value::DateTime(value) => WireValue::DateTime(value.to_string()),
            Value::Date(value) => WireValue::Date(value.to_string()),
            Value::Time(value) => WireValue::Time(value.to_string()),
            Value::Bytes(value) => WireValue::Bytes(base64_encode(value)),
            Value::BigInt(value) => WireValue::BigInt(value.to_string()),
            Value::Decimal(value) => WireValue::Decimal(value.to_string()),
            Value::Uuid(value) => WireValue::Uuid(value.to_string()),
            Value::Map(entries) => {
                check_keys(entries.iter().map(|(key, _)| key), "map key")?;
                WireValue::Map(
                    entries
                        .iter()
                        .map(|(key, value)| {
                            // Undefined is null in data (design V10).
                            let value = match value {
                                Value::Undefined => WireValue::Data(Json::Null),
                                value => self.encode_inner(value, levels - 1, grants)?,
                            };
                            Ok((self.encode_inner(key, levels - 1, grants)?, value))
                        })
                        .collect::<Result<_, Error>>()?,
                )
            }
            Value::Set(elements) => {
                check_keys(elements, "set element")?;
                WireValue::Set(
                    elements
                        .iter()
                        .map(|element| self.encode_inner(element, levels - 1, grants))
                        .collect::<Result<_, _>>()?,
                )
            }
            Value::Undefined => WireValue::Undefined,
            Value::Data(value) => {
                if !fits(value, levels) {
                    return Err(too_deep());
                }
                self.encode_data(value)?
            }
            // Undefined is null at any depth (#687 §七, design V10): only a
            // whole argument (each encoded alone, `encode_args`) or a whole
            // result keeps it.
            Value::List(values) => WireValue::List(
                values
                    .iter()
                    .map(|value| match value {
                        Value::Undefined => Ok(WireValue::Data(Json::Null)),
                        value => self.encode_inner(value, levels - 1, grants),
                    })
                    .collect::<Result<_, _>>()?,
            ),
            Value::Record(fields) => WireValue::Record(
                fields
                    .iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Value::Undefined => WireValue::Data(Json::Null),
                            value => self.encode_inner(value, levels - 1, grants)?,
                        };
                        Ok((key.clone(), value))
                    })
                    .collect::<Result<_, Error>>()?,
            ),
            Value::Signal => WireValue::Signal,
            Value::Reference(Reference(ReferenceInner::Remote(import))) => {
                self.encode_import(import, grants)?
            }
            // A plugin definition only goes home (design-plugin-values §5).
            Value::Reference(Reference(ReferenceInner::Home(import))) => {
                if !Weak::ptr_eq(&import.peer, &Arc::downgrade(&self.0)) {
                    return Err(not_home());
                }
                self.encode_import(import, grants)?
            }
            // Decoding unwraps relays, so Rust code should never hold one;
            // if it does, forward from the innermost import all the same.
            Value::Reference(Reference(ReferenceInner::Local(object))) => match &object.body {
                Body::Relay(import) => self.encode_import(import, grants)?,
                _ => self.encode_local(object, grants)?,
            },
        })
    }
    /// Whether a value tagged `tag` may be sent: only to a far end that
    /// declared `value-<tag>`; `what` names the value for the error.
    fn sendable(&self, tag: &str, what: impl FnOnce() -> String) -> Result<(), Error> {
        let capability = format!("value-{tag}");
        if self.supports(&capability) {
            return Ok(());
        }
        Err(Error::value(format!(
            "cannot send {}: the far end does not take {tag} values \
             (it did not declare the capability {capability})",
            what()
        )))
    }
    /// JSON data as sent: an integer beyond ±(2^53−1) crosses as a bigint
    /// (design V6), and the arrays and objects holding one as lists and
    /// records.
    fn encode_data(&self, value: &Json) -> Result<WireValue, Error> {
        if !holds_beyond_safe(value) {
            return Ok(WireValue::Data(value.clone()));
        }
        Ok(match value {
            Json::Array(items) => WireValue::List(
                items
                    .iter()
                    .map(|item| self.encode_data(item))
                    .collect::<Result<_, _>>()?,
            ),
            Json::Object(fields) => WireValue::Record(
                fields
                    .iter()
                    .map(|(key, value)| Ok((key.clone(), self.encode_data(value)?)))
                    .collect::<Result<_, Error>>()?,
            ),
            number => {
                self.sendable("bigint", || {
                    format!("the integer {number}, beyond ±(2^53-1) and so a bigint")
                })?;
                WireValue::BigInt(number.to_string())
            }
        })
    }
    fn encode_local(
        &self,
        object: &Arc<Object>,
        grants: &mut Vec<u64>,
    ) -> Result<WireValue, Error> {
        let identity = Arc::as_ptr(object) as usize;
        let mut exports = self.0.exports.lock().unwrap();
        let id = match exports.identities.get(&identity) {
            Some(id) => *id,
            None => {
                let id = allocate(&mut exports, object.clone())?;
                exports.identities.insert(identity, id);
                id
            }
        };
        let mut wire = grant(&mut exports, id, grants)?;
        // Made while another session's call was handled: its origin is in
        // that session's terms, rebased to this one's.
        if let (Some(chain), WireValue::Reference { origin, .. }) = (&object.chain, &mut wire) {
            if chain != self.tag() {
                *origin = rebase(origin, chain, self.tag());
            }
        }
        Ok(wire)
    }
    /// Decode every one of `values`, even past a value error (so each
    /// reference in them is imported); the first value error, if any. A
    /// transport error ends the session and stops at once.
    fn decode_each(
        &self,
        values: impl IntoIterator<Item = WireValue>,
    ) -> Result<Vec<Value>, Error> {
        let mut decoded = Vec::new();
        let mut refused = None;
        for value in values {
            match self.decode(value) {
                Ok(value) => decoded.push(value),
                Err(error @ Error::Value { .. }) => {
                    refused.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        match refused {
            Some(error) => Err(error),
            None => Ok(decoded),
        }
    }
    /// Decode a value from the far end. A transport error ends the session;
    /// a value error (a tagged value this side did not declare, or one not
    /// in its format) fails only the call it came in.
    ///
    /// A value error does not stop the decode: every reference in the value
    /// is still imported, so dropping what was decoded releases each one
    /// on the far end, as for a value taken.
    fn decode(&self, value: WireValue) -> Reply {
        let refused = value.tag().and_then(|tag| {
            let capability = format!("value-{tag}");
            (!self.declares(&capability)).then(|| {
                Error::value(format!(
                    "received a {tag} value, which this side does not take \
                     (it did not declare the capability {capability})"
                ))
            })
        });
        let value = match (refused, value) {
            // Their entries are still read, for the references in them.
            (Some(error), WireValue::Map(entries)) => {
                self.decode_each(entries.into_iter().flat_map(|(key, value)| [key, value]))?;
                return Err(error);
            }
            (Some(error), WireValue::Set(elements)) => {
                self.decode_each(elements)?;
                return Err(error);
            }
            (Some(error), _) => return Err(error),
            (None, value) => value,
        };
        let value = match decode_text(value) {
            Ok(decoded) => return decoded,
            Err(value) => value,
        };
        Ok(match value {
            WireValue::Instant(_)
            | WireValue::DateTime(_)
            | WireValue::Date(_)
            | WireValue::Time(_)
            | WireValue::Bytes(_)
            | WireValue::BigInt(_)
            | WireValue::Decimal(_)
            | WireValue::Uuid(_) => unreachable!("decode_text decodes the tagged texts"),
            WireValue::Map(entries) => {
                let mut decoded = self
                    .decode_each(entries.into_iter().flat_map(|(key, value)| [key, value]))?
                    .into_iter();
                let mut entries = Vec::new();
                while let (Some(key), Some(value)) = (decoded.next(), decoded.next()) {
                    // Undefined is null in data (design V10).
                    let value = match value {
                        Value::Undefined => Value::Data(Json::Null),
                        value => value,
                    };
                    entries.push((key, value));
                }
                check_keys(entries.iter().map(|(key, _)| key), "map key")?;
                Value::Map(entries)
            }
            WireValue::Set(elements) => {
                let elements = self.decode_each(elements)?;
                check_keys(&elements, "set element")?;
                Value::Set(elements)
            }
            WireValue::Undefined => Value::Undefined,
            WireValue::Data(value) => Value::Data(value),
            // Undefined is null at any depth, also from an older far end
            // that sent it (#687 §七); `decode_args` keeps whole arguments.
            WireValue::List(values) => Value::List(nulls(self.decode_each(values)?)),
            // A Rust callee is cancelled by its future being dropped, once
            // the caller gives the call up and releases its result; the
            // signal itself only marks the call as cancellable.
            WireValue::Signal => Value::Signal,
            WireValue::Record(fields) => {
                let (keys, values): (Vec<_>, Vec<_>) = fields.into_iter().unzip();
                Value::Record(
                    keys.into_iter()
                        .zip(nulls(self.decode_each(values)?))
                        .collect(),
                )
            }
            // Every runtime checks an origin entry when it takes a
            // reference (#637): a session tag, then an endpoint and a
            // number. A malformed one is a protocol error, as in the
            // runtimes.
            WireValue::Reference { origin, .. }
                if !origin.iter().all(|entry| origin_entry(entry)) =>
            {
                return Err(transport("invalid reference"))
            }
            WireValue::Reference {
                id,
                home: true,
                kind,
                origin: _,
            } => {
                let object = self.export(id)?;
                if object.kind() != kind {
                    return Err(transport("reference kind mismatch"));
                }
                // A relay coming home is the reference it forwards to, so
                // Rust code compares it equal to the import it sent.
                match &object.body {
                    Body::Relay(import) => {
                        Value::Reference(Reference(ReferenceInner::Remote(import.clone())))
                    }
                    _ => Value::Reference(Reference(ReferenceInner::Local(object))),
                }
            }
            WireValue::Reference {
                id,
                home: false,
                kind,
                origin,
            } => {
                if id == 0 || id > 9_007_199_254_740_991 {
                    return Err(transport("invalid reference identity"));
                }
                // Only look up and insert under the lock. The import found
                // may become the last holder while it is checked, and
                // dropping the last one takes this lock (`impl Drop for
                // Import`), so every early return happens after unlocking.
                let mut imports = self.0.imports.lock().unwrap();
                let existing = imports.get(&id).and_then(Weak::upgrade);
                #[cfg(test)]
                tests::hooks::after_import_upgrade(&self.0);
                let import = match existing {
                    Some(import) => {
                        drop(imports);
                        if import.kind != kind || import.origin != origin {
                            return Err(transport("reference kind mismatch"));
                        }
                        let mut grants = import.grants.lock().unwrap();
                        *grants = grants
                            .checked_add(1)
                            .ok_or_else(|| transport("import grant overflow"))?;
                        drop(grants);
                        import
                    }
                    None => {
                        let import = Arc::new(Import {
                            peer: Arc::downgrade(&self.0),
                            id,
                            kind,
                            grants: SeamMutex::new(1),
                            origin,
                            source: self.far_name(),
                            end: self.0.end.clone(),
                        });
                        imports.insert(id, Arc::downgrade(&import));
                        drop(imports);
                        import
                    }
                };
                Value::Reference(Reference(ReferenceInner::Remote(import)))
            }
        })
    }
    /// The waiter for a reply, `None` for a late reply to a cancelled call.
    /// The far end's call id prefix; empty (matching nothing a valid far
    /// end sends) before it greeted.
    fn remote_prefix(&self) -> &str {
        self.0.remote_prefix.get().map_or("\0", String::as_str)
    }
    /// Check the far end's handshake against this side's endpoint.
    fn greet(
        &self,
        version: u32,
        endpoint: Option<String>,
        implementation: Option<Implementation>,
        capabilities: Option<Vec<String>>,
    ) -> Result<(), Error> {
        let incompatible = |reason: String| Error::Handshake(Handshake::Incompatible(reason));
        let local = &self.0.endpoint;
        if version != crate::session::ENDPOINT_PROTOCOL {
            return Err(incompatible(version_mismatch(
                version,
                crate::session::ENDPOINT_PROTOCOL,
                implementation.as_ref(),
            )));
        }
        let endpoint = endpoint
            .ok_or_else(|| incompatible("the far end named no endpoint".into()))
            .and_then(|endpoint| {
                PeerId::new(endpoint).map_err(|error| incompatible(error.to_string()))
            })?;
        if let Some(expected) = &local.expected {
            if expected != &endpoint {
                return Err(Error::Handshake(Handshake::IdentityMismatch(format!(
                    "the far end greeted as {endpoint}, but {expected} is the expected endpoint"
                ))));
            }
        }
        if endpoint == local.local {
            return Err(Error::Handshake(Handshake::IdentityMismatch(format!(
                "the far end greeted as this endpoint ({endpoint})"
            ))));
        }
        let capabilities = capabilities.unwrap_or_default();
        let _ = self.0.remote_prefix.set(format!("{endpoint}:"));
        let _ = self.0.greeting.set(Greeting {
            endpoint,
            implementation,
            capabilities,
        });
        self.record_profile();
        Ok(())
    }
    fn reply_target(&self, id: &str) -> Result<Option<Waiting>, Error> {
        // On the reader thread, before any later frame of this session is
        // read: the order the wait-cycle check relies on.
        waits::returned(&self.0.tag, id);
        let mut calls = self.0.calls.lock().unwrap();
        if let Some(waiting) = calls.waiting.remove(id) {
            return Ok(Some(waiting));
        }
        if calls.cancelled.remove(id) {
            calls.orphans += 1;
            return Ok(None);
        }
        Err(transport("response for unknown call"))
    }
    fn export(&self, id: u64) -> Result<Arc<Object>, Error> {
        self.0
            .exports
            .lock()
            .unwrap()
            .entries
            .get(&id)
            .map(|e| e.object.clone())
            .ok_or_else(|| transport("unknown or released reference"))
    }
    /// A frame nested deeper than [`MAX_FRAME_DEPTH`], from a far end that
    /// does not keep values within [`MAX_DEPTH`]: its call fails, a call to
    /// this side with a throw and a reply by failing the call waiting for it;
    /// the session goes on. References it carries are not read, so they stay
    /// granted until the session ends. A frame that names no call ends the
    /// session.
    fn too_deep(&self, text: &[u8]) -> Result<(), Error> {
        #[derive(serde::Deserialize)]
        struct Head {
            op: String,
            #[serde(default)]
            id: Option<String>,
        }
        let message = format!(
            "frame nested deeper than {MAX_FRAME_DEPTH} levels: a value crossing a session \
             may nest at most {MAX_DEPTH} levels"
        );
        // serde_json skips the fields not named here without recursing.
        let head = serde_json::from_slice::<Head>(text).ok();
        match head {
            Some(Head { op, id: Some(id) }) if op == "return" || op == "throw" => {
                if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
                    return Err(transport("request before protocol handshake"));
                }
                if let Some(waiting) = self.reply_target(&id)? {
                    finish(
                        waiting,
                        Err(Error::Value {
                            message,
                            reason: None,
                        }),
                    );
                }
                Ok(())
            }
            Some(Head { op, id: Some(id) })
                if matches!(op.as_str(), "invoke" | "call" | "get" | "await")
                    && matches!(*self.0.ready.borrow(), Some(Ok(())))
                    && id.starts_with(self.remote_prefix()) =>
            {
                let _ = self.write(Frame::Throw {
                    id,
                    error: Error::value(message).into(),
                });
                Ok(())
            }
            _ => Err(Error::Transport(message)),
        }
    }
    /// The arguments of the far end's call `id`; `None` when they hold a
    /// value this side does not take (one it did not declare, or not in
    /// its format): that call fails with a throw saying why, and the
    /// session goes on.
    fn decode_args(&self, id: &str, args: WireValue) -> Result<Option<Value>, Error> {
        // Each argument decoded alone: an undefined one stays undefined
        // ("not given"), unlike one inside a value.
        let decoded = match args {
            WireValue::List(items) => self.decode_each(items).map(Value::List),
            args => self.decode(args),
        };
        match decoded {
            Ok(args) => Ok(Some(args)),
            Err(error @ Error::Value { .. }) => {
                if !id.starts_with(self.remote_prefix()) {
                    return Err(transport("invalid invocation identity/path"));
                }
                // Refused, it is still a call: its id is taken as a
                // completed call's is, so sending it again does not run it.
                {
                    let mut calls = self.0.calls.lock().unwrap();
                    if let Some(error) = &calls.closed {
                        return Err(error.clone());
                    }
                    calls.admit(id.strip_prefix(self.remote_prefix()))?;
                }
                let _ = self.write(Frame::Throw {
                    id: id.to_owned(),
                    error: error.into(),
                });
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
    /// Unknown fields are not a session error (#635): a call frame fails only
    /// its own call, a greeting fails the handshake, and `release`/`cancel`
    /// ignore the extras. Returns whether the frame was handled here.
    fn reject_unknown_fields(&self, frame: &Frame, ignored: &[String]) -> Result<bool, Error> {
        if ignored.is_empty() {
            return Ok(false);
        }
        let op = frame_op(frame);
        match frame {
            Frame::Hello { .. } => Err(Error::Handshake(Handshake::Incompatible(format!(
                "unknown field {} in hello",
                quoted_fields(ignored)
            )))),
            Frame::Release { .. } | Frame::Cancel { .. } | Frame::Ack { .. } => Ok(false),
            Frame::Invoke { id, .. }
            | Frame::Call { id, .. }
            | Frame::Get { id, .. }
            | Frame::Await { id, .. } => {
                if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
                    return Err(transport("request before protocol handshake"));
                }
                if !id.starts_with(self.remote_prefix()) {
                    return Err(transport("invalid invocation identity/path"));
                }
                // The id is taken as a completed call's is, so a repeat does
                // not run it later.
                {
                    let mut calls = self.0.calls.lock().unwrap();
                    if let Some(error) = &calls.closed {
                        return Err(error.clone());
                    }
                    calls.admit(id.strip_prefix(self.remote_prefix()))?;
                }
                let _ = self.write(Frame::Throw {
                    id: id.clone(),
                    error: bad_frame(op, ignored).into(),
                });
                Ok(true)
            }
            Frame::Return { id, .. } | Frame::Throw { id, .. } => {
                if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
                    return Err(transport("request before protocol handshake"));
                }
                if let Some(waiting) = self.reply_target(id)? {
                    finish(waiting, Err(bad_frame(op, ignored)));
                }
                Ok(true)
            }
        }
    }
    /// The far end's `chunk` (#1361): buffer it, and give back a frame's
    /// bytes once its transfer is complete. A `chunk` before the greeting,
    /// from a far end that did not declare `chunked`, out of its transfer's
    /// order, or past the reassembly cap ends the session: a chunk belongs
    /// to no call, so there is nothing smaller to fail.
    fn accept_chunk(&self, chunk: Chunk) -> Result<Option<Vec<u8>>, Error> {
        if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
            return Err(transport("request before protocol handshake"));
        }
        if !self.supports(chunks::CHUNKED) {
            return Err(transport(
                "chunk frame from a far end that did not declare chunked",
            ));
        }
        self.0.reassembly.lock().unwrap().accept(chunk)
    }
    fn receive(&self, frame: Frame) -> Result<(), Error> {
        if let Some(error) = &self.0.calls.lock().unwrap().closed {
            return Err(error.clone());
        }
        if let Frame::Hello {
            version,
            endpoint,
            implementation,
            capabilities,
        } = frame
        {
            if self.0.ready.borrow().is_some() {
                return Err(transport("duplicate protocol handshake"));
            }
            self.greet(version, endpoint, implementation, capabilities)?;
            self.0.ready.send_replace(Some(Ok(())));
            return Ok(());
        }
        if !matches!(*self.0.ready.borrow(), Some(Ok(()))) {
            return Err(transport("request before protocol handshake"));
        }
        let (id, mut path, call, sync, awaited) = match frame {
            Frame::Return { id, value } => {
                // Decode first: a discarded late reply still releases the
                // references it granted when its values drop. A value this
                // side cannot take fails the call waiting for it.
                let value = match self.decode(value) {
                    Err(error @ Error::Value { .. }) => Err(error),
                    value => Ok(value?),
                };
                if let Some(waiting) = self.reply_target(&id)? {
                    finish(waiting, value);
                }
                return Ok(());
            }
            Frame::Throw { id, error } => {
                if let Some(waiting) = self.reply_target(&id)? {
                    finish(waiting, Err(error.into()));
                }
                return Ok(());
            }
            Frame::Ack { id } => {
                // The callee resolved the cancel and will answer no more. An
                // `ack` for a call whose entry is gone is the ack crossing the
                // reply it was meant to resolve: read and ignored (#1099).
                let mut calls = self.0.calls.lock().unwrap();
                calls.cancelled.remove(&id);
                return Ok(());
            }
            Frame::Cancel { id } => {
                // Stop awaiting on the caller's behalf; queued work is dropped.
                // An `emit` dispatch that was admitted keeps its turn (events
                // protocol §5.7): its caller gave up, the listeners still hear
                // it, and its reply is dropped. A synchronous call already
                // running completes, and its result is dropped: whichever the
                // call, the callee acknowledges and answers no more (#1099).
                let (awaiting, incoming, known, answered) = {
                    let mut calls = self.0.calls.lock().unwrap();
                    let already = calls.suppressed.contains(&id);
                    let kept = calls.incoming.get(&id).is_some_and(Incoming::is_emit);
                    let incoming = if kept {
                        None
                    } else {
                        calls.incoming.remove(&id)
                    };
                    let awaiting = calls.awaiting.remove(&id);
                    let running = calls.running.contains(&id);
                    if awaiting.is_some() {
                        // The await's task is cancelled by dropping its
                        // `Awaiting`: no reply will come to drop.
                        calls.running.remove(&id);
                    }
                    if kept || (running && awaiting.is_none()) {
                        calls.suppressed.insert(id.clone());
                    }
                    let known =
                        !already && (kept || running || incoming.is_some() || awaiting.is_some());
                    // A call dropped here is answered now; one still running
                    // keeps its mark until it finishes (its reply is dropped,
                    // and `respond_to` answers then), so a forward it makes
                    // after the cancel is still a hop in this chain.
                    let answered = incoming.is_some() || awaiting.is_some();
                    (awaiting, incoming, known, answered)
                };
                drop((awaiting, incoming));
                // The caller no longer waits for it. The `ack` (when one is
                // owed) and the record of the answer are made under the
                // queue's lock, which `close` takes before it records the
                // session's end: the model sees this answer before the end,
                // and never an answer whose `ack` did not go out (#1460).
                if answered && !known {
                    // Nothing is sent for a call no `ack` resolves: its mark
                    // goes without an answer being recorded.
                    waits::dropped(&self.0.tag, &id);
                } else if known {
                    let mut queued = self.0.outbound.queued.lock().unwrap();
                    if let Err(error) =
                        self.write_locked(&mut queued, Frame::Ack { id: id.clone() })
                    {
                        // No `ack` went out, so nothing is answered here; the
                        // session ends, and its end takes the mark with it.
                        drop(queued);
                        self.close(error);
                        return Ok(());
                    }
                    if answered {
                        waits::answered(&self.0.tag, &id);
                    }
                }
                return Ok(());
            }
            Frame::Release { reference, count } => {
                let removed = {
                    let mut exports = self.0.exports.lock().unwrap();
                    let entry = exports
                        .entries
                        .get_mut(&reference)
                        .ok_or_else(|| transport("release of unknown reference"))?;
                    if count == 0 || count > entry.grants {
                        return Err(transport("invalid reference release count"));
                    }
                    entry.grants -= count;
                    if entry.grants == 0 {
                        exports.remove(reference)
                    } else {
                        None
                    }
                };
                // Outside the lock: a dropped relay may release its import,
                // which writes to the other session.
                drop(removed);
                return Ok(());
            }
            Frame::Invoke {
                id,
                path,
                target,
                method,
                args,
                sync,
                awaited,
            } => {
                let Some(args) = self.decode_args(&id, args)? else {
                    return Ok(());
                };
                (
                    id,
                    path,
                    Accepted::Invoke(target, method, args),
                    sync,
                    awaited,
                )
            }
            // Rust exports objects only as relays of other sessions' objects.
            Frame::Call {
                id,
                path,
                reference,
                method: Some(method),
                args,
                sync,
                awaited,
            } => {
                let object = self.export_object(reference)?;
                let Some(args) = self.decode_args(&id, args)? else {
                    return Ok(());
                };
                (
                    id,
                    path,
                    Accepted::Method(object, method, args),
                    sync,
                    awaited,
                )
            }
            Frame::Get {
                id,
                path,
                reference,
                property,
                sync,
                awaited,
            } => (
                id,
                path,
                Accepted::Get(self.export_object(reference)?, property),
                sync,
                awaited,
            ),
            Frame::Call {
                id,
                path,
                reference,
                method: None,
                args,
                sync,
                awaited,
            } => {
                let object = self.export(reference)?;
                let Some(args) = self.decode_args(&id, args)? else {
                    return Ok(());
                };
                (id, path, Accepted::Call(object, args), sync, awaited)
            }
            Frame::Await {
                id,
                path,
                reference,
                sync,
                awaited,
            } => (
                id,
                path,
                Accepted::Await(self.export(reference)?),
                sync,
                awaited,
            ),
            Frame::Hello { .. } => unreachable!(),
        };
        if !id.starts_with(self.remote_prefix()) || path.contains(&id) {
            return Err(transport("invalid invocation identity/path"));
        }
        path.push(id.clone());
        let business = match &call {
            Accepted::Invoke(target, _, _) => !target.is_empty(),
            Accepted::Call(object, _)
            | Accepted::Await(object)
            | Accepted::Method(object, _, _)
            | Accepted::Get(object, _) => object.business,
        };
        let flight = business.then(|| {
            *self.0.activity.count.lock().unwrap() += 1;
            Flight(self.0.activity.clone())
        });
        let incoming = Incoming {
            id,
            path,
            call,
            awaited,
            _flight: flight,
        };
        let handle = match &incoming.call {
            Accepted::Call(object, _)
            | Accepted::Await(object)
            | Accepted::Method(object, _, _)
            | Accepted::Get(object, _) => object.executor.handle.clone(),
            Accepted::Invoke(..) => self.0.executor.clone(),
        };
        // Event operations run in frame order (events protocol §4.1, §5.5):
        // table changes and emits each in its turn, the rest started in it.
        // `rows.ended` withdraws a row's entries (§7.1), a table change in
        // the same order: an `events.on` before it is applied first, an
        // `events.dispatch` after it no longer reaches the row.
        // Never here: a reader runs no plugin code (a listener, an
        // observer), which could wait for a frame only this reader reads.
        let event_op = match &incoming.call {
            Accepted::Invoke(target, method, _) if target.is_empty() && is_ordered_op(method) => {
                Some(method.clone())
            }
            _ => None,
        };
        let inline = matches!(
            &incoming.call,
            Accepted::Invoke(target, method, args) if target.is_empty() && inline_event_op(method, args)
        );
        let delivery = {
            let mut calls = self.0.calls.lock().unwrap();
            if let Some(error) = &calls.closed {
                return Err(error.clone());
            }
            // Its caller waits for it synchronously: what it forwards to
            // another session is checked for wait cycles. Marked before
            // anything can run or answer it, and under this session's lock:
            // a session that ends records `ended` under the same lock (and
            // drops its marks there), so the model never has a mark of a
            // session that already ended (#1460). A call refused below closes
            // the session, which drops the mark.
            if sync {
                waits::marked(&self.0.tag, &incoming.id);
            }
            calls.admit(incoming.id.strip_prefix(self.remote_prefix()))?;
            let waiter = incoming
                .path
                .iter()
                .rev()
                .find_map(|id| match calls.waiting.get(id) {
                    Some(Waiting::Sync { sender, .. }) => Some(sender.clone()),
                    _ => None,
                })
                .or_else(|| {
                    calls.waiting.values().find_map(|waiting| match waiting {
                        Waiting::Sync { sender, origins }
                            if origins.iter().any(|id| incoming.path.contains(id)) =>
                        {
                            Some(sender.clone())
                        }
                        _ => None,
                    })
                });
            if let Some(waiter) = waiter {
                Ok((waiter, incoming))
            } else {
                let id = incoming.id.clone();
                calls.incoming.insert(id.clone(), incoming);
                Err(id)
            }
        };
        if let (Err(id), true) = (&delivery, event_op.is_some()) {
            self.run_ordered(id.clone(), inline);
        } else if let Err(id) = delivery {
            let peer = self.clone();
            handle.spawn(async move {
                let incoming = peer.0.calls.lock().unwrap().incoming.remove(&id);
                if let Some(incoming) = incoming {
                    peer.execute(incoming, false);
                }
            });
        } else if let Ok((waiter, incoming)) = delivery {
            // A dropped receiver may release imported arguments. Do not run
            // their destructors (and protocol writes) under the calls lock.
            waiter.send(Message::Invoke(incoming)).map_err(transport)?;
        }
        Ok(())
    }
    /// Queue the admitted event operation `id` behind the session's others;
    /// the session's ordered task takes it in its turn.
    fn run_ordered(&self, id: String, inline: bool) {
        {
            let mut ordered = self.0.ordered.lock().unwrap();
            ordered.queue.push_back((id, inline));
            if ordered.busy {
                return;
            }
            ordered.busy = true;
        }
        let peer = self.clone();
        self.0.executor.spawn(async move { peer.drain_ordered() });
    }
    /// The session's ordered task: each queued event operation in arrival
    /// order, run (`inline`) or started as a task, until none is left.
    fn drain_ordered(&self) {
        loop {
            let (id, inline) = {
                let mut ordered = self.0.ordered.lock().unwrap();
                match ordered.queue.pop_front() {
                    Some(next) => next,
                    None => {
                        ordered.busy = false;
                        // Nothing is left of what was received so far, so
                        // those waiting for it go on (`settled`).
                        let waiting = std::mem::take(&mut ordered.watchers);
                        drop(ordered);
                        for watcher in waiting {
                            let _ = watcher.send(());
                        }
                        return;
                    }
                }
            };
            if inline {
                let incoming = self.0.calls.lock().unwrap().incoming.remove(&id);
                if let Some(incoming) = incoming {
                    self.execute(incoming, false);
                }
            } else {
                let peer = self.clone();
                self.0.executor.spawn(async move {
                    let incoming = peer.0.calls.lock().unwrap().incoming.remove(&id);
                    if let Some(incoming) = incoming {
                        peer.execute(incoming, false);
                    }
                });
            }
        }
    }
    fn execute(&self, incoming: Incoming, sync: bool) {
        {
            let mut calls = self.0.calls.lock().unwrap();
            if calls.closed.is_some() {
                return;
            }
            // A cancel that arrives from now on finds this call running: it
            // drops the reply this execution would write (#1099).
            calls.running.insert(incoming.id.clone());
        }
        let Incoming {
            id,
            path,
            call,
            awaited,
            _flight,
        } = incoming;
        let _path = PathGuard::enter(path.clone());
        // What this call's caller waits for: a forward made here says it on
        // its frame (SESS-83), so a call nobody waits for is no wait edge.
        let _awaited = AwaitedGuard::enter(awaited);
        let call = match call {
            Accepted::Call(object, args) if matches!(object.body, Body::Relay(_)) => {
                return self.relay(id, path, object, Relayed::Call(None, args), sync, _flight);
            }
            Accepted::Await(object) if matches!(object.body, Body::Relay(_)) => {
                return self.relay(id, path, object, Relayed::Await, sync, _flight);
            }
            Accepted::Method(object, method, args) => {
                return self.relay(
                    id,
                    path,
                    object,
                    Relayed::Call(Some(method), args),
                    sync,
                    _flight,
                );
            }
            Accepted::Get(object, property) => {
                return self.relay(id, path, object, Relayed::Get(property), sync, _flight);
            }
            call => call,
        };
        match call {
            Accepted::Method(..) | Accepted::Get(..) => unreachable!("objects are relays"),
            Accepted::Await(object) => {
                // Check on the pumping thread before handing the async waiter
                // to the executor that might itself be blocked by this stack.
                if sync && object.executor.blocked_here() {
                    let call = object.result_of();
                    // Awaited by this session: run on its behalf.
                    let result = {
                        let _caller = CallerGuard::enter(self.clone());
                        object.ready_on_blocked_executor()
                    };
                    self.respond_to(id, result, call.as_deref());
                    drop(_flight);
                    return;
                }
                let (cancel, cancelled) = oneshot::channel();
                {
                    let mut calls = self.0.calls.lock().unwrap();
                    if calls.closed.is_some() {
                        return;
                    }
                    calls.awaiting.insert(
                        id.clone(),
                        Awaiting {
                            object: object.clone(),
                            path: path.clone(),
                            _cancel: cancel,
                        },
                    );
                }
                let peer = self.clone();
                object
                    .executor
                    .handle
                    .clone()
                    .spawn(ASYNC_PATH.scope(path.clone(), async move {
                        tokio::select! {
                            result = object.wait(false, path, Some(peer.clone())) => peer.finish_await(id, result),
                            _ = cancelled => {},
                        }
                        drop(_flight);
                    }));
            }
            Accepted::Call(object, args) => {
                // A function this side exported, called by this session: code
                // in it that calls another session forwards from this one.
                // It names no calling row: only a call to a host service a
                // row leased does (`caller_row`).
                let previous = CALLER.with(|caller| caller.replace(Some(self.clone())));
                let result = crate::session::with_caller_row(None, || object.call(args));
                CALLER.with(|caller| caller.replace(previous));
                self.respond_to(id, result, Some("a function"));
                drop(_flight);
            }
            Accepted::Invoke(target, method, args) => {
                let previous = CALLER.with(|caller| caller.replace(Some(self.clone())));
                let sequence = id
                    .strip_prefix(self.remote_prefix())
                    .and_then(|n| n.parse::<u64>().ok());
                let invoking = sequence.map(|n| (self.0.tag.clone(), n));
                let outer = INVOKING.with(|cell| cell.replace(invoking));
                let event_op = target.is_empty() && method.starts_with("events.");
                // An `emit` dispatch is answered once its calls started
                // (events protocol §5.5): with a plain value, never a future
                // the emitter would have to await.
                let emit =
                    event_op && method == "events.dispatch" && inline_event_op(&method, &args);
                let result = crate::session::with_caller_row(None, || {
                    protected(|| self.0.dispatch.invoke(self, &target, &method, args))
                });
                INVOKING.with(|cell| cell.replace(outer));
                CALLER.with(|caller| caller.replace(previous));
                // What it returned, or a future of it, is of this call: a
                // result that cannot be sent says so.
                let call = crossing::invocation(&target, &method);
                if let Ok(Value::Reference(Reference(ReferenceInner::Local(object)))) = &result {
                    if let Body::Future(state) = &object.body {
                        let _ = state.call.set(call.clone());
                    }
                }
                if let (true, Ok(Value::Reference(reference))) = (emit, &result) {
                    if reference.is_future() {
                        let future = result.unwrap();
                        let peer = self.clone();
                        self.0.executor.spawn(async move {
                            let settled = settle(future).await;
                            peer.respond_to(id, settled, Some(&call));
                            drop(_flight);
                        });
                        return;
                    }
                }
                self.respond_to(id, result, Some(&call));
                drop(_flight);
            }
        }
    }
    fn finish_await(&self, id: String, result: Reply) {
        let awaiting = self.0.calls.lock().unwrap().awaiting.remove(&id);
        if let Some(awaiting) = awaiting {
            self.respond_to(id, result, awaiting.object.result_of().as_deref());
        }
    }
    fn respond(&self, id: String, result: Reply) {
        self.respond_to(id, result, None);
    }
    /// Answer the far end's call `id`, a call of `call` when it is known
    /// (for messages). A result that cannot be sent (a value the far end
    /// does not take, a message over the channel's limit) is answered with
    /// an error saying why instead (#675).
    fn respond_to(&self, id: String, result: Reply, call: Option<&str>) {
        // A call a cancel resolved while it ran is answered by the `ack`
        // already written: its result is dropped here, which releases what
        // the result held, and no reply follows (#1099). The wait table's
        // mark goes with it, but an answer nobody receives is not recorded
        // as one (#1460).
        {
            let mut calls = self.0.calls.lock().unwrap();
            let suppressed = calls.suppressed.remove(&id);
            calls.running.remove(&id);
            if suppressed {
                waits::dropped(&self.0.tag, &id);
                return;
            }
        }
        let result = {
            let mut queued = self.0.outbound.queued.lock().unwrap();
            // The session ended before the answer was encoded: nothing can
            // be written, and a reference the answer grants would be put
            // back in the export table the ended session cleared. The
            // answer's future holds the connection that made it, so that
            // entry would keep the session alive for good (#1216).
            if self.0.calls.lock().unwrap().closed.is_some() {
                // No answer is sent, so none is recorded; the session's end
                // cleared its marks (#1460).
                waits::dropped(&self.0.tag, &id);
                return;
            }
            let (frame, mut grants) = match &result {
                Ok(value) => match self.encode_granting(value, MAX_DEPTH) {
                    Ok((value, grants)) => (
                        Frame::Return {
                            id: id.clone(),
                            value,
                        },
                        grants,
                    ),
                    Err(error) => (
                        Frame::Throw {
                            id: id.clone(),
                            error: crossing::of_result(error, call).into(),
                        },
                        Vec::new(),
                    ),
                },
                Err(error) => (
                    Frame::Throw {
                        id: id.clone(),
                        error: error.clone().into(),
                    },
                    Vec::new(),
                ),
            };
            let what = match (&frame, &result) {
                (Frame::Return { .. }, _) => "the result".to_owned(),
                (_, Err(Error::Remote { name, .. })) => format!("the error {name}"),
                _ => "the error".to_owned(),
            };
            let described = || match call {
                Some(call) => format!("{call}: {what} cannot be sent"),
                None => format!("{what} cannot be sent"),
            };
            let bytes = match self.serialized(&frame, self.send_limit(), &described) {
                Ok(bytes) => Ok(bytes),
                Err(error) => {
                    self.ungrant(std::mem::take(&mut grants));
                    serde_json::to_vec(&Frame::Throw {
                        id: id.clone(),
                        error: error.into(),
                    })
                    .map_err(transport)
                }
            };
            match bytes {
                Ok(bytes) => match self.write_bytes_locked(&mut queued, bytes) {
                    Ok(()) => {
                        // Recorded now, under the queue's lock: a session
                        // that ends next (which records `ended` under the
                        // same lock) ends after this answer in the model
                        // too, and an answer dropped above was not recorded
                        // (#1460).
                        waits::answered(&self.0.tag, &id);
                        Ok(())
                    }
                    Err(error) => {
                        // Nothing went out, and the session may have ended
                        // while the answer was encoded: give back what it
                        // granted, or it stays exported for good (#1216).
                        self.ungrant(grants);
                        Err(error)
                    }
                },
                Err(error) => Err(error),
            }
        };
        if let Err(error) = result {
            self.close(error);
        }
    }
}
fn allocate(exports: &mut Exports, object: Arc<Object>) -> Result<u64, Error> {
    exports.next = exports
        .next
        .checked_add(1)
        .filter(|n| *n <= 9_007_199_254_740_991)
        .ok_or_else(|| transport("reference identifiers exhausted"))?;
    let id = exports.next;
    exports.entries.insert(id, Export { object, grants: 0 });
    Ok(id)
}
fn grant(exports: &mut Exports, id: u64, grants: &mut Vec<u64>) -> Result<WireValue, Error> {
    let export = exports.entries.get_mut(&id).unwrap();
    export.grants = export
        .grants
        .checked_add(1)
        .ok_or_else(|| transport("reference grant overflow"))?;
    grants.push(id);
    Ok(WireValue::Reference {
        id,
        kind: export.object.kind(),
        home: false,
        origin: export.object.origin.clone(),
    })
}
fn finish(waiting: Waiting, result: Reply) {
    match waiting {
        Waiting::Sync { sender, .. } => {
            let _ = sender.send(Message::Reply(result));
        }
        Waiting::Async { sender, .. } => {
            let _ = sender.send(result);
        }
    }
}
/// How deep a value crossing a session may nest: an array or object (of
/// data, or a list or record holding references) is one level, so a value
/// of 64 nested arrays crosses and one of 65 does not. A call's argument
/// list is not a level: each argument may nest this deep. A value nested
/// deeper fails its own call on the side that sends it (#279).
pub const MAX_DEPTH: usize = 64;

/// How deep a frame this side reads may nest, counting every JSON array
/// and object. Each level of a value takes at most three on the wire (the
/// `{"type":"map","value":[[k, v]]}` wrapper, its array and an entry's
/// pair; a list or record takes two), the frame and argument list three
/// more, and a reference at the bottom three: a value within
/// [`MAX_DEPTH`] stays within `3 * MAX_DEPTH + 6`; the rest is margin. A
/// deeper frame fails its call, or, if no call can be told from it, ends
/// the session.
pub(crate) const MAX_FRAME_DEPTH: usize = 3 * MAX_DEPTH + 16;

/// The reader thread's stack: room for parsing, decoding and dropping a
/// frame [`MAX_FRAME_DEPTH`] deep, whatever `RUST_MIN_STACK` says.
pub(crate) const READER_STACK: usize = 2 << 20;

/// The refusal of a value nested too far. A value that holds itself gets
/// this one on this side: serde's `Serializer` gives no container identity
/// to tell the two apart (see `session::objects::Exact`).
fn too_deep() -> Error {
    Error::why(
        "too-deep",
        format!("the value nests deeper than {MAX_DEPTH} levels"),
    )
}

/// Whether `value` nests at most `levels` arrays and objects deep.
fn fits(value: &Json, levels: usize) -> bool {
    match value {
        Json::Array(items) => levels > 0 && items.iter().all(|item| fits(item, levels - 1)),
        Json::Object(fields) => levels > 0 && fields.values().all(|item| fits(item, levels - 1)),
        _ => true,
    }
}

/// Whether a JSON text nests arrays and objects deeper than `limit`,
/// found without parsing it (so without recursing).
/// A tagged value carried as text (instant, datetime, date, time, bytes,
/// bigint, decimal, uuid) decoded from it: `Ok` with what decoding gave,
/// or the value back when it is of another kind. The fuzz target
/// `session_frame` decodes them with this too (`fuzzing.rs`).
pub(crate) fn decode_text(value: WireValue) -> Result<Reply, WireValue> {
    Ok(match value {
        WireValue::Instant(text) => text.parse().map(Value::Instant),
        WireValue::DateTime(text) => text.parse().map(Value::DateTime),
        WireValue::Date(text) => text.parse().map(Value::Date),
        WireValue::Time(text) => text.parse().map(Value::Time),
        WireValue::Bytes(text) => base64_decode(&text).map(Value::Bytes),
        WireValue::BigInt(text) => text.parse().map(Value::BigInt),
        WireValue::Decimal(text) => text.parse().map(Value::Decimal),
        WireValue::Uuid(text) => text.parse().map(Value::Uuid),
        other => return Err(other),
    })
}

pub(crate) fn deeper_than(text: &[u8], limit: usize) -> bool {
    let (mut depth, mut string, mut escaped) = (0usize, false, false);
    for &byte in text {
        if string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                string = false;
            }
            continue;
        }
        match byte {
            b'"' => string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// The wire name of a frame, for an error that names what the far end sent.
fn frame_op(frame: &Frame) -> &'static str {
    match frame {
        Frame::Hello { .. } => "hello",
        Frame::Invoke { .. } => "invoke",
        Frame::Call { .. } => "call",
        Frame::Get { .. } => "get",
        Frame::Await { .. } => "await",
        Frame::Return { .. } => "return",
        Frame::Throw { .. } => "throw",
        Frame::Release { .. } => "release",
        Frame::Cancel { .. } => "cancel",
        Frame::Ack { .. } => "ack",
    }
}

fn quoted_fields(fields: &[String]) -> String {
    fields
        .iter()
        .map(|field| format!("\"{field}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The error a call gets when its frame carried a field this side does not
/// know (#635): code `bad-frame`, data `{op, fields}`.
fn bad_frame(op: &str, fields: &[String]) -> Error {
    crate::exports::failure(
        "BindingError",
        "bad-frame",
        format!("unknown field {} in {op}", quoted_fields(fields)),
        Some(serde_json::json!({ "op": op, "fields": fields })),
    )
}

/// A decoded frame and the field paths it did not know (#635). The caller
/// decides the scope: a call frame fails only its call, a greeting fails the
/// handshake, `release`/`cancel` ignore the extras.
pub(crate) struct ParsedFrame {
    pub frame: Frame,
    pub ignored: Vec<String>,
}

/// Parse a frame, nested at most [`MAX_FRAME_DEPTH`] deep (checked before),
/// past serde_json's own limit of 128. The JSON is read once into a value so
/// unknown fields can be found without denying the whole frame (#635); the
/// frame is then decoded from that value.
/// [`parse_json`] and [`frame_from`] together: a frame from its bytes. Read by
/// the tests and by the fuzz targets (`src/fuzzing.rs`), not by a session.
#[cfg(any(test, fuzzing))]
pub(crate) fn parse_frame(text: &[u8]) -> Result<ParsedFrame, Error> {
    let value = parse_json(text)?;
    frame_from(text, &value)
}

/// The frame `text` holds as JSON, past serde_json's nesting limit of 128
/// (the caller checked [`MAX_FRAME_DEPTH`] first). A reader that must look at
/// the `op` before decoding the frame reads it once here (#1361).
pub(crate) fn parse_json(text: &[u8]) -> Result<Json, Error> {
    use serde::Deserialize;
    let mut deserializer = serde_json::Deserializer::from_slice(text);
    deserializer.disable_recursion_limit();
    let value = Json::deserialize(&mut deserializer).map_err(transport)?;
    deserializer.end().map_err(transport)?;
    Ok(value)
}

/// The frame `text` holds, decoded from its parsed `value`.
pub(crate) fn frame_from(text: &[u8], value: &Json) -> Result<ParsedFrame, Error> {
    use serde::Deserialize;
    let ignored = unknown_fields(value);
    let mut deserializer = serde_json::Deserializer::from_slice(text);
    deserializer.disable_recursion_limit();
    let frame = Frame::deserialize(&mut deserializer).map_err(transport)?;
    deserializer.end().map_err(transport)?;
    Ok(ParsedFrame { frame, ignored })
}

/// The field paths a frame carries beyond the ones its `op` defines. `data`
/// values and error graphs are arbitrary JSON and are not inspected.
fn unknown_fields(value: &Json) -> Vec<String> {
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let op = object.get("op").and_then(Json::as_str).unwrap_or("");
    let allowed: &[&str] = match op {
        "hello" => &[
            "op",
            "version",
            "endpoint",
            "implementation",
            "capabilities",
        ],
        "invoke" => &[
            "op", "id", "path", "target", "method", "args", "sync", "awaited",
        ],
        "call" => &[
            "op",
            "id",
            "path",
            "reference",
            "method",
            "args",
            "sync",
            "awaited",
        ],
        "get" => &[
            "op",
            "id",
            "path",
            "reference",
            "property",
            "sync",
            "awaited",
        ],
        "await" => &["op", "id", "path", "reference", "sync", "awaited"],
        "return" => &["op", "id", "value"],
        "throw" => &["op", "id", "error"],
        "release" => &["op", "reference", "count"],
        "cancel" => &["op", "id"],
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            out.push(key.clone());
        }
    }
    match op {
        "hello" => {
            if let Some(implementation) = object.get("implementation") {
                unknown_object_fields(
                    implementation,
                    &["name", "version"],
                    "implementation",
                    &mut out,
                );
            }
        }
        "invoke" | "call" | "get" | "await" => {
            if let Some(args) = object.get("args") {
                unknown_value_fields(args, "args", &mut out);
            }
        }
        "return" => {
            if let Some(value) = object.get("value") {
                unknown_value_fields(value, "value", &mut out);
            }
        }
        "throw" => {
            if let Some(error) = object.get("error") {
                unknown_object_fields(error, &["name", "message", "graph"], "error", &mut out);
            }
        }
        _ => {}
    }
    out
}

fn unknown_object_fields(value: &Json, allowed: &[&str], path: &str, out: &mut Vec<String>) {
    let Some(object) = value.as_object() else {
        return;
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            out.push(format!("{path}.{key}"));
        }
    }
}

/// A `WireValue`: `{type, value}`, with further fields only in a reference.
fn unknown_value_fields(value: &Json, path: &str, out: &mut Vec<String>) {
    let Some(object) = value.as_object() else {
        return;
    };
    for key in object.keys() {
        if key != "type" && key != "value" {
            out.push(format!("{path}.{key}"));
        }
    }
    let Some(kind) = object.get("type").and_then(Json::as_str) else {
        return;
    };
    let Some(content) = object.get("value") else {
        return;
    };
    match kind {
        "list" | "set" => {
            if let Some(items) = content.as_array() {
                for (index, item) in items.iter().enumerate() {
                    unknown_value_fields(item, &format!("{path}.value[{index}]"), out);
                }
            }
        }
        "map" => {
            if let Some(pairs) = content.as_array() {
                for (index, pair) in pairs.iter().enumerate() {
                    if let Some(pair) = pair.as_array() {
                        for (part, item) in pair.iter().enumerate() {
                            unknown_value_fields(
                                item,
                                &format!("{path}.value[{index}][{part}]"),
                                out,
                            );
                        }
                    }
                }
            }
        }
        "record" => {
            if let Some(entries) = content.as_object() {
                for (name, item) in entries {
                    unknown_value_fields(item, &format!("{path}.value.{name}"), out);
                }
            }
        }
        "reference" => {
            unknown_object_fields(
                content,
                &["id", "home", "kind", "origin"],
                &format!("{path}.value"),
                out,
            );
        }
        _ => {}
    }
}

fn transport(error: impl std::fmt::Display) -> Error {
    Error::Transport(error.to_string())
}
/// The error a channel failure ends a session with: `"<label>: <reason>"`,
/// or the bare reason for an unlabelled channel.
fn ended(error: ChannelError) -> Error {
    let reason = error.to_string();
    match error {
        ChannelError::Closed { .. } => Error::Transport(reason),
        ChannelError::Rejected { .. } => Error::Handshake(Handshake::IdentityMismatch(reason)),
    }
}

pub(crate) mod crossing;
mod relay;
pub(crate) mod waits;
use relay::Relayed;
/// What the wait table did, for a test to check against the model
/// (`specs/cross-runtime-sync`; feature `testing`).
#[cfg(feature = "testing")]
pub use waits::trace as waits_trace;

// The tests script the far end over a memory channel.
#[cfg(test)]
mod tests;

// The shuttle models (#628): call and reference tables, and close.
#[cfg(all(test, rutis_shuttle))]
mod shuttle_tests;

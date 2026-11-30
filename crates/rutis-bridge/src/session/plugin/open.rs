//! `rutis/sessions.open(far)`: a session for a connection plugin of any language
//! (`docs/design-remote-session-2026-10-28.md` §5.2). The caller hands its
//! end as `far = { send(bytes), close({ kind, reason? }) }` and gets
//! `near = { receive(bytes), end({ kind, reason? }) }`; the session is
//! mounted below the calling row, on a [`Channel`] made of the two.
//!
//! - What the session sends goes to `far.send`, one message at a time, in
//!   order, from a queue of [`CAPACITY`] messages: a full queue blocks the
//!   session's sender, as any channel's does.
//! - What `near.receive` takes waits in a queue of [`CAPACITY`] messages:
//!   its promise settles once the message is queued, so a full queue holds
//!   the caller back.
//! - `open(far, { maxMessage })` declares the most bytes one `far.send`
//!   takes (#1411): the session then chunks a larger frame when both ends
//!   declared `chunked`. Without it the channel has no declared limit.
//! - `far.close` is called once, when the session closes the channel;
//!   `near.end` ends what the session receives (`done`: a normal end,
//!   `replaced`, `rejected`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect};
use rutis::{Ctx, Error as RutisError};
use serde_json::{json, Value as Json};

use crate::channel::{Channel, ChannelError, Close, Closer, Receiver, Sender};
use crate::memory::CAPACITY;
use crate::session::rpc::{settle, Reference, Reply, Value};
use crate::session::{caller_row, chunks, code, host_key, Error, HostDispatch};

use super::{Session, NAME};
use crate::LocalId;

/// The name of the service: under `rutis/`, as rutis's own events are, so
/// that `sessions` stays the host's (#986).
const SERVICE: &str = "rutis/sessions";

/// The root plugin serving `rutis/sessions` ([`Session::service`]).
pub(super) struct Sessions;

impl DynPlugin for Sessions {
    fn platform(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        NAME
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, RutisError>> {
        Box::pin(async move {
            ctx.provide_at(
                host_key(SERVICE),
                Arc::new(Service {
                    tokio: tokio::runtime::Handle::current(),
                }),
            )?;
            Ok(Effect::Done)
        })
    }
}

/// The service `rutis/sessions`.
pub(super) struct Service {
    tokio: tokio::runtime::Handle,
}

impl HostDispatch for Service {
    fn invoke(&self, method: &str, args: Value) -> Reply {
        match method {
            "open" => self.open(args),
            _ => Err(Error::no_method(SERVICE, method, vec!["open"])),
        }
    }

    fn methods(&self) -> Option<Json> {
        Some(json!({ "open": "sync" }))
    }
}

/// A field of a record argument that must be a function.
fn function(
    fields: &mut BTreeMap<String, Value>,
    name: &str,
    of: &str,
) -> Result<Reference, Error> {
    fields
        .remove(name)
        .ok_or_else(|| bad(format!("{of} needs the function {name}")))?
        .reference()
        .map_err(|_| bad(format!("{of}.{name} must be a function")))
}

fn bad(message: String) -> Error {
    Error::binding(code::BAD_ARGUMENT, message, None)
}

/// The name of the optional `sessions.open` option that declares the most
/// bytes one `far.send` takes (#1411).
const MAX_MESSAGE: &str = "maxMessage";

impl Service {
    fn open(&self, args: Value) -> Reply {
        let caller = caller_row().ok_or_else(|| {
            Error::binding(
                code::NOT_DECLARED,
                format!("declare {SERVICE} in inject"),
                Some(json!({ "service": SERVICE })),
            )
        })?;
        let mut given = args.list()?.into_iter();
        // A record of functions (Python), or an object whose methods they
        // are (a plain object from Node).
        let far = match given.next() {
            Some(Value::Record(mut fields)) => {
                if fields.contains_key(MAX_MESSAGE) {
                    return Err(bad(format!(
                        "rutis/sessions.open: maxMessage goes in the second argument, {{ {MAX_MESSAGE} }}"
                    )));
                }
                Far::Functions {
                    send: function(&mut fields, "send", "far")?,
                    close: function(&mut fields, "close", "far")?,
                }
            }
            Some(Value::Reference(object)) if object.is_object() => Far::Object(object),
            _ => return Err(bad("rutis/sessions.open needs far = { send, close }".into())),
        };
        let max_message = channel_limit(given.next(), greeting_min(caller.ctx()))?;
        if given.next().is_some() {
            return Err(bad(
                "rutis/sessions.open takes far = { send, close } and, optionally, { maxMessage }"
                    .into(),
            ));
        }
        let (channel, near) = far_channel(far, self.tokio.clone(), max_message);
        caller.ctx().plugin(Session::new(channel));
        Ok(near)
    }
}

/// The least a declared channel limit may be: the greeting this session
/// sends first (before capability negotiation, so it cannot be chunked) and
/// one `chunk` frame. The greeting is encoded exactly as the session will
/// send it (#1411).
fn greeting_min(ctx: &Ctx) -> usize {
    let Some(local) = ctx.get::<LocalId>() else {
        return chunks::MIN_MESSAGE_LIMIT;
    };
    let greeting = super::greet::session_endpoint(&local.0, None, &[])
        .hello_bytes()
        .len();
    let transfer = format!("{}:1", local.0);
    greeting.max(chunks::min_message_limit(&transfer))
}

/// `rutis/sessions.open`'s optional second argument: `{ maxMessage }`.
/// `None` or `null` leaves the channel without a declared limit, as before
/// (#1411).
fn channel_limit(option: Option<Value>, min: usize) -> Result<Option<usize>, Error> {
    let Some(option) = option else {
        return Ok(None);
    };
    let json = match option {
        Value::Undefined | Value::Data(Json::Null) => return Ok(None),
        option => option
            .json()
            .map_err(|_| bad("rutis/sessions.open options are a record: { maxMessage }".into()))?,
    };
    let Json::Object(mut fields) = json else {
        return Err(bad(
            "rutis/sessions.open options are a record: { maxMessage }".into(),
        ));
    };
    let value = fields.remove(MAX_MESSAGE);
    if let Some(field) = fields.keys().next() {
        return Err(bad(format!(
            "rutis/sessions.open options have no field {field:?}: only maxMessage"
        )));
    }
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(value) => max_message(value, min).map(Some),
    }
}

/// A declared `maxMessage`: a whole number of bytes big enough for the
/// session's greeting and one `chunk` frame; anything else fails the open
/// (#1411).
fn max_message(value: Json, min: usize) -> Result<usize, Error> {
    let Json::Number(number) = value else {
        return Err(bad(
            "rutis/sessions.open maxMessage must be a number of bytes".into(),
        ));
    };
    let Some(bytes) = number.as_u128() else {
        return Err(match number.as_i128() {
            Some(bytes) if bytes < 0 => bad(format!(
                "rutis/sessions.open maxMessage {bytes} must be a positive number of bytes"
            )),
            _ => match number.as_f64() {
                Some(value) if value >= usize::MAX as f64 => too_large(),
                _ => bad("rutis/sessions.open maxMessage must be a whole number of bytes".into()),
            },
        });
    };
    let bytes = usize::try_from(bytes).map_err(|_| too_large())?;
    if bytes < min {
        return Err(too_small(bytes, min));
    }
    Ok(bytes)
}

fn too_large() -> Error {
    bad(format!(
        "rutis/sessions.open maxMessage is too large for this host: at most {} bytes",
        usize::MAX
    ))
}

fn too_small(bytes: impl std::fmt::Display, min: usize) -> Error {
    bad(format!(
        "rutis/sessions.open maxMessage {bytes} is too small: at least {min} bytes, the session's greeting and one chunk frame"
    ))
}

/// The caller's end: its `send` and `close`.
pub(super) enum Far {
    Functions { send: Reference, close: Reference },
    Object(Reference),
}

impl Far {
    async fn call(&self, method: &str, argument: Value) -> Reply {
        let args = Value::List(vec![argument]);
        let reply = match (self, method) {
            (Far::Functions { send, .. }, "send") => send.call_async(args).await?,
            (Far::Functions { close, .. }, _) => close.call_async(args).await?,
            (Far::Object(object), method) => object.call_method_async(method, args).await?,
        };
        settle(reply).await
    }
}

/// A channel whose far end is `far`, and the `near` record that feeds what
/// it receives.
pub(super) fn far_channel(
    far: Far,
    tokio: tokio::runtime::Handle,
    max_message: Option<usize>,
) -> (Channel, Value) {
    let far = Arc::new(far);
    let queue = Arc::new(Queue::default());
    let (sender, outgoing) = std::sync::mpsc::sync_channel::<Vec<u8>>(CAPACITY);
    // One message at a time, in order.
    let draining = tokio.clone();
    let sending = far.clone();
    let receiving = queue.clone();
    let _ = std::thread::Builder::new()
        .name("rutis-sessions-open".into())
        .spawn(move || {
            for message in outgoing {
                let sent = draining.block_on(sending.call("send", Value::Bytes(message)));
                if let Err(error) = sent {
                    // Enqueuing already succeeded. Wake the reader so in-flight
                    // calls also see the disconnect when near.end never comes.
                    receiving.send_failed(error.to_string());
                    return;
                }
            }
        });
    let channel = Channel {
        sender: Box::new(FarSender {
            queue: sender,
            max_message,
        }),
        receiver: Box::new(NearReceiver(queue.clone())),
        closer: Arc::new(FarCloser {
            far,
            closed: AtomicBool::new(false),
            queue: queue.clone(),
            tokio,
        }),
    };
    let receiving = queue.clone();
    let receive = Value::callback(move |args| {
        let message = match args.list()?.into_iter().next() {
            Some(Value::Bytes(message)) => message,
            _ => return Err(bad("near.receive takes the message's bytes".into())),
        };
        let queue = receiving.clone();
        Ok(Value::future(async move {
            queue.receive(message).await;
            Ok(Value::Undefined)
        }))
    });
    let end = Value::callback(move |args| {
        let why = match args.list()?.into_iter().next() {
            Some(why) => why.json()?,
            None => Json::Null,
        };
        let why = match why["kind"].as_str() {
            Some("done") => Close::Done,
            Some("replaced") => Close::Replaced,
            Some("rejected") => {
                Close::Rejected(why["reason"].as_str().unwrap_or_default().to_owned())
            }
            _ => {
                return Err(bad(
                    "near.end takes { kind: 'done' | 'replaced' | 'rejected', reason? }".into(),
                ))
            }
        };
        queue.end(why);
        Ok(Value::Undefined)
    });
    let near = Value::Record(BTreeMap::from([
        ("receive".to_owned(), receive),
        ("end".to_owned(), end),
    ]));
    (channel, near)
}

struct FarSender {
    queue: std::sync::mpsc::SyncSender<Vec<u8>>,
    /// What `sessions.open` declared `far.send` takes (#1411).
    max_message: Option<usize>,
}

impl Sender for FarSender {
    fn send(&mut self, message: &[u8]) -> Result<(), ChannelError> {
        self.queue
            .send(message.to_vec())
            .map_err(|_| ChannelError::Closed {
                reason: "the far end's send failed".into(),
            })
    }

    fn max_message(&self) -> Option<usize> {
        self.max_message
    }
}

struct FarCloser {
    far: Arc<Far>,
    closed: AtomicBool,
    queue: Arc<Queue>,
    tokio: tokio::runtime::Handle,
}

impl Closer for FarCloser {
    fn close(&self, why: Close) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.queue.close();
        let why = match why {
            Close::Done => json!({ "kind": "done" }),
            Close::Replaced => json!({ "kind": "replaced" }),
            Close::Rejected(reason) => json!({ "kind": "rejected", "reason": reason }),
        };
        let far = self.far.clone();
        self.tokio.spawn(async move {
            let _ = far.call("close", Value::Data(why)).await;
        });
    }
}

struct NearReceiver(Arc<Queue>);

impl Receiver for NearReceiver {
    fn recv(&mut self) -> Result<Option<Vec<u8>>, ChannelError> {
        self.0.recv()
    }
}

/// What `near.receive` takes, until the session reads it.
#[derive(Default)]
pub(super) struct Queue {
    state: Mutex<QueueState>,
    readable: Condvar,
    writable: tokio::sync::Notify,
}

#[derive(Default)]
struct QueueState {
    messages: VecDeque<Vec<u8>>,
    /// How the far end ended (`near.end`).
    end: Option<Result<(), ChannelError>>,
    /// A failed send wakes the reader immediately. Until it reads the error,
    /// a rejection from the peer can still give the session its precise cause.
    send_failure: Option<String>,
    /// Closed here.
    closed: bool,
}

impl Queue {
    /// Queue `message`, waiting while the queue is full. After the end it
    /// is dropped.
    pub(super) async fn receive(&self, message: Vec<u8>) {
        let mut message = Some(message);
        loop {
            let writable = self.writable.notified();
            let mut writable = std::pin::pin!(writable);
            writable.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                if state.closed || state.end.is_some() || state.send_failure.is_some() {
                    return;
                }
                if state.messages.len() < CAPACITY {
                    state.messages.extend(message.take());
                    self.readable.notify_all();
                    return;
                }
            }
            writable.await;
        }
    }

    fn end(&self, why: Close) {
        let mut state = self.state.lock().unwrap();
        let end = match (why, state.send_failure.take()) {
            (Close::Rejected(reason), _) => Err(ChannelError::Rejected { reason }),
            (_, Some(reason)) => Err(ChannelError::Closed { reason }),
            (Close::Done, None) => Ok(()),
            (Close::Replaced, None) => Err(ChannelError::Closed {
                reason: "replaced by a new connection".into(),
            }),
        };
        state.end.get_or_insert(end);
        self.readable.notify_all();
        self.writable.notify_waiters();
    }

    fn send_failed(&self, reason: String) {
        let mut state = self.state.lock().unwrap();
        if state.end.is_none() {
            state.send_failure.get_or_insert(reason);
        }
        self.readable.notify_all();
        self.writable.notify_waiters();
    }

    fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.readable.notify_all();
        self.writable.notify_waiters();
    }

    fn recv(&self) -> Result<Option<Vec<u8>>, ChannelError> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.closed {
                return Err(ChannelError::Closed {
                    reason: "the channel is closed".into(),
                });
            }
            if let Some(message) = state.messages.pop_front() {
                self.writable.notify_waiters();
                return Ok(Some(message));
            }
            if let Some(reason) = state.send_failure.take() {
                state.end = Some(Err(ChannelError::Closed { reason }));
            }
            if let Some(end) = &state.end {
                return end.clone().map(|()| None);
            }
            state = self.readable.wait(state).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use rutis::host::FiberState;
    use rutis_test_support::{eventually, within};

    use super::*;
    use crate::session::{
        call_service, decode_value, with_caller_row, CallerRow, Connection, Dispatch, Endpoint,
        SessionOptions,
    };
    use crate::{LocalId, PeerId};

    /// What `far.send` took in each message: its length and frame `op`.
    type Sent = Arc<Mutex<Vec<(usize, Option<String>)>>>;

    fn callback() -> Reference {
        Value::callback(|_| Ok(Value::Undefined))
            .reference()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_far_send_wakes_the_reader_without_near_end() {
        let send = Value::callback(|_| Err(bad("relay disconnected".into())))
            .reference()
            .unwrap();
        let (mut channel, _near) = far_channel(
            Far::Functions {
                send,
                close: callback(),
            },
            tokio::runtime::Handle::current(),
            None,
        );
        channel.sender.send(b"unload").unwrap();
        let (result, received) = tokio::sync::oneshot::channel();
        let reader = std::thread::spawn(move || {
            let _ = result.send(channel.receiver.recv());
        });
        let received = tokio::time::timeout(Duration::from_secs(5), received).await;
        channel.closer.close(Close::Done);
        reader.join().unwrap();
        assert!(
            matches!(received.unwrap().unwrap(), Err(ChannelError::Closed { reason })
            if reason.contains("relay disconnected"))
        );
    }

    #[test]
    fn peer_rejection_wins_until_the_send_failure_has_been_read() {
        for rejected_first in [false, true] {
            let queue = Queue::default();
            if rejected_first {
                queue.end(Close::Rejected("bad token".into()));
            }
            queue.send_failed("disconnected".into());
            if !rejected_first {
                queue.end(Close::Rejected("bad token".into()));
            }
            assert_eq!(
                queue.recv(),
                Err(ChannelError::Rejected {
                    reason: "bad token".into()
                })
            );
        }

        let queue = Queue::default();
        queue.send_failed("disconnected".into());
        let observed = queue.recv();
        assert!(matches!(observed, Err(ChannelError::Closed { .. })));
        queue.end(Close::Rejected("late".into()));
        assert_eq!(queue.recv(), observed);
    }

    #[test]
    fn a_declared_channel_limit_is_a_whole_number_of_bytes_a_chunk_frame_fits() {
        let min = chunks::MIN_MESSAGE_LIMIT;
        let limit = |value: Json| channel_limit(Some(Value::Data(value)), min);
        assert_eq!(channel_limit(None, min).unwrap(), None);
        assert_eq!(
            channel_limit(Some(Value::Data(Json::Null)), min).unwrap(),
            None
        );
        assert_eq!(limit(json!({})).unwrap(), None);
        assert_eq!(limit(json!({ "maxMessage": null })).unwrap(), None);
        assert_eq!(
            limit(json!({ "maxMessage": 16 << 20 })).unwrap(),
            Some(16 << 20)
        );
        assert_eq!(limit(json!({ "maxMessage": 260 })).unwrap(), Some(260));
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            limit(json!({ "maxMessage": u64::MAX })).unwrap(),
            Some(usize::MAX)
        );

        let refused = |value: Json| {
            channel_limit(Some(Value::Data(value)), min)
                .unwrap_err()
                .to_string()
        };
        let error = channel_limit(Some(Value::Data(json!({ "maxMessage": 0 }))), min).unwrap_err();
        assert_eq!(error.code(), Some(code::BAD_ARGUMENT));
        assert_eq!(
            refused(json!({ "maxMessage": 0 })),
            "rutis/sessions.open maxMessage 0 is too small: at least 260 bytes, the session's greeting and one chunk frame"
        );
        assert_eq!(
            refused(json!({ "maxMessage": 259 })),
            "rutis/sessions.open maxMessage 259 is too small: at least 260 bytes, the session's greeting and one chunk frame"
        );
        assert_eq!(
            refused(json!({ "maxMessage": -1 })),
            "rutis/sessions.open maxMessage -1 must be a positive number of bytes"
        );
        assert_eq!(
            refused(json!({ "maxMessage": 1.5 })),
            "rutis/sessions.open maxMessage must be a whole number of bytes"
        );
        assert_eq!(
            refused(json!({ "maxMessage": 16.0 })),
            "rutis/sessions.open maxMessage must be a whole number of bytes"
        );
        assert_eq!(
            refused(json!({ "maxMessage": "16" })),
            "rutis/sessions.open maxMessage must be a number of bytes"
        );
        assert_eq!(
            refused(json!({ "maxMessage": 16, "max_transfer": 1 })),
            "rutis/sessions.open options have no field \"max_transfer\": only maxMessage"
        );
        assert_eq!(
            refused(json!([])),
            "rutis/sessions.open options are a record: { maxMessage }"
        );
        let too_large: Json =
            serde_json::from_str("{\"maxMessage\":18446744073709551616}").unwrap();
        assert_eq!(
            channel_limit(Some(Value::Data(too_large)), min)
                .unwrap_err()
                .to_string(),
            format!(
                "rutis/sessions.open maxMessage is too large for this host: at most {} bytes",
                usize::MAX
            )
        );
    }

    /// The declared limit is what the session sees as `Sender::max_message`
    /// (#1411): from there the existing chunking path takes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_declared_limit_is_the_senders_max_message() {
        let far = Far::Functions {
            send: callback(),
            close: callback(),
        };
        let (channel, _near) = far_channel(far, tokio::runtime::Handle::current(), Some(16 << 20));
        assert_eq!(channel.sender.max_message(), Some(16 << 20));
    }

    /// `near.receive` settles once its message is queued: with 64 waiting,
    /// the 65th waits until the session reads one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_queue_holds_receive_back() {
        let queue = Arc::new(Queue::default());
        for n in 0..CAPACITY {
            within("a free place", queue.receive(vec![n as u8])).await;
        }
        let mut next = Box::pin(queue.receive(vec![CAPACITY as u8]));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut next)
                .await
                .is_err(),
            "the 65th waits"
        );
        let reader = queue.clone();
        let first = tokio::task::spawn_blocking(move || reader.recv())
            .await
            .unwrap();
        assert_eq!(first, Ok(Some(vec![0])));
        within("the 65th, queued", next).await;
        // The end comes after what was queued.
        queue.end(Close::Rejected("token".into()));
        let reader = queue.clone();
        let rest = tokio::task::spawn_blocking(move || {
            let mut rest = Vec::new();
            loop {
                match reader.recv() {
                    Ok(Some(message)) => rest.push(message[0]),
                    end => return (rest, end),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(rest.0, (1..=CAPACITY as u8).collect::<Vec<_>>());
        assert_eq!(
            rest.1,
            Err(ChannelError::Rejected {
                reason: "token".into()
            })
        );
    }

    /// Answers `get` with `noon`; `take` says how many times it ran, so a
    /// duplicated chunked call would show.
    #[derive(Default)]
    struct Clock {
        takes: AtomicUsize,
    }

    impl HostDispatch for Clock {
        fn invoke(&self, method: &str, args: Value) -> Reply {
            match method {
                "get" => Ok(json!("noon").into()),
                "take" => match args.list()?.into_iter().next() {
                    Some(Value::Bytes(bytes)) => {
                        let takes = self.takes.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(json!([bytes.len(), takes]).into())
                    }
                    _ => Err(bad("clock.take takes the message's bytes".into())),
                },
                _ => Err(Error::no_method("clock", method, vec!["get", "take"])),
            }
        }

        fn methods(&self) -> Option<Json> {
            Some(json!({ "get": "async", "take": "async" }))
        }
    }

    /// A plugin: provides `clock` when `provides`, and hands its context
    /// out.
    struct Plugin {
        name: &'static str,
        provides: bool,
        ctx: std::sync::mpsc::Sender<Ctx>,
    }

    impl DynPlugin for Plugin {
        fn name(&self) -> &str {
            self.name
        }

        fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, RutisError>> {
            Box::pin(async move {
                if self.provides {
                    ctx.provide_at(
                        host_key("clock"),
                        Arc::new(Clock::default()) as Arc<dyn HostDispatch>,
                    )?;
                }
                let _ = self.ctx.send(ctx.clone());
                Ok(Effect::Done)
            })
        }
    }

    fn plugin(ctx: &Ctx, name: &'static str, provides: bool) -> (rutis::host::FiberView, Ctx) {
        let (sender, ctx_of) = std::sync::mpsc::channel();
        let view = ctx.plugin(Plugin {
            name,
            provides,
            ctx: sender,
        });
        (view, rutis_test_support::recv_within("the plugin", &ctx_of))
    }

    fn kernel(id: &str) -> Ctx {
        let root = Ctx::root().unwrap();
        root.provide(LocalId(PeerId::new(id).unwrap())).unwrap();
        root
    }

    /// A raw session pair for the tests that need a far end without Cordis
    /// plugins: the sender's `Channel` is `far_channel`'s, so `far.send`
    /// records every message's length and frame `op`. Both connections must
    /// stay alive for the test's length.
    fn raw_relay(
        far_endpoint: Endpoint,
        far_options: SessionOptions,
        max_message: Option<usize>,
        options: SessionOptions,
    ) -> (Connection, Connection, Sent) {
        struct Answering;
        impl Dispatch for Answering {
            fn invoke(&self, _: &Connection, target: &str, method: &str, _: Value) -> Reply {
                match (target, method) {
                    ("clock", "get") => Ok(json!("noon").into()),
                    _ => Err(Error::no_method(target, method, vec!["get"])),
                }
            }
        }

        let (ours, theirs) = crate::memory::pair();
        let far =
            Connection::open_with(theirs, Arc::new(Answering), far_endpoint, far_options).unwrap();
        let Channel {
            sender,
            mut receiver,
            closer,
        } = ours;
        let sender = Arc::new(Mutex::new(sender));
        let sent: Sent = Arc::default();
        let send = {
            let sent = sent.clone();
            Value::callback(move |args| {
                let Some(Value::Bytes(message)) = args.list()?.into_iter().next() else {
                    return Err(bad("bytes".into()));
                };
                let op = serde_json::from_slice::<Json>(&message)
                    .ok()
                    .and_then(|frame| frame.get("op").and_then(Json::as_str).map(str::to_owned));
                sent.lock().unwrap().push((message.len(), op));
                sender
                    .lock()
                    .unwrap()
                    .send(&message)
                    .map_err(|error| Error::Transport(error.to_string()))?;
                Ok(Value::Undefined)
            })
            .reference()
            .unwrap()
        };
        let close = Value::callback(move |_| {
            closer.close(Close::Done);
            Ok(Value::Undefined)
        })
        .reference()
        .unwrap();
        let (channel, near) = far_channel(
            Far::Functions { send, close },
            tokio::runtime::Handle::current(),
            max_message,
        );
        let Value::Record(mut near) = near else {
            panic!("near is a record")
        };
        let receive = near.remove("receive").unwrap().reference().unwrap();
        let end = near.remove("end").unwrap().reference().unwrap();
        let tokio = tokio::runtime::Handle::current();
        std::thread::spawn(move || loop {
            let call = |reference: &Reference, value: Value| {
                tokio.block_on(async {
                    settle(reference.call_async(Value::List(vec![value])).await?).await
                })
            };
            match receiver.recv() {
                Ok(Some(message)) => {
                    let _ = call(&receive, Value::Bytes(message));
                }
                _ => {
                    let _ = call(&end, Value::Data(json!({ "kind": "done" })));
                    return;
                }
            }
        });
        let connection = Connection::open_with(
            channel,
            Arc::new(Answering),
            Endpoint::rust(PeerId::new("relay").unwrap()),
            options,
        )
        .unwrap();
        (connection, far, sent)
    }

    /// A connection plugin of another language: `rutis/sessions.open` with its
    /// `send` and `close`, its messages fed to `near.receive`. The session
    /// is mounted below it, and its end calls `close` with `done`.
    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_open_runs_a_session_on_the_callers_functions() {
        let (relay, office) = (kernel("relay"), kernel("office"));
        within("rutis/sessions", async {
            (&relay.plugin(super::super::Session::service()))
                .await
                .unwrap()
        })
        .await;
        let _clock = plugin(&office, "clock", true);
        let (ours, theirs) = crate::memory::pair();
        let _at_office = office.plugin(super::super::Session::new(theirs));

        let Channel {
            sender,
            mut receiver,
            closer,
        } = ours;
        let sender = Arc::new(Mutex::new(sender));
        let closed: Arc<Mutex<Option<Json>>> = Arc::default();
        let min = super::greeting_min(&relay);
        let far = {
            let closed = closed.clone();
            Value::Record(BTreeMap::from([
                (
                    "send".to_owned(),
                    Value::callback(move |args| {
                        let Some(Value::Bytes(message)) = args.list()?.into_iter().next() else {
                            return Err(bad("bytes".into()));
                        };
                        if message.len() > min {
                            return Err(Error::Transport(format!(
                                "far.send took {} bytes, over the declared {min}",
                                message.len()
                            )));
                        }
                        sender
                            .lock()
                            .unwrap()
                            .send(&message)
                            .map_err(|error| Error::Transport(error.to_string()))?;
                        Ok(Value::Undefined)
                    }),
                ),
                (
                    "close".to_owned(),
                    Value::callback(move |args| {
                        *closed.lock().unwrap() = Some(args.json()?);
                        closer.close(Close::Done);
                        Ok(Value::Undefined)
                    }),
                ),
            ]))
        };
        let args = Value::List(vec![far, Value::Data(json!({ "maxMessage": min }))]);
        let service = relay.get_at(&host_key(SERVICE)).unwrap();

        let refused = service.invoke("open", args.clone()).err().unwrap();
        assert_eq!(refused.code(), Some(code::NOT_DECLARED));
        assert_eq!(refused.to_string(), "declare rutis/sessions in inject");

        let (row, row_ctx) = plugin(&relay, "connection", false);
        let caller = CallerRow::new("connection", "connection", row_ctx);
        let near = with_caller_row(Some(caller), || service.invoke("open", args)).unwrap();
        let Value::Record(mut near) = near else {
            panic!("near is a record")
        };
        let receive = near.remove("receive").unwrap().reference().unwrap();
        let end = near.remove("end").unwrap().reference().unwrap();
        let tokio = tokio::runtime::Handle::current();
        std::thread::spawn(move || loop {
            let call = |reference: &Reference, value: Value| {
                tokio.block_on(async {
                    settle(reference.call_async(Value::List(vec![value])).await?).await
                })
            };
            match receiver.recv() {
                Ok(Some(message)) => {
                    let _ = call(&receive, Value::Bytes(message));
                }
                _ => {
                    let _ = call(&end, Value::Data(json!({ "kind": "done" })));
                    return;
                }
            }
        });

        let now: String = within("the clock", async {
            eventually(|| relay.get_at(&host_key("clock")), "office's clock").await;
            call_service(&relay, "clock", "get", ()).await
        })
        .await
        .unwrap();
        assert_eq!(now, "noon");
        let session = relay
            .diagnostics()
            .plugins
            .into_iter()
            .find(|plugin| plugin.name == "office:clock")
            .unwrap();
        assert_eq!(session.state, FiberState::Active);

        // The row goes, and its session with it: `close` with `done`.
        within("the row unloading", row.dispose()).await.unwrap();
        eventually(|| closed.lock().unwrap().clone(), "far.close").await;
        assert_eq!(
            closed.lock().unwrap().clone().unwrap(),
            json!([{ "kind": "done" }])
        );
    }

    /// A declared channel limit is what makes a frame over it chunked: the
    /// far end gets `chunk` frames no larger than the declared limit, the
    /// value arrives whole and is handled once, and the session stays
    /// usable (#1411).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_declared_limit_chunks_a_larger_value() {
        const LIMIT: usize = 16 << 20;
        let (relay, office) = (kernel("relay"), kernel("office"));
        within("rutis/sessions", async {
            (&relay.plugin(super::super::Session::service()))
                .await
                .unwrap()
        })
        .await;
        let _clock = plugin(&office, "clock", true);
        let (ours, theirs) = crate::memory::pair();
        let _at_office = office.plugin(super::super::Session::new(theirs));

        let Channel {
            sender,
            mut receiver,
            closer,
        } = ours;
        let sender = Arc::new(Mutex::new(sender));
        let sent: Sent = Arc::default();
        let closed: Arc<Mutex<Option<Json>>> = Arc::default();
        let far = {
            let sender = sender.clone();
            let sent = sent.clone();
            let closed = closed.clone();
            Value::Record(BTreeMap::from([
                (
                    "send".to_owned(),
                    Value::callback(move |args| {
                        let Some(Value::Bytes(message)) = args.list()?.into_iter().next() else {
                            return Err(bad("bytes".into()));
                        };
                        let op = serde_json::from_slice::<Json>(&message)
                            .ok()
                            .and_then(|frame| {
                                frame.get("op").and_then(Json::as_str).map(str::to_owned)
                            });
                        sent.lock().unwrap().push((message.len(), op));
                        if message.len() > LIMIT {
                            return Err(Error::Transport(format!(
                                "far.send took {} bytes, over the declared {LIMIT}",
                                message.len()
                            )));
                        }
                        sender
                            .lock()
                            .unwrap()
                            .send(&message)
                            .map_err(|error| Error::Transport(error.to_string()))?;
                        Ok(Value::Undefined)
                    }),
                ),
                (
                    "close".to_owned(),
                    Value::callback(move |args| {
                        *closed.lock().unwrap() = Some(args.json()?);
                        closer.close(Close::Done);
                        Ok(Value::Undefined)
                    }),
                ),
            ]))
        };
        let service = relay.get_at(&host_key(SERVICE)).unwrap();
        let (row, row_ctx) = plugin(&relay, "connection", false);
        let caller = CallerRow::new("connection", "connection", row_ctx);
        let near = with_caller_row(Some(caller), || {
            service.invoke(
                "open",
                Value::List(vec![far, Value::Data(json!({ "maxMessage": LIMIT }))]),
            )
        })
        .unwrap();
        let Value::Record(mut near) = near else {
            panic!("near is a record")
        };
        let receive = near.remove("receive").unwrap().reference().unwrap();
        let end = near.remove("end").unwrap().reference().unwrap();
        let tokio = tokio::runtime::Handle::current();
        std::thread::spawn(move || loop {
            let call = |reference: &Reference, value: Value| {
                tokio.block_on(async {
                    settle(reference.call_async(Value::List(vec![value])).await?).await
                })
            };
            match receiver.recv() {
                Ok(Some(message)) => {
                    let _ = call(&receive, Value::Bytes(message));
                }
                _ => {
                    let _ = call(&end, Value::Data(json!({ "kind": "done" })));
                    return;
                }
            }
        });

        within("office's clock", async {
            eventually(|| relay.get_at(&host_key("clock")), "office's clock").await;
        })
        .await;
        let clock = relay.get_at(&host_key("clock")).unwrap();
        let big = vec![0x5a; 17 << 20];
        let reply = clock
            .invoke("take", Value::List(vec![Value::Bytes(big.clone())]))
            .unwrap();
        let reply = within("the 17 MiB call", settle(reply)).await.unwrap();
        let (length, takes): (usize, usize) = decode_value(reply).unwrap();
        assert_eq!(length, big.len());
        assert_eq!(takes, 1, "the far end ran the call once");

        let sent = sent.lock().unwrap().clone();
        assert!(
            sent.iter().all(|(length, _)| *length <= LIMIT),
            "every far.send message fits the declared limit: {sent:?}"
        );
        let chunks = sent
            .iter()
            .filter(|(_, op)| op.as_deref() == Some("chunk"))
            .count();
        assert!(chunks >= 2, "{chunks} chunk frames: {sent:?}");

        let now: String = within("the next call", call_service(&relay, "clock", "get", ()))
            .await
            .unwrap();
        assert_eq!(now, "noon");

        within("the row unloading", row.dispose()).await.unwrap();
    }

    /// Without `chunked` on the far end, a declared limit still fails a
    /// larger frame only for its own call and sends no `chunk` frame: the
    /// declaration does not bypass capability negotiation (#1411).
    #[tokio::test(flavor = "multi_thread")]
    async fn without_chunked_a_declared_limit_fails_only_the_large_call() {
        const LIMIT: usize = 16 << 20;
        let mut endpoint = Endpoint::rust(PeerId::new("office").unwrap());
        endpoint
            .capabilities
            .retain(|capability| capability != chunks::CHUNKED);
        let (connection, _far, sent) = raw_relay(
            endpoint,
            SessionOptions::default(),
            Some(LIMIT),
            SessionOptions::default(),
        );
        within("the handshake", connection.ready()).await.unwrap();

        let big = vec![0x5a; 17 << 20];
        let error = connection
            .invoke_async("clock", "take", Value::List(vec![Value::Bytes(big)]))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(code::BAD_VALUE));
        assert_eq!(
            error.data().unwrap()["limit"],
            json!(LIMIT),
            "the declared channel limit is the one named"
        );
        let sent = sent.lock().unwrap().clone();
        assert!(
            !sent.iter().any(|(_, op)| op.as_deref() == Some("chunk")),
            "no chunk frame without negotiation: {sent:?}"
        );

        let reply = connection
            .invoke_async("clock", "get", Value::List(Vec::new()))
            .await
            .unwrap();
        let now: String = decode_value(reply).unwrap();
        assert_eq!(now, "noon");
    }

    /// `maxMessage` and `maxTransfer` are different limits: a frame under
    /// the channel's declared limit still fails only its own call when the
    /// session's total budget is smaller (#1411).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_frame_over_the_transfer_budget_fails_only_its_call() {
        const LIMIT: usize = 16 << 20;
        const BUDGET: usize = 1 << 20;
        let (connection, _far, sent) = raw_relay(
            Endpoint::rust(PeerId::new("office").unwrap()),
            SessionOptions::default(),
            Some(LIMIT),
            SessionOptions::default().max_transfer(BUDGET),
        );
        within("the handshake", connection.ready()).await.unwrap();

        let value = vec![0x5a; BUDGET + 1024];
        let error = connection
            .invoke_async("clock", "take", Value::List(vec![Value::Bytes(value)]))
            .await
            .unwrap_err();
        assert_eq!(error.code(), Some(code::BAD_VALUE));
        assert_eq!(
            error.data().unwrap()["limit"],
            json!(BUDGET),
            "the session's budget is the one named"
        );
        let sent = sent.lock().unwrap().clone();
        assert!(
            !sent.iter().any(|(_, op)| op.as_deref() == Some("chunk")),
            "no chunk frame over the budget: {sent:?}"
        );

        let reply = connection
            .invoke_async("clock", "get", Value::List(Vec::new()))
            .await
            .unwrap();
        let now: String = decode_value(reply).unwrap();
        assert_eq!(now, "noon");
    }

    /// The two arguments the service itself refuses: `maxMessage` put in the
    /// `far` record, and a third argument (#1411).
    #[tokio::test(flavor = "multi_thread")]
    async fn open_refuses_max_message_in_far_and_a_third_argument() {
        let relay = kernel("relay");
        within("rutis/sessions", async {
            (&relay.plugin(super::super::Session::service()))
                .await
                .unwrap()
        })
        .await;
        let (row, row_ctx) = plugin(&relay, "connection", false);
        let caller = CallerRow::new("connection", "connection", row_ctx);
        let service = relay.get_at(&host_key(SERVICE)).unwrap();
        let far = |max_message: bool| {
            let mut fields = BTreeMap::from([
                ("send".to_owned(), Value::Reference(callback())),
                ("close".to_owned(), Value::Reference(callback())),
            ]);
            if max_message {
                fields.insert("maxMessage".to_owned(), Value::Data(json!(16 << 20)));
            }
            Value::Record(fields)
        };

        let errors = with_caller_row(Some(caller), || {
            let in_far = service
                .invoke(
                    "open",
                    Value::List(vec![
                        far(true),
                        Value::Data(json!({ "maxMessage": 16 << 20 })),
                    ]),
                )
                .unwrap_err();
            let extra = service
                .invoke(
                    "open",
                    Value::List(vec![
                        far(false),
                        Value::Data(json!({})),
                        Value::Data(json!({})),
                    ]),
                )
                .unwrap_err();
            (in_far, extra)
        });
        assert_eq!(
            errors.0.to_string(),
            "rutis/sessions.open: maxMessage goes in the second argument, { maxMessage }"
        );
        assert_eq!(
            errors.1.to_string(),
            "rutis/sessions.open takes far = { send, close } and, optionally, { maxMessage }"
        );
        within("the row unloading", row.dispose()).await.unwrap();
    }

    /// The minimum is the greeting this side will actually send, not just
    /// one chunk frame (#1411).
    #[test]
    fn the_minimum_fits_the_sessions_greeting() {
        let local = PeerId::new("relay").unwrap();
        let endpoint = super::super::greet::session_endpoint(&local, None, &[]);
        let transfer = format!("{local}:1");
        let min = endpoint
            .hello_bytes()
            .len()
            .max(chunks::MIN_MESSAGE_LIMIT)
            .max(chunks::min_message_limit(&transfer));
        assert!(
            min > chunks::MIN_MESSAGE_LIMIT,
            "the default capabilities make the greeting larger than one chunk frame"
        );
        let refused =
            channel_limit(Some(Value::Data(json!({ "maxMessage": min - 1 }))), min).unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!(
                "rutis/sessions.open maxMessage {} is too small: at least {min} bytes, the session's greeting and one chunk frame",
                min - 1
            )
        );
        assert_eq!(
            channel_limit(Some(Value::Data(json!({ "maxMessage": min }))), min).unwrap(),
            Some(min)
        );
    }

    /// A real `open` near the minimum: one below the greeting is refused
    /// before mounting; exactly the greeting mounts (#1411).
    #[tokio::test(flavor = "multi_thread")]
    async fn open_refuses_a_limit_smaller_than_its_greeting() {
        let relay = kernel("relay");
        within("rutis/sessions", async {
            (&relay.plugin(super::super::Session::service()))
                .await
                .unwrap()
        })
        .await;
        let (row, row_ctx) = plugin(&relay, "connection", false);
        let caller = CallerRow::new("connection", "connection", row_ctx);
        let service = relay.get_at(&host_key(SERVICE)).unwrap();
        let min = super::greeting_min(&relay);
        let far = || {
            Value::Record(BTreeMap::from([
                ("send".to_owned(), Value::Reference(callback())),
                ("close".to_owned(), Value::Reference(callback())),
            ]))
        };

        let refused = with_caller_row(Some(caller), || {
            service
                .invoke(
                    "open",
                    Value::List(vec![far(), Value::Data(json!({ "maxMessage": min - 1 }))]),
                )
                .unwrap_err()
        });
        assert_eq!(refused.code(), Some(code::BAD_ARGUMENT));
        assert_eq!(
            refused.to_string(),
            format!(
                "rutis/sessions.open maxMessage {} is too small: at least {min} bytes, the session's greeting and one chunk frame",
                min - 1
            )
        );
        within("the row unloading", row.dispose()).await.unwrap();
    }

    /// The service is `rutis/sessions`, so a host that mounts it can still
    /// provide a service of its own named `sessions` (#986).
    /// guarantee: bridge/session-service
    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_is_left_to_the_host() {
        let root = kernel("host");
        within("rutis/sessions", async {
            (&root.plugin(super::super::Session::service()))
                .await
                .unwrap()
        })
        .await;
        root.provide_at(
            host_key("sessions"),
            Arc::new(Clock::default()) as Arc<dyn HostDispatch>,
        )
        .unwrap();
        assert!(root.get_at(&host_key(SERVICE)).is_some());
        let now: String = within("the host's sessions", async {
            call_service(&root, "sessions", "get", ()).await
        })
        .await
        .unwrap();
        assert_eq!(now, "noon");
    }
}

//! A connection plugin of another language (`docs/design-remote-session-2026-10-28.md`
//! §5.2): Node and Python rows `relay` open a session with
//! `rutis/sessions.open({ send, close })` over the Rust service `wire`, one end
//! of a memory channel whose other end is a session in the kernel
//! `office`; the row `relay:contacts` then runs `contacts` there. A Go row
//! opens the same session over a real TCP socket with a four-byte length
//! prefix and a declared 16 MiB frame limit (#1411).
//! guarantee: bridge/session-service
#![cfg(feature = "runtimes")]

#[cfg(feature = "go")]
use std::io::{Read, Write};
#[cfg(feature = "go")]
use std::net::{Shutdown, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(feature = "go")]
use crate::common::runtimes::{go_binary, spawner};
use crate::common::runtimes::{repo, rows_stage, TestRuntime, COLD};
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, FiberState, PluginFactory};
use rutis::Ctx;
use rutis_bridge::channel::{Channel, Receiver, Sender};
#[cfg(feature = "go")]
use rutis_bridge::channel::{ChannelError, Close, Closer};
use rutis_bridge::session::{
    call_service, host_key, settle, HostDispatch, Reply, Value as RpcValue,
};
use rutis_bridge::{
    catalog_key, Installed, LocalId, PeerId, PluginCatalog, Session, StaticCatalog,
};
use rutis_loader::report::EntryStatus;
#[cfg(feature = "go")]
use rutis_loader::runtime::binary::{Binaries, BinaryResolver, BinaryRuntimes};
#[cfg(feature = "go")]
use rutis_loader::runtime::go::Go;
use rutis_loader::runtime::SessionResolver;
use rutis_loader::{Chain, Layer, Loader, LoaderOptions, LoaderPlugin, Patch, ServiceCatalog};
use rutis_test_support::{within, Guard, HANG_GUARD};
use serde_json::{json, Value};

/// A kernel greeting as `name`.
fn kernel(name: &str) -> Ctx {
    let root = Ctx::root().unwrap();
    root.provide(LocalId(PeerId::new(name).unwrap())).unwrap();
    root
}

// ── the far end: the kernel `office` ────────────────────────────

/// Answers `get` with `office`; `echo` returns the bytes whole and how many
/// times it ran, so a duplicated chunked call would show.
struct Answer {
    takes: AtomicUsize,
}

impl Answer {
    fn new() -> Self {
        Self {
            takes: AtomicUsize::new(0),
        }
    }
}

impl HostDispatch for Answer {
    fn invoke(&self, method: &str, args: RpcValue) -> Reply {
        match method {
            "get" => Ok(json!("office").into()),
            "echo" => match args.list()?.into_iter().next() {
                Some(RpcValue::Bytes(bytes)) => {
                    let takes = self.takes.fetch_add(1, Ordering::SeqCst) + 1;
                    Ok(RpcValue::List(vec![
                        RpcValue::Bytes(bytes),
                        RpcValue::Data(json!(takes)),
                    ]))
                }
                _ => Err(rutis_bridge::session::Error::value(
                    "contacts.echo takes the message's bytes",
                )),
            },
            _ => Err(rutis_bridge::session::Error::no_method(
                "contacts",
                method,
                vec!["get", "echo"],
            )),
        }
    }

    fn methods(&self) -> Option<Value> {
        Some(json!({ "get": "async", "echo": "async" }))
    }
}

struct Contacts;

impl DynPlugin for Contacts {
    fn name(&self) -> &str {
        "contacts"
    }

    fn apply<'a>(&'a self, ctx: &'a Ctx) -> BoxFuture<'a, Result<Effect, rutis::Error>> {
        Box::pin(async move {
            ctx.provide_at(host_key("contacts"), Arc::new(Answer::new()))?;
            Ok(Effect::Done)
        })
    }
}

struct ContactsFactory;

impl PluginFactory<Value> for ContactsFactory {
    fn name(&self) -> &str {
        "contacts"
    }

    fn build(&self, _: &Value) -> Result<Box<dyn DynPlugin>, rutis::Error> {
        Ok(Box::new(Contacts))
    }
}

/// The kernel `office`, which can run `contacts`, with a session on
/// `channel`.
fn office(channel: Channel) -> Ctx {
    let office = kernel("office");
    let catalog: Arc<dyn PluginCatalog> =
        Arc::new(StaticCatalog::new().with("contacts", Installed::new(ContactsFactory)));
    office.provide_at(catalog_key(), catalog).unwrap();
    office.plugin(Session::new(channel));
    office
}

// ── the service `wire` ──────────────────────────────────────────

/// One end of a channel as a service: `send(bytes)` sends on it,
/// `subscribe(fn)` hands every message it receives to `fn`, in order,
/// each once the previous call settled. `send` records what it took and
/// enforces the 16 MiB a real TCP bridge takes, so a chunk frame over it
/// fails the test's session.
struct Wire {
    sender: Mutex<Box<dyn Sender>>,
    receiver: Mutex<Option<Box<dyn Receiver>>>,
    tokio: tokio::runtime::Handle,
    sent: Mutex<Vec<(usize, Option<String>)>>,
}

const MAX_MESSAGE: usize = 16 << 20;

impl Wire {
    fn new(channel: Channel) -> Self {
        Self {
            sender: Mutex::new(channel.sender),
            receiver: Mutex::new(Some(channel.receiver)),
            tokio: tokio::runtime::Handle::current(),
            sent: Mutex::new(Vec::new()),
        }
    }

    fn sent(&self) -> Vec<(usize, Option<String>)> {
        self.sent.lock().unwrap().clone()
    }
}

impl HostDispatch for Wire {
    fn invoke(&self, method: &str, args: RpcValue) -> Reply {
        let first = args.list()?.into_iter().next();
        match (method, first) {
            ("send", Some(RpcValue::Bytes(message))) => {
                let op = serde_json::from_slice::<Value>(&message)
                    .ok()
                    .and_then(|frame| frame.get("op").and_then(Value::as_str).map(str::to_owned));
                self.sent.lock().unwrap().push((message.len(), op));
                if message.len() > MAX_MESSAGE {
                    return Err(rutis_bridge::session::Error::value(format!(
                        "wire.send took {} bytes, over {MAX_MESSAGE}",
                        message.len()
                    )));
                }
                self.sender
                    .lock()
                    .unwrap()
                    .send(&message)
                    .map_err(|error| rutis_bridge::session::Error::value(error.to_string()))?;
                Ok(RpcValue::Undefined)
            }
            ("subscribe", Some(listener)) => {
                let listener = listener.reference()?;
                let mut receiver = self
                    .receiver
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one subscriber");
                let tokio = self.tokio.clone();
                std::thread::spawn(move || {
                    while let Ok(Some(message)) = receiver.recv() {
                        let delivered = tokio.block_on(async {
                            settle(
                                listener
                                    .call_async(RpcValue::List(vec![RpcValue::Bytes(message)]))
                                    .await?,
                            )
                            .await
                        });
                        if delivered.is_err() {
                            return;
                        }
                    }
                });
                Ok(RpcValue::Undefined)
            }
            (method, args) => Err(rutis_bridge::session::Error::value(format!(
                "wire.{method}({args:?})"
            ))),
        }
    }

    fn methods(&self) -> Option<Value> {
        Some(json!({ "send": "async", "subscribe": "sync" }))
    }
}

// ── the relays ──────────────────────────────────────────────────

const JS_RELAY: &str = r#"
import { definePlugin } from 'PLUGIN'
export default definePlugin({
  inject: ['rutis/sessions', 'wire'],
  async apply(ctx) {
    const sessions = ctx.use('rutis/sessions'), wire = ctx.use('wire')
    const near = await sessions.open({
      send: m => wire.send(m),
      close: () => {},
    })
    await wire.subscribe(m => near.receive(m))
  },
})
"#;

const JS_RELAY_LIMITED: &str = r#"
import { definePlugin } from 'PLUGIN'
export default definePlugin({
  inject: ['rutis/sessions', 'wire'],
  async apply(ctx) {
    const sessions = ctx.use('rutis/sessions'), wire = ctx.use('wire')
    const near = await sessions.open({
      send: m => wire.send(m),
      close: () => {},
    }, { maxMessage: 16 * 1024 * 1024 })
    await wire.subscribe(m => near.receive(m))
  },
})
"#;

const PY_RELAY: &str = r#"
import inspect

inject = ["rutis/sessions", "wire"]


async def settled(value):
    if inspect.isawaitable(value):
        return await value
    return value


async def apply(ctx, config):
    sessions = ctx.use("rutis/sessions")
    wire = ctx.use("wire")

    async def send(message):
        await settled(wire.send(message))

    async def close(why):
        return None

    near = await settled(sessions.open({"send": send, "close": close}OPTIONS))

    async def receive(message):
        await settled(near["receive"](message))

    await settled(wire.subscribe(receive))
"#;

/// rutis `main` with `rutis/sessions`, `wire` and the rows `relay` (named
/// `relay`) and `relay:contacts`, `relay` on the local runtime `runtime`:
/// one session resolver for the runtime's rows and the connection's
/// (with `npm`, the Node names on the runtime too).
async fn main(
    root: &Ctx,
    runtime: TestRuntime,
    npm: bool,
    relay: &str,
    catalog: ServiceCatalog,
) -> Loader {
    root.plugin(Session::service());
    let name = runtime.handle().name().to_owned();
    let sessions = Arc::new(match npm {
        true => SessionResolver::npm(&catalog, &name),
        false => SessionResolver::new(&catalog),
    });
    sessions.runtime(runtime.handle());
    root.plugin(runtime);
    let plugin = LoaderPlugin::new(
        Chain::new().with_shared(sessions.clone()),
        LoaderOptions {
            catalog,
            ..LoaderOptions::default()
        },
    );
    let loader = plugin.handle();
    sessions.attach(&loader);
    (&root.plugin(plugin)).await.unwrap();
    rows_stage(root, &sessions, &name).await;
    let patches: Vec<Patch> = serde_json::from_value(json!([{ "insert": [
        { "id": "relay", "name": relay, "config": {} },
        { "id": "contacts", "name": "relay:contacts", "config": {} },
    ] }]))
    .unwrap();
    loader
        .reconcile(vec![Layer::new("rows", patches)], None)
        .await
        .unwrap();
    loader
}

fn catalog() -> ServiceCatalog {
    let mut catalog = ServiceCatalog::new();
    for name in ["rutis/sessions", "wire"] {
        catalog.register_shared(name);
    }
    catalog
}

/// `main` with `wire` on one end of a channel; `office` on the other.
fn wired() -> (Ctx, Ctx, Arc<Wire>) {
    let (ours, theirs) = rutis_bridge::memory::pair();
    let root = kernel("main");
    let wire = Arc::new(Wire::new(ours));
    root.provide_at(host_key("wire"), wire.clone() as Arc<dyn HostDispatch>)
        .unwrap();
    (root, office(theirs), wire)
}

// ── a real TCP channel for the Go relay ────────────────────────

/// A `Channel` over a TCP stream, framed with a four-byte big-endian
/// length, as the network plugin's TCP bridge is. Both directions record
/// every message's length and frame `op`, so the test can see what the Go
/// relay's `far.send` took and what the office sent back.
#[cfg(feature = "go")]
type Frames = Arc<Mutex<Vec<(usize, Option<String>)>>>;

#[cfg(feature = "go")]
fn frame(message: &[u8]) -> (usize, Option<String>) {
    let op = serde_json::from_slice::<Value>(message)
        .ok()
        .and_then(|frame| frame.get("op").and_then(Value::as_str).map(str::to_owned));
    (message.len(), op)
}

#[cfg(feature = "go")]
fn tcp_channel(stream: TcpStream) -> (Channel, Frames) {
    let sender = stream.try_clone().unwrap();
    let receiver = stream.try_clone().unwrap();
    let closer = stream;
    let frames = Frames::default();
    (
        Channel {
            sender: Box::new(TcpSender {
                stream: sender,
                frames: frames.clone(),
            }),
            receiver: Box::new(TcpReceiver {
                stream: receiver,
                frames: frames.clone(),
            }),
            closer: Arc::new(TcpCloser(closer)),
        },
        frames,
    )
}

#[cfg(feature = "go")]
struct TcpSender {
    stream: TcpStream,
    frames: Frames,
}

#[cfg(feature = "go")]
impl Sender for TcpSender {
    fn send(&mut self, message: &[u8]) -> Result<(), ChannelError> {
        self.frames.lock().unwrap().push(frame(message));
        let mut framed = Vec::with_capacity(4 + message.len());
        framed.extend_from_slice(&(message.len() as u32).to_be_bytes());
        framed.extend_from_slice(message);
        self.stream
            .write_all(&framed)
            .map_err(|error| ChannelError::Closed {
                reason: error.to_string(),
            })
    }

    fn max_message(&self) -> Option<usize> {
        Some(MAX_MESSAGE)
    }
}

#[cfg(feature = "go")]
struct TcpReceiver {
    stream: TcpStream,
    frames: Frames,
}

#[cfg(feature = "go")]
impl Receiver for TcpReceiver {
    fn recv(&mut self) -> Result<Option<Vec<u8>>, ChannelError> {
        let mut header = [0u8; 4];
        match self.stream.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => {
                return Err(ChannelError::Closed {
                    reason: error.to_string(),
                })
            }
        }
        let size = u32::from_be_bytes(header) as usize;
        if size > MAX_MESSAGE {
            return Err(ChannelError::Closed {
                reason: format!("frame-too-large: {size} bytes, over {MAX_MESSAGE}"),
            });
        }
        let mut message = vec![0u8; size];
        self.stream
            .read_exact(&mut message)
            .map_err(|error| ChannelError::Closed {
                reason: error.to_string(),
            })?;
        self.frames.lock().unwrap().push(frame(&message));
        Ok(Some(message))
    }
}

#[cfg(feature = "go")]
struct TcpCloser(TcpStream);

#[cfg(feature = "go")]
impl Closer for TcpCloser {
    fn close(&self, _: Close) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

/// Once `relay:contacts` runs, `contacts` answers from `office`.
async fn contacts_run_there(root: &Ctx, loader: &Loader) {
    COLD.eventually_with(
        || match loader.get("contacts")?.status {
            EntryStatus::Running(snapshot) if snapshot.state == FiberState::Active => Some(()),
            _ => None,
        },
        "relay:contacts running",
        || {
            let rows = loader
                .entries()
                .into_iter()
                .map(|entry| format!("{}: {:?}", entry.id, entry.status));
            let plugins = root.diagnostics().plugins.into_iter().map(|plugin| {
                format!(
                    "plugin {} ({:?}): {:?} {:?}",
                    plugin.name, plugin.row, plugin.state, plugin.error
                )
            });
            rows.chain(plugins).collect::<Vec<_>>().join("\n")
        },
    )
    .await;
    // Its services come as the far end announces them.
    COLD.until(
        || root.get_at(&host_key("contacts")).is_some(),
        "contacts here",
    )
    .await;
    let answer: String = within("the call", call_service(root, "contacts", "get", ()))
        .await
        .unwrap();
    assert_eq!(answer, "office");
}

/// A 17 MiB value through the relay's session: the far end echoes it whole
/// and once, and the next call still succeeds (#1411).
async fn a_relay_carries_17_mib(root: &Ctx) {
    let contacts = root.get_at(&host_key("contacts")).unwrap();
    // Non-uniform: a reordered, duplicated or shifted slice would not
    // compare equal.
    let big: Vec<u8> = (0..(17 << 20)).map(|index| (index % 251) as u8).collect();
    let reply = contacts
        .invoke("echo", RpcValue::List(vec![RpcValue::Bytes(big.clone())]))
        .unwrap();
    // Six HANG_GUARDs: 17 MiB each way, beside the whole runtime suite
    // (#238). The echo doubles the work of the former one-way calls.
    let reply = Guard(HANG_GUARD * 6)
        .within("the 17 MiB call", settle(reply))
        .await
        .unwrap();
    let RpcValue::List(mut values) = reply else {
        panic!("echo returns the bytes and the count")
    };
    let takes = match values.pop() {
        Some(RpcValue::Data(value)) => value.as_u64().unwrap(),
        other => panic!("the count: {other:?}"),
    };
    let echoed = match values.pop() {
        Some(RpcValue::Bytes(bytes)) => bytes,
        other => panic!("the bytes: {other:?}"),
    };
    assert_eq!(
        echoed, big,
        "the far end got the bytes whole and sent them back"
    );
    assert_eq!(takes, 1, "one call ran once");

    let answer: String = within("the next call", call_service(root, "contacts", "get", ()))
        .await
        .unwrap();
    assert_eq!(answer, "office");
}

/// Every message the relay's channel took fits 16 MiB, and the 17 MiB call
/// went out in at least two `chunk` frames (#1411).
fn a_relay_frames_fit(sent: &[(usize, Option<String>)]) {
    assert!(
        sent.iter().all(|(length, _)| *length <= MAX_MESSAGE),
        "every channel message fits the declared 16 MiB: {sent:?}"
    );
    let chunks = sent
        .iter()
        .filter(|(_, op)| op.as_deref() == Some("chunk"))
        .count();
    assert!(chunks >= 2, "{chunks} chunk frames: {sent:?}");
}

/// A Node connection plugin opens the session; `relay:contacts` runs on
/// its far end.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_relay_opens_a_session() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sdk = repo()
        .join("node/rutis/src/index.mjs")
        .canonicalize()
        .unwrap();
    let sdk = url::Url::from_file_path(&sdk).unwrap().to_string();
    let relay = dir.path().join("relay.mjs");
    std::fs::write(&relay, JS_RELAY.replace("PLUGIN", &sdk)).unwrap();
    let catalog = catalog();
    let (root, office, _wire) = wired();
    let node = TestRuntime::node(&repo().join("node/rutis-runtime/package.json"));
    let loader = main(&root, node, true, &relay.to_string_lossy(), catalog).await;
    contacts_run_there(&root, &loader).await;
    root.shutdown().await.unwrap();
    office.shutdown().await.unwrap();
}

/// A Node connection plugin that declares its channel's 16 MiB frame limit:
/// a 17 MiB value is chunked, every `wire.send` fits the limit, the far
/// end gets the whole value once, and the next call still succeeds (#1411).
#[tokio::test(flavor = "multi_thread")]
async fn a_node_relay_declares_its_channel_limit() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let sdk = repo()
        .join("node/rutis/src/index.mjs")
        .canonicalize()
        .unwrap();
    let sdk = url::Url::from_file_path(&sdk).unwrap().to_string();
    let relay = dir.path().join("relay.mjs");
    std::fs::write(&relay, JS_RELAY_LIMITED.replace("PLUGIN", &sdk)).unwrap();
    let catalog = catalog();
    let (root, office, wire) = wired();
    let node = TestRuntime::node(&repo().join("node/rutis-runtime/package.json"));
    let loader = main(&root, node, true, &relay.to_string_lossy(), catalog).await;
    contacts_run_there(&root, &loader).await;
    a_relay_carries_17_mib(&root).await;
    a_relay_frames_fit(&wire.sent());

    root.shutdown().await.unwrap();
    office.shutdown().await.unwrap();
}

/// A Python connection plugin that declares the same 16 MiB in its second
/// dictionary; the record form of `open(far, options)` chunks a 17 MiB value
/// the same way (#1411).
#[tokio::test(flavor = "multi_thread")]
async fn a_python_relay_declares_its_channel_limit() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("relay.py"),
        PY_RELAY.replace("OPTIONS", r#", {"maxMessage": 16 << 20}"#),
    )
    .unwrap();
    let catalog = catalog();
    let (root, office, wire) = wired();
    let python = TestRuntime::python(dir.path());
    let loader = main(&root, python, false, "py:relay", catalog).await;
    contacts_run_there(&root, &loader).await;
    a_relay_carries_17_mib(&root).await;
    a_relay_frames_fit(&wire.sent());
    root.shutdown().await.unwrap();
    office.shutdown().await.unwrap();
}

/// A real TCP + Go connection plugin: the fixture dials a TCP listener,
/// frames with a four-byte length and a 16 MiB limit, and calls
/// `sessions.open(far, { maxMessage: 16 MiB })`. A 17 MiB value is chunked
/// by the session, every TCP frame fits the limit, the far end gets the
/// value whole once, and the next call succeeds (#1411).
#[cfg(feature = "go")]
#[tokio::test(flavor = "multi_thread")]
async fn a_go_tcp_relay_declares_its_channel_limit() {
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();

    let office = kernel("office");
    let office_catalog: Arc<dyn PluginCatalog> =
        Arc::new(StaticCatalog::new().with("contacts", Installed::new(ContactsFactory)));
    office.provide_at(catalog_key(), office_catalog).unwrap();

    let root = kernel("main");
    root.plugin(Session::service()).await.unwrap();
    let mut services = ServiceCatalog::new();
    services.register_shared("rutis/sessions");
    let sessions = Arc::new(SessionResolver::new(&services));
    let go = Arc::new(
        BinaryResolver::<Go>::new(Binaries::new().file(go_binary())).with_catalog(&services),
    );
    let plugin = LoaderPlugin::new(
        Chain::new()
            .with_shared(go.clone())
            .with_shared(sessions.clone()),
        LoaderOptions {
            catalog: services,
            ..LoaderOptions::default()
        },
    );
    let loader = plugin.handle();
    sessions.attach(&loader);
    root.plugin(plugin).await.unwrap();
    root.plugin(BinaryRuntimes::<Go>::new(go, dir.path(), spawner()).idle(None))
        .await
        .unwrap();

    let patches: Vec<Patch> = serde_json::from_value(json!([{ "insert": [
        { "id": "relay", "name": "go:tcp_relay", "config": { "address": address } },
        { "id": "contacts", "name": "relay:contacts", "config": {} },
    ] }]))
    .unwrap();
    loader
        .reconcile(vec![Layer::new("rows", patches)], None)
        .await
        .unwrap();

    // The Go plugin dials at start; take its stream and mount the office
    // session on the other end.
    let (stream, _) = Guard(HANG_GUARD * 2)
        .within("the Go relay connecting", listener.accept())
        .await
        .unwrap();
    let stream = stream.into_std().unwrap();
    stream.set_nonblocking(false).unwrap();
    let (channel, frames) = tcp_channel(stream);
    let at_office = office.plugin(Session::new(channel));

    contacts_run_there(&root, &loader).await;
    a_relay_carries_17_mib(&root).await;
    a_relay_frames_fit(&frames.lock().unwrap());

    // Close the TCP session first: the host's shutdown otherwise waits on
    // the Go runtime row whose plugin still holds this socket.
    within("the office session unloading", at_office.dispose())
        .await
        .unwrap();
    // Unload the Go rows before the host: on Windows the Go runtime can
    // otherwise keep the host's shutdown waiting on the closed socket.
    loader
        .reconcile(vec![Layer::new("rows", Vec::<Patch>::new())], None)
        .await
        .unwrap();

    // The release gate's shared runner can take tens of seconds to stop
    // the Go runtime; leave room before the 300 s test watchdog.
    Guard(HANG_GUARD * 6)
        .within("the host shutdown", root.shutdown())
        .await
        .unwrap();
    within("the office shutdown", office.shutdown())
        .await
        .unwrap();
}

/// A Python connection plugin opens the session; `relay:contacts` runs on
/// its far end.
#[tokio::test(flavor = "multi_thread")]
async fn a_python_relay_opens_a_session() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("relay.py"), PY_RELAY.replace("OPTIONS", "")).unwrap();
    let catalog = catalog();
    let (root, office, _wire) = wired();
    let python = TestRuntime::python(dir.path());
    let loader = main(&root, python, false, "py:relay", catalog).await;
    contacts_run_there(&root, &loader).await;
    root.shutdown().await.unwrap();
    office.shutdown().await.unwrap();
}

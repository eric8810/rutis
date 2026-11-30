//! The session conformance suite against every implementation of the
//! session: Rust, Node, Python, Go, Bun, (macOS) Swift and Kotlin, each serving `conformance` as
//! endpoint of an endpoint-format session, on each channel it can take: a
//! Unix socket path, a loopback TCP address it presents a token on (how
//! runtimes are started on Windows), and a loopback WebSocket it listens on. Risk C10: the matrix, with
//! every skipped cell's reason, is in docs/ci.md. The Go, Swift, Bun and Kotlin cells run when
//! `RUTIS_TEST_RUNTIMES` lists their language.
#![cfg(feature = "testing")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rutis_bridge::channel::{Channel, PeerId};
use rutis_bridge::session::testing::{malformed, session, Fixture};
use rutis_bridge::session::{Connection, Endpoint};
use rutis_test_support::{Guard, HANG_GUARD};

fn id(s: &str) -> PeerId {
    PeerId::new(s).unwrap()
}

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// No calls into `main`: the suite only calls the far end.
struct Nothing;
impl rutis_bridge::session::Dispatch for Nothing {
    fn invoke(
        &self,
        _: &Connection,
        _: &str,
        _: &str,
        _: rutis_bridge::session::Value,
    ) -> rutis_bridge::session::Reply {
        Err(rutis_bridge::session::Error::value("main serves nothing"))
    }
}

fn main_endpoint(far: &str) -> Endpoint {
    Endpoint::rust(id("main")).expect(id(far))
}

async fn run(far: Connection) {
    far.ready().await.unwrap();
    // The whole session contract against one far end: a far end that stops
    // answering must fail the test, not hold it (2026-11-18: two Swift
    // contract tests on a GitHub macOS runner ran for two hours after the
    // fixture stopped answering, #1080). Two nominal guards: several calls
    // run a runtime's first work.
    Guard(HANG_GUARD * 2)
        .within(
            "the session contract",
            tokio::task::spawn_blocking(move || session(&far)),
        )
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_meets_the_session_contract() {
    let (a, b) = rutis_bridge::memory::pair();
    let _far = Connection::open(
        b,
        Arc::new(Fixture::default()),
        Endpoint::rust(id("rust")).expect(id("main")),
    )
    .unwrap();
    run(Connection::open(a, Arc::new(Nothing), main_endpoint("rust")).unwrap()).await;
}

/// The channel to the far end: one it dials, framed by `pipe::framed`,
/// or a WebSocket it listens on.
#[derive(Clone, Copy, Debug)]
enum Via {
    /// A Unix socket path. Not on Windows: see [`NO_UNIX_SOCKET`].
    UnixSocket,
    /// A loopback TCP address (`tcp:127.0.0.1:<port>`); the far end sends
    /// the token in `RUTIS_CHANNEL_TOKEN` and a newline first.
    Loopback,
    /// `listen:ws://127.0.0.1:0/rutis`: the far end listens, announces its
    /// address on stderr, and takes a dial presenting `RUTIS_TOKEN`.
    #[cfg(feature = "websocket")]
    WebSocket,
}

/// Why the Unix socket column does not run on Windows (Q7.8). Kept in step
/// with the `ignore` reasons below, which must be literals.
#[cfg(not(unix))]
const NO_UNIX_SOCKET: &str = "Unix socket column: Windows runtimes connect on loopback TCP";

/// The token the far end presents on a loopback channel.
const TOKEN: &str = "conformance-token";

/// A started far end: killed when dropped.
#[allow(dead_code)]
struct Child(tokio::process::Child);

/// Shuts the stream down: wakes the channel's reader and writer.
struct Shut(Box<dyn Fn() + Send + Sync>);
impl rutis_bridge::channel::Closer for Shut {
    fn close(&self, _: rutis_bridge::Close) {
        (self.0)()
    }
}

/// Start `command` on `via`, the address as its last argument, and take
/// the channel. Fails if the process ends before it connects.
async fn connect(mut command: tokio::process::Command, via: Via) -> (Channel, Child) {
    command.kill_on_drop(true);
    match via {
        #[cfg(unix)]
        Via::UnixSocket => {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("conformance.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let mut child = command.arg(&socket).spawn().unwrap();
            let stream = Guard(HANG_GUARD)
                .within("the far end connecting", async {
                    tokio::select! {
                        accepted = listener.accept() => accepted.unwrap().0,
                        status = child.wait() => panic!("the far end ended before connecting: {status:?}"),
                    }
                })
                .await;
            let stream = stream.into_std().unwrap();
            stream.set_nonblocking(false).unwrap();
            let reader = stream.try_clone().unwrap();
            let shut = stream.try_clone().unwrap();
            let closer = Arc::new(Shut(Box::new(move || {
                let _ = shut.shutdown(std::net::Shutdown::Both);
            })));
            (
                rutis_bridge::pipe::framed(reader, stream, closer),
                Child(child),
            )
        }
        #[cfg(not(unix))]
        Via::UnixSocket => unreachable!("{NO_UNIX_SOCKET}"),
        Via::Loopback => {
            use tokio::io::AsyncReadExt;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let mut child = command
                .arg(format!("tcp:{address}"))
                .env("RUTIS_CHANNEL_TOKEN", TOKEN)
                .spawn()
                .unwrap();
            let mut stream = Guard(HANG_GUARD)
                .within("the far end connecting", async {
                    tokio::select! {
                        accepted = listener.accept() => accepted.unwrap().0,
                        status = child.wait() => panic!("the far end ended before connecting: {status:?}"),
                    }
                })
                .await;
            let mut presented = vec![0; TOKEN.len() + 1];
            stream.read_exact(&mut presented).await.unwrap();
            assert_eq!(
                presented,
                format!("{TOKEN}\n").as_bytes(),
                "the token first"
            );
            let stream = stream.into_std().unwrap();
            stream.set_nonblocking(false).unwrap();
            stream.set_nodelay(true).unwrap();
            let reader = stream.try_clone().unwrap();
            let shut = stream.try_clone().unwrap();
            let closer = Arc::new(Shut(Box::new(move || {
                let _ = shut.shutdown(std::net::Shutdown::Both);
            })));
            (
                rutis_bridge::pipe::framed(reader, stream, closer),
                Child(child),
            )
        }
        #[cfg(feature = "websocket")]
        Via::WebSocket => listening(command).await,
    }
}

/// Start `command` listening on a loopback WebSocket, and dial it.
#[cfg(feature = "websocket")]
async fn listening(mut command: tokio::process::Command) -> (Channel, Child) {
    use rutis_bridge::websocket::Credential;
    use rutis_bridge::websocket::{Limits, Trust};
    use tokio::io::AsyncBufReadExt;

    let mut child = command
        .arg("listen:ws://127.0.0.1:0/rutis")
        .env("RUTIS_TOKEN", TOKEN)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.stderr.take().unwrap()).lines();
    let address = Guard(HANG_GUARD)
        .within("the far end listening", async {
            loop {
                let line = tokio::select! {
                    line = lines.next_line() => line.unwrap(),
                    status = child.wait() => panic!("the far end ended before listening: {status:?}"),
                };
                let line = line.expect("the far end's address");
                match line.strip_prefix("rutis: listening on ") {
                    Some(address) => break address.to_owned(),
                    None => eprintln!("{line}"),
                }
            }
        })
        .await;
    // Pass the rest of its stderr on, for a failure's record.
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("{line}");
        }
    });
    let channel = rutis_bridge::websocket::dial(
        &address,
        &format!("rutis.{}", rutis_bridge::session::ENDPOINT_PROTOCOL),
        Some(&Credential::Bearer(TOKEN.into())),
        &Trust::default(),
        &Limits::default(),
    )
    .await
    .unwrap();
    (channel, Child(child))
}

fn node() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("node");
    command
        .args(["--import", "tsx"])
        .arg(repo().join("node/rutis-runtime/test/fixtures/conformance-session.mjs"))
        .current_dir(repo().join("node/rutis-runtime"));
    command
}

/// The Python interpreter: one with `websockets` for the WebSocket column
/// (`RUTIS_PYTHON`), else `python3` (`python` on Windows, where
/// setup-python installs no `python3`).
fn python() -> tokio::process::Command {
    let program = std::env::var("RUTIS_PYTHON")
        .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into());
    let mut command = tokio::process::Command::new(program);
    command
        .arg(repo().join("python/rutis/tests/conformance_session.py"))
        .env("PYTHONPATH", repo().join("python/rutis"));
    command
}

/// The Go session fixture (`go/rutis/internal/fixtures/session`), built
/// once per test binary with the `go` on PATH.
fn go() -> tokio::process::Command {
    static BINARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let binary = BINARY.get_or_init(|| {
        let directory = tempfile::tempdir().unwrap().keep();
        let binary = directory.join(format!("conformance{}", std::env::consts::EXE_SUFFIX));
        let status = std::process::Command::new("go")
            .args(["build", "-o"])
            .arg(&binary)
            .arg("./internal/fixtures/session")
            .current_dir(repo().join("go/rutis"))
            .status()
            .expect("go is on PATH");
        assert!(status.success(), "go build ./internal/fixtures/session");
        binary
    });
    tokio::process::Command::new(binary)
}

/// A product of the Swift package (the repository's root `Package.swift`),
/// built with the `swift` on PATH.
#[cfg(target_os = "macos")]
fn swift_product(product: &str) -> PathBuf {
    let status = std::process::Command::new("swift")
        .args(["build", "--product", product])
        .current_dir(repo())
        .status()
        .expect("swift is on PATH");
    assert!(status.success(), "swift build --product {product}");
    let output = std::process::Command::new("swift")
        .args(["build", "--show-bin-path"])
        .current_dir(repo())
        .output()
        .expect("swift is on PATH");
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim()).join(product)
}

/// The Swift session fixture (`swift/rutis/Sources/RutisSessionFixture`),
/// built once per test binary.
#[cfg(target_os = "macos")]
fn swift() -> tokio::process::Command {
    static BINARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    tokio::process::Command::new(BINARY.get_or_init(|| swift_product("RutisSessionFixture")))
}

/// Bun: Unix only, as the whole Bun runtime is (Bun on Windows is not a
/// declared platform; docs/ci.md).
#[cfg(unix)]
fn bun() -> tokio::process::Command {
    let mut command = tokio::process::Command::new("bun");
    command
        .args(["--no-install", "--no-env-file"])
        .arg(repo().join("bun/rutis-bun/test/fixtures/conformance-session.ts"))
        .current_dir(repo().join("bun/rutis-bun"));
    command
}

/// The Kotlin session fixture (`kotlin/rutis/rutis-conformance`, the jvm
/// target), endpoint `kotlin`.
fn kotlin() -> tokio::process::Command {
    crate::kotlin::session()
}

/// The session contract against `command`'s implementation, on `via`.
async fn contract(command: tokio::process::Command, via: Via, far: &str) {
    let (channel, _child) = connect(command, via).await;
    run(Connection::open(channel, Arc::new(Nothing), main_endpoint(far)).unwrap()).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn node_meets_the_session_contract_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    contract(node(), Via::UnixSocket, "node").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn node_meets_the_session_contract_on_loopback() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    contract(node(), Via::Loopback, "node").await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn python_meets_the_session_contract_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    contract(python(), Via::UnixSocket, "python").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn python_meets_the_session_contract_on_loopback() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    contract(python(), Via::Loopback, "python").await;
}

#[cfg(feature = "websocket")]
#[tokio::test(flavor = "multi_thread")]
async fn node_meets_the_session_contract_on_a_websocket() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    contract(node(), Via::WebSocket, "node").await;
}

#[cfg(feature = "websocket")]
#[tokio::test(flavor = "multi_thread")]
async fn python_meets_the_session_contract_on_a_websocket() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    contract(python(), Via::WebSocket, "python").await;
}

// No Go cell on a WebSocket: the Go SDK's WebSocket listener is internal to
// the runtime (package rutis, `listen.go`), and the session fixture is a
// separate program; the Go runtime's WebSocket column is in
// session_matrix.rs. No Swift cell: listening is a later phase of the
// Swift SDK (A1, docs/design-swift-sdk-2026-10-12.md §15). No Bun cell either: the Bun runtime's WebSocket
// listener is in its supervising process (`src/remote.ts`), and its
// WebSocket column is in session_matrix.rs too.

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn go_meets_the_session_contract_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("go") {
        return;
    }
    contract(go(), Via::UnixSocket, "go").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn go_meets_the_session_contract_on_loopback() {
    if !rutis_test_support::runtimes::enabled("go") {
        return;
    }
    contract(go(), Via::Loopback, "go").await;
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn swift_meets_the_session_contract_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("swift") {
        return;
    }
    contract(swift(), Via::UnixSocket, "swift").await;
}

/// A Rust future captures a cross-session origin whose numeric tag starts
/// with zero. Swift must decode it, await it over the wire, and return data.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn swift_settles_a_rust_future_with_a_padded_session_tag() {
    use rutis_bridge::session::{testing::with_call_path, Value};
    if !rutis_test_support::runtimes::enabled("swift") {
        return;
    }
    let (channel, _child) = connect(swift(), Via::UnixSocket).await;
    let far = Connection::open(channel, Arc::new(Nothing), main_endpoint("swift")).unwrap();
    Guard(HANG_GUARD)
        .within("Swift settling a Rust future", async {
            far.ready().await.unwrap();
            let value = serde_json::json!("settled on Swift");
            let future = with_call_path(vec!["s0000000123456781/main:3".into()], async {
                Value::future(std::future::ready(Ok(Value::Data(value.clone()))))
            })
            .await;
            let reply = far
                .invoke_async("conformance", "settle", Value::List(vec![future]))
                .await
                .unwrap();
            assert_eq!(reply.json().unwrap(), value);
        })
        .await;
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn swift_meets_the_session_contract_on_loopback() {
    if !rutis_test_support::runtimes::enabled("swift") {
        return;
    }
    contract(swift(), Via::Loopback, "swift").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn bun_meets_the_session_contract_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("bun") {
        return;
    }
    contract(bun(), Via::UnixSocket, "bun").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn bun_meets_the_session_contract_on_loopback() {
    if !rutis_test_support::runtimes::enabled("bun") {
        return;
    }
    contract(bun(), Via::Loopback, "bun").await;
}

/// Far ends started one per channel by `command`, on `via`. Dropped, it
/// kills them all.
struct Started {
    command: fn() -> tokio::process::Command,
    via: Via,
    children: std::sync::Mutex<Vec<Child>>,
}
impl Started {
    fn new(command: fn() -> tokio::process::Command, via: Via) -> Self {
        Self {
            command,
            via,
            children: Default::default(),
        }
    }

    /// A fresh channel to a fresh far end. Called from a blocking thread.
    fn open(&self) -> Channel {
        let (channel, child) =
            tokio::runtime::Handle::current().block_on(connect((self.command)(), self.via));
        self.children.lock().unwrap().push(child);
        channel
    }
}

/// Q6.2.2, Q6.2.3, risk P3: every implementation ends the session on the
/// same malformed and dangling frames.
#[tokio::test(flavor = "multi_thread")]
async fn rust_ends_the_session_on_malformed_frames() {
    tokio::task::spawn_blocking(|| {
        let kept = std::sync::Mutex::new(Vec::new());
        malformed(|| {
            let (a, b) = rutis_bridge::memory::pair();
            let far = Connection::open(
                b,
                Arc::new(Fixture::default()),
                Endpoint::rust(id("rust")).expect(id("main")),
            )
            .unwrap();
            kept.lock().unwrap().push(far);
            a
        })
    })
    .await
    .unwrap();
}

/// The malformed-frame checks against `command`'s implementation, on `via`.
async fn ends_on_malformed(command: fn() -> tokio::process::Command, via: Via) {
    tokio::task::spawn_blocking(move || {
        let started = Started::new(command, via);
        malformed(|| started.open())
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn node_ends_the_session_on_malformed_frames_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    ends_on_malformed(node, Via::UnixSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn node_ends_the_session_on_malformed_frames_on_loopback() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    ends_on_malformed(node, Via::Loopback).await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn python_ends_the_session_on_malformed_frames_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    ends_on_malformed(python, Via::UnixSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn python_ends_the_session_on_malformed_frames_on_loopback() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    ends_on_malformed(python, Via::Loopback).await;
}

#[cfg(feature = "websocket")]
#[tokio::test(flavor = "multi_thread")]
async fn node_ends_the_session_on_malformed_frames_on_a_websocket() {
    if !rutis_test_support::runtimes::enabled("node") {
        return;
    }
    ends_on_malformed(node, Via::WebSocket).await;
}

#[cfg(feature = "websocket")]
#[tokio::test(flavor = "multi_thread")]
async fn python_ends_the_session_on_malformed_frames_on_a_websocket() {
    if !rutis_test_support::runtimes::enabled("python") {
        return;
    }
    ends_on_malformed(python, Via::WebSocket).await;
}

/// Q6.2.2, Q6.2.3, risk P3: Go ends the session on the same malformed and
/// dangling frames as every other implementation (#294); Go's
/// `encoding/json` replaces invalid UTF-8 instead of failing, so its
/// channel checks each frame.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn go_ends_the_session_on_malformed_frames_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("go") {
        return;
    }
    ends_on_malformed(go, Via::UnixSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn go_ends_the_session_on_malformed_frames_on_loopback() {
    if !rutis_test_support::runtimes::enabled("go") {
        return;
    }
    ends_on_malformed(go, Via::Loopback).await;
}

/// Swift ends the session on the same malformed and dangling frames.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn swift_ends_the_session_on_malformed_frames_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("swift") {
        return;
    }
    ends_on_malformed(swift, Via::UnixSocket).await;
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn swift_ends_the_session_on_malformed_frames_on_loopback() {
    if !rutis_test_support::runtimes::enabled("swift") {
        return;
    }
    ends_on_malformed(swift, Via::Loopback).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn bun_ends_the_session_on_malformed_frames() {
    if !rutis_test_support::runtimes::enabled("bun") {
        return;
    }
    ends_on_malformed(bun, Via::UnixSocket).await;
}

// Kotlin: the session of the Kotlin SDK's jvm target, on a
// socket path it dials back and on loopback. No WebSocket cell: listening
// is K-P2 (docs/design-android-runtime-2026-10-12.md §九).

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn kotlin_meets_the_session_contract_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("kotlin") {
        return;
    }
    contract(kotlin(), Via::UnixSocket, "kotlin").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kotlin_meets_the_session_contract_on_loopback() {
    if !rutis_test_support::runtimes::enabled("kotlin") {
        return;
    }
    contract(kotlin(), Via::Loopback, "kotlin").await;
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    windows,
    ignore = "Unix socket column: Windows runtimes connect on loopback TCP"
)]
async fn kotlin_ends_the_session_on_malformed_frames_on_a_unix_socket() {
    if !rutis_test_support::runtimes::enabled("kotlin") {
        return;
    }
    ends_on_malformed(kotlin, Via::UnixSocket).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kotlin_ends_the_session_on_malformed_frames_on_loopback() {
    if !rutis_test_support::runtimes::enabled("kotlin") {
        return;
    }
    ends_on_malformed(kotlin, Via::Loopback).await;
}

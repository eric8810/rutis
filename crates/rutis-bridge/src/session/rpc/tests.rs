use super::*;
use crate::channel::Receiver;
use crate::session::ENDPOINT_PROTOCOL;
use proptest::prelude::*;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The greeting of a far end `node` speaking `version`, declaring nothing
/// (§2.1).
fn hello(version: u32) -> Frame {
    Frame::Hello {
        version,
        endpoint: Some("node".into()),
        implementation: None,
        capabilities: None,
    }
}

struct NoExports;
impl Dispatch for NoExports {
    fn invoke(&self, _: &Connection, _: &str, _: &str, _: Value) -> Reply {
        Err(Error::value("no exports"))
    }
}
/// Answers every call with its arguments, for tests that only need the
/// session to stay open.
struct EchoCall;
impl Dispatch for EchoCall {
    fn invoke(&self, _: &Connection, _: &str, _: &str, args: Value) -> Reply {
        Ok(args)
    }
}
/// The far end of a session's memory channel, scripted by a test. Clones
/// share it, so one thread can read while another writes.
#[derive(Clone)]
struct Far {
    sender: Arc<Mutex<Box<dyn Sender>>>,
    receiver: Arc<Mutex<Box<dyn Receiver>>>,
    _closer: Arc<dyn Closer>,
}
impl Far {
    fn try_clone(&self) -> Result<Self, std::convert::Infallible> {
        Ok(self.clone())
    }
}
fn read(far: &mut Far) -> Frame {
    let message = far.receiver.lock().unwrap().recv().unwrap().unwrap();
    serde_json::from_slice(&message).unwrap()
}
fn send(far: &mut Far, frame: Frame) {
    let message = serde_json::to_vec(&frame).unwrap();
    far.sender.lock().unwrap().send(&message).unwrap();
}
fn far_pair() -> (Channel, Far) {
    let (local, far) = crate::memory::pair();
    let far = Far {
        sender: Arc::new(Mutex::new(far.sender)),
        receiver: Arc::new(Mutex::new(far.receiver)),
        _closer: far.closer,
    };
    (local, far)
}
/// The near end's endpoint in the scripted sessions: `rust`, calling as
/// `rust:<n>`; the far end greets as `node` ([`hello`]).
fn rust() -> Endpoint {
    Endpoint::rust(PeerId::new("rust").unwrap())
}
fn pair() -> (Connection, Far) {
    let (local, far) = far_pair();
    (
        Connection::open(local, Arc::new(NoExports), rust()).unwrap(),
        far,
    )
}

/// The chain of a slow dispatch is taken when `with_caller` is made, not
/// when its future is first polled: a filter that suspends before polling
/// still forwards from its caller's chain.
#[tokio::test(flavor = "current_thread")]
async fn with_caller_captures_the_chain_when_it_is_made() {
    let (peer, _far) = pair();
    let path = vec!["node:7".to_owned()];
    let guard = PathGuard::enter(path.clone());
    let future = with_caller(peer, async { current_path() });
    drop(guard);
    assert_eq!(future.await, path);
}

#[tokio::test(flavor = "current_thread")]
async fn admitted_call_pins_its_target_before_a_following_counted_release() {
    let (peer, mut remote) = pair();
    let remote = std::thread::spawn(move || {
        let mut reader = remote.try_clone().unwrap();
        assert!(matches!(
            read(&mut reader),
            Frame::Hello {
                version: ENDPOINT_PROTOCOL,
                ..
            }
        ));
        send(&mut remote, hello(ENDPOINT_PROTOCOL));
        let Frame::Invoke {
            id,
            args: WireValue::List(args),
            ..
        } = read(&mut reader)
        else {
            panic!("invoke expected")
        };
        let WireValue::Reference { id: reference, .. } = &args[0] else {
            panic!("ref expected")
        };
        assert!(matches!(&args[1], WireValue::Reference { id, .. } if id == reference));
        // Unrelated work stays queued while the current_thread caller blocks.
        send(
            &mut remote,
            Frame::Call {
                method: None,
                id: "node:1".into(),
                path: vec![],
                reference: *reference,
                args: WireValue::Data(json!([])),
                sync: false,
                awaited: true,
            },
        );
        send(
            &mut remote,
            Frame::Release {
                reference: *reference,
                count: 2,
            },
        );
        send(
            &mut remote,
            Frame::Return {
                id,
                value: WireValue::Undefined,
            },
        );
        assert!(matches!(read(&mut reader), Frame::Return { id, .. } if id == "node:1"));
    });
    peer.ready().await.unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let guard = Guard(dropped.clone());
    let observed = called.clone();
    let callback = Value::callback(move |_| {
        assert!(!guard.0.load(Ordering::SeqCst));
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(Value::Undefined)
    });
    peer.invoke("", "test", Value::List(vec![callback.clone(), callback]))
        .unwrap();
    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert!(!dropped.load(Ordering::SeqCst));
    assert!(peer.0.exports.lock().unwrap().entries.is_empty());
    peer.drain().await;
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(dropped.load(Ordering::SeqCst));
    remote.join().unwrap();
    peer.closed().await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_old_release_does_not_remove_a_concurrent_new_grant() {
    let (peer, mut remote) = pair();
    let remote = std::thread::spawn(move || {
        let mut reader = remote.try_clone().unwrap();
        read(&mut reader);
        send(&mut remote, hello(ENDPOINT_PROTOCOL));
        let Frame::Invoke {
            id,
            args: WireValue::Reference { id: reference, .. },
            ..
        } = read(&mut reader)
        else {
            panic!("reference expected")
        };
        send(
            &mut remote,
            Frame::Return {
                id,
                value: WireValue::Undefined,
            },
        );
        let Frame::Invoke {
            id,
            args: WireValue::Reference { id: again, .. },
            ..
        } = read(&mut reader)
        else {
            panic!("second grant expected")
        };
        assert_eq!(again, reference);
        send(
            &mut remote,
            Frame::Release {
                reference,
                count: 1,
            },
        );
        send(
            &mut remote,
            Frame::Call {
                method: None,
                id: "node:1".into(),
                path: vec![id.clone()],
                reference,
                args: WireValue::Data(json!([])),
                sync: false,
                awaited: true,
            },
        );
        assert!(matches!(read(&mut reader), Frame::Return { id, .. } if id == "node:1"));
        send(
            &mut remote,
            Frame::Release {
                reference,
                count: 1,
            },
        );
        send(
            &mut remote,
            Frame::Return {
                id,
                value: WireValue::Undefined,
            },
        );
    });
    peer.ready().await.unwrap();
    let called = Arc::new(AtomicUsize::new(0));
    let observed = called.clone();
    let callback = Value::callback(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        Ok(Value::Undefined)
    });
    peer.invoke("", "test", callback.clone()).unwrap();
    peer.invoke("", "test", callback).unwrap();
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(peer.0.exports.lock().unwrap().entries.is_empty());
    remote.join().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn handshake_and_release_count_fail_closed() {
    let (peer, mut remote) = pair();
    send(&mut remote, hello(ENDPOINT_PROTOCOL + 1));
    assert!(peer.ready().await.is_err());
    peer.closed().await;

    let (peer, mut remote) = pair();
    send(&mut remote, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    let reference = peer
        .encode(&Value::callback(|_| Ok(Value::Undefined)), MAX_DEPTH)
        .unwrap();
    let WireValue::Reference { id, .. } = reference else {
        unreachable!()
    };
    send(
        &mut remote,
        Frame::Release {
            reference: id,
            count: 2,
        },
    );
    peer.closed().await;
    assert!(peer.0.exports.lock().unwrap().entries.is_empty());
    assert!(peer.invoke("", "test", Value::Undefined).is_err());
}

/// Q6.2.3, Q5.3.4, risk P3: a message that is not a frame of this protocol,
/// or names a call or reference this side does not have, closes the session
/// with a transport error, whatever was in flight.
#[tokio::test(flavor = "multi_thread")]
async fn malformed_and_dangling_frames_close_the_session() {
    let cases: [(&str, &[u8]); 13] = [
        ("malformed JSON", br#"{"op":"invoke","id":"node:1""#),
    ("empty", b""),
    ("a leading BOM", b"\xef\xbb\xbf{\"op\":\"cancel\",\"id\":\"node:1\"}"),
    (
        "invalid UTF-8 inside a string",
        b"{\"op\":\"invoke\",\"id\":\"node:1\",\"path\":[],\"target\":\"t\",\"method\":\"m\",\"args\":{\"type\":\"data\",\"value\":\"\xff\"}}",
    ),
        ("not an object", b"42"),
        ("unknown op", br#"{"op":"frobnicate","id":"node:1"}"#),
        (
            "wrong field type",
            br#"{"op":"invoke","id":"node:1","path":[],"target":7,"method":"m","args":{"type":"undefined"}}"#,
        ),
        (
            "missing field",
            br#"{"op":"invoke","id":"node:1","path":[],"target":"t","args":{"type":"undefined"}}"#,
        ),
        (
            "unknown wire value",
            br#"{"op":"invoke","id":"node:1","path":[],"target":"t","method":"m","args":{"type":"bogus"}}"#,
        ),
        (
            "call of an unknown reference",
            br#"{"op":"call","id":"node:1","path":[],"reference":99,"args":{"type":"undefined"}}"#,
        ),
        (
            "await of an unknown reference",
            br#"{"op":"await","id":"node:1","path":[],"reference":99}"#,
        ),
        (
            "release of an unknown reference",
            br#"{"op":"release","reference":99,"count":1}"#,
        ),
        (
            "reply to an unknown call",
            br#"{"op":"return","id":"rust:99","value":{"type":"undefined"}}"#,
        ),
    ];
    for (case, message) in cases {
        let (peer, mut remote) = pair();
        send(&mut remote, hello(ENDPOINT_PROTOCOL));
        peer.ready().await.unwrap();
        remote.sender.lock().unwrap().send(message).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), peer.closed())
            .await
            .unwrap_or_else(|_| panic!("{case}: the session stayed open"));
        assert!(
            matches!(peer.close_reason(), Some(Error::Transport(_))),
            "{case}: {:?}",
            peer.close_reason()
        );
        assert!(peer.invoke("t", "m", Value::Undefined).is_err(), "{case}");
    }
}

/// The exception: a cancel may cross the reply of the call it cancels, so
/// one for a call this side does not have is ignored.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_for_an_unknown_call_is_ignored() {
    struct Echo;
    impl Dispatch for Echo {
        fn invoke(&self, _: &Connection, _: &str, _: &str, args: Value) -> Reply {
            Ok(args)
        }
    }
    let (peer, remote) = connected(Arc::new(Echo));
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(remote);
        remote.send(Frame::Cancel {
            id: "node:7".into(),
        });
        let echoed = remote.call(
            1,
            Frame::Invoke {
                id: "node:1".into(),
                path: vec![],
                target: "t".into(),
                method: "echo".into(),
                args: data(json!("still here")),
                sync: false,
                awaited: true,
            },
        );
        (echoed, remote)
    });
    let (echoed, _remote) = remote.await.unwrap();
    assert_eq!(echoed, json!("still here"));
    assert!(peer.close_reason().is_none());
}

/// A cancel is resolved by the callee's `ack`: the caller's cancelled entry
/// goes, and the session goes on (#1099).
/// guarantee: bridge/cancel-reaches-callee
#[tokio::test(flavor = "multi_thread")]
async fn an_ack_resolves_a_cancel_and_drains_the_table() {
    let (peer, far) = connected(Arc::new(EchoCall));
    let far = tokio::task::spawn_blocking(move || Remote::start(far))
        .await
        .unwrap();
    peer.ready().await.unwrap();
    let caller = peer.clone();
    let script = tokio::task::spawn_blocking(move || {
        let mut remote = far;
        let pending = caller
            .invoke_started("t", "slow", Value::Undefined)
            .expect("the call is sent");
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("the call expected")
        };
        drop(pending);
        let Frame::Cancel { id: cancelled } = remote.read() else {
            panic!("the cancel expected")
        };
        assert_eq!(cancelled, id);
        assert_eq!(caller.cancelled(), 1, "the cancelled entry is kept");
        remote.send(Frame::Ack {
            id: cancelled.clone(),
        });
        let echoed = remote.call(2, invoke("node:2", "echo", false));
        (echoed, remote)
    });
    let (echoed, _remote) = script.await.unwrap();
    assert_eq!(echoed, json!([]));
    assert_eq!(peer.cancelled(), 0, "the acknowledgement drains the entry");
    assert_eq!(peer.orphans(), 0);
    assert!(peer.close_reason().is_none());
}

/// A reply that crossed the cancel is a late reply: discarded and counted,
/// and the `ack` that follows clears nothing (the entry is gone) without
/// ending the session (#1099).
#[tokio::test(flavor = "multi_thread")]
async fn a_late_reply_before_the_ack_is_dropped_and_the_session_goes_on() {
    let (peer, far) = connected(Arc::new(EchoCall));
    let far = tokio::task::spawn_blocking(move || Remote::start(far))
        .await
        .unwrap();
    peer.ready().await.unwrap();
    let caller = peer.clone();
    let script = tokio::task::spawn_blocking(move || {
        let mut remote = far;
        let pending = caller
            .invoke_started("t", "slow", Value::Undefined)
            .expect("the call is sent");
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("the call expected")
        };
        drop(pending);
        let Frame::Cancel { id: cancelled } = remote.read() else {
            panic!("the cancel expected")
        };
        assert_eq!(cancelled, id);
        // Written before the cancel was read: on its way already.
        remote.ret(cancelled.clone(), data(json!("late")));
        remote.send(Frame::Ack { id: cancelled });
        let echoed = remote.call(2, invoke("node:2", "echo", false));
        (echoed, remote)
    });
    let (echoed, _remote) = script.await.unwrap();
    assert_eq!(echoed, json!([]));
    assert_eq!(peer.orphans(), 1, "the crossed reply is dropped");
    assert_eq!(peer.cancelled(), 0);
    assert!(peer.close_reason().is_none());
}

/// A reply after the `ack` is the one reply a conforming callee never sends:
/// it is an unknown call and ends the session (SESS-41, #1099).
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_after_the_ack_ends_the_session() {
    let (peer, far) = connected(Arc::new(EchoCall));
    let far = tokio::task::spawn_blocking(move || Remote::start(far))
        .await
        .unwrap();
    peer.ready().await.unwrap();
    let caller = peer.clone();
    let script = tokio::task::spawn_blocking(move || {
        let mut remote = far;
        let pending = caller
            .invoke_started("t", "slow", Value::Undefined)
            .expect("the call is sent");
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("the call expected")
        };
        drop(pending);
        let Frame::Cancel { id: cancelled } = remote.read() else {
            panic!("the cancel expected")
        };
        assert_eq!(cancelled, id);
        remote.send(Frame::Ack {
            id: cancelled.clone(),
        });
        // Read the session's answer to a later call first: the ack was taken.
        remote.call(2, invoke("node:2", "echo", false));
        remote.send(Frame::Return {
            id: cancelled,
            value: data(json!("after the ack")),
        });
        remote
    });
    let _remote = script.await.unwrap();
    tokio::time::timeout(STEP, peer.closed()).await.unwrap();
    assert!(
        matches!(peer.close_reason(), Some(Error::Transport(reason)) if reason.contains("response for unknown call")),
        "{:?}",
        peer.close_reason()
    );
}

/// An `ack` for a call this side did not cancel changes nothing: the cancel
/// may have crossed a reply that cleared the entry (#1099).
#[tokio::test(flavor = "multi_thread")]
async fn an_ack_without_a_cancelled_entry_is_ignored() {
    let (peer, far) = connected(Arc::new(EchoCall));
    let script = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(far);
        remote.send(Frame::Ack {
            id: "node:99".into(),
        });
        let echoed = remote.call(1, invoke("node:1", "echo", false));
        (echoed, remote)
    });
    let _remote = script.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// A queued call a cancel names is dropped without running and without a
/// reply; the cancel is acknowledged, and the table does not grow with
/// cancellations (#1099).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_cancelled_call_is_dropped_and_acknowledged() {
    struct Held {
        started: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
        ran: Arc<AtomicUsize>,
    }
    impl Dispatch for Held {
        fn invoke(&self, _: &Connection, _: &str, method: &str, args: Value) -> Reply {
            if method == "echo" {
                return Ok(args);
            }
            if method == "rows.ended" {
                self.started.lock().unwrap().send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
            } else if method == "events.dispatch" {
                self.ran.fetch_add(1, Ordering::SeqCst);
            }
            Ok(Value::Undefined)
        }
    }
    let (started, has_started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let held = Arc::new(Held {
        started: Mutex::new(started),
        release: Mutex::new(released),
        ran: Arc::new(AtomicUsize::new(0)),
    });
    let (peer, far) = connected(held.clone() as Arc<dyn Dispatch>);
    let script = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(far);
        remote.send(Frame::Invoke {
            id: "node:1".into(),
            path: vec![],
            target: String::new(),
            method: "rows.ended".into(),
            args: data(json!([])),
            sync: false,
            awaited: true,
        });
        has_started.recv_timeout(STEP).expect("rows.ended runs");
        remote.send(Frame::Invoke {
            id: "node:2".into(),
            path: vec![],
            target: String::new(),
            method: "events.dispatch".into(),
            args: data(json!([{ "name": "t/e", "mode": "parallel", "args": [] }])),
            sync: false,
            awaited: true,
        });
        // Queued behind `rows.ended`, still in `calls.incoming`.
        remote.send(Frame::Cancel {
            id: "node:2".into(),
        });
        assert!(
            matches!(remote.read(), Frame::Ack { id } if id == "node:2"),
            "the queued cancel is acknowledged"
        );
        release.send(()).unwrap();
        assert!(
            matches!(remote.read(), Frame::Return { id, .. } if id == "node:1"),
            "the held operation answers"
        );
        let echoed = remote.call(3, invoke("node:3", "echo", false));
        (echoed, remote)
    });
    let (echoed, _remote) = script.await.unwrap();
    assert_eq!(echoed, json!([]));
    assert_eq!(held.ran.load(Ordering::SeqCst), 0, "the call never ran");
    assert_eq!(peer.cancelled(), 0);
    assert!(peer.close_reason().is_none());
}

/// A running call a cancel names finishes; its result is dropped, the cancel
/// is acknowledged, and no reply follows (#1099).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_cancelled_call_is_acknowledged_and_its_reply_dropped() {
    struct Slow {
        started: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl Dispatch for Slow {
        fn invoke(&self, _: &Connection, _: &str, method: &str, args: Value) -> Reply {
            if method == "echo" {
                return Ok(args);
            }
            self.started.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            Ok(Value::List(vec![Value::Data(json!("the result"))]))
        }
    }
    let (started, has_started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (peer, far) = connected(Arc::new(Slow {
        started: Mutex::new(started),
        release: Mutex::new(released),
    }));
    let script = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(far);
        remote.send(Frame::Invoke {
            id: "node:1".into(),
            path: vec![],
            target: "t".into(),
            method: "slow".into(),
            args: data(json!([])),
            sync: false,
            awaited: true,
        });
        has_started.recv_timeout(STEP).expect("the call runs");
        remote.send(Frame::Cancel {
            id: "node:1".into(),
        });
        assert!(
            matches!(remote.read(), Frame::Ack { id } if id == "node:1"),
            "the running cancel is acknowledged"
        );
        release.send(()).unwrap();
        // Any reply to node:1 would be written before this call's.
        let echoed = remote.call(2, invoke("node:2", "echo", false));
        (echoed, remote)
    });
    let (echoed, _remote) = script.await.unwrap();
    assert_eq!(echoed, json!([]));
    tokio::time::timeout(STEP, peer.drain()).await.unwrap();
    assert_eq!(peer.cancelled(), 0);
    assert!(peer.close_reason().is_none());
}

/// An `emit` dispatch already admitted keeps its turn when its caller gives
/// up: `cancel` drops queued calls, but not this one (events protocol §5.7).
/// The ordered task is held inside an earlier operation, so the dispatch is
/// still queued when the cancel is read — the race the conformance test
/// `an_emit_is_not_cancelled` lost about half the time (#1121).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_emit_dispatch_stays_queued() {
    struct Held {
        started: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
        dispatched: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }
    impl Dispatch for Held {
        fn invoke(&self, _: &Connection, _: &str, method: &str, args: Value) -> Reply {
            if method == "echo" {
                return Ok(args);
            }
            if method == "rows.ended" {
                self.started.lock().unwrap().send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
            } else if method == "events.dispatch" {
                if let Some(sender) = self.dispatched.lock().unwrap().take() {
                    let _ = sender.send(());
                }
            }
            Ok(Value::Undefined)
        }
    }
    let (started, has_started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (dispatched, was_dispatched) = tokio::sync::oneshot::channel();
    let held = Arc::new(Held {
        started: Mutex::new(started),
        release: Mutex::new(released),
        dispatched: Mutex::new(Some(dispatched)),
    });
    let (peer, _far) = connected(held);
    peer.receive(hello(ENDPOINT_PROTOCOL)).unwrap();
    // An ordered operation in progress: the dispatch admitted behind it is
    // still in `calls.incoming`, so the cancel below can reach it.
    peer.receive(Frame::Invoke {
        id: "node:1".into(),
        path: vec![],
        target: String::new(),
        method: "rows.ended".into(),
        args: data(json!([])),
        sync: false,
        awaited: true,
    })
    .unwrap();
    has_started.recv().unwrap();
    peer.receive(Frame::Invoke {
        id: "node:2".into(),
        path: vec![],
        target: String::new(),
        method: "events.dispatch".into(),
        args: data(json!([{ "name": "t/e", "mode": "emit", "args": [] }])),
        sync: false,
        awaited: true,
    })
    .unwrap();
    peer.receive(Frame::Cancel {
        id: "node:2".into(),
    })
    .unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(STEP, was_dispatched)
        .await
        .expect("the cancelled emit dispatch still starts")
        .unwrap();
    assert!(peer.close_reason().is_none());
}

fn invoke(id: &str, method: &str, sync: bool) -> Frame {
    Frame::Invoke {
        id: id.into(),
        path: vec![],
        target: "t".into(),
        method: method.into(),
        args: data(json!([])),
        sync,
        awaited: true,
    }
}

/// What the far ends of the cancellation and object tests declare: they run
/// one stack, not reentrant (Node's profile).
const ONE_STACK: [&str; 1] = ["sync-stack"];
/// How long a step of those tests may take before it counts as hung.
const STEP: std::time::Duration = std::time::Duration::from_secs(20);

/// A synchronous call cancelled while it runs keeps its mark until it
/// finishes (its reply is dropped and the cancel acknowledged): a forward it
/// makes afterwards is still a hop, and one closing a cycle is refused. Session A's far end calls `hold`; it is cancelled
/// while running; B's far end calls `work`, which B forwards to A (A's far
/// end is busy, so it waits); then `hold` forwards to B, which waits for A:
/// the cycle.
/// guarantee: bridge/sync-wait-cycle-refused
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_synchronous_call_cancelled_keeps_its_mark() {
    struct Hold {
        started: Mutex<mpsc::Sender<()>>,
        release: Mutex<mpsc::Receiver<()>>,
        outcome: Mutex<mpsc::Sender<Reply>>,
        other: std::sync::OnceLock<Connection>,
    }
    impl Dispatch for Hold {
        fn invoke(&self, peer: &Connection, _: &str, method: &str, args: Value) -> Reply {
            if method == "echo" {
                return Ok(args);
            }
            self.started.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            let other = self.other.get().unwrap();
            let forwarded = other.forward(peer, || other.invoke("t", "work", Value::List(vec![])));
            self.outcome.lock().unwrap().send(forwarded).unwrap();
            Ok(Value::Undefined)
        }
    }
    /// Forwards every call to the other session.
    struct Forward(std::sync::OnceLock<Connection>);
    impl Dispatch for Forward {
        fn invoke(&self, peer: &Connection, target: &str, method: &str, args: Value) -> Reply {
            let other = self.0.get().unwrap();
            other.forward(peer, || other.invoke(target, method, args))
        }
    }
    let (started, has_started) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let (outcome, outcomes) = mpsc::channel();
    let hold = Arc::new(Hold {
        started: Mutex::new(started),
        release: Mutex::new(released),
        outcome: Mutex::new(outcome),
        other: std::sync::OnceLock::new(),
    });
    let forward = Arc::new(Forward(std::sync::OnceLock::new()));
    let (a, far_a) = connected(hold.clone());
    let (b, far_b) = connected(forward.clone());
    assert!(hold.other.set(b.clone()).is_ok());
    assert!(forward.0.set(a.clone()).is_ok());
    let (a_tag, closing) = (a.tag().to_owned(), (a.clone(), b.clone()));
    let script = tokio::task::spawn_blocking(move || {
        let mut far_a = Remote::start_declaring(far_a, &ONE_STACK);
        let mut far_b = Remote::start_declaring(far_b, &ONE_STACK);
        far_a.send(invoke("node:1", "hold", true));
        has_started.recv_timeout(STEP).expect("hold runs");
        far_a.send(Frame::Cancel {
            id: "node:1".into(),
        });
        // The callee resolves the cancel: it will answer no more.
        assert!(matches!(far_a.read(), Frame::Ack { id } if id == "node:1"));
        // Read after the cancel: the cancel was handled.
        far_a.call(2, invoke("node:2", "echo", false));
        assert_eq!(
            waits::marks_of(&a_tag),
            1,
            "the running call keeps its mark"
        );
        far_b.send(invoke("node:1", "work", true));
        let Frame::Invoke { id: work, .. } = far_a.read() else {
            panic!("the forwarded work expected")
        };
        release.send(()).unwrap();
        let refused = outcomes.recv_timeout(STEP);
        if refused.is_err() {
            // Sent instead of refused: it waits for ever. End both sessions
            // so nothing stays blocked.
            closing.0.close(Error::Transport("test over".into()));
            closing.1.close(Error::Transport("test over".into()));
        }
        assert!(
            matches!(&refused, Ok(Err(Error::SyncWaitCycle(message)))
                if message.ends_with(" would wait on itself (synchronous calls)")
                    && !message.contains(':')),
            "the forward closing the cycle is refused, naming the call: {refused:?}"
        );
        let deadline = std::time::Instant::now() + STEP;
        while waits::marks_of(&a_tag) != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the cancelled call leaves the wait graph when it finishes"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        far_a.ret(work, data(json!("worked")));
        match far_b.read() {
            Frame::Return { id, value } if id == "node:1" => {
                assert_eq!(data_of(value), json!("worked"));
            }
            _ => panic!("the reply to work expected"),
        }
        assert_eq!(waits::marks_of(&a_tag), 0);
    });
    script.await.unwrap();
}

/// A synchronous `await` cancelled while the future is awaited on the
/// caller's behalf leaves the wait graph: its mark goes with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_awaited_call_leaves_no_mark() {
    struct Later(Mutex<mpsc::Sender<()>>);
    impl Dispatch for Later {
        fn invoke(&self, _: &Connection, _: &str, method: &str, args: Value) -> Reply {
            if method == "echo" {
                return Ok(args);
            }
            let polled = self.0.lock().unwrap().clone();
            Ok(Value::future(async move {
                let _ = polled.send(());
                std::future::pending::<Reply>().await
            }))
        }
    }
    let (polled, was_polled) = mpsc::channel();
    let (a, far) = connected(Arc::new(Later(Mutex::new(polled))));
    let tag = a.tag().to_owned();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &ONE_STACK);
        far.send(invoke("node:1", "later", false));
        let (reference, kind) = match far.read() {
            Frame::Return { id, value } if id == "node:1" => granted(&value),
            _ => panic!("the future expected"),
        };
        assert_eq!(kind, Kind::Future);
        far.send(Frame::Await {
            id: "node:2".into(),
            path: vec![],
            reference,
            sync: true,
            awaited: true,
        });
        // Polled once awaited on the caller's behalf.
        was_polled
            .recv_timeout(STEP)
            .expect("the future is awaited");
        assert_eq!(waits::marks_of(&tag), 1);
        far.send(Frame::Cancel {
            id: "node:2".into(),
        });
        assert!(matches!(far.read(), Frame::Ack { id } if id == "node:2"));
        far.call(3, invoke("node:3", "echo", false));
        assert_eq!(waits::marks_of(&tag), 0, "the cancelled await is unmarked");
    });
    script.await.unwrap();
    drop(a);
}

/// #1005: a far end that stopped reading (a suspended process, a slow
/// link) holds neither the thread that made the frame nor the other
/// sessions of the process, and what waited for it goes out in order once
/// it reads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_to_a_peer_that_stopped_reading_wait_in_order_and_hold_nobody() {
    let (peer, mut remote) = pair();
    send(&mut remote, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    assert!(
        matches!(read(&mut remote), Frame::Hello { .. }),
        "the greeting"
    );
    const COUNT: usize = 200;
    let sending = peer.clone();
    let (sent, sending_done) = mpsc::channel();
    std::thread::spawn(move || {
        // More frames than the memory channel buffers (64): a send to a
        // far end that reads nothing must not wait for it.
        let mut started = Vec::new();
        for n in 0..COUNT {
            let args = Value::List(vec![Value::Data(json!(n))]);
            started.push(sending.invoke_started("", "echo", args).unwrap());
        }
        let _ = sent.send(());
    });
    sending_done
        .recv_timeout(STEP)
        .expect("a far end that reads nothing held the thread sending to it");
    // Another client attaches meanwhile, and its far end reads and answers.
    let (other, mut far) = pair();
    send(&mut far, hello(ENDPOINT_PROTOCOL));
    other.ready().await.unwrap();
    // The far end reads again: every frame it waited for, in the order the
    // calls were made.
    for n in 1..=COUNT {
        let Frame::Invoke { id, args, .. } = read(&mut remote) else {
            panic!("invoke expected")
        };
        assert_eq!(id, format!("rust:{n}"), "frame {n} out of order");
        let WireValue::List(mut arguments) = args else {
            panic!("the arguments expected")
        };
        assert_eq!(
            data_of(arguments.remove(0)),
            json!(n - 1),
            "frame {n} changed"
        );
    }
}

/// #1005: by default nothing bounds what waits for a far end that never
/// reads — more than the 8 MiB a fixed limit would have held — and it all
/// goes out, in order, once the far end reads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_far_end_that_never_reads_keeps_its_frames_by_default() {
    let (local, mut remote) = far_pair();
    let (local, halt) = holding(local);
    let peer = Connection::open(local, Arc::new(NoExports), rust()).unwrap();
    send(&mut remote, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    assert!(
        matches!(read(&mut remote), Frame::Hello { .. }),
        "the greeting"
    );
    halt.hold();
    // Past what a fixed 8 MiB limit would hold: the writer waits on the far
    // end, so every frame is in the session's queue.
    const COUNT: usize = 40;
    let chunk = Value::Data(json!("x".repeat(256 << 10)));
    let mut started = Vec::new();
    for _ in 0..COUNT {
        let call = peer
            .invoke_started("", "echo", Value::List(vec![chunk.clone()]))
            .expect("nothing bounds the queue by default");
        started.push(call);
    }
    assert!(peer.close_reason().is_none(), "the session goes on");
    // The far end reads again: every frame, in order.
    halt.go();
    for n in 1..=COUNT {
        let Frame::Invoke { id, .. } = read(&mut remote) else {
            panic!("invoke expected")
        };
        assert_eq!(id, format!("rust:{n}"), "frame {n} out of order");
    }
    drop(started);
}

/// #1005: the limit a host turns on ends the session, saying how far the
/// far end is behind, rather than queueing for it beyond it; what was
/// queued goes with the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_limit_the_host_turns_on_ends_a_far_end_that_never_reads() {
    /// The frame the `n`th call of this test is written as.
    fn frame(n: u64) -> Frame {
        Frame::Invoke {
            id: format!("rust:{n}"),
            path: vec![],
            target: "".into(),
            method: "echo".into(),
            args: WireValue::List(Vec::new()),
            sync: false,
            awaited: true,
        }
    }
    let size = serde_json::to_vec(&frame(1)).unwrap().len();
    // What §7 of `docs/design-remote-session-2026-10-28.md` prints, word for
    // word: two frames of 101 bytes.
    assert_eq!(size, 101, "the frame the design doc counts");
    let (local, mut remote) = far_pair();
    let (local, halt) = holding(local);
    let peer = Connection::open_with(
        local,
        Arc::new(NoExports),
        rust(),
        SessionOptions {
            outbound_limit: Some(2 * size),
            ..Default::default()
        },
    )
    .unwrap();
    send(&mut remote, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    assert!(
        matches!(read(&mut remote), Frame::Hello { .. }),
        "the greeting"
    );
    halt.hold();
    // The writer takes the first frame and waits on the far end with it;
    // two wait behind it, and the fourth is over the limit.
    let first = peer.invoke_started("", "echo", Value::List(Vec::new()));
    halt.held();
    let second = peer
        .invoke_started("", "echo", Value::List(Vec::new()))
        .expect("within the limit");
    let third = peer
        .invoke_started("", "echo", Value::List(Vec::new()))
        .expect("within the limit");
    let error = match peer.invoke_started("", "echo", Value::List(Vec::new())) {
        Ok(_) => panic!("over the limit"),
        Err(error) => error,
    };
    assert_eq!(
        error.to_string(),
        format!(
            "the far end is not reading: 2 messages, {} bytes waited for it",
            2 * size
        )
    );
    assert_eq!(
        error.code(),
        Some(crate::session::code::PEER_GONE),
        "a program decides by the code"
    );
    assert!(peer.close_reason().is_some(), "the session ended");
    assert!(
        peer.invoke_started("", "echo", Value::List(Vec::new()))
            .is_err(),
        "no more calls after it"
    );
    drop((first, second, third));
    halt.go();
}

/// #1005: the edges of a limit: an empty queue takes one frame whatever
/// the limit, `0` included, and the frame the writer already holds waits
/// outside the count, so only the queue behind it is bounded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limit_of_zero_still_takes_one_frame_at_a_time() {
    /// The frame the `n`th call of this test is written as.
    fn frame(n: u64) -> Frame {
        Frame::Invoke {
            id: format!("rust:{n}"),
            path: vec![],
            target: "".into(),
            method: "echo".into(),
            args: WireValue::List(Vec::new()),
            sync: false,
            awaited: true,
        }
    }
    let size = serde_json::to_vec(&frame(1)).unwrap().len();
    let (local, mut remote) = far_pair();
    let (local, halt) = holding(local);
    let peer = Connection::open_with(
        local,
        Arc::new(NoExports),
        rust(),
        SessionOptions {
            outbound_limit: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    send(&mut remote, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    assert!(
        matches!(read(&mut remote), Frame::Hello { .. }),
        "the greeting"
    );
    halt.hold();
    // The writer takes the first frame and waits on the far end with it.
    let first = peer
        .invoke_started("", "echo", Value::List(Vec::new()))
        .expect("an empty queue takes one frame, whatever the limit");
    halt.held();
    // The queue is empty again (the writer holds that frame), so a second
    // one is taken too: what is bounded is what waits behind it.
    let second = peer
        .invoke_started("", "echo", Value::List(Vec::new()))
        .expect("the frame the writer holds is not counted");
    let error = match peer.invoke_started("", "echo", Value::List(Vec::new())) {
        Ok(_) => panic!("over the limit of 0"),
        Err(error) => error,
    };
    assert_eq!(
        error.to_string(),
        format!("the far end is not reading: 1 messages, {size} bytes waited for it")
    );
    drop((first, second));
    halt.go();
}

/// A channel whose sending side waits on the test once [`Halt::hold`] is
/// called: a far end that reads nothing, with the session's queue
/// countable.
fn holding(local: Channel) -> (Channel, Halt) {
    let halt = Halt::default();
    let channel = Channel {
        sender: Box::new(Held {
            inner: local.sender,
            halt: halt.clone(),
        }),
        receiver: local.receiver,
        closer: local.closer,
    };
    (channel, halt)
}

/// Whether a [`Held`] sender waits, and the test's side of it.
#[derive(Clone, Default)]
struct Halt {
    /// Sends wait while this is set.
    holding: Arc<AtomicBool>,
    /// A send is waiting now.
    stuck: Arc<AtomicBool>,
}

impl Halt {
    /// From now on, sends wait.
    fn hold(&self) {
        self.holding.store(true, Ordering::SeqCst);
    }

    /// Wait until a send waits on the test.
    fn held(&self) {
        let deadline = std::time::Instant::now() + STEP;
        while !self.stuck.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the writer is not waiting on the far end"
            );
            std::thread::yield_now();
        }
    }

    /// Sends go again.
    fn go(&self) {
        self.holding.store(false, Ordering::SeqCst);
    }
}

/// A [`Sender`] that waits while its [`Halt`] holds.
struct Held {
    inner: Box<dyn Sender>,
    halt: Halt,
}

impl Sender for Held {
    fn send(&mut self, message: &[u8]) -> Result<(), ChannelError> {
        if self.halt.holding.load(Ordering::SeqCst) {
            self.halt.stuck.store(true, Ordering::SeqCst);
            while self.halt.holding.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            self.halt.stuck.store(false, Ordering::SeqCst);
        }
        self.inner.send(message)
    }
    fn max_message(&self) -> Option<usize> {
        self.inner.max_message()
    }
}

/// Closing does not wait for the writer: a far end that stopped reading
/// holds its send (some platforms do not wake one when the stream is shut
/// down, `pipe::lines`), and closing goes on without it. Before (#1005),
/// closing waited for the writer lock, which that send held.
#[tokio::test(flavor = "multi_thread")]
async fn explicit_close_does_not_wait_for_a_writer_whose_peer_stopped_reading() {
    /// A channel that holds what is sent once it is armed, until the test
    /// lets it go, and whose close does not wake it.
    struct Held {
        inner: Box<dyn Sender>,
        armed: Arc<AtomicBool>,
        blocked: mpsc::Sender<()>,
        go: mpsc::Receiver<()>,
        returned: mpsc::Sender<()>,
    }
    impl Sender for Held {
        fn send(&mut self, message: &[u8]) -> Result<(), ChannelError> {
            if !self.armed.load(Ordering::SeqCst) {
                return self.inner.send(message);
            }
            self.blocked.send(()).unwrap();
            let _ = self.go.recv();
            let _ = self.returned.send(());
            Err(ChannelError::Closed {
                reason: "released".into(),
            })
        }
        fn max_message(&self) -> Option<usize> {
            self.inner.max_message()
        }
    }
    let (local, mut remote) = far_pair();
    let (entered, blocked) = mpsc::channel();
    let (go, released) = mpsc::channel();
    let (returned, written) = mpsc::channel();
    let armed = Arc::new(AtomicBool::new(false));
    let held = Channel {
        sender: Box::new(Held {
            inner: local.sender,
            armed: armed.clone(),
            blocked: entered,
            go: released,
            returned,
        }),
        receiver: local.receiver,
        closer: local.closer,
    };
    let peer = Connection::open(held, Arc::new(NoExports), rust()).unwrap();
    send(&mut remote, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    armed.store(true, Ordering::SeqCst);
    // A frame for the far end, written by the writer thread, which stops.
    let frame = peer
        .invoke_started("", "echo", Value::List(Vec::new()))
        .unwrap();
    blocked
        .recv_timeout(STEP)
        .expect("the writer waits for the far end");
    let closing = peer.clone();
    let (closed, closing_done) = mpsc::channel();
    std::thread::spawn(move || {
        closing.close(Error::Transport("explicit close".into()));
        let _ = closed.send(());
    });
    closing_done
        .recv_timeout(STEP)
        .expect("closing waited for the writer");
    // The send let go of, the writer thread ends.
    go.send(()).unwrap();
    written.recv_timeout(STEP).expect("the send returned");
    peer.closed().await;
    drop(frame);
}

/// What ends a session is what it was closed with, though closing wakes
/// its reader, which sees its channel end and closes it too: here the
/// reader is let finish first. Not recorded before the reader woke, the
/// session ended as `peer disconnected`, and an object from a runtime
/// whose process exited said `runtime py disconnected` (#965).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_closed_with_a_reason_ends_with_it_though_its_reader_wakes_first() {
    /// Closes the channel, then, the first time, waits until the session
    /// recorded why it ended: the reader's close, if it got there first.
    struct ReaderFirst {
        closer: Arc<dyn Closer>,
        session: Arc<std::sync::OnceLock<std::sync::Weak<SessionState>>>,
        waited: AtomicBool,
    }
    impl Closer for ReaderFirst {
        fn close(&self, why: crate::channel::Close) {
            self.closer.close(why);
            if self.waited.swap(true, Ordering::SeqCst) {
                return;
            }
            let Some(session) = self.session.get().and_then(std::sync::Weak::upgrade) else {
                return;
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while Connection(session.clone()).close_reason().is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the reader closed nothing"
                );
                std::thread::yield_now();
            }
        }
    }
    let (local, mut far) = far_pair();
    let session = Arc::default();
    let local = Channel {
        closer: Arc::new(ReaderFirst {
            closer: local.closer,
            session: Arc::clone(&session),
            waited: AtomicBool::new(false),
        }),
        ..local
    };
    let peer = Connection::open(local, Arc::new(NoExports), rust()).unwrap();
    session.set(Arc::downgrade(&peer.0)).unwrap();
    send(&mut far, hello(ENDPOINT_PROTOCOL));
    peer.ready().await.unwrap();
    peer.close(Error::Transport(
        "the process exited with exit status: 1".into(),
    ));
    assert_eq!(
        peer.close_reason().map(|error| error.to_string()),
        Some(Error::Transport("the process exited with exit status: 1".into()).to_string())
    );
    assert_eq!(peer.0.end.get().map(String::as_str), Some("exited"));
}

/// A scripted peer on the far end of a connection, after the handshake.
struct Remote {
    reader: Far,
    writer: Far,
}
impl Remote {
    fn start(stream: Far) -> Self {
        let mut remote = Self {
            reader: stream.try_clone().unwrap(),
            writer: stream,
        };
        assert!(matches!(
            remote.read(),
            Frame::Hello {
                version: ENDPOINT_PROTOCOL,
                ..
            }
        ));
        remote.send(hello(ENDPOINT_PROTOCOL));
        remote
    }
    fn read(&mut self) -> Frame {
        read(&mut self.reader)
    }
    fn send(&mut self, frame: Frame) {
        send(&mut self.writer, frame)
    }
    fn ret(&mut self, id: String, value: WireValue) {
        self.send(Frame::Return { id, value })
    }
    /// Make call `node:{n}` and read its return value.
    fn call(&mut self, n: u64, frame: Frame) -> Json {
        self.send(frame);
        match self.read() {
            Frame::Return { id, value } if id == format!("node:{n}") => data_of(value),
            _ => panic!("return of node:{n} expected"),
        }
    }
}
fn reference(id: u64, kind: Kind, home: bool) -> WireValue {
    WireValue::Reference {
        id,
        kind,
        home,
        origin: vec![],
    }
}
fn data(value: Json) -> WireValue {
    WireValue::Data(value)
}
fn data_of(value: WireValue) -> Json {
    match value {
        WireValue::Data(value) => value,
        _ => panic!("data expected"),
    }
}
fn granted(value: &WireValue) -> (u64, Kind) {
    match value {
        WireValue::Reference {
            id,
            kind,
            home: false,
            ..
        } => (*id, *kind),
        _ => panic!("granted reference expected"),
    }
}
fn ids(path: &[&str]) -> Vec<String> {
    path.iter().map(|id| id.to_string()).collect()
}
fn connected(dispatch: Arc<dyn Dispatch>) -> (Connection, Far) {
    let (local, remote) = far_pair();
    (Connection::open(local, dispatch, rust()).unwrap(), remote)
}

#[test]
fn rebase_tags_the_source_restores_the_target_and_keeps_third_sessions() {
    let path = ids(&["node:3", "rust:5", "s2/node:1", "s7/rust:2"]);
    assert_eq!(
        rebase(&path, "s1", "s2"),
        ids(&["s1/node:3", "s1/rust:5", "node:1", "s7/rust:2"])
    );
    // Forwarding back restores the original chain.
    assert_eq!(rebase(&rebase(&path, "s1", "s2"), "s2", "s1"), path);
    assert!(rebase(&[], "s1", "s2").is_empty());
}

/// A native call id, as the runtimes write them: an endpoint of lowercase
/// letters, digits and `-`, a colon, and a number without a leading zero.
fn native_id() -> impl Strategy<Value = String> {
    ("[a-z][a-z0-9-]{0,7}", 1u64..10_000)
        .prop_map(|(endpoint, number)| format!("{endpoint}:{number}"))
}

/// A session tag on the wire: `s` and digits (a process draws a 15-digit
/// nonce and a counter, but `rebase` treats every `s[0-9]+` alike).
fn session_tag() -> impl Strategy<Value = String> {
    "[1-9][0-9]{0,8}".prop_map(|digits| format!("s{digits}"))
}

/// An entry of a call chain: a native id, or another session's tagged id.
fn chain_entry() -> impl Strategy<Value = String> {
    prop_oneof![
        2 => native_id(),
        3 => (session_tag(), native_id()).prop_map(|(tag, id)| format!("{tag}/{id}")),
    ]
}

fn no_entry_of(tag: &str, path: &[String]) -> bool {
    path.iter()
        .all(|entry| entry.split_once('/').is_none_or(|(t, _)| t != tag))
}

proptest! {
    /// guarantee: bridge/call-chains-across-processes
    ///
    /// A chain rewritten for another session and back is the same chain:
    /// a native id comes back native, the target's own entries come back
    /// untagged to it, and entries of third sessions keep their tag. A
    /// chain in one session's terms carries none of its own tags, so that
    /// is the input the rewrite is a bijection on (SYN-5-12, M1-7.2-2).
    #[test]
    fn rewriting_a_chain_to_another_session_and_back_restores_it(
        from in session_tag(),
        to in session_tag(),
        path in prop::collection::vec(chain_entry(), 0..=8),
    ) {
        prop_assume!(from != to);
        prop_assume!(no_entry_of(&from, &path));
        let rewritten = rebase(&path, &from, &to);
        prop_assert_eq!(&rebase(&rewritten, &to, &from), &path);
    }

    /// guarantee: bridge/call-chains-across-processes
    ///
    /// The rewrite is the rule itself: a native entry gets the source's
    /// tag, an entry of the target returns to its native id, and any other
    /// entry is untouched. In particular no foreign tag becomes native.
    #[test]
    fn rewriting_keeps_foreign_tags_and_restores_only_the_targets(
        from in session_tag(),
        to in session_tag(),
        path in prop::collection::vec(chain_entry(), 0..=8),
    ) {
        prop_assume!(from != to);
        let rewritten = rebase(&path, &from, &to);
        for (before, after) in path.iter().zip(&rewritten) {
            let expected = match before.split_once('/') {
                Some((tag, id)) if tag == to => id.to_owned(),
                Some(_) => before.clone(),
                None => format!("{from}/{before}"),
            };
            prop_assert_eq!(after, &expected);
            if let Some((tag, _)) = before.split_once('/') {
                if tag != to {
                    prop_assert_eq!(after, before);
                    prop_assert!(after.contains('/'), "{after} is not tagged");
                }
            } else {
                prop_assert!(after.contains('/'), "{after} is not tagged");
            }
        }
    }

    /// guarantee: bridge/call-chains-across-processes
    ///
    /// An id belongs to one session: rewriting a chain is injective, so two
    /// different chains never become one (and a call is never mistaken for
    /// another).
    #[test]
    fn rewriting_a_chain_is_injective(
        from in session_tag(),
        to in session_tag(),
        a in prop::collection::vec(chain_entry(), 0..=8),
        b in prop::collection::vec(chain_entry(), 0..=8),
    ) {
        prop_assume!(from != to);
        prop_assume!(a != b);
        prop_assume!(no_entry_of(&from, &a) && no_entry_of(&from, &b));
        prop_assert_ne!(rebase(&a, &from, &to), rebase(&b, &from, &to));
    }

    /// guarantee: bridge/call-chains-across-processes
    ///
    /// A chain that passes through k sessions and comes back the same way
    /// is the chain it started as: each session restores only its own
    /// entries (SYN-5-12).
    #[test]
    fn rewriting_through_k_sessions_and_back_restores_the_chain(
        sessions in prop::collection::vec(session_tag(), 2..=5),
        path in prop::collection::vec(chain_entry(), 0..=8),
    ) {
        prop_assume!(sessions.windows(2).all(|pair| pair[0] != pair[1]));
        prop_assume!(no_entry_of(&sessions[0], &path));
        let mut rewritten = path.clone();
        for pair in sessions.windows(2) {
            rewritten = rebase(&rewritten, &pair[0], &pair[1]);
        }
        for pair in sessions.windows(2).rev() {
            rewritten = rebase(&rewritten, &pair[1], &pair[0]);
        }
        prop_assert_eq!(rewritten, path);
    }
}

/// What the far end said in its greeting (SESS-23, SESS-24, CHN-2-8), as a
/// test decides it: only the protocol version, the endpoint and the
/// expected endpoint decide; capabilities are declared, never required
/// (SESS-25).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandshakeVerdict {
    Ready,
    Incompatible,
    IdentityMismatch,
}

fn reference_handshake(
    local: &str,
    expected: Option<&str>,
    version: u32,
    endpoint: Option<&str>,
) -> HandshakeVerdict {
    if version != ENDPOINT_PROTOCOL {
        return HandshakeVerdict::Incompatible;
    }
    let Some(endpoint) = endpoint else {
        return HandshakeVerdict::Incompatible;
    };
    let Ok(endpoint) = PeerId::new(endpoint) else {
        return HandshakeVerdict::Incompatible;
    };
    if let Some(expected) = expected {
        if expected != endpoint.as_str() {
            return HandshakeVerdict::IdentityMismatch;
        }
    }
    if endpoint.as_str() == local {
        return HandshakeVerdict::IdentityMismatch;
    }
    HandshakeVerdict::Ready
}

fn verdict_of(result: &Result<(), Error>) -> HandshakeVerdict {
    match result {
        Ok(()) => HandshakeVerdict::Ready,
        Err(Error::Handshake(Handshake::Incompatible(_))) => HandshakeVerdict::Incompatible,
        Err(Error::Handshake(Handshake::IdentityMismatch(_))) => HandshakeVerdict::IdentityMismatch,
        Err(other) => panic!("not a handshake decision: {other:?}"),
    }
}

/// The id of an endpoint that greets: lowercase letters, digits and `-`.
fn endpoint_id() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9-]{0,7}"
}

/// What a `hello` names: a valid endpoint, nothing, or anything a broken
/// or much older far end might send.
fn greeted_endpoint() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        4 => endpoint_id().prop_map(Some),
        2 => Just(None),
        1 => Just(Some(String::new())),
        1 => "[A-Za-z0-9/:_ .]{1,8}".prop_map(Some),
        1 => any::<String>().prop_map(Some),
    ]
}

fn protocol_version() -> impl Strategy<Value = u32> {
    prop_oneof![
        2 => Just(ENDPOINT_PROTOCOL),
        2 => 0u32..ENDPOINT_PROTOCOL,
        2 => (ENDPOINT_PROTOCOL + 1)..=10,
        1 => any::<u32>(),
    ]
}

fn implementation() -> impl Strategy<Value = Implementation> {
    ("[ -~]{0,16}", "[ -~]{0,16}").prop_map(|(name, version)| Implementation { name, version })
}

fn capabilities() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec("[a-z][a-z0-9-]{0,11}", 0..=4)
}

fn endpoint_with(local: String, expected: Option<String>, capabilities: Vec<String>) -> Endpoint {
    Endpoint {
        local: PeerId::new(local).unwrap(),
        expected: expected.map(|id| PeerId::new(id).unwrap()),
        implementation: Implementation {
            name: "test".into(),
            version: "0".into(),
        },
        capabilities,
    }
}

/// A session whose far end has not greeted yet, as `endpoint`.
fn pair_as_endpoint(endpoint: Endpoint) -> (Connection, Far) {
    let (local, far) = far_pair();
    (
        Connection::open(local, Arc::new(NoExports), endpoint).unwrap(),
        far,
    )
}

proptest! {
    /// guarantee: bridge/version-refusal; CHN-2-8; SESS-23, SESS-24
    ///
    /// The handshake is the decision table: a protocol version other than
    /// 4 fails as incompatible, a greeting that names no endpoint or an
    /// invalid one fails as incompatible, an endpoint other than the one
    /// the channel verified (passed here as `expected`) or this side itself
    /// fails as an identity mismatch, and everything else greets. The far
    /// end's capabilities and implementation never decide (SESS-25), and a
    /// ready session keeps them as sent.
    ///
    /// Protocol 4 has one wire format, so another format is another version
    /// here (SESS-12, SESS-13); the identity the connector verified reaches
    /// the session as `expected` (CHN-2-8), and both ends of a real exchange
    /// are covered below.
    #[test]
    fn the_handshake_decides_as_its_table_says(
        local in endpoint_id(),
        expected in prop::option::of(endpoint_id()),
        version in protocol_version(),
        endpoint in greeted_endpoint(),
        implementation in prop::option::of(implementation()),
        capabilities in prop::option::of(capabilities()),
        local_capabilities in capabilities(),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (peer, _far) = runtime.block_on(async {
            pair_as_endpoint(endpoint_with(
                local.clone(),
                expected.clone(),
                local_capabilities.clone(),
            ))
        });
        let result = peer.greet(
            version,
            endpoint.clone(),
            implementation.clone(),
            capabilities.clone(),
        );
        let expected_verdict = reference_handshake(
            &local,
            expected.as_deref(),
            version,
            endpoint.as_deref(),
        );
        prop_assert_eq!(verdict_of(&result), expected_verdict, "{:?}", result);

        match (&result, expected_verdict) {
            (Ok(()), HandshakeVerdict::Ready) => {
                let greeting = peer.greeting().expect("a ready session keeps the greeting");
                prop_assert_eq!(greeting.endpoint.as_str(), endpoint.as_deref().unwrap());
                prop_assert_eq!(&greeting.implementation, &implementation);
                prop_assert_eq!(greeting.capabilities.clone(), capabilities.unwrap_or_default());
            }
            (
                Err(Error::Handshake(Handshake::Incompatible(reason))),
                HandshakeVerdict::Incompatible,
            ) => {
                if version != ENDPOINT_PROTOCOL {
                    let expected = if version > ENDPOINT_PROTOCOL {
                        format!(
                            "the far end speaks protocol {version}, this side {ENDPOINT_PROTOCOL}: \
                             upgrade this side (Rust crates rutis-host / rutis-bridge)"
                        )
                    } else {
                        match &implementation {
                            Some(implementation) => format!(
                                "the far end speaks protocol {version}, this side {ENDPOINT_PROTOCOL}: \
                                 upgrade the far end ({} {})",
                                implementation.name, implementation.version
                            ),
                            None => format!(
                                "the far end speaks protocol {version}, this side {ENDPOINT_PROTOCOL}: \
                                 upgrade the far end"
                            ),
                        }
                    };
                    prop_assert_eq!(reason, &expected);
                } else {
                    prop_assert!(
                        reason.starts_with("the far end named no endpoint")
                            || reason.starts_with("invalid endpoint id"),
                        "{}",
                        reason
                    );
                }
            }
            (
                Err(Error::Handshake(Handshake::IdentityMismatch(reason))),
                HandshakeVerdict::IdentityMismatch,
            ) => {
                let endpoint = endpoint.as_deref().unwrap();
                match &expected {
                    Some(expected) if expected != endpoint => prop_assert_eq!(
                        reason,
                        &format!(
                            "the far end greeted as {endpoint}, but {expected} is the expected endpoint"
                        )
                    ),
                    _ => prop_assert_eq!(
                        reason,
                        &format!("the far end greeted as this endpoint ({endpoint})")
                    ),
                }
            }
            (other, verdict) => prop_assert!(false, "{:?} does not match {:?}", other, verdict),
        }
        peer.close(Error::Transport("the test is done".into()));
    }
}

proptest! {
    /// guarantee: bridge/version-refusal (CHN-2-8; SESS-23, SESS-24)
    ///
    /// Both ends of one real exchange decide as the same table: each one
    /// checks the other's greeting against what it expects, and the two
    /// greetings are what each end declared. Capabilities do not decide,
    /// whichever side declares them.
    #[test]
    fn two_ends_decide_their_handshakes_as_the_same_table(
        a_local in endpoint_id(),
        a_expected in prop::option::of(endpoint_id()),
        a_capabilities in capabilities(),
        b_local in endpoint_id(),
        b_expected in prop::option::of(endpoint_id()),
        b_capabilities in capabilities(),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (a, b, a_result, b_result, a_greeting, b_greeting) = runtime.block_on(async {
            let (left, right) = crate::memory::pair();
            let a = Connection::open(
                left,
                Arc::new(NoExports),
                endpoint_with(a_local.clone(), a_expected.clone(), a_capabilities.clone()),
            )
            .unwrap();
            let b = Connection::open(
                right,
                Arc::new(NoExports),
                endpoint_with(b_local.clone(), b_expected.clone(), b_capabilities.clone()),
            )
            .unwrap();
            let a_result = a.ready().await;
            let b_result = b.ready().await;
            (
                a.clone(),
                b.clone(),
                a_result,
                b_result,
                a.greeting().cloned(),
                b.greeting().cloned(),
            )
        });

        prop_assert_eq!(
            verdict_of(&a_result),
            reference_handshake(
                &a_local,
                a_expected.as_deref(),
                ENDPOINT_PROTOCOL,
                Some(&b_local),
            ),
            "{:?}",
            a_result
        );
        prop_assert_eq!(
            verdict_of(&b_result),
            reference_handshake(
                &b_local,
                b_expected.as_deref(),
                ENDPOINT_PROTOCOL,
                Some(&a_local),
            ),
            "{:?}",
            b_result
        );
        if let Some(greeting) = a_greeting {
            prop_assert_eq!(greeting.endpoint.as_str(), b_local.as_str());
            prop_assert_eq!(greeting.capabilities, b_capabilities);
        }
        if let Some(greeting) = b_greeting {
            prop_assert_eq!(greeting.endpoint.as_str(), a_local.as_str());
            prop_assert_eq!(greeting.capabilities, a_capabilities);
        }
        a.close(Error::Transport("the test is done".into()));
        b.close(Error::Transport("the test is done".into()));
    }
}

/// A call made into one session while another session's call is handled
/// carries that call's chain rebased, also when it is sent without
/// `forward` (an `invoke_async` from a host service serving the other
/// session): untagged, the caller's `rust:1` would name this session's own
/// first call, the very call being sent, and the far end would refuse it as
/// an invalid invocation, ending the session (#813).
#[tokio::test(flavor = "multi_thread")]
async fn a_call_for_another_session_s_call_carries_its_chain_rebased() {
    // Every wait is bounded: a frame that never comes fails the test,
    // saying where it stood, instead of hanging it.
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(10);
    let (caller, _caller_far) = pair();
    let (target, mut far) = pair();
    let mut reader = far.try_clone().unwrap();
    let greeting = tokio::time::timeout(
        LIMIT,
        tokio::task::spawn_blocking(move || (read(&mut reader), reader)),
    )
    .await
    .expect("the target session's greeting")
    .unwrap();
    let (first, mut reader) = greeting;
    assert!(matches!(first, Frame::Hello { .. }));
    send(&mut far, hello(ENDPOINT_PROTOCOL));
    tokio::time::timeout(LIMIT, target.ready())
        .await
        .expect("the target session ready")
        .unwrap();
    // The caller session's chain: its own call `rust:1` (an id the target
    // session also gives its first call) and its far end's `node:2`.
    let chain = ids(&["rust:1", "node:2"]);
    let guard = PathGuard::enter(chain.clone());
    let call = with_caller(caller.clone(), {
        let target = target.clone();
        async move { target.invoke_async("t", "m", Value::Undefined).await }
    });
    drop(guard);
    let call = tokio::spawn(call);
    let frame = tokio::time::timeout(
        LIMIT,
        tokio::task::spawn_blocking(move || read(&mut reader)),
    )
    .await;
    call.abort();
    let frame = match frame {
        Ok(frame) => frame.unwrap(),
        Err(_) => panic!(
            "no frame from the target session in {LIMIT:?}: call finished {}, target closed {:?}",
            call.is_finished(),
            target.close_reason()
        ),
    };
    let Frame::Invoke { id, path, .. } = frame else {
        panic!("invoke expected")
    };
    assert_eq!(id, "rust:1");
    assert_eq!(path, rebase(&chain, caller.tag(), target.tag()));
    assert!(!path.contains(&id), "{path:?}");
}

/// A call made on behalf of another session says on its frame whether that
/// session's caller waits for it (`awaited`, SESS-83): a host service
/// forwarding a call it was given says what the frame it got said.
#[tokio::test(flavor = "multi_thread")]
async fn a_forwarded_call_carries_the_callers_awaited_signal() {
    /// Forwards every call to the other session, as a host service does
    /// when it serves a call for a runtime.
    struct Forwarding(std::sync::OnceLock<Connection>);
    impl Dispatch for Forwarding {
        fn invoke(&self, _: &Connection, _: &str, _: &str, _: Value) -> Reply {
            let other = self.0.get().unwrap();
            // Queued before this returns; nobody here waits for its reply.
            std::mem::forget(other.invoke_started("t", "work", Value::Undefined)?);
            Ok(Value::Undefined)
        }
    }
    let forwarding = Arc::new(Forwarding(std::sync::OnceLock::new()));
    let (_caller, far) = connected(forwarding.clone());
    let (other, other_far) = connected(Arc::new(NoExports));
    let other_ready = other.clone();
    assert!(forwarding.0.set(other).is_ok());
    // Both greetings are read before the first call is forwarded: a forward
    // sends on the other session, which refuses before its handshake
    // (`protocol handshake incomplete`), so greeting and the first call
    // would otherwise race (#1361's suite load exposed it).
    let (greeted, both_greeted) = mpsc::channel();
    let (go, may_call) = mpsc::channel();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start(far);
        let mut other = Remote::start(other_far);
        greeted.send(()).unwrap();
        may_call.recv().unwrap();
        // The caller will not wait for the call it makes: the forward says
        // so, and is no wait edge.
        far.send(Frame::Invoke {
            id: "node:1".into(),
            path: vec![],
            target: String::new(),
            method: "go".into(),
            args: data(json!([])),
            sync: false,
            awaited: false,
        });
        let first = far.read();
        assert!(
            matches!(&first, Frame::Return { id, .. } if id == "node:1"),
            "{}",
            serde_json::to_string(&first).unwrap()
        );
        match other.read() {
            Frame::Invoke {
                id, awaited, sync, ..
            } => {
                assert_eq!(id, "rust:1");
                assert!(!sync);
                assert!(!awaited, "the forward keeps the caller's signal");
            }
            _ => panic!("an invoke expected"),
        }
        // A caller that says nothing is taken to wait for the result: the
        // forward writes the default, not `awaited: true`.
        far.send(Frame::Invoke {
            id: "node:2".into(),
            path: vec![],
            target: String::new(),
            method: "go".into(),
            args: data(json!([])),
            sync: false,
            awaited: true,
        });
        assert!(matches!(far.read(), Frame::Return { id, .. } if id == "node:2"));
        match other.read() {
            Frame::Invoke {
                id, awaited, sync, ..
            } => {
                assert_eq!(id, "rust:2");
                assert!(!sync);
                assert!(awaited, "the conservative default");
            }
            _ => panic!("an invoke expected"),
        }
    });
    both_greeted.recv().unwrap();
    other_ready.ready().await.unwrap();
    go.send(()).unwrap();
    script.await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn sessions_have_distinct_tags_and_forward_rebases_the_current_chain() {
    let (a, _ra) = pair();
    let (b, _rb) = pair();
    assert_ne!(a.tag(), b.tag());
    // What runtimes accept in an origin entry: `s[0-9]+` (#325: digits
    // only, so the random nonce changes nothing on the wire). The nonce is
    // the process's; the counter follows it.
    for tag in [a.tag(), b.tag()] {
        let digits = tag.strip_prefix('s').unwrap();
        assert!(digits.len() > 15 && digits.bytes().all(|b| b.is_ascii_digit()));
    }
    assert_eq!(a.tag()[..16], b.tag()[..16]);
    let _path = PathGuard::enter(ids(&["node:1"]));
    let expected = vec![format!("{}/node:1", a.tag())];
    assert_eq!(b.forward(&a, current_path), expected);
    assert_eq!(
        b.forward_async(&a, async { current_path() }).await,
        expected
    );
    assert_eq!(current_path(), ids(&["node:1"]));
}

/// A session as `main` (the far end greets as `node`, [`Remote::start`]).
fn endpoint_pair() -> (Connection, Far) {
    let (local, far) = far_pair();
    let endpoint = Endpoint::rust(PeerId::new("main").unwrap());
    let connection = Connection::open(local, Arc::new(NoExports), endpoint).unwrap();
    (connection, far)
}

/// guarantee: bridge/object-refs
/// objects-case(rust): plain-object-by-reference
/// objects-case(rust): third-language
/// objects-case(rust): return-array-event
/// objects-case(rust): receiver-releases
#[tokio::test(flavor = "current_thread")]
async fn references_forwarded_to_another_session_reach_their_owner() {
    let (a, ra) = pair();
    // A far end that takes objects.
    let (b, rb) = endpoint_pair();
    let b_tag = b.tag().to_owned();
    // A owns a function (1), a future (2) and an object (3).
    let owner = std::thread::spawn(move || {
        let mut a = Remote::start(ra);
        let Frame::Invoke { id, .. } = a.read() else {
            panic!("invoke expected")
        };
        a.ret(
            id,
            WireValue::List(vec![
                reference(1, Kind::Function, false),
                reference(2, Kind::Future, false),
                reference(3, Kind::Object, false),
            ]),
        );
        let mut paths = Vec::new();
        let mut released = Vec::new();
        while released.len() < 3 {
            match a.read() {
                Frame::Call {
                    id,
                    path,
                    reference: 1,
                    method: None,
                    args,
                    ..
                } => {
                    let n = data_of(args)[0].as_i64().unwrap();
                    paths.push(path);
                    a.ret(id, data(json!(n * 2)));
                }
                Frame::Await {
                    id,
                    path,
                    reference: 2,
                    ..
                } => {
                    paths.push(path);
                    a.ret(id, data(json!(7)));
                }
                Frame::Call {
                    id,
                    reference: 3,
                    method: Some(method),
                    ..
                } => a.ret(id, data(json!(method))),
                Frame::Get {
                    id,
                    reference: 3,
                    property,
                    ..
                } => a.ret(id, data(json!(property))),
                Frame::Invoke { id, args, .. } => {
                    // The relay came home through Rust: A gets its own id.
                    assert!(matches!(
                        args,
                        WireValue::Reference {
                            id: 1,
                            home: true,
                            ..
                        }
                    ));
                    a.ret(id, WireValue::Undefined);
                }
                Frame::Release { reference, count } => {
                    assert_eq!(count, 1);
                    released.push(reference);
                }
                _ => panic!("unexpected frame"),
            }
        }
        released.sort();
        assert_eq!(released, vec![1, 2, 3]);
        paths
    });
    let user = std::thread::spawn(move || {
        let mut b = Remote::start(rb);
        let Frame::Invoke {
            id,
            args: WireValue::List(args),
            ..
        } = b.read()
        else {
            panic!("invoke expected")
        };
        let (function, kind) = granted(&args[0]);
        assert_eq!(kind, Kind::Function);
        let (future, kind) = granted(&args[1]);
        assert_eq!(kind, Kind::Future);
        let (object, kind) = granted(&args[2]);
        assert_eq!(kind, Kind::Object);
        // The same import forwarded twice is one reference.
        assert_eq!(granted(&args[3]).0, function);
        // Pumped by Rust's synchronous waiter: forwarded synchronously.
        let path = vec![id.clone()];
        let call = Frame::Call {
            id: "node:1".into(),
            path: path.clone(),
            reference: function,
            method: None,
            args: data(json!([20])),
            sync: false,
            awaited: true,
        };
        assert_eq!(b.call(1, call), json!(40));
        let wait = Frame::Await {
            id: "node:2".into(),
            path: path.clone(),
            reference: future,
            sync: false,
            awaited: true,
        };
        assert_eq!(b.call(2, wait), json!(7));
        let method = Frame::Call {
            id: "node:3".into(),
            path: path.clone(),
            reference: object,
            method: Some("greet".into()),
            args: data(json!([])),
            sync: false,
            awaited: true,
        };
        assert_eq!(b.call(3, method), json!("greet"));
        let get = Frame::Get {
            id: "node:4".into(),
            path: path.clone(),
            reference: object,
            property: "name".into(),
            sync: false,
            awaited: true,
        };
        assert_eq!(b.call(4, get), json!("name"));
        // Outside any Rust call chain: forwarded asynchronously.
        let unrelated = Frame::Call {
            id: "node:5".into(),
            path: vec![],
            reference: function,
            method: None,
            args: data(json!([1])),
            sync: false,
            awaited: true,
        };
        assert_eq!(b.call(5, unrelated), json!(2));
        // A mismatched operation is refused without reaching the owner,
        // which would fail its session on it.
        b.send(Frame::Await {
            id: "node:6".into(),
            path: vec![],
            reference: function,
            sync: false,
            awaited: true,
        });
        assert!(matches!(b.read(), Frame::Throw { id, .. } if id == "node:6"));
        b.ret(id, WireValue::Undefined);
        // Forwarded again later: still the same reference. Send it home.
        let Frame::Invoke {
            id,
            args: WireValue::List(args),
            ..
        } = b.read()
        else {
            panic!("invoke expected")
        };
        assert_eq!(granted(&args[0]).0, function);
        b.ret(id, reference(function, Kind::Function, true));
        for (reference, count) in [(function, 3), (future, 1), (object, 1)] {
            b.send(Frame::Release { reference, count });
        }
    });
    a.ready().await.unwrap();
    b.ready().await.unwrap();
    let references = a
        .invoke("", "references", Value::Undefined)
        .unwrap()
        .list()
        .unwrap();
    let mut args = references.clone();
    args.push(references[0].clone());
    b.invoke("", "use", Value::List(args)).unwrap();
    let returned = b
        .invoke("", "again", Value::List(vec![references[0].clone()]))
        .unwrap()
        .reference()
        .unwrap();
    // The relay decodes back to the import it forwards to.
    assert!(returned == references[0].clone().reference().unwrap());
    a.invoke("", "home", Value::Reference(returned)).unwrap();
    drop(references);
    user.join().unwrap();
    // B released every relay: their imports drop and A gets its releases.
    let paths = tokio::task::spawn_blocking(move || owner.join().unwrap())
        .await
        .unwrap();
    // B's chain reaches A tagged with B's session.
    let tagged = |id: &str| format!("{b_tag}/{id}");
    assert_eq!(paths[0], vec![tagged("main:1"), tagged("node:1")]);
    assert_eq!(paths[1], vec![tagged("main:1"), tagged("node:2")]);
    assert_eq!(paths[2], vec![tagged("node:5")]);
    let exports = b.0.exports.lock().unwrap();
    assert!(exports.entries.is_empty() && exports.relays.is_empty());
}

/// Both sessions have a synchronous call `node:1` outstanding. A's call is
/// forwarded to B, and B synchronously calls back a function from A: the
/// callback reaches the Rust thread serving A's `node:1` (no deadlock), A
/// finds its own `node:1` in the chain, and B's `node:1` stays untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reverse_call_through_a_relay_reaches_the_waiting_session() {
    struct Hold(Mutex<mpsc::Receiver<()>>);
    impl Dispatch for Hold {
        fn invoke(&self, _: &Connection, _: &str, _: &str, _: Value) -> Reply {
            self.0.lock().unwrap().recv().unwrap();
            Ok(json!("held").into())
        }
    }
    struct Forward(Connection);
    impl Dispatch for Forward {
        fn invoke(&self, peer: &Connection, _: &str, _: &str, args: Value) -> Reply {
            let target = &self.0;
            target.forward(peer, || target.invoke("svc", "run", args))
        }
    }
    let (release, held) = mpsc::channel();
    let (b, rb) = connected(Arc::new(Hold(Mutex::new(held))));
    let (a, ra) = connected(Arc::new(Forward(b.clone())));
    let (a_tag, b_tag) = (a.tag().to_owned(), b.tag().to_owned());

    let (b_waiting, b_waits) = mpsc::channel();
    let (b_ready, b_readied) = mpsc::channel();
    let user = std::thread::spawn(move || {
        let mut b = Remote::start(rb);
        // B's own synchronous call node:1, held open by Rust.
        b.send(Frame::Invoke {
            id: "node:1".into(),
            path: vec![],
            target: "svc".into(),
            method: "hold".into(),
            args: data(json!([])),
            sync: false,
            awaited: true,
        });
        b_waiting.send(()).unwrap();
        let Frame::Invoke {
            id,
            path,
            args: WireValue::List(args),
            ..
        } = b.read()
        else {
            panic!("forwarded invoke expected")
        };
        // A's node:1 is tagged, so B cannot take it for its own node:1.
        assert_eq!(path, vec![format!("{a_tag}/node:1")]);
        let (function, _) = granted(&args[0]);
        // B calls back synchronously, inside the forwarded call.
        let mut chain = path;
        chain.push(id.clone());
        let callback = Frame::Call {
            id: "node:2".into(),
            path: chain,
            reference: function,
            method: None,
            args: data(json!([4])),
            sync: false,
            awaited: true,
        };
        let value = b.call(2, callback);
        b.ret(id, data(value));
        b
    });
    let owner = std::thread::spawn(move || {
        let mut a = Remote::start(ra);
        b_waits.recv().unwrap();
        // Rust must have read B's handshake before A's call is forwarded
        // there; it reads it on B's reader thread, apart from this one.
        b_readied.recv().unwrap();
        a.send(Frame::Invoke {
            id: "node:1".into(),
            path: vec![],
            target: "svc".into(),
            method: "forward".into(),
            args: WireValue::List(vec![reference(1, Kind::Function, false)]),
            sync: false,
            awaited: true,
        });
        let frame = a.read();
        let Frame::Call {
            id,
            path,
            reference: 1,
            args,
            ..
        } = frame
        else {
            panic!(
                "callback expected, got {}",
                serde_json::to_string(&frame).unwrap()
            )
        };
        // A finds its own waiting node:1 in the chain.
        assert_eq!(
            path,
            vec![
                "node:1".to_owned(),
                format!("{b_tag}/rust:1"),
                format!("{b_tag}/node:2")
            ]
        );
        let n = data_of(args)[0].as_i64().unwrap();
        a.ret(id, data(json!(n + 1)));
        let Frame::Return { id, value } = a.read() else {
            panic!("forward return expected")
        };
        assert_eq!((id.as_str(), data_of(value)), ("node:1", json!(5)));
        a
    });
    b.ready().await.unwrap();
    b_ready.send(()).unwrap();
    a.ready().await.unwrap();
    let mut user = tokio::task::spawn_blocking(move || user.join().unwrap())
        .await
        .unwrap();
    let _owner = tokio::task::spawn_blocking(move || owner.join().unwrap())
        .await
        .unwrap();
    // B's own node:1 was never answered on the way.
    release.send(()).unwrap();
    let Frame::Return { id, value } = user.read() else {
        panic!("held return expected")
    };
    assert_eq!((id.as_str(), data_of(value)), ("node:1", json!("held")));
}

mod endpoint_format {
    use super::*;

    fn id(s: &str) -> PeerId {
        PeerId::new(s).unwrap()
    }

    struct Echo(&'static str);
    impl Dispatch for Echo {
        fn invoke(&self, _: &Connection, target: &str, method: &str, args: Value) -> Reply {
            if method == "callback" {
                // Call back through the reference the far end passed.
                let callback = args.list()?.remove(0).reference()?;
                return callback.call(Value::Data(json!([self.0])));
            }
            Ok(Value::Data(
                json!({ "at": self.0, "target": target, "method": method }),
            ))
        }
    }

    fn pair_as(left: Endpoint, right: Endpoint) -> (Connection, Connection) {
        let (a, b) = crate::memory::pair();
        (
            Connection::open(a, Arc::new(Echo("left")), left).unwrap(),
            Connection::open(b, Arc::new(Echo("right")), right).unwrap(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_rust_endpoints_call_each_other_with_their_own_ids() {
        let (main, mac) = pair_as(
            Endpoint::rust(id("main")).expect(id("mac")),
            Endpoint::rust(id("mac")).expect(id("main")),
        );
        main.ready().await.unwrap();
        mac.ready().await.unwrap();
        assert_eq!(main.greeting().unwrap().endpoint, id("mac"));
        assert!(main.supports("reentrant-sync") && main.supports(PLUGINS_CAPABILITY));
        assert!(!main.supports("teleport"));

        let reply = main
            .invoke_async("x", "ping", Value::Undefined)
            .await
            .unwrap();
        assert_eq!(reply.json().unwrap()["at"], "right");
        let reply = mac
            .invoke_async("y", "pong", Value::Undefined)
            .await
            .unwrap();
        assert_eq!(reply.json().unwrap()["at"], "left");

        // A callback crosses back while its caller waits synchronously.
        let main2 = main.clone();
        let reply = tokio::task::spawn_blocking(move || {
            main2.invoke(
                "",
                "callback",
                Value::List(vec![Value::callback(|args| {
                    Ok(Value::Data(json!(format!("called by {}", args.json()?[0]))))
                })]),
            )
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reply.json().unwrap(), json!("called by \"right\""));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_greeting_from_another_endpoint_fails_the_handshake() {
        // The channel verified "mac", but "pi" greets.
        let (main, pi) = pair_as(
            Endpoint::rust(id("main")).expect(id("mac")),
            Endpoint::rust(id("pi")),
        );
        assert!(matches!(
            main.ready().await,
            Err(Error::Handshake(Handshake::IdentityMismatch(_)))
        ));
        drop(pi);
    }

    /// What a session did on its channel, in order: whether it had tried
    /// to greet, and had greeted, by the time it first read.
    #[derive(Default)]
    struct Order {
        state: Mutex<(bool, bool, Option<bool>)>,
        changed: std::sync::Condvar,
    }
    /// `channel`, noting the [`Order`] of its first send and first read.
    /// With `greet_first`, the first read waits until a send was tried,
    /// fixing the order of a session that greets and reads at once.
    fn ordered(channel: Channel, greet_first: bool) -> (Channel, Arc<Order>) {
        struct Sending(Box<dyn Sender>, Arc<Order>);
        impl Sender for Sending {
            fn send(&mut self, message: &[u8]) -> Result<(), crate::channel::ChannelError> {
                self.1.state.lock().unwrap().0 = true;
                self.1.changed.notify_all();
                let result = self.0.send(message);
                if result.is_ok() {
                    self.1.state.lock().unwrap().1 = true;
                }
                result
            }
        }
        struct Reading(Box<dyn Receiver>, Arc<Order>, bool);
        impl Receiver for Reading {
            fn recv(&mut self) -> Result<Option<Vec<u8>>, crate::channel::ChannelError> {
                let mut state = self.1.state.lock().unwrap();
                while self.2 && !state.0 {
                    state = self.1.changed.wait(state).unwrap();
                }
                let sent = state.1;
                state.2.get_or_insert(sent);
                drop(state);
                self.0.recv()
            }
        }
        let order = Arc::new(Order::default());
        let Channel {
            sender,
            receiver,
            closer,
        } = channel;
        (
            Channel {
                sender: Box::new(Sending(sender, order.clone())),
                receiver: Box::new(Reading(receiver, order.clone(), greet_first)),
                closer,
            },
            order,
        )
    }

    // #239: the far end's greeting, of another protocol version, is
    // waiting when this side opens. This side finds it incompatible and
    // closes at once; it must have greeted before reading it, or the far end
    // sees only the channel end (`peer disconnected`), not which protocol
    // this side speaks, and this side's `open` fails writing to the channel
    // it closed itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn issue_239_an_incompatible_side_greets_before_it_reads_the_far_greeting() {
        let (local, mut far) = far_pair();
        send(&mut far, hello(3));
        let (local, order) = ordered(local, false);
        let session = Connection::open(local, Arc::new(NoExports), Endpoint::rust(id("main")))
            .unwrap_or_else(|error| panic!("open: {error:?}"));
        let result = session.ready().await;
        assert!(
            matches!(result, Err(Error::Handshake(Handshake::Incompatible(_)))),
            "{result:?}"
        );
        assert_eq!(
            order.state.lock().unwrap().2,
            Some(true),
            "read before greeting"
        );
        // The far end reads this side's greeting before the channel end.
        assert!(
            matches!(
                read(&mut far),
                Frame::Hello { version: ENDPOINT_PROTOCOL, endpoint: Some(endpoint), .. }
                    if endpoint == "main"
            ),
            "the far end reads the greeting"
        );
    }

    // #239, from the other side: a far end that does not greet first may
    // greet and close the channel before this side greets. Its greeting
    // still decides the handshake, not the channel end.
    #[tokio::test(flavor = "multi_thread")]
    async fn issue_239_a_greeting_followed_by_the_channel_end_is_incompatible() {
        let (local, mut far) = far_pair();
        send(&mut far, hello(3));
        far._closer.close(crate::channel::Close::Done);
        // This side tries to greet (and fails: the channel ended) before it
        // reads the far end's greeting.
        let (local, _) = ordered(local, true);
        let endpoint = Connection::open(local, Arc::new(NoExports), Endpoint::rust(id("main")))
            .unwrap_or_else(|error| panic!("open: {error:?}"));
        let result = endpoint.ready().await;
        assert!(
            matches!(result, Err(Error::Handshake(Handshake::Incompatible(_)))),
            "{result:?}"
        );
    }

    // Without a greeting, a channel that ended is a channel end.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_end_before_any_greeting_is_a_transport_error() {
        let (local, far) = far_pair();
        far._closer.close(crate::channel::Close::Done);
        let endpoint = Connection::open(local, Arc::new(NoExports), Endpoint::rust(id("main")))
            .unwrap_or_else(|error| panic!("open: {error:?}"));
        let result = endpoint.ready().await;
        assert!(matches!(result, Err(Error::Transport(_))), "{result:?}");
    }

    /// Why a session as `main` refuses a far end greeting with `version`
    /// (and `implementation`).
    async fn refusal(version: u32, implementation: Option<Implementation>) -> String {
        let (local, mut far) = far_pair();
        send(
            &mut far,
            Frame::Hello {
                version,
                endpoint: Some("far".into()),
                implementation,
                capabilities: None,
            },
        );
        let session = Connection::open(local, Arc::new(NoExports), Endpoint::rust(id("main")))
            .unwrap_or_else(|error| panic!("open: {error:?}"));
        match session.ready().await {
            Err(Error::Handshake(Handshake::Incompatible(reason))) => reason,
            other => panic!("expected an incompatible handshake: {other:?}"),
        }
    }

    // Risk P8, standard Q6.2.4: the refusal of another protocol version
    // says which end to upgrade: this side, naming what to upgrade here,
    // when the far end is newer; the far end, naming its implementation
    // when it said, when it is older.
    // guarantee: bridge/version-refusal
    #[tokio::test(flavor = "multi_thread")]
    async fn a_far_end_of_another_protocol_version_is_told_which_end_to_upgrade() {
        let ours = ENDPOINT_PROTOCOL;
        assert_eq!(
            refusal(99, None).await,
            format!(
                "the far end speaks protocol 99, this side {ours}: \
                 upgrade this side (Rust crates rutis-host / rutis-bridge)"
            )
        );
        // A 0.18 far end (protocol 3).
        let previous = Implementation {
            name: "rutis-runtime".into(),
            version: "0.18.0".into(),
        };
        assert_eq!(
            refusal(3, Some(previous)).await,
            format!(
                "the far end speaks protocol 3, this side {ours}: \
                 upgrade the far end (rutis-runtime 0.18.0)"
            )
        );
        assert_eq!(
            refusal(3, None).await,
            format!("the far end speaks protocol 3, this side {ours}: upgrade the far end")
        );
        let older = Implementation {
            name: "rutis".into(),
            version: "0.1.0".into(),
        };
        assert_eq!(
            refusal(1, Some(older)).await,
            format!(
                "the far end speaks protocol 1, this side {ours}: \
                 upgrade the far end (rutis 0.1.0)"
            )
        );
    }
}

// ── Value depth (#279) ───────────────────────────────────────────────

/// JSON data `depth` arrays deep.
fn arrays(depth: usize) -> Json {
    (0..depth).fold(json!("bottom"), |inner, _| json!([inner]))
}
/// Lists `depth` deep around a reference, as a far end sends them, with
/// `value` written before `type` (serde buffers such an object before it
/// reads it: the deepest stack the reader can take for a frame).
fn wire_lists(depth: usize) -> String {
    let leaf = r#"{"value":{"id":1,"kind":"function","home":false,"origin":["node:1"]},"type":"reference"}"#;
    (0..depth).fold(leaf.to_string(), |inner, _| {
        format!(r#"{{"value":[{inner}],"type":"list"}}"#)
    })
}

#[test]
fn depth_is_counted_in_arrays_and_objects() {
    assert!(fits(&json!("scalar"), 0));
    assert!(!fits(&json!([]), 0));
    assert!(fits(&arrays(MAX_DEPTH), MAX_DEPTH));
    assert!(!fits(&arrays(MAX_DEPTH + 1), MAX_DEPTH));
    assert!(fits(&json!({ "a": [1, { "b": 2 }] }), 3));
    assert!(!fits(&json!({ "a": [1, { "b": 2 }] }), 2));
    // Brackets in strings, escaped quotes, are not levels.
    let text = br#"{"a":"[[[[\"[[[[","b":[[1]]}"#;
    assert!(!deeper_than(text, 3));
    assert!(deeper_than(text, 2));
}

/// How deep arrays and objects nest in `text`, as the reader counts.
fn frame_depth(text: &str) -> usize {
    (0..).find(|&n| !deeper_than(text.as_bytes(), n)).unwrap()
}
const REFERENCE: &str =
    r#"{"value":{"id":1,"kind":"function","home":false,"origin":["node:1"]},"type":"reference"}"#;
/// Records `depth` deep around a reference, `value` before `type`.
fn wire_records(depth: usize) -> String {
    (0..depth).fold(REFERENCE.to_string(), |inner, _| {
        format!(r#"{{"value":{{"k":{inner}}},"type":"record"}}"#)
    })
}
/// Maps `depth` deep around a reference, each holding the next as the
/// value of its one entry, `value` before `type`.
fn wire_maps(depth: usize) -> String {
    (0..depth).fold(REFERENCE.to_string(), |inner, _| {
        format!(r#"{{"value":[[{{"type":"data","value":"k"}},{inner}]],"type":"map"}}"#)
    })
}
/// A JSON object `depth` deep.
fn objects(depth: usize) -> String {
    (0..depth).fold("1".to_string(), |inner, _| format!(r#"{{"k":{inner}}}"#))
}
fn invoke_frame(id: &str, args: &str) -> String {
    format!(r#"{{"args":{args},"op":"invoke","id":"{id}","path":[],"target":"t","method":"m"}}"#)
}
/// Invocations of each kind exactly [`MAX_FRAME_DEPTH`] deep: lists and
/// records around a reference (two levels each), maps around one (three
/// levels each), a data object.
fn deepest_invocations() -> Vec<(&'static str, String)> {
    let levels = (MAX_FRAME_DEPTH - 4) / 2;
    let frames = vec![
        ("lists", invoke_frame("node:1", &wire_lists(levels))),
        ("records", invoke_frame("node:2", &wire_records(levels))),
        (
            "maps",
            invoke_frame("node:3", &wire_maps((MAX_FRAME_DEPTH - 4) / 3)),
        ),
        (
            "a data object",
            invoke_frame(
                "node:4",
                &format!(
                    r#"{{"value":{},"type":"data"}}"#,
                    objects(MAX_FRAME_DEPTH - 2)
                ),
            ),
        ),
    ];
    for (kind, frame) in &frames {
        assert_eq!(frame_depth(frame), MAX_FRAME_DEPTH, "{kind}");
    }
    frames
}
/// A throw whose error graph makes it exactly [`MAX_FRAME_DEPTH`] deep.
fn deepest_throw(id: &str) -> String {
    let frame = format!(
        r#"{{"error":{{"graph":{},"name":"E","message":"deep"}},"op":"throw","id":"{id}"}}"#,
        objects(MAX_FRAME_DEPTH - 2)
    );
    assert_eq!(frame_depth(&frame), MAX_FRAME_DEPTH);
    frame
}

/// A frame the deepest a far end within the limit sends parses: lists
/// take two wire levels each, maps three.
#[test]
fn a_frame_from_within_the_limit_is_within_the_frame_depth() {
    let lists = invoke_frame("node:1", &wire_lists(MAX_DEPTH + 1));
    assert_eq!(frame_depth(&lists), 2 * MAX_DEPTH + 6);
    // The argument list, then maps to the limit.
    let maps = invoke_frame(
        "node:1",
        &format!(r#"{{"value":[{}],"type":"list"}}"#, wire_maps(MAX_DEPTH)),
    );
    assert_eq!(frame_depth(&maps), 3 * MAX_DEPTH + 6);
    for frame in [lists, maps] {
        assert!(frame_depth(&frame) <= MAX_FRAME_DEPTH);
        assert!(matches!(
            parse_frame(frame.as_bytes()).map(|parsed| parsed.frame),
            Ok(Frame::Invoke { .. })
        ));
    }
}

/// Frames exactly [`MAX_FRAME_DEPTH`] deep, of every kind (lists, records
/// and maps holding references, a data object, an error graph), go the
/// real receive path: parsed and decoded on the reader thread (its stack
/// set explicitly, [`READER_STACK`]), dropped after the call. In a debug
/// build too. Parsing alone is also checked on a thread with that stack.
#[tokio::test(flavor = "multi_thread")]
async fn the_deepest_frames_allowed_go_the_receive_path_on_the_readers_stack() {
    let mut frames = deepest_invocations();
    frames.push(("an error graph", deepest_throw("main:1")));
    std::thread::Builder::new()
        .stack_size(READER_STACK)
        .spawn(move || {
            for (kind, frame) in frames {
                assert!(parse_frame(frame.as_bytes()).is_ok(), "{kind}");
            }
        })
        .unwrap()
        .join()
        .unwrap();

    struct Nothing;
    impl Dispatch for Nothing {
        fn invoke(&self, _: &Connection, _: &str, _: &str, args: Value) -> Reply {
            drop(args);
            Ok(Value::Undefined)
        }
    }
    let (peer, remote) = connected(Arc::new(Nothing));
    let (answered, calls) = tokio::sync::oneshot::channel();
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(remote);
        // Skip the releases of the references the calls carried.
        let reply = |remote: &mut Remote| loop {
            match remote.read() {
                Frame::Release { .. } => continue,
                frame => return frame,
            }
        };
        for (kind, frame) in deepest_invocations() {
            remote
                .writer
                .sender
                .lock()
                .unwrap()
                .send(frame.as_bytes())
                .unwrap();
            match reply(&mut remote) {
                Frame::Return { .. } => {}
                Frame::Throw { error, .. } => panic!("{kind}: {}", error.message),
                _ => panic!("{kind}: a return expected"),
            }
        }
        answered.send(()).unwrap();
        // This side calls; the reply is a throw with the deepest graph.
        let Frame::Invoke { id, .. } = reply(&mut remote) else {
            panic!("invoke expected")
        };
        let throw = deepest_throw(&id);
        remote
            .writer
            .sender
            .lock()
            .unwrap()
            .send(throw.as_bytes())
            .unwrap();
        remote
    });
    calls.await.unwrap();
    let thrown = peer.invoke_async("t", "m", Value::Undefined).await;
    assert!(
        matches!(&thrown, Err(Error::Remote { graph: Some(_), .. })),
        "the deep error arrives"
    );
    drop(thrown);
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
}

struct EchoArgs;
impl Dispatch for EchoArgs {
    fn invoke(&self, _: &Connection, _: &str, _: &str, args: Value) -> Reply {
        Ok(args)
    }
}
fn assert_too_deep(result: Reply) {
    match result {
        Err(Error::Value { message, reason }) => {
            // This side's own refusal names the reason; a frame the far
            // end nested too far is the protocol's, without one.
            assert!(reason.is_none() || reason == Some("too-deep"), "{reason:?}");
            assert!(message.contains("64 levels"), "{message}")
        }
        other => panic!("a value error naming the limit expected: {other:?}"),
    }
}

/// guarantee: bridge/value-limits, bridge/large-and-deep-values
///
/// A value nested deeper than the limit fails its own call on the side
/// that sends it, as a value error naming the limit; nothing is sent, and
/// the session goes on. A value at the limit crosses.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_deeper_than_the_limit_fails_its_call_before_it_is_sent() {
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(remote);
        // The first frame the far end reads is the call at the limit.
        let message = remote
            .reader
            .receiver
            .lock()
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        let frame = parse_frame(&message).unwrap().frame;
        let Frame::Invoke { id, args, .. } = frame else {
            panic!("invoke expected")
        };
        remote.ret(id, args);
        remote
    });
    peer.ready().await.unwrap();
    assert_too_deep(
        peer.invoke_async("t", "m", Value::Data(json!([arrays(MAX_DEPTH + 1)])))
            .await,
    );
    let lists = (0..MAX_DEPTH + 1).fold(Value::Data(json!(1)), |inner, _| Value::List(vec![inner]));
    assert_too_deep(peer.invoke_async("t", "m", Value::List(vec![lists])).await);
    let back = peer
        .invoke_async("t", "m", Value::Data(json!([arrays(MAX_DEPTH)])))
        .await
        .unwrap();
    assert_eq!(back.json().unwrap(), json!([arrays(MAX_DEPTH)]));
    // Keep the far end until after the check: dropping it closes the
    // channel, which the session would see as the far end leaving.
    let remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
    drop(remote);
}

/// guarantee: bridge/value-limits
///
/// A far end that does not keep to the limit: a call to this side in a
/// frame too deep to read fails with a throw naming the limit, a reply
/// too deep fails the call waiting for it; the session goes on. A frame
/// too deep that names no call ends the session, saying why.
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_too_deep_fails_its_call_and_the_session_goes_on() {
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let too_deep = arrays(MAX_FRAME_DEPTH + 10);
    let (answered, calls) = tokio::sync::oneshot::channel();
    let remote = tokio::task::spawn_blocking({
        let too_deep = too_deep.clone();
        move || {
            let mut remote = Remote::start(remote);
            let invoke = serde_json::to_vec(&json!({
                "op": "invoke", "id": "node:1", "path": [], "target": "t", "method": "m",
                "args": { "type": "data", "value": [too_deep] },
            }))
            .unwrap();
            remote.writer.sender.lock().unwrap().send(&invoke).unwrap();
            match remote.read() {
                Frame::Throw { id, error } => {
                    assert_eq!(id, "node:1");
                    assert!(error.message.contains("64 levels"), "{}", error.message);
                }
                _ => panic!("throw of node:1 expected"),
            }
            let echoed = remote.call(
                2,
                Frame::Invoke {
                    id: "node:2".into(),
                    path: vec![],
                    target: "t".into(),
                    method: "m".into(),
                    args: data(json!(["after"])),
                    sync: false,
                    awaited: true,
                },
            );
            assert_eq!(echoed, json!(["after"]));
            answered.send(()).unwrap();
            // This side calls: the reply is too deep.
            let Frame::Invoke { id, .. } = remote.read() else {
                panic!("invoke expected")
            };
            let reply = serde_json::to_vec(&json!({
                "op": "return", "id": id, "value": { "type": "data", "value": too_deep },
            }))
            .unwrap();
            remote.writer.sender.lock().unwrap().send(&reply).unwrap();
            let Frame::Invoke { id, args, .. } = remote.read() else {
                panic!("invoke expected")
            };
            remote.ret(id, args);
            remote
        }
    });
    calls.await.unwrap();
    assert_too_deep(peer.invoke_async("t", "m", Value::Data(json!([]))).await);
    let back = peer
        .invoke_async("t", "m", Value::Data(json!(["after"])))
        .await
        .unwrap();
    assert_eq!(back.json().unwrap(), json!(["after"]));
    let remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());

    let cancel = format!(
        r#"{{"op":"cancel","id":"node:9","x":{}}}"#,
        serde_json::to_string(&too_deep).unwrap()
    );
    remote
        .writer
        .sender
        .lock()
        .unwrap()
        .send(cancel.as_bytes())
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), peer.closed())
        .await
        .expect("the session stayed open");
    match peer.close_reason() {
        Some(Error::Transport(message)) => assert!(message.contains("64 levels"), "{message}"),
        other => panic!("{other:?}"),
    }
}

// ── Unknown frame fields (#635) ─────────────────────────────────────

/// `release` and `cancel` have no call to fail: their extra fields are
/// ignored and the frame is processed as usual.
/// guarantee: bridge/unknown-fields
#[tokio::test(flavor = "current_thread")]
async fn release_and_cancel_ignore_unknown_fields() {
    let (peer, _far) = pair();
    let ignored = vec!["extra".to_string()];
    assert!(!peer
        .reject_unknown_fields(
            &Frame::Release {
                reference: 0,
                count: 0
            },
            &ignored
        )
        .unwrap());
    assert!(!peer
        .reject_unknown_fields(
            &Frame::Cancel {
                id: "node:1".into()
            },
            &ignored
        )
        .unwrap());
}

/// A field the receiver does not know is not a session error: a call to
/// this side fails with a `bad-frame` throw, a reply fails the call waiting
/// for it, and the session goes on. `cancel` with an extra field is
/// ignored. A greeting with one fails the handshake.
/// guarantee: bridge/unknown-fields
#[tokio::test(flavor = "multi_thread")]
async fn unknown_frame_fields_fail_only_their_call() {
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let (answered, calls) = tokio::sync::oneshot::channel();
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start(remote);
        // A call from the far end with an unknown top-level field.
        let invoke = br#"{"op":"invoke","id":"node:1","path":[],"target":"t","method":"m","args":{"type":"data","value":[]},"trace":"x"}"#;
        remote.writer.sender.lock().unwrap().send(invoke).unwrap();
        let Frame::Throw { id, error } = remote.read() else {
            panic!("throw of node:1 expected")
        };
        assert_eq!(id, "node:1");
        let error: Error = error.into();
        assert_eq!(error.code(), Some("bad-frame"));
        assert_eq!(
            error.data(),
            Some(json!({"op": "invoke", "fields": ["trace"]}))
        );
        assert!(
            error
                .to_string()
                .contains("unknown field \"trace\" in invoke"),
            "{error}"
        );

        // The same for a field nested in a value.
        let invoke = br#"{"op":"invoke","id":"node:2","path":[],"target":"t","method":"m","args":{"type":"record","value":{"x":{"type":"undefined","extra":1}}}}"#;
        remote.writer.sender.lock().unwrap().send(invoke).unwrap();
        let Frame::Throw { id, error } = remote.read() else {
            panic!("throw of node:2 expected")
        };
        assert_eq!(id, "node:2");
        let error: Error = error.into();
        assert_eq!(error.code(), Some("bad-frame"));
        assert!(error.to_string().contains("extra"), "{error}");

        // A valid call still works after both.
        let echoed = remote.call(
            3,
            Frame::Invoke {
                id: "node:3".into(),
                path: vec![],
                target: "t".into(),
                method: "m".into(),
                args: data(json!(["after"])),
                sync: false,
                awaited: true,
            },
        );
        assert_eq!(echoed, json!(["after"]));

        // `cancel` has no call to fail; its extra field is ignored.
        remote
            .writer
            .sender
            .lock()
            .unwrap()
            .send(br#"{"op":"cancel","id":"node:99","extra":1}"#)
            .unwrap();
        answered.send(()).unwrap();

        // This side calls: the reply carries an unknown field, which fails
        // only that call.
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("invoke expected")
        };
        let reply = format!(
            r#"{{"op":"return","id":"{id}","value":{{"type":"data","value":[]}},"extra":1}}"#
        );
        remote
            .writer
            .sender
            .lock()
            .unwrap()
            .send(reply.as_bytes())
            .unwrap();

        // The next call gets a normal reply.
        let Frame::Invoke { id, args, .. } = remote.read() else {
            panic!("invoke expected")
        };
        remote.ret(id, args);
        remote
    });

    peer.ready().await.unwrap();
    calls.await.unwrap();
    let error = peer
        .invoke_async("t", "m", Value::Data(json!([])))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Some("bad-frame"));
    assert_eq!(
        error.data(),
        Some(json!({"op": "return", "fields": ["extra"]}))
    );
    let back = peer
        .invoke_async("t", "m", Value::Data(json!(["after"])))
        .await
        .unwrap();
    assert_eq!(back.json().unwrap(), json!(["after"]));
    let remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
    drop(remote);
}

/// guarantee: bridge/unknown-fields
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_field_in_hello_fails_the_handshake() {
    let (local, far) = far_pair();
    let peer = Connection::open(local, Arc::new(NoExports), rust()).unwrap();
    far.sender
        .lock()
        .unwrap()
        .send(br#"{"op":"hello","version":5,"endpoint":"node","extra":1}"#)
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), peer.closed())
        .await
        .expect("the session closed");
    match peer.close_reason() {
        Some(Error::Handshake(Handshake::Incompatible(message))) => assert!(
            message.contains("unknown field \"extra\" in hello"),
            "{message}"
        ),
        other => panic!("{other:?}"),
    }
}

// ── Tagged values (#308) ─────────────────────────────────────────────

/// The capabilities this side declares cover every tagged value.
#[test]
fn this_side_declares_every_value_capability() {
    use crate::session::values::VALUE_TAGS;
    let endpoint = Endpoint::rust(PeerId::new("main").unwrap());
    for tag in VALUE_TAGS {
        let capability = format!("value-{tag}");
        assert!(VALUE_CAPABILITIES.contains(&capability.as_str()), "{tag}");
        assert!(endpoint.capabilities.contains(&capability), "{tag}");
    }
}

impl Remote {
    /// [`Remote::start`], greeting as `node` with `capabilities`.
    fn start_declaring(stream: Far, capabilities: &[&str]) -> Self {
        Self::start_as(stream, "node", capabilities)
    }
    /// [`Remote::start`], greeting as `endpoint` with `capabilities`: the
    /// far end then calls as `<endpoint>:<n>`.
    fn start_as(stream: Far, endpoint: &str, capabilities: &[&str]) -> Self {
        let mut remote = Self {
            reader: stream.try_clone().unwrap(),
            writer: stream,
        };
        assert!(matches!(remote.read(), Frame::Hello { .. }));
        remote.send(Frame::Hello {
            version: ENDPOINT_PROTOCOL,
            endpoint: Some(endpoint.into()),
            implementation: None,
            capabilities: Some(capabilities.iter().map(|c| c.to_string()).collect()),
        });
        remote
    }
    fn send_json(&mut self, frame: Json) {
        let bytes = serde_json::to_vec(&frame).unwrap();
        self.writer.sender.lock().unwrap().send(&bytes).unwrap();
    }
    fn read_json(&mut self) -> Json {
        let message = self
            .reader
            .receiver
            .lock()
            .unwrap()
            .recv()
            .unwrap()
            .unwrap();
        serde_json::from_slice(&message).unwrap()
    }
}

/// Each tagged value, and its wire form.
fn tagged_samples() -> Vec<(Value, Json)> {
    let instant: Instant = "2026-10-15T03:22:15.123456789Z".parse().unwrap();
    let uuid: Uuid = "0f8fad5b-d9cb-469f-a165-70867728950e".parse().unwrap();
    vec![
        (
            Value::Instant(instant),
            json!({ "type": "instant", "value": "2026-10-15T03:22:15.123456789Z" }),
        ),
        (
            Value::DateTime("2026-10-15T14:30:05.25".parse().unwrap()),
            json!({ "type": "datetime", "value": "2026-10-15T14:30:05.25" }),
        ),
        (
            Value::Date("2026-10-15".parse().unwrap()),
            json!({ "type": "date", "value": "2026-10-15" }),
        ),
        (
            Value::Time("14:30:05.25".parse().unwrap()),
            json!({ "type": "time", "value": "14:30:05.25" }),
        ),
        (
            Value::Bytes(b"hello".to_vec()),
            json!({ "type": "bytes", "value": "aGVsbG8=" }),
        ),
        (
            Value::Map(vec![
                (Value::Data(json!("a")), Value::Data(json!(1))),
                (Value::BigInt(2.into()), Value::Instant(instant)),
            ]),
            json!({ "type": "map", "value": [
                [{ "type": "data", "value": "a" }, { "type": "data", "value": 1 }],
                [{ "type": "bigint", "value": "2" },
                 { "type": "instant", "value": "2026-10-15T03:22:15.123456789Z" }],
            ] }),
        ),
        (
            Value::Set(vec![Value::Data(json!(1)), Value::Uuid(uuid)]),
            json!({ "type": "set", "value": [
                { "type": "data", "value": 1 },
                { "type": "uuid", "value": "0f8fad5b-d9cb-469f-a165-70867728950e" },
            ] }),
        ),
        (
            Value::BigInt("-123456789012345678901".parse().unwrap()),
            json!({ "type": "bigint", "value": "-123456789012345678901" }),
        ),
        (
            Value::Decimal("-12.3400".parse().unwrap()),
            json!({ "type": "decimal", "value": "-12.3400" }),
        ),
        (
            Value::Uuid(uuid),
            json!({ "type": "uuid", "value": "0f8fad5b-d9cb-469f-a165-70867728950e" }),
        ),
        // In an object: a record, as with references.
        (
            Value::Record([("at".to_owned(), Value::Instant(instant))].into()),
            json!({ "type": "record", "value": {
                "at": { "type": "instant", "value": "2026-10-15T03:22:15.123456789Z" },
            } }),
        ),
    ]
}

/// guarantee: bridge/value-tags
///
/// To a far end that declared their capabilities, tagged values go out in
/// their wire formats and come back as the same values.
#[tokio::test(flavor = "multi_thread")]
async fn tagged_values_cross_in_their_wire_formats_to_a_far_end_that_declared_them() {
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let (values, wire): (Vec<_>, Vec<_>) = tagged_samples().into_iter().unzip();
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start_declaring(remote, &VALUE_CAPABILITIES);
        let frame = remote.read_json();
        assert_eq!(frame["op"], "invoke");
        assert_eq!(frame["args"], json!({ "type": "list", "value": wire }));
        // Echo the arguments back as they came.
        remote.send_json(json!({ "op": "return", "id": frame["id"], "value": frame["args"] }));
        // A map value undefined is null (design V10).
        let frame = remote.read_json();
        assert_eq!(
            frame["args"]["value"][0]["value"][0][1],
            json!({ "type": "data", "value": null })
        );
        remote.send_json(
            json!({ "op": "return", "id": frame["id"], "value": { "type": "undefined" } }),
        );
        remote
    });
    peer.ready().await.unwrap();
    let back = peer
        .invoke_async("t", "m", Value::List(values.clone()))
        .await
        .unwrap();
    assert_eq!(back, Value::List(values));
    peer.invoke_async(
        "t",
        "m",
        Value::List(vec![Value::Map(vec![(
            Value::Data(json!("gone")),
            Value::Undefined,
        )])]),
    )
    .await
    .unwrap();
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// guarantee: bridge/value-tags
///
/// Map keys and set elements this side would send are checked before the
/// call goes out: of a kind every language takes as a key, none equal to
/// another; a map nests as a level of the depth limit. Each failure fails
/// only its call.
#[tokio::test(flavor = "multi_thread")]
async fn map_keys_and_set_elements_are_checked_before_sending() {
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start_declaring(remote, &VALUE_CAPABILITIES);
        // Only the last call is sent.
        let Frame::Invoke { id, args, .. } = remote.read() else {
            panic!("invoke expected")
        };
        remote.ret(id, args);
        remote
    });
    peer.ready().await.unwrap();
    let instant = Instant::from_unix(0, 0).unwrap();
    let refused = |value: Value| {
        let peer = peer.clone();
        async move {
            match peer.invoke_async("t", "m", Value::List(vec![value])).await {
                Err(Error::Value {
                    message,
                    reason: None,
                }) => message,
                other => panic!("a value error expected, got {other:?}"),
            }
        }
    };
    for (key, kind) in [
        (Value::Instant(instant), "an instant"),
        (Value::Bytes(vec![1]), "bytes"),
        (Value::Data(json!(null)), "null"),
        (Value::Data(json!([1])), "an array"),
        (Value::Map(vec![]), "a map"),
        (Value::callback(|_| Ok(Value::Undefined)), "a reference"),
    ] {
        let message = refused(Value::Map(vec![(key.clone(), Value::Data(json!(1)))])).await;
        assert!(
            message.contains(&format!("a map key cannot be {kind}")),
            "{message}"
        );
        let message = refused(Value::Set(vec![key])).await;
        assert!(
            message.contains(&format!("a set element cannot be {kind}")),
            "{message}"
        );
    }
    let message = refused(Value::Map(vec![
        (Value::Data(json!(1)), Value::Data(json!("a"))),
        (Value::Data(json!(1.0)), Value::Data(json!("b"))),
    ]))
    .await;
    assert!(message.contains("duplicate map key 1"), "{message}");
    let message = refused(Value::Set(vec![
        Value::Date("2026-10-15".parse().unwrap()),
        Value::Date("2026-10-15".parse().unwrap()),
    ]))
    .await;
    assert!(
        message.contains("duplicate set element 2026-10-15"),
        "{message}"
    );
    let maps = (0..MAX_DEPTH + 1).fold(Value::Data(json!(1)), |inner, _| {
        Value::Map(vec![(Value::Data(json!("k")), inner)])
    });
    assert_too_deep(peer.invoke_async("t", "m", Value::List(vec![maps])).await);
    let set = Value::List(vec![Value::Set(vec![Value::Data(json!("x"))])]);
    assert_eq!(peer.invoke_async("t", "m", set.clone()).await.unwrap(), set);
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// guarantee: bridge/value-tags
///
/// An integer in data beyond ±(2^53−1) crosses as a bigint (design V6),
/// the arrays and objects holding it as lists and records; data without
/// one, floats included, crosses as it is. As a map key or set element it
/// is the bigint key, equal to the same `BigInt`; a whole number that
/// large written as a float is not exact and is refused as a key. To a far
/// end that did not declare `value-bigint`, the call fails before it is
/// sent and the session goes on.
#[tokio::test(flavor = "multi_thread")]
async fn integers_beyond_2_53_cross_as_bigints() {
    const SAFE: i64 = (1 << 53) - 1;
    let sent = json!([
        [SAFE, -SAFE, 1.5, 9007199254740993.0],
        { "id": SAFE + 1, "ok": true, "deep": [[u64::MAX], { "small": 1 }] },
    ]);
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start_declaring(remote, &VALUE_CAPABILITIES);
        let frame = remote.read_json();
        let bigint = |text: &str| json!({ "type": "bigint", "value": text });
        assert_eq!(
            frame["args"],
            json!({ "type": "list", "value": [
                { "type": "data", "value": [SAFE, -SAFE, 1.5, 9007199254740993.0] },
                { "type": "record", "value": {
                    "id": bigint("9007199254740992"),
                    "ok": { "type": "data", "value": true },
                    "deep": { "type": "list", "value": [
                        { "type": "list", "value": [bigint("18446744073709551615")] },
                        { "type": "data", "value": { "small": 1 } },
                    ] },
                } },
            ] })
        );
        remote.send_json(json!({ "op": "return", "id": frame["id"], "value": frame["args"] }));
        let frame = remote.read_json();
        assert_eq!(
            frame["args"]["value"][0],
            json!({ "type": "map", "value": [
                [bigint("-9223372036854775808"), { "type": "data", "value": "min" }],
                [{ "type": "data", "value": SAFE }, { "type": "data", "value": "safe" }],
            ] })
        );
        remote.send_json(json!({ "op": "return", "id": frame["id"], "value": frame["args"] }));
        remote
    });
    peer.ready().await.unwrap();
    let args = Value::Data(sent.clone()).list().unwrap();
    let back = peer
        .invoke_async("t", "m", Value::List(args))
        .await
        .unwrap();
    // Received, the bigints are `BigInt`s; as data, the numbers sent.
    assert_eq!(back.json().unwrap(), sent);
    let map = Value::Map(vec![
        (Value::Data(json!(i64::MIN)), Value::Data(json!("min"))),
        (Value::Data(json!(SAFE)), Value::Data(json!("safe"))),
    ]);
    let back = peer
        .invoke_async("t", "m", Value::List(vec![map]))
        .await
        .unwrap();
    let Value::List(back) = back else {
        panic!("a list expected")
    };
    assert_eq!(
        back[0],
        Value::Map(vec![
            (Value::BigInt(i64::MIN.into()), Value::Data(json!("min"))),
            (Value::Data(json!(SAFE)), Value::Data(json!("safe"))),
        ])
    );
    let refused = |value: Value| {
        let peer = peer.clone();
        async move {
            match peer.invoke_async("t", "m", Value::List(vec![value])).await {
                Err(Error::Value {
                    message,
                    reason: None,
                }) => message,
                other => panic!("a value error expected, got {other:?}"),
            }
        }
    };
    let message = refused(Value::Set(vec![
        Value::Data(json!(SAFE + 1)),
        Value::BigInt((SAFE + 1).into()),
    ]))
    .await;
    assert!(
        message.contains("duplicate set element 9007199254740992"),
        "{message}"
    );
    let message = refused(Value::Map(vec![(
        Value::Data(json!(9007199254740993.0)),
        Value::Data(json!(1)),
    )]))
    .await;
    assert!(
        message.contains("a map key cannot be the float 9007199254740992.0"),
        "{message}"
    );
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());

    // A far end without `value-bigint`: data within the range still
    // crosses.
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start_declaring(remote, &["value-date"]);
        let frame = remote.read_json();
        remote.send_json(json!({ "op": "return", "id": frame["id"], "value": frame["args"] }));
        remote
    });
    peer.ready().await.unwrap();
    match peer
        .invoke_async(
            "t",
            "m",
            Value::List(vec![Value::Data(json!({ "n": [u64::MAX] }))]),
        )
        .await
    {
        Err(Error::Value { message, reason: None }) => assert_eq!(
            message,
            "t.m: argument 1 cannot be sent: cannot send the integer 18446744073709551615, beyond \
             ±(2^53-1) and so a bigint: the far end does not take bigint values (it did not declare the capability \
             value-bigint)"
        ),
        other => panic!("a value error expected, got {other:?}"),
    }
    let safe = Value::List(vec![Value::Data(json!([SAFE, -SAFE]))]);
    assert_eq!(
        peer.invoke_async("t", "m", safe.clone()).await.unwrap(),
        safe
    );
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// guarantee: bridge/value-tags
///
/// A call refused for a value it carries still takes the references it
/// carries, and releases them: the far end's exports do not stay granted
/// until the session ends. The session keeps serving.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_call_releases_the_references_it_carries() {
    let (peer, remote) = connected(Arc::new(EchoArgs));
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote::start_declaring(remote, &VALUE_CAPABILITIES);
        let function = |id: u64| {
            json!({ "type": "reference",
                    "value": { "id": id, "kind": "function", "home": false, "origin": [] } })
        };
        let refused = [
            // Bad base64 beside a function.
            json!([{ "type": "bytes", "value": "not base64!" }, function(1)]),
            // A map with colliding keys holding one.
            json!([{ "type": "map", "value": [
                [{ "type": "data", "value": 1 }, function(2)],
                [{ "type": "data", "value": 1 }, { "type": "data", "value": 2 }],
            ] }]),
            // A function after the bad value, nested in a record.
            json!([{ "type": "record", "value": {
                "a": { "type": "instant", "value": "yesterday" },
                "b": function(3),
            } }]),
        ];
        for (n, args) in refused.into_iter().enumerate() {
            let id = format!("node:{}", n + 1);
            remote.send_json(json!({
                "op": "invoke", "id": id, "path": [], "target": "t", "method": "m",
                "args": { "type": "list", "value": args },
            }));
            // A release of the function, and the call's throw, in any order.
            let (mut released, mut thrown) = (false, false);
            while !(released && thrown) {
                let frame = remote.read_json();
                match frame["op"].as_str() {
                    Some("release") => {
                        assert_eq!(frame["reference"], json!(n + 1));
                        assert_eq!(frame["count"], json!(1));
                        released = true;
                    }
                    Some("throw") => {
                        assert_eq!(frame["id"], id);
                        thrown = true;
                    }
                    _ => panic!("a release or a throw expected, got {frame}"),
                }
            }
        }
        // Still serving.
        remote.send_json(json!({
            "op": "invoke", "id": "node:9", "path": [], "target": "t", "method": "m",
            "args": { "type": "list", "value": [{ "type": "date", "value": "2026-10-15" }] },
        }));
        let reply = remote.read_json();
        assert_eq!(reply["op"], "return", "{reply}");
        remote
    });
    peer.ready().await.unwrap();
    let _remote = remote.await.unwrap();
    assert!(peer.0.imports.lock().unwrap().is_empty());
    assert!(peer.close_reason().is_none());
}

/// Returns a tagged value for `instant`, its arguments otherwise.
struct Tagging;
impl Dispatch for Tagging {
    fn invoke(&self, _: &Connection, _: &str, method: &str, args: Value) -> Reply {
        match method {
            "instant" => Ok(Value::Instant(Instant::from_unix(0, 0).unwrap())),
            _ => Ok(args),
        }
    }
}

/// guarantee: bridge/value-tags
///
/// A far end that did not declare a value's capability (an older runtime)
/// is never sent that value: a call carrying it fails before it is sent,
/// with an error naming the value and the capability, as does a reply
/// carrying one (the far end receives the error). Values it declared still
/// cross, and the session goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_tagged_value_to_a_far_end_without_its_capability_fails_only_that_call() {
    let (peer, remote) = connected(Arc::new(Tagging));
    let (answered, calls) = tokio::sync::oneshot::channel();
    let remote = tokio::task::spawn_blocking(move || {
        // `value-date` only.
        let mut remote = Remote::start_declaring(remote, &["value-date"]);
        // The first frame read is the date: the bytes were not sent.
        let frame = remote.read_json();
        assert_eq!(
            frame["args"]["value"][0],
            json!({ "type": "date", "value": "2026-10-15" })
        );
        remote.send_json(json!({ "op": "return", "id": frame["id"], "value": frame["args"] }));
        // A reply carrying an instant fails on this side's end: the far end
        // receives the error.
        remote.send_json(json!({
            "op": "invoke", "id": "node:1", "path": [], "target": "t", "method": "instant",
            "args": { "type": "data", "value": [] },
        }));
        let reply = remote.read_json();
        assert_eq!(reply["op"], "throw", "{reply}");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("cannot send an instant")
                && message.contains("capability value-instant"),
            "{message}"
        );
        answered.send(()).unwrap();
        remote
    });
    peer.ready().await.unwrap();
    assert!(peer.supports("value-date") && !peer.supports("value-bytes"));
    match peer
        .invoke_async("t", "m", Value::List(vec![Value::Bytes(vec![1, 2])]))
        .await
    {
        Err(Error::Value { message, reason: None }) => assert_eq!(
            message,
            "t.m: argument 1 cannot be sent: cannot send bytes: the far end does not take bytes values \
             (it did not declare the capability value-bytes)"
        ),
        other => panic!("a value error expected, got {other:?}"),
    }
    let date = Value::List(vec![Value::Date("2026-10-15".parse().unwrap())]);
    assert_eq!(
        peer.invoke_async("t", "m", date.clone()).await.unwrap(),
        date
    );
    calls.await.unwrap();
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// guarantee: bridge/value-tags
///
/// What this side receives is checked: a tagged value it did not declare,
/// one not in its format, a map whose keys collide or a key of a kind no
/// key may be fails only the call it came in (a call from the far end
/// with a throw, a reply by failing the call waiting for it); the session
/// goes on.
#[tokio::test(flavor = "multi_thread")]
async fn received_tagged_values_are_checked_and_only_their_call_fails() {
    // This side takes every tagged value but `uuid`.
    let mut endpoint = Endpoint::rust(PeerId::new("main").unwrap());
    endpoint.capabilities.retain(|c| c != "value-uuid");
    let (local, far) = far_pair();
    let peer = Connection::open(local, Arc::new(EchoArgs), endpoint).unwrap();
    let (answered, calls) = tokio::sync::oneshot::channel();
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote {
            reader: far.try_clone().unwrap(),
            writer: far,
        };
        assert!(matches!(remote.read(), Frame::Hello { .. }));
        remote.send(Frame::Hello {
            version: ENDPOINT_PROTOCOL,
            endpoint: Some("far".into()),
            implementation: None,
            capabilities: Some(VALUE_CAPABILITIES.iter().map(|c| c.to_string()).collect()),
        });
        let data = |value: Json| json!({ "type": "data", "value": value });
        let refusals = [
            (
                json!({ "type": "uuid", "value": "0f8fad5b-d9cb-469f-a165-70867728950e" }),
                "received a uuid value, which this side does not take \
                 (it did not declare the capability value-uuid)",
            ),
            (
                json!({ "type": "map", "value": [[data(json!(1)), data(json!("a"))],
                                                 [data(json!(1.0)), data(json!("b"))]] }),
                "duplicate map key 1",
            ),
            (
                json!({ "type": "map", "value": [[{ "type": "bytes", "value": "AA==" },
                                                  data(json!(1))]] }),
                "a map key cannot be bytes",
            ),
            (
                json!({ "type": "set", "value": [data(json!(null))] }),
                "a set element cannot be null",
            ),
            (
                json!({ "type": "instant", "value": "2026-13-01T00:00:00Z" }),
                "invalid instant \"2026-13-01T00:00:00Z\"",
            ),
            (
                json!({ "type": "instant", "value": "2026-10-15T03:22:15+02:00" }),
                "invalid instant",
            ),
            (
                json!({ "type": "bytes", "value": "aGVsbG8" }),
                "invalid bytes",
            ),
            (
                json!({ "type": "bigint", "value": "007" }),
                "invalid bigint",
            ),
            (
                json!({ "type": "decimal", "value": "1e5" }),
                "invalid decimal",
            ),
            // A good one after all of them.
            (
                json!({ "type": "instant", "value": "2026-10-15T03:22:15.5Z" }),
                "",
            ),
        ];
        for (n, (arg, expected)) in refusals.into_iter().enumerate() {
            let id = format!("far:{}", n + 1);
            remote.send_json(json!({
                "op": "invoke", "id": id, "path": [], "target": "t",
                "method": "m", "args": { "type": "list", "value": [arg.clone()] },
            }));
            let reply = remote.read_json();
            assert_eq!(reply["id"], id);
            if expected.is_empty() {
                assert_eq!(reply["op"], "return", "{reply}");
                assert_eq!(reply["value"], json!({ "type": "list", "value": [arg] }));
                continue;
            }
            assert_eq!(reply["op"], "throw", "{reply}");
            let message = reply["error"]["message"].as_str().unwrap();
            assert!(message.contains(expected), "{message}");
        }
        answered.send(()).unwrap();
        // This side calls: the reply is a set with equal elements.
        let frame = remote.read_json();
        remote.send_json(json!({
            "op": "return", "id": frame["id"],
            "value": { "type": "set", "value": [data(json!("x")), data(json!("x"))] },
        }));
        remote
    });
    peer.ready().await.unwrap();
    calls.await.unwrap();
    match peer.invoke_async("t", "m", Value::Undefined).await {
        Err(Error::Value {
            message,
            reason: None,
        }) => {
            assert!(message.contains("duplicate set element \"x\""), "{message}")
        }
        other => panic!("a value error expected, got {other:?}"),
    }
    let _remote = remote.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// A call refused while decoding its arguments takes its id as any call
/// does (#407): sent again, even with arguments this side takes, it is a
/// repeated invocation identity and closes the session, not a new call.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_call_takes_its_id() {
    let mut endpoint = Endpoint::rust(PeerId::new("main").unwrap());
    endpoint.capabilities.retain(|c| c != "value-uuid");
    let (local, far) = far_pair();
    let peer = Connection::open(local, Arc::new(EchoArgs), endpoint).unwrap();
    let remote = tokio::task::spawn_blocking(move || {
        let mut remote = Remote {
            reader: far.try_clone().unwrap(),
            writer: far,
        };
        assert!(matches!(remote.read(), Frame::Hello { .. }));
        remote.send(Frame::Hello {
            version: ENDPOINT_PROTOCOL,
            endpoint: Some("far".into()),
            implementation: None,
            capabilities: Some(VALUE_CAPABILITIES.iter().map(|c| c.to_string()).collect()),
        });
        let invoke = |arg: Json| {
            json!({
                "op": "invoke", "id": "far:1", "path": [], "target": "t",
                "method": "m", "args": { "type": "list", "value": [arg] },
            })
        };
        remote.send_json(invoke(
            json!({ "type": "uuid", "value": "0f8fad5b-d9cb-469f-a165-70867728950e" }),
        ));
        let reply = remote.read_json();
        assert_eq!(reply["op"], "throw", "{reply}");
        remote.send_json(invoke(json!({ "type": "data", "value": 1 })));
        remote
    });
    peer.ready().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), peer.closed())
        .await
        .expect("the repeated id closes the session");
    match peer.close_reason() {
        Some(Error::Transport(message)) => {
            assert!(
                message.contains("repeated invocation identity"),
                "{message}"
            )
        }
        other => panic!("a transport error expected, got {other:?}"),
    }
    let _remote = remote.await.unwrap();
}

/// guarantee: bridge/plugin-values
/// A plugin definition (`plugin` reference) goes back to the runtime that
/// defined it as its own id, and is never relayed to another session: the
/// call that would carry it there fails before anything is sent
/// (`docs/design-plugin-values-2026-10-25.md` §5).
#[tokio::test(flavor = "current_thread")]
async fn a_plugin_definition_goes_home_and_is_never_relayed() {
    let (a, ra) = pair();
    let (b, rb) = pair();
    let owner = std::thread::spawn(move || {
        let mut a = Remote::start(ra);
        let Frame::Invoke { id, .. } = a.read() else {
            panic!("invoke expected")
        };
        a.ret(id, reference(1, Kind::Plugin, false));
        // Sent home twice: as it came, and as a home-only reference.
        for _ in 0..2 {
            let Frame::Invoke {
                id,
                args: WireValue::List(args),
                ..
            } = a.read()
            else {
                panic!("invoke expected")
            };
            assert!(matches!(
                args[0],
                WireValue::Reference {
                    id: 1,
                    home: true,
                    kind: Kind::Plugin,
                    ..
                }
            ));
            a.ret(id, WireValue::Undefined);
        }
        let Frame::Release { reference, count } = a.read() else {
            panic!("release expected")
        };
        assert_eq!((reference, count), (1, 1));
    });
    let user = std::thread::spawn(move || {
        let mut b = Remote::start(rb);
        // Only the call after the refused ones arrives.
        let Frame::Invoke {
            id, method, args, ..
        } = b.read()
        else {
            panic!("invoke expected")
        };
        assert_eq!(method, "done");
        assert!(matches!(args, WireValue::Undefined));
        b.ret(id, WireValue::Undefined);
    });
    a.ready().await.unwrap();
    b.ready().await.unwrap();
    let plugin = a
        .invoke("", "definition", Value::Undefined)
        .unwrap()
        .reference()
        .unwrap();
    assert!(plugin.is_plugin() && !plugin.is_function() && !plugin.is_object());
    let home = plugin.home_only().unwrap();
    assert!(home.is_plugin() && home.is_from(&a) && !home.is_from(&b));
    assert_eq!(plugin.identity(), home.identity());
    for refused in [plugin.clone(), home.clone()] {
        let error = b
            .invoke("", "use", Value::List(vec![Value::Reference(refused)]))
            .expect_err("refused");
        assert!(
            error
                .to_string()
                .contains("can only go back to the runtime that defined it"),
            "{error}"
        );
    }
    assert!(home.call(Value::Undefined).is_err());
    b.invoke("", "done", Value::Undefined).unwrap();
    for sent in [plugin.clone(), home.clone()] {
        a.invoke("", "home", Value::List(vec![Value::Reference(sent)]))
            .unwrap();
    }
    drop((plugin, home));
    user.join().unwrap();
    tokio::task::spawn_blocking(move || owner.join().unwrap())
        .await
        .unwrap();
}

/// Test-only hooks into the session's code paths.
pub(super) mod hooks {
    use super::super::SessionState;
    use super::Connection;
    use std::sync::{Arc, Mutex};

    type Hook = Box<dyn FnOnce() + Send>;
    /// Hooks run once, by session, right after decoding a far-end
    /// reference looked up the import it names.
    static AFTER_IMPORT_UPGRADE: Mutex<Vec<(usize, Hook)>> = Mutex::new(Vec::new());

    pub(super) fn on_import_upgrade(session: &Connection, hook: Hook) {
        let key = Arc::as_ptr(&session.0) as usize;
        AFTER_IMPORT_UPGRADE.lock().unwrap().push((key, hook));
    }
    pub(in crate::session::rpc) fn after_import_upgrade(session: &Arc<SessionState>) {
        let key = Arc::as_ptr(session) as usize;
        let hook = {
            let mut hooks = AFTER_IMPORT_UPGRADE.lock().unwrap();
            let found = hooks.iter().position(|(k, _)| *k == key);
            found.map(|i| hooks.swap_remove(i).1)
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

/// #621: a far-end reference whose kind does not match the import it names
/// closes the session with a transport error, even when the import found is
/// left as the last holder while it is checked. Dropping the last holder
/// takes the imports lock, so the check must not hold it.
#[tokio::test(flavor = "multi_thread")]
async fn a_mismatched_reference_to_an_import_left_last_closes_the_session() {
    let (peer, far) = pair();
    let remote = std::thread::spawn(move || {
        let mut remote = Remote::start(far);
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("invoke expected")
        };
        remote.ret(id, reference(5, Kind::Function, false));
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("invoke expected")
        };
        // The same id, now claimed to be an object.
        remote.ret(id, reference(5, Kind::Object, false));
        // Stay connected until the session closes: the release of the
        // dropped import must not be what ends it.
        let mut released = 0;
        while let Ok(Some(message)) = remote.reader.receiver.lock().unwrap().recv() {
            if let Ok(Frame::Release { reference: 5, .. }) = serde_json::from_slice(&message) {
                released += 1;
            }
        }
        released
    });
    peer.ready().await.unwrap();
    let held = peer
        .invoke_async("", "first", Value::Undefined)
        .await
        .unwrap();
    assert!(matches!(held, Value::Reference(_)));
    // Between the reader's lookup and its check, the other holder goes.
    hooks::on_import_upgrade(&peer, Box::new(move || drop(held)));
    let second = {
        let peer = peer.clone();
        tokio::spawn(async move { peer.invoke_async("", "second", Value::Undefined).await })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), peer.closed())
        .await
        .expect("the session closes instead of hanging");
    let reason = peer.close_reason();
    assert!(
        matches!(&reason, Some(Error::Transport(r)) if r.contains("reference kind mismatch")),
        "{reason:?}"
    );
    assert!(second.await.unwrap().is_err());
    assert!(peer.0.imports.lock().unwrap().is_empty());
    drop(peer);
    // The import was released when its last holder dropped; if the writer
    // had not written that release when the session ended, it went with the
    // session (a frame waits in the session's queue, #1005). At most once,
    // and never what ended the session.
    assert!(remote.join().unwrap() <= 1);
}

/// An origin entry is a call id: an optional session tag, then an
/// endpoint and a number. Every runtime checks it; Rust takes the same
/// format (#637).
#[test]
fn an_origin_entry_is_a_call_id() {
    for entry in ["node:1", "rust:12", "s1/node:3", "s9007199254740991/py-2:4"] {
        assert!(origin_entry(entry), "{entry}");
    }
    for entry in [
        "",
        "node:0",
        "node:01",
        "Node:1",
        "node",
        "s1/s2/node:1",
        "s/node:1",
        "/node:1",
        "node:x",
    ] {
        assert!(!origin_entry(entry), "{entry}");
    }
}

/// A reference whose origin names no call ends the session, as every
/// runtime's check does (#637).
#[tokio::test(flavor = "current_thread")]
async fn a_reference_with_a_malformed_origin_closes_the_session() {
    let (peer, far) = pair();
    let remote = std::thread::spawn(move || {
        let mut remote = Remote::start(far);
        let Frame::Invoke { id, .. } = remote.read() else {
            panic!("invoke expected")
        };
        remote.ret(
            id,
            WireValue::Reference {
                id: 1,
                kind: Kind::Function,
                home: false,
                origin: vec!["s1/s2/node:1".into()],
            },
        );
        // Stay until the session closes.
        while let Ok(Some(_)) = remote.reader.receiver.lock().unwrap().recv() {}
    });
    peer.ready().await.unwrap();
    let result = peer.invoke_async("", "use", Value::Undefined).await;
    assert!(result.is_err(), "{result:?}");
    tokio::time::timeout(std::time::Duration::from_secs(10), peer.closed())
        .await
        .expect("the session closes");
    let reason = peer.close_reason();
    assert!(
        matches!(&reason, Some(Error::Transport(r)) if r.contains("invalid reference")),
        "{reason:?}"
    );
    remote.join().unwrap();
}

// ── What a call cannot send (#675) ───────────────────────────────────

/// A memory channel whose sending side (this side's) takes messages of at
/// most `limit` bytes, as the local and WebSocket transports do.
fn limited_pair(limit: usize) -> (Channel, Far) {
    struct Limited(Box<dyn Sender>, usize);
    impl Sender for Limited {
        fn send(&mut self, message: &[u8]) -> Result<(), ChannelError> {
            if message.len() > self.1 {
                return Err(ChannelError::Closed {
                    reason: "over the limit".into(),
                });
            }
            self.0.send(message)
        }
        fn max_message(&self) -> Option<usize> {
            Some(self.1)
        }
    }
    let (mut local, far) = far_pair();
    local.sender = Box::new(Limited(local.sender, limit));
    (local, far)
}

/// The greeting is the first frame and cannot be chunked: a channel whose
/// declared limit cannot hold it fails before sending anything (#1411).
#[test]
fn a_greeting_over_the_channel_limit_fails_the_session() {
    let (local, _far) = limited_pair(100);
    let error = Connection::open(local, Arc::new(NoExports), rust())
        .err()
        .unwrap();
    assert_eq!(
        error.code(),
        Some(crate::session::code::PEER_GONE),
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        format!(
            "the greeting would be {} bytes, over the channel's limit of 100 bytes",
            rust().hello_bytes().len()
        )
    );
}

/// guarantee: bridge/bad-values
///
/// A call or a result whose message would be over the channel's limit
/// fails on this side before it is sent, naming the call, the argument (the
/// largest) or the result, the size and the limit: nothing reaches the
/// channel, which would end on it, references it would grant are not left
/// granted, and the session goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_over_the_limit_fails_only_its_call() {
    struct Big;
    impl Dispatch for Big {
        fn invoke(&self, _: &Connection, _: &str, method: &str, _: Value) -> Reply {
            let big = json!("x".repeat(2048));
            Ok(match method {
                "big" => Value::Data(big),
                // Its result is sent when the far end awaits it.
                "later" => Value::future(async move { Ok(Value::Data(big)) }),
                _ => Value::Data(json!("small")),
            })
        }
    }
    let (local, far) = limited_pair(1024);
    let peer = Connection::open(local, Arc::new(Big), rust()).unwrap();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start(far);
        let frame = far.read_json();
        assert_eq!(frame["method"], "after", "the call over the limit was sent");
        far.send_json(json!({ "op": "return", "id": frame["id"], "value": { "type": "data", "value": "fine" } }));
        far.send_json(json!({
            "op": "invoke", "id": "node:1", "path": [], "target": "host:svc", "method": "big",
            "args": { "type": "data", "value": [] },
        }));
        let reply = far.read_json();
        assert_eq!(reply["op"], "throw", "{reply}");
        far.send_json(json!({
            "op": "invoke", "id": "node:2", "path": [], "target": "svc", "method": "small",
            "args": { "type": "data", "value": [] },
        }));
        let after = far.read_json();
        assert_eq!(after["value"]["value"], "small", "{after}");
        far.send_json(json!({
            "op": "invoke", "id": "node:3", "path": [], "target": "host:svc", "method": "later",
            "args": { "type": "data", "value": [] },
        }));
        let future = far.read_json();
        assert_eq!(future["value"]["value"]["kind"], "future", "{future}");
        far.send_json(json!({
            "op": "await", "id": "node:4", "path": [], "reference": future["value"]["value"]["id"],
        }));
        let awaited = far.read_json();
        assert_eq!(awaited["op"], "throw", "{awaited}");
        let messages =
            [&reply, &awaited].map(|reply| reply["error"]["message"].as_str().unwrap().to_owned());
        // Kept open until the end of the test.
        (messages, far)
    });
    peer.ready().await.unwrap();
    let args = Value::List(vec![
        Value::callback(|_| Ok(Value::Undefined)),
        Value::Data(json!("y".repeat(2048))),
    ]);
    match peer.invoke_async("svc", "m", args).await {
        Err(Error::Value { message, reason }) => {
            assert_eq!(reason, Some("limit"));
            assert!(
                message.starts_with("svc.m: argument 2 cannot be sent: the message would be ")
                    && message.ends_with(" bytes, over the limit of 1024 bytes"),
                "{message}"
            )
        }
        other => panic!("a value error expected, got {other:?}"),
    }
    assert!(
        peer.0.exports.lock().unwrap().entries.is_empty(),
        "the callback is left granted"
    );
    assert_eq!(
        peer.invoke_async("svc", "after", Value::List(vec![]))
            .await
            .unwrap(),
        Value::Data(json!("fine"))
    );
    let ([message, awaited], _far) = script.await.unwrap();
    assert!(
        message.starts_with("svc.big: the result cannot be sent: the message would be "),
        "{message}"
    );
    // An async result names the call that returned it.
    assert!(
        awaited.starts_with("svc.later: the result cannot be sent: the message would be "),
        "{awaited}"
    );
    assert!(peer.close_reason().is_none());
}

// ── Frames over the message limit, carried in chunks (#1361) ──────────

/// The deployment's environment sets the cap; [`SessionOptions::default`]
/// alone stays at the 256 MiB default (#1361).
#[test]
fn the_environment_sets_the_default_cap() {
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var(MAX_TRANSFER_ENV, value),
                None => std::env::remove_var(MAX_TRANSFER_ENV),
            }
        }
    }
    let _restore = Restore(std::env::var_os(MAX_TRANSFER_ENV));
    std::env::set_var(MAX_TRANSFER_ENV, "4096");
    assert_eq!(SessionOptions::from_environment().max_transfer, 4096);
    assert_eq!(
        SessionOptions::default().max_transfer,
        crate::session::DEFAULT_MAX_TRANSFER
    );
}

/// A dispatch that records the arguments each call ran with.
struct Recorded(Arc<Mutex<Vec<Value>>>);
impl Dispatch for Recorded {
    fn invoke(&self, _: &Connection, _: &str, _: &str, args: Value) -> Reply {
        self.0.lock().unwrap().push(args.clone());
        Ok(args)
    }
}

fn recorded_pair() -> (Connection, Far, Arc<Mutex<Vec<Value>>>) {
    recorded_pair_with(SessionOptions::default())
}

/// [`recorded_pair`], with the session's limits.
fn recorded_pair_with(options: SessionOptions) -> (Connection, Far, Arc<Mutex<Vec<Value>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (local, far) = far_pair();
    (
        Connection::open_with(local, Arc::new(Recorded(calls.clone())), rust(), options).unwrap(),
        far,
        calls,
    )
}

/// A call of the `conformance` echo with `value` as its one argument.
fn echo_frame(id: &str, value: Json) -> Frame {
    Frame::Invoke {
        id: id.into(),
        path: Vec::new(),
        target: "conformance".into(),
        method: "echo".into(),
        args: WireValue::Data(value),
        sync: false,
        awaited: true,
    }
}

/// The chunks of `frame` as wire objects, split so each fits `limit`.
fn chunks_of(frame: &Frame, limit: usize, transfer: &str) -> Vec<Json> {
    let bytes = serde_json::to_vec(frame).unwrap();
    crate::session::chunks::Chunk::frames(&bytes, limit, transfer)
        .into_iter()
        .map(|chunk| serde_json::to_value(chunk).unwrap())
        .collect()
}

fn send_chunks(far: &mut Remote, chunks: &[Json]) {
    for chunk in chunks {
        far.send_json(chunk.clone());
    }
}

/// A chunked call is reassembled before dispatch: the method runs once, with
/// the whole value, after the last chunk (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_chunked_call_is_dispatched_once_after_its_last_chunk() {
    let (peer, far, calls) = recorded_pair();
    let value = json!({ "text": "x".repeat(4096) });
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let chunks = chunks_of(&echo_frame("node:1", value.clone()), 1024, "node:1");
        assert!(chunks.len() > 1, "one frame, many chunks");
        for chunk in &chunks {
            assert!(
                serde_json::to_vec(chunk).unwrap().len() <= 1024,
                "a chunk frame over the channel's limit: {chunk}"
            );
        }
        send_chunks(&mut far, &chunks);
        match far.read() {
            Frame::Return {
                id,
                value: WireValue::Data(back),
            } => {
                assert_eq!(id, "node:1");
                assert_eq!(back, value, "the far-end reply carries the value");
            }
            _ => panic!("a return of node:1 expected"),
        }
        far
    });
    peer.ready().await.unwrap();
    let _far = script.await.unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "the call ran once");
    assert_eq!(
        calls[0].clone().json().unwrap(),
        json!({ "text": "x".repeat(4096) }),
        "the call ran with the whole value"
    );
    assert!(peer.close_reason().is_none());
}

/// A transfer the session never finishes is never dispatched: the far end
/// goes in the middle of it, and the method does not run (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn an_incomplete_transfer_is_never_dispatched() {
    let (peer, far, calls) = recorded_pair();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let chunks = chunks_of(
            &echo_frame("node:1", json!({ "text": "y".repeat(4096) })),
            1024,
            "node:1",
        );
        assert!(chunks.len() > 1);
        send_chunks(&mut far, &chunks[..chunks.len() - 1]);
        // The far end goes midway: the last chunk never comes.
        far.writer._closer.close(crate::channel::Close::Done);
    });
    peer.ready().await.unwrap();
    script.await.unwrap();
    peer.closed().await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "a call was dispatched from an incomplete transfer"
    );
    let reason = peer.close_reason().expect("a session end").to_string();
    assert_eq!(reason, "peer disconnected", "{reason}");
}

/// A chunk out of order is a protocol error: the session ends (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_out_of_order_ends_the_session() {
    let (peer, far, _calls) = recorded_pair();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let mut chunks = chunks_of(&echo_frame("node:1", json!("x")), 1024, "node:1");
        chunks[0]["seq"] = json!(1);
        send_chunks(&mut far, &chunks);
        far
    });
    peer.ready().await.unwrap();
    let _far = script.await.unwrap();
    peer.closed().await;
    let reason = peer.close_reason().expect("a session end").to_string();
    assert!(
        reason.contains("chunked transfer node:1: expected chunk 0, got 1"),
        "{reason}"
    );
}

/// Another transfer before this one ended is a protocol error: one transfer
/// runs at a time (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_second_transfer_before_the_first_ends_ends_the_session() {
    let (peer, far, _calls) = recorded_pair();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let bytes = serde_json::to_vec(&echo_frame("node:1", json!("z".repeat(2048)))).unwrap();
        let first = crate::session::chunks::Chunk::frames(&bytes, 1024, "node:1");
        assert!(first.len() > 1);
        far.send_json(serde_json::to_value(&first[0]).unwrap());
        let second = chunks_of(&echo_frame("node:2", json!("y")), 1024, "node:2");
        far.send_json(second[0].clone());
        far
    });
    peer.ready().await.unwrap();
    let _far = script.await.unwrap();
    peer.closed().await;
    let reason = peer.close_reason().expect("a session end").to_string();
    assert!(
        reason.contains("chunked transfer node:1: transfer node:2 started before it ended"),
        "{reason}"
    );
}

/// A chunk before the greeting ends the session like any other frame (#1361,
/// SESS-21).
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_before_the_handshake_ends_the_session() {
    let (local, far) = far_pair();
    let peer = Connection::open(local, Arc::new(NoExports), rust()).unwrap();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote {
            reader: far.try_clone().unwrap(),
            writer: far,
        };
        assert!(matches!(far.read(), Frame::Hello { .. }));
        let chunk = crate::session::chunks::Chunk::new("node:1", 0, true, b"{}");
        far.send_json(serde_json::to_value(chunk).unwrap());
        far
    });
    let _far = script.await.unwrap();
    peer.closed().await;
    let reason = peer.close_reason().expect("a session end").to_string();
    assert_eq!(reason, "request before protocol handshake", "{reason}");
}

/// A `chunk` from a far end that did not declare `chunked` is a protocol
/// error: the declaration is what makes sending it legal (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_from_a_far_end_without_the_capability_ends_the_session() {
    let (peer, far, _calls) = recorded_pair();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &[]);
        let chunk = crate::session::chunks::Chunk::new("node:1", 0, true, b"{}");
        far.send_json(serde_json::to_value(chunk).unwrap());
        far
    });
    peer.ready().await.unwrap();
    let _far = script.await.unwrap();
    peer.closed().await;
    let reason = peer.close_reason().expect("a session end").to_string();
    assert_eq!(
        reason, "chunk frame from a far end that did not declare chunked",
        "{reason}"
    );
}

/// The reassembly cap is the session's `max_transfer`, not a constant: over
/// it, the session ends saying the configured number (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_over_the_configured_cap_ends_the_session() {
    let (peer, far, calls) = recorded_pair_with(SessionOptions {
        max_transfer: 1024,
        ..Default::default()
    });
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let bytes = serde_json::to_vec(&echo_frame("node:1", json!("x".repeat(2048)))).unwrap();
        for chunk in crate::session::chunks::Chunk::frames(&bytes, 4096, "node:1") {
            far.send_json(serde_json::to_value(chunk).unwrap());
        }
        far
    });
    peer.ready().await.unwrap();
    let _far = script.await.unwrap();
    peer.closed().await;
    assert!(calls.lock().unwrap().is_empty());
    let reason = peer.close_reason().expect("a session end").to_string();
    assert_eq!(
        reason, "chunked transfer node:1: over the limit of 1024 bytes",
        "{reason}"
    );
}

/// A frame over the session's `max_transfer` fails only its call, naming the
/// configured cap (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_over_the_configured_cap_fails_its_call() {
    let (local, far) = limited_pair(4096);
    let peer = Connection::open_with(
        local,
        Arc::new(EchoCall),
        rust(),
        SessionOptions {
            max_transfer: 2048,
            ..Default::default()
        },
    )
    .unwrap();
    let script = tokio::task::spawn_blocking(move || Remote::start_declaring(far, &["chunked"]));
    peer.ready().await.unwrap();
    let near = peer.clone();
    let value = "x".repeat(8192);
    let error = tokio::task::spawn_blocking(move || {
        near.invoke(
            "conformance",
            "echo",
            Value::List(vec![Value::Data(json!(value))]),
        )
    })
    .await
    .unwrap()
    .expect_err("a frame over the session's cap");
    match error {
        Error::Value { message, reason } => {
            assert_eq!(reason, Some("limit"));
            assert!(
                message.starts_with("conformance.echo: argument 1 cannot be sent: ")
                    && message.ends_with("over the limit of 2048 bytes"),
                "{message}"
            );
        }
        other => panic!("a value error expected, got {other:?}"),
    }
    let _far = script.await.unwrap();
    assert!(peer.close_reason().is_none());
}

/// A chunk whose `data` is not canonical base64 is a protocol error (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_with_invalid_base64_ends_the_session() {
    let (peer, far, _calls) = recorded_pair();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let chunk = crate::session::chunks::Chunk::new("node:1", 0, true, b"{}");
        let mut chunk = serde_json::to_value(chunk).unwrap();
        chunk["data"] = json!("not base64!");
        far.send_json(chunk);
        far
    });
    peer.ready().await.unwrap();
    let _far = script.await.unwrap();
    peer.closed().await;
    let reason = peer.close_reason().expect("a session end").to_string();
    assert!(
        reason
            .starts_with("chunked transfer node:1: invalid bytes (11 characters): expected base64"),
        "{reason}"
    );
}

/// A frame over the channel's limit is cut into `chunk` frames that fit it,
/// all of one transfer, and the far end gets the whole frame (#1361).
#[tokio::test(flavor = "multi_thread")]
async fn a_frame_over_the_limit_is_chunked_to_a_far_end_that_declared_it() {
    let (local, far) = limited_pair(4096);
    let peer = Connection::open(local, Arc::new(EchoCall), rust()).unwrap();
    let value = json!({ "text": "x".repeat(8192) });
    let expected = value.clone();
    let script = tokio::task::spawn_blocking(move || {
        let mut far = Remote::start_declaring(far, &["chunked"]);
        let mut chunks = Vec::new();
        loop {
            let frame = far.read_json();
            assert_eq!(
                frame["op"], "chunk",
                "a message that is not a chunk: {frame}"
            );
            let size = serde_json::to_vec(&frame).unwrap().len();
            assert!(
                size <= 4096,
                "a chunk frame of {size} bytes, over the limit"
            );
            let last = frame["last"].as_bool().unwrap();
            chunks.push(frame);
            if last {
                break;
            }
        }
        assert!(chunks.len() > 1, "one chunk for a frame over the limit");
        let transfer = chunks[0]["transfer"].as_str().unwrap();
        let mut bytes = Vec::new();
        for (seq, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk["transfer"].as_str(), Some(transfer));
            assert_eq!(chunk["seq"].as_u64(), Some(seq as u64));
            let part = base64_decode(chunk["data"].as_str().unwrap()).unwrap();
            bytes.extend_from_slice(&part);
        }
        let call: Json = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(call["op"], "invoke");
        assert_eq!(call["args"]["value"][0]["value"], expected);
        far.send_json(json!({
            "op": "return",
            "id": call["id"],
            "value": { "type": "data", "value": "ok" },
        }));
        far
    });
    peer.ready().await.unwrap();
    let near = peer.clone();
    let back = tokio::task::spawn_blocking(move || {
        near.invoke("conformance", "echo", Value::List(vec![Value::Data(value)]))
    })
    .await
    .unwrap();
    assert_eq!(back.unwrap(), Value::Data(json!("ok")));
    let _far = script.await.unwrap();
    assert!(peer.close_reason().is_none());
}

// What a value that cannot cross says (design §5.4, docs/design-value-errors-
// 2026-11-03.md): one sentence of reason, `bad-value`, and `data.reason` for a
// program. The sentences are rutis's own; the reasons are the closed names.
#[test]
fn a_value_that_cannot_cross_says_why() {
    let check = |error: Error, reason: &'static str, says: &str| {
        let Error::Value {
            message,
            reason: carried,
        } = &error
        else {
            panic!("a value error expected, got {error:?}");
        };
        assert_eq!(message, says);
        assert_eq!(carried, &Some(reason));
        assert_eq!(error.code(), Some("bad-value"));
        let data = error.data().expect("data");
        assert_eq!(data["reason"].as_str(), Some(reason));
    };
    check(
        crate::session::objects::arg(&f64::NAN).expect_err("NaN crossed"),
        "non-finite",
        "the number NaN is not finite",
    );
    check(
        crate::session::objects::arg(&f64::NEG_INFINITY).expect_err("-Infinity crossed"),
        "non-finite",
        "the number -Infinity is not finite",
    );
    let deep = (0..MAX_DEPTH + 1).fold(json!(1), |inner, _| json!([inner]));
    check(
        crate::session::objects::arg(&deep).expect_err("a deep value crossed"),
        "too-deep",
        "the value nests deeper than 64 levels",
    );
}

#[test]
fn the_limit_and_the_call_are_named() {
    assert_eq!(
        crossing::over_limit(30_889_096, 16 * 1024 * 1024),
        "the message would be 30889096 bytes, over the limit of 16777216 bytes (16 MiB)"
    );
    assert_eq!(
        crossing::invocation("host:weather\0row:a", "today"),
        "weather.today"
    );
    assert_eq!(
        crossing::invocation("", "events.dispatch"),
        "events.dispatch"
    );
}

/// #1250: the sync await polls a future without the state's lock (a poll may
/// run anything, including a wait on this state), so the last waiter can give
/// up before the task the future was started as is recorded. The task is then
/// aborted instead of recorded: the future does not run with nobody waiting
/// for it, and no later wait gives up on a second, unrecorded task.
#[test]
fn a_future_started_as_its_last_waiter_leaves_is_cancelled() {
    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime");
    let _entered = runtime.enter();
    let (polling, polling_now) = mpsc::channel::<()>();
    let (given_up, has_given_up) = mpsc::channel::<()>();
    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Flag(dropped.clone());
    let first = async move {
        // The first poll of the future: the sync await is now between taking
        // it and recording the task it started.
        let _flag = flag;
        polling.send(()).expect("the waiter hears of the poll");
        has_given_up.recv().expect("the waiter gives up");
        std::future::pending().await
    };
    let value = Value::cancellable_future(first);
    let Value::Reference(Reference(ReferenceInner::Local(object))) = value else {
        panic!("a future is a local reference");
    };
    let Body::Future(state) = &object.body else {
        panic!("a future reference is a future");
    };
    // The one waiter the future has, given up inside that poll.
    let waiting = {
        let (object, polling_now) = (object.clone(), polling_now);
        std::thread::spawn(move || {
            let Body::Future(state) = &object.body else {
                panic!("a future reference is a future");
            };
            state.future.lock().unwrap().waiters += 1;
            let waiter = Waiter(state);
            polling_now.recv().expect("the sync await polls the future");
            drop(waiter);
            given_up.send(()).expect("the sync await waits");
        })
    };
    assert!(
        object.ready_on_blocked_executor().is_err(),
        "a blocked executor waits for nothing"
    );
    waiting.join().unwrap();

    let recorded = state.future.lock().unwrap();
    assert_eq!(recorded.waiters, 0, "a waiter was left counted");
    assert!(
        recorded.task.is_none(),
        "the future runs with nobody waiting for it: the abort handle was recorded after the \
         last waiter gave up"
    );
    drop(recorded);
    assert!(
        state.result.borrow().is_none(),
        "the future finished after its last waiter gave up"
    );
    // Aborted before the runtime ever polled it: the future the task held is
    // dropped, not left to run.
    runtime.block_on(async {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    });
    assert!(
        dropped.load(Ordering::SeqCst),
        "the aborted task still holds the future"
    );
}

/// #1088: what a row's unload waits for (`Connection::settled`) ends when the
/// session does, not later: the event operations still queued will never run,
/// and a row's unload must not hang on them.
#[test]
fn a_session_that_ends_wakes_those_waiting_for_its_operations() {
    struct Nothing;
    impl Dispatch for Nothing {
        fn invoke(&self, _: &Connection, _: &str, _: &str, _: Value) -> Reply {
            Ok(Value::Undefined)
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a current-thread runtime");
    let _guard = runtime.enter();
    let (peer, _far) = connected(Arc::new(Nothing));
    peer.receive(hello(ENDPOINT_PROTOCOL)).unwrap();
    // `events.on` is admitted and waits for its turn on this runtime, which
    // nothing drives yet.
    peer.receive(Frame::Invoke {
        id: "node:1".into(),
        path: vec![],
        target: String::new(),
        method: "events.on".into(),
        args: data(json!([
            {"id": "1", "name": "t/a", "plugin": "node", "kind": "sync"}
        ])),
        sync: false,
        awaited: true,
    })
    .unwrap();
    assert!(
        peer.0.ordered.lock().unwrap().busy,
        "the operation waits its turn"
    );
    let mut waiting = Box::pin(peer.settled());
    assert!(
        !eval_once(waiting.as_mut()),
        "the wait ended while the operation still waits its turn"
    );
    peer.close(Error::Transport("gone".into()));
    assert!(
        eval_once(waiting.as_mut()),
        "the session's end wakes those waiting for its operations"
    );
}

/// Poll `future` once with a no-op waker: `false` when it is still pending.
fn eval_once<F: std::future::Future + ?Sized>(future: std::pin::Pin<&mut F>) -> bool {
    std::future::Future::poll(
        future,
        &mut std::task::Context::from_waker(std::task::Waker::noop()),
    )
    .is_ready()
}

mod objects;
mod workers;

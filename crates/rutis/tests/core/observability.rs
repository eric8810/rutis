//! Host-only observability (`observability` feature, #1479).
//!
//! The store is bounded and carries fixed identifiers only: no payloads,
//! arguments, results, dynamic names, paths, or raw errors.
#![cfg(feature = "observability")]

use std::time::Duration;

use rutis::host::observability::{
    InstrumentMode, MetricRow, ObservabilitySnapshot, OperationId, Phase,
};
use rutis::host::{BoxFuture, CtxHost, DynPlugin, Effect, FiberState};
use rutis::{Ctx, Error, Event};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ping(i64);

impl Event for Ping {
    const NAME: &'static str = "obs/ping";
    type Value = ();
}

struct Noop;

impl DynPlugin for Noop {
    fn name(&self) -> &str {
        "obs-noop"
    }

    fn apply<'a>(&'a self, _: &'a Ctx) -> BoxFuture<'a, Result<Effect, Error>> {
        Box::pin(async { Ok(Effect::Done) })
    }
}

fn root(mode: InstrumentMode) -> Ctx {
    Ctx::root_with_instrument_mode(tokio::runtime::Handle::current(), mode)
}

fn row(
    snapshot: &ObservabilitySnapshot,
    operation: OperationId,
    phase: Phase,
) -> Option<&MetricRow> {
    snapshot
        .rows
        .iter()
        .find(|row| row.operation == operation && row.phase == phase)
}

async fn wait_active(view: &rutis::host::FiberView) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if view.state().state == FiberState::Active {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the plugin becomes active");
}

#[tokio::test]
async fn off_records_nothing() {
    let root = root(InstrumentMode::Off);
    let _listener = root
        .on::<Ping>(|_, _| async { Ok(None) })
        .expect("register a listener");
    let _service = root.provide(7u64).expect("provide a service");
    let _plugin = root.plugin(Noop);

    root.serial(Ping(1)).await.expect("dispatch");
    let _ = root.require::<u64>().expect("read the service");

    let snapshot = root.observability_snapshot();
    assert_eq!(snapshot.mode, InstrumentMode::Off);
    assert!(snapshot.rows.is_empty());
    assert!(snapshot.samples.is_empty());
    assert_eq!(snapshot.active_listeners, 0);
}

#[tokio::test]
async fn metrics_records_events_services_and_apply() {
    let root = root(InstrumentMode::Metrics);
    let _listener = root
        .on::<Ping>(|_, _| async { Ok(None) })
        .expect("register a listener");
    let _service = root.provide(7u64).expect("provide a service");
    let view = root.plugin(Noop);
    wait_active(&view).await;

    root.serial(Ping(1)).await.expect("dispatch");
    root.require::<u64>().expect("read the service");

    let snapshot = root.observability_snapshot();
    assert_eq!(snapshot.mode, InstrumentMode::Metrics);

    let listener =
        row(&snapshot, OperationId::EventDispatch, Phase::Listener).expect("a listener row");
    assert!(listener.ok >= 1, "{listener:?}");
    assert_ne!(listener.code_site.value(), 0);

    let selection =
        row(&snapshot, OperationId::EventDispatch, Phase::Selection).expect("a selection row");
    assert!(selection.ok >= 1, "{selection:?}");

    let lookup =
        row(&snapshot, OperationId::ServiceCall, Phase::Lookup).expect("a service lookup row");
    assert!(lookup.ok >= 1, "{lookup:?}");

    let apply = row(&snapshot, OperationId::FiberLifecycle, Phase::Apply).expect("an apply row");
    assert!(apply.ok >= 1, "{apply:?}");

    assert_eq!(snapshot.active_listeners, 0);
    assert!(snapshot.samples.is_empty());
}

#[tokio::test]
async fn sampled_keeps_bounded_internal_samples() {
    let root = root(InstrumentMode::Sampled);
    let _listener = root
        .on::<Ping>(|_, _| async { Ok(None) })
        .expect("register a listener");

    for value in 0..4 {
        root.serial(Ping(value)).await.expect("dispatch");
    }

    let snapshot = root.observability_snapshot();
    assert_eq!(snapshot.mode, InstrumentMode::Sampled);
    assert!(snapshot
        .rows
        .iter()
        .any(|row| row.operation == OperationId::EventDispatch && row.phase == Phase::Listener));
    assert!(!snapshot.samples.is_empty());
    assert!(snapshot.samples.len() <= 64);
    assert!(snapshot
        .samples
        .iter()
        .all(|sample| sample.code_site.value() != 0));
}

#[tokio::test]
async fn snapshot_carries_no_business_data() {
    let root = root(InstrumentMode::Metrics);
    let _listener = root
        .on::<Ping>(|_, _| async { Ok(None) })
        .expect("register a listener");

    root.serial(Ping(9_876_543_210)).await.expect("dispatch");
    let debug = format!("{:?}", root.observability_snapshot());
    assert!(!debug.contains("9876543210"), "{debug}");
    assert!(!debug.contains("obs/ping"), "{debug}");
    assert!(!debug.contains("src/"), "{debug}");
}

#[tokio::test]
async fn two_roots_keep_separate_modes() {
    let measured = root(InstrumentMode::Metrics);
    let quiet = root(InstrumentMode::Off);

    let _a = measured
        .on::<Ping>(|_, _| async { Ok(None) })
        .expect("register on the measured root");
    let _b = quiet
        .on::<Ping>(|_, _| async { Ok(None) })
        .expect("register on the quiet root");

    measured.serial(Ping(1)).await.expect("measured dispatch");
    quiet.serial(Ping(2)).await.expect("quiet dispatch");

    assert_eq!(measured.instrument_mode(), InstrumentMode::Metrics);
    assert_eq!(quiet.instrument_mode(), InstrumentMode::Off);
    assert!(!measured.observability_snapshot().rows.is_empty());
    assert!(quiet.observability_snapshot().rows.is_empty());
}

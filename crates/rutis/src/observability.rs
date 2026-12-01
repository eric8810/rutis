//! Optional, host-only runtime observability.
//!
//! Compiled only with the `observability` feature. It contains fixed
//! identifiers, a bounded aggregate store, and the host-only snapshot. It does
//! not start a task, open a socket, or write a file.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use crate::instrument::InstrumentMode;

/// What Rutis is doing at an instrumented boundary.
///
/// Values are part of the snapshot vocabulary. Existing values must never be
/// reused for a different operation; add a new value when semantics change.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OperationId {
    EventDispatch = 0x0100,
    ServiceCall = 0x0200,
    FiberLifecycle = 0x0300,
    BridgeRoundtrip = 0x0400,
}

impl OperationId {
    pub(crate) const fn code(self) -> u16 {
        self as u16
    }

    fn from_code(code: u16) -> Option<Self> {
        match code {
            0x0100 => Some(Self::EventDispatch),
            0x0200 => Some(Self::ServiceCall),
            0x0300 => Some(Self::FiberLifecycle),
            0x0400 => Some(Self::BridgeRoundtrip),
            _ => None,
        }
    }
}

/// The phase of an [`OperationId`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Phase {
    Admission = 1,
    Selection = 2,
    QueueWait = 3,
    Listener = 4,
    Lookup = 5,
    Invoke = 6,
    Apply = 7,
    Cleanup = 8,
    Encode = 9,
    Decode = 10,
    Roundtrip = 11,
}

impl Phase {
    pub(crate) const fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Admission),
            2 => Some(Self::Selection),
            3 => Some(Self::QueueWait),
            4 => Some(Self::Listener),
            5 => Some(Self::Lookup),
            6 => Some(Self::Invoke),
            7 => Some(Self::Apply),
            8 => Some(Self::Cleanup),
            9 => Some(Self::Encode),
            10 => Some(Self::Decode),
            11 => Some(Self::Roundtrip),
            _ => None,
        }
    }
}

/// A bounded outcome category. Raw error text is never an outcome.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OutcomeCode {
    Ok = 1,
    Error = 2,
    Cancelled = 3,
    Timeout = 4,
    Unknown = 255,
}

impl OutcomeCode {
    const fn index(self) -> usize {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::Cancelled => 2,
            Self::Timeout => 3,
            Self::Unknown => 4,
        }
    }
}

/// An opaque code location used by an internal metric key.
///
/// `0` is reserved for [`CodeSiteId::UNKNOWN`]. The mapping to a package,
/// symbol, file, and line belongs to a controlled build source map and is not
/// carried by a runtime snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct CodeSiteId(u32);

impl CodeSiteId {
    /// The fallback site used when no bounded registration site is available.
    pub const UNKNOWN: Self = Self(0);

    /// Returns the opaque numeric value for host-side source-map lookup.
    pub const fn value(self) -> u32 {
        self.0
    }

    pub(crate) const fn from_raw(value: u32) -> Self {
        Self(value)
    }
}

/// Fixed upper bounds, in nanoseconds, of the latency histogram buckets.
///
/// The last value covers every longer call. A snapshot's `buckets` field has
/// one count per bound, in this order.
pub const LATENCY_BUCKETS_NS: [u64; 9] = [
    100_000,
    500_000,
    1_000_000,
    5_000_000,
    10_000_000,
    50_000_000,
    100_000_000,
    500_000_000,
    u64::MAX,
];

/// Core code sites. They stay stable across builds of this crate; dynamic
/// listener sites start at [`FIRST_DYNAMIC_SITE`].
pub(crate) const SITE_EVENT_ADMISSION: CodeSiteId = CodeSiteId::from_raw(1);
pub(crate) const SITE_EVENT_SELECTION: CodeSiteId = CodeSiteId::from_raw(2);
pub(crate) const SITE_SERVICE_LOOKUP: CodeSiteId = CodeSiteId::from_raw(3);
pub(crate) const SITE_FIBER_APPLY: CodeSiteId = CodeSiteId::from_raw(4);
pub(crate) const SITE_FIBER_CLEANUP: CodeSiteId = CodeSiteId::from_raw(5);
pub(crate) const SITE_REMOTE_LISTENER: u32 = 6;

/// Where dynamic listener sites begin; values below are core sites.
const FIRST_DYNAMIC_SITE: u32 = 64;

/// A bounded number of distinct registration sites. After this, new sites use
/// [`CodeSiteId::UNKNOWN`] so a dynamic plugin cannot grow the registry.
const MAX_DYNAMIC_SITES: u32 = 256;

struct SiteMap {
    next: u32,
    seen: HashMap<(&'static str, u32, u32), u32>,
}

/// The registration sites of this process: cold-path only.
static SITES: OnceLock<Mutex<SiteMap>> = OnceLock::new();

/// The opaque site of a listener registration.
pub(crate) fn site_for(location: &'static std::panic::Location<'static>) -> CodeSiteId {
    let map = SITES.get_or_init(|| {
        Mutex::new(SiteMap {
            next: FIRST_DYNAMIC_SITE,
            seen: HashMap::new(),
        })
    });
    let mut map = map.lock().unwrap();
    let key = (location.file(), location.line(), location.column());
    if let Some(&id) = map.seen.get(&key) {
        return CodeSiteId::from_raw(id);
    }
    if map.next >= FIRST_DYNAMIC_SITE + MAX_DYNAMIC_SITES {
        return CodeSiteId::UNKNOWN;
    }
    let id = map.next;
    map.next += 1;
    map.seen.insert(key, id);
    CodeSiteId::from_raw(id)
}

// ── aggregate store ─────────────────────────────────────────────

/// A power of two, so probing uses a mask. 512 slots bound one root's distinct
/// `(operation, phase, site)` keys when metrics are enabled.
const SLOT_COUNT: usize = 512;
const PROBE_LIMIT: usize = 64;
const MAX_SAMPLES: usize = 64;

struct Slot {
    /// `0` when empty; [`key`] never returns zero.
    key: AtomicU64,
    counts: [AtomicU64; 5],
    latency: [AtomicU64; 9],
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            key: AtomicU64::new(0),
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
            latency: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

pub(crate) struct Metrics {
    slots: Box<[Slot]>,
    active_listeners: AtomicU64,
    sampled: bool,
    samples: Mutex<VecDeque<TimingSample>>,
}

impl Metrics {
    fn new(sampled: bool) -> Self {
        Self {
            slots: (0..SLOT_COUNT)
                .map(|_| Slot::default())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            active_listeners: AtomicU64::new(0),
            sampled,
            samples: Mutex::new(VecDeque::with_capacity(MAX_SAMPLES)),
        }
    }

    fn slot(&self, operation: OperationId, phase: Phase, site: CodeSiteId) -> Option<&Slot> {
        let key = metric_key(operation, phase, site);
        let mask = self.slots.len() - 1;
        let mut index = (mix(key) as usize) & mask;
        for _ in 0..PROBE_LIMIT {
            let slot = &self.slots[index];
            let current = slot.key.load(Ordering::Acquire);
            if current == key {
                return Some(slot);
            }
            if current == 0 {
                match slot
                    .key
                    .compare_exchange(0, key, Ordering::AcqRel, Ordering::Acquire)
                {
                    Ok(_) => return Some(slot),
                    Err(seen) if seen == key => return Some(slot),
                    Err(_) => {}
                }
            }
            index = (index + 1) & mask;
        }
        None
    }

    fn observe(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
        outcome: OutcomeCode,
        elapsed: Duration,
    ) {
        let Some(slot) = self.slot(operation, phase, site) else {
            return;
        };
        slot.counts[outcome.index()].fetch_add(1, Ordering::Relaxed);
        let ns = elapsed_ns(elapsed);
        slot.latency[bucket(ns)].fetch_add(1, Ordering::Relaxed);
        if self.sampled {
            let sample = TimingSample {
                operation,
                phase,
                code_site: site,
                outcome,
                elapsed_ns: ns,
            };
            if let Ok(mut samples) = self.samples.lock() {
                if samples.len() == MAX_SAMPLES {
                    samples.pop_front();
                }
                samples.push_back(sample);
            }
        }
    }

    pub(crate) fn start_listener(&self, site: CodeSiteId) -> CallSample<'_> {
        self.active_listeners.fetch_add(1, Ordering::Relaxed);
        self.start_tracked(OperationId::EventDispatch, Phase::Listener, site, true)
    }

    pub(crate) fn start(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
    ) -> CallSample<'_> {
        self.start_tracked(operation, phase, site, false)
    }

    fn start_tracked(
        &self,
        operation: OperationId,
        phase: Phase,
        site: CodeSiteId,
        active_listener: bool,
    ) -> CallSample<'_> {
        CallSample {
            metrics: self,
            operation,
            phase,
            site,
            started: Instant::now(),
            active_listener,
        }
    }

    fn snapshot(&self, mode: InstrumentMode) -> ObservabilitySnapshot {
        let mut rows = Vec::new();
        for slot in self.slots.iter() {
            let key = slot.key.load(Ordering::Acquire);
            if key == 0 {
                continue;
            }
            let Some(operation) = OperationId::from_code(((key >> 8) & 0xffff) as u16) else {
                continue;
            };
            let Some(phase) = Phase::from_code((key & 0xff) as u8) else {
                continue;
            };
            let counts: [u64; 5] =
                std::array::from_fn(|index| slot.counts[index].load(Ordering::Relaxed));
            rows.push(MetricRow {
                operation,
                phase,
                code_site: CodeSiteId::from_raw((key >> 24) as u32),
                ok: counts[0],
                error: counts[1],
                cancelled: counts[2],
                timeout: counts[3],
                unknown: counts[4],
                buckets: slot
                    .latency
                    .iter()
                    .map(|count| count.load(Ordering::Relaxed))
                    .collect(),
            });
        }
        rows.sort_by_key(|row| {
            (
                row.operation.code(),
                row.phase.code(),
                row.code_site.value(),
            )
        });
        let samples = if self.sampled {
            self.samples
                .lock()
                .map(|samples| samples.iter().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        ObservabilitySnapshot {
            mode,
            active_listeners: self.active_listeners.load(Ordering::Relaxed),
            rows,
            samples,
        }
    }
}

/// A call being timed. Dropping it without [`finish`](Self::finish) still
/// releases the active-listener gauge, so a cancelled future cannot leak it.
pub(crate) struct CallSample<'a> {
    metrics: &'a Metrics,
    operation: OperationId,
    phase: Phase,
    site: CodeSiteId,
    started: Instant,
    active_listener: bool,
}

impl CallSample<'_> {
    pub(crate) fn finish(self, outcome: OutcomeCode) {
        self.metrics.observe(
            self.operation,
            self.phase,
            self.site,
            outcome,
            self.started.elapsed(),
        );
    }
}

impl Drop for CallSample<'_> {
    fn drop(&mut self) {
        if self.active_listener {
            self.metrics
                .active_listeners
                .fetch_sub(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn outcome_of(ok: bool) -> OutcomeCode {
    if ok {
        OutcomeCode::Ok
    } else {
        OutcomeCode::Error
    }
}

fn metric_key(operation: OperationId, phase: Phase, site: CodeSiteId) -> u64 {
    ((site.value() as u64) << 24) | ((operation.code() as u64) << 8) | phase.code() as u64
}

fn mix(key: u64) -> u64 {
    key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32
}

fn elapsed_ns(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
}

fn bucket(ns: u64) -> usize {
    LATENCY_BUCKETS_NS
        .iter()
        .position(|&bound| ns <= bound)
        .unwrap_or(LATENCY_BUCKETS_NS.len() - 1)
}

/// How one root collects, and the store it writes to.
pub(crate) struct Instrumentation {
    mode: InstrumentMode,
    metrics: Option<Arc<Metrics>>,
}

impl Instrumentation {
    pub(crate) fn new(mode: InstrumentMode) -> Self {
        let metrics = (mode != InstrumentMode::Off)
            .then(|| Arc::new(Metrics::new(mode == InstrumentMode::Sampled)));
        Self { mode, metrics }
    }

    pub(crate) fn mode(&self) -> InstrumentMode {
        self.mode
    }

    pub(crate) fn metrics(&self) -> Option<&Metrics> {
        self.metrics.as_deref()
    }

    pub(crate) fn metrics_arc(&self) -> Option<Arc<Metrics>> {
        self.metrics.clone()
    }

    pub(crate) fn snapshot(&self) -> ObservabilitySnapshot {
        match self.metrics.as_deref() {
            Some(metrics) => metrics.snapshot(self.mode),
            None => ObservabilitySnapshot {
                mode: self.mode,
                active_listeners: 0,
                rows: Vec::new(),
                samples: Vec::new(),
            },
        }
    }
}

// ── host-only snapshot ──────────────────────────────────────────

/// A bounded, best-effort snapshot of one root's observability store.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObservabilitySnapshot {
    /// The mode the root was created with.
    pub mode: InstrumentMode,
    /// Listener calls running at the moment the snapshot was read.
    pub active_listeners: u64,
    /// Aggregate rows, sorted by operation, phase, and opaque site.
    pub rows: Vec<MetricRow>,
    /// The fixed-capacity sample ring, empty unless the mode is `Sampled`.
    pub samples: Vec<TimingSample>,
}

/// One aggregate key and its counters.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetricRow {
    pub operation: OperationId,
    pub phase: Phase,
    /// Opaque; interpreted only with a controlled build source map.
    pub code_site: CodeSiteId,
    pub ok: u64,
    pub error: u64,
    pub cancelled: u64,
    pub timeout: u64,
    pub unknown: u64,
    /// One count per [`LATENCY_BUCKETS_NS`] bound, in that order.
    pub buckets: Vec<u64>,
}

/// One internal timing sample, never containing business data.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TimingSample {
    pub operation: OperationId,
    pub phase: Phase,
    pub code_site: CodeSiteId,
    pub outcome: OutcomeCode,
    pub elapsed_ns: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_through_the_snapshot() {
        let metrics = Metrics::new(false);
        let site = CodeSiteId::from_raw(64);
        metrics.observe(
            OperationId::EventDispatch,
            Phase::Listener,
            site,
            OutcomeCode::Ok,
            Duration::from_micros(250),
        );
        let snapshot = metrics.snapshot(InstrumentMode::Metrics);
        assert_eq!(snapshot.rows.len(), 1);
        assert_eq!(snapshot.rows[0].operation, OperationId::EventDispatch);
        assert_eq!(snapshot.rows[0].phase, Phase::Listener);
        assert_eq!(snapshot.rows[0].code_site, site);
        assert_eq!(snapshot.rows[0].ok, 1);
        assert_eq!(snapshot.rows[0].buckets.iter().sum::<u64>(), 1);
    }

    #[test]
    fn off_keeps_no_store() {
        let instrumentation = Instrumentation::new(InstrumentMode::Off);
        assert!(instrumentation.metrics().is_none());
        let snapshot = instrumentation.snapshot();
        assert!(snapshot.rows.is_empty());
        assert!(snapshot.samples.is_empty());
    }

    #[test]
    fn sampled_keeps_a_bounded_ring() {
        let metrics = Metrics::new(true);
        for index in 0..(MAX_SAMPLES + 10) {
            metrics.observe(
                OperationId::ServiceCall,
                Phase::Lookup,
                CodeSiteId::from_raw(64),
                OutcomeCode::Error,
                Duration::from_nanos(index as u64),
            );
        }
        let snapshot = metrics.snapshot(InstrumentMode::Sampled);
        assert_eq!(snapshot.samples.len(), MAX_SAMPLES);
        assert_eq!(snapshot.rows[0].error, (MAX_SAMPLES + 10) as u64);
    }

    #[test]
    fn bucket_bounds_are_ordered_and_end_at_infinity() {
        assert!(LATENCY_BUCKETS_NS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(LATENCY_BUCKETS_NS.last(), Some(&u64::MAX));
    }
}

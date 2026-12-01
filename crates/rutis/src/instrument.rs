//! Instrumentation modes shared by the kernel and the optional host API.
//!
//! The type is always compiled so root construction keeps one shape; it is
//! re-exported to hosts only with the `observability` feature.

/// How much in-memory observability a root collects.
///
/// The mode is fixed when the root is created. No mode starts a background
/// task, opens a socket, or writes a file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "observability"), allow(dead_code))]
#[non_exhaustive]
pub enum InstrumentMode {
    /// Do not allocate or update observability state.
    #[default]
    Off,
    /// Collect fixed counters, one active-listener gauge, and fixed-bucket
    /// latency histograms.
    Metrics,
    /// [`Metrics`](Self::Metrics) plus a fixed-capacity ring of internal
    /// timing samples. Meant for controlled troubleshooting.
    Sampled,
}

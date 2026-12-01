# Zero-intrusion internal observability

[中文](design-zero-intrusion-observability-2026-11-30.md)

Status: first version implemented (2026-12-01, in process, host-only), unreleased. Date: 2026-11-30.
Issue: [#1479](https://github.com/arcships/rutis/issues/1479).

## 1. Where things stand and what to solve

rutis already has on-demand `Ctx::diagnostics()`, event-backlog snapshots, runtime state, and `rutis-host status`. These can say what is waiting now, but cannot reliably answer which Rutis operation boundary and registered code site consumed time. Adding tracing or backtraces directly to event, service, and fiber hot paths would create three problems:

1. every deployment would pay for extra branches, atomics, allocations, or background tasks even when nobody observes it;
2. plugin authors would have to edit every listener and service method for coverage;
3. payloads, arguments, results, user identifiers, dynamic event names, or raw errors could accidentally become labels or log data.

This design covers only **in-process, host-readable, off-by-default, aggregated data without business data**. It does not design network exporters, OpenTelemetry, full tracing, payload recording, or cross-process correlation IDs.

## 2. Decisions

### D1: observability is an optional `rutis` feature, not a default capability

`crates/rutis` gains an `observability` feature with no default value.

- A build without the feature contains no observability fields, registry, histogram, ring buffer, background task, or observability dependency; hot paths do not call observability code.
- With the feature enabled but the root mode set to `off`, the path performs only one predictable mode check; it does not allocate, take an observability lock, update an observability atomic, read the clock, or construct a string.
- `metrics` records fixed counters, an active-listener gauge, and fixed-bucket latency histograms; it does not record per-call business data.
- `sampled` adds a fixed-capacity set of internal latency samples to `metrics` for controlled troubleshooting; it does not record business data.

Only the host sets the mode. Ordinary plugins have no API to set, read, or export observability. The first version does not propagate the mode through the wire protocol; out-of-process plugins are observed only inside their own process.

**Rejected:** enabling tracing by default or installing a subscriber automatically, because every product would pay the cost and inherit a logging/network boundary; starting an exporter in the core library, because the core must not implicitly connect to the network or write to a user directory.

### D2: `OperationId` and `Phase` are fixed enums

`OperationId` says what Rutis is doing; `Phase` says which phase of that operation is running. Rutis maintains both. They are never generated from event names, service names, user input, or runtime plugin strings.

The first version fixes these operations and phases:

| operation | phase | code boundary |
| --- | --- | --- |
| `EventDispatch` | `Admission` | dispatch admission in `EventBus::emit_erased` |
| `EventDispatch` | `Selection` | listener selection in `EventBus::snapshot_with` |
| `EventDispatch` | `QueueWait` | waiting for a same-name emit or dispatch chain |
| `EventDispatch` | `Listener` | listener-chain execution |
| `ServiceCall` | `Lookup` | service lookup in `Ctx::require_inner` |
| `ServiceCall` | `Invoke` | service-method invocation boundary |
| `FiberLifecycle` | `Apply` | fiber plugin apply |
| `FiberLifecycle` | `Cleanup` | fiber cleanup |
| `BridgeRoundtrip` | `Encode` / `Decode` / `Roundtrip` | bridge encoding and roundtrip (later step) |

When semantics change, add an enum value; never reuse one. Metric consumers may recognize these values across versions; source function names are not a protocol.

### D3: `CodeSiteId` is internal, opaque, and bounded

`CodeSiteId` is a fixed-width integer; `0` means `unknown`. Metrics store only the ID, never a path, symbol, line number, or source text.

- Rutis core boundaries use maintainer-registered constants such as `rutis.event_bus.emit`, `rutis.event_bus.run_listener`, and `rutis.ctx.require`. Core IDs are never reused after release.
- A plugin listener records its registration site at registration time; this is a cold-path operation, not a backtrace scan while an asynchronous listener runs. Without a usable site, it uses `unknown`.
- Rust registration sites may be captured with `#[track_caller]` and mapped to a `CodeSiteId` for the current build when the feature is enabled. This is stable within a build, not across file moves; cross-version comparison requires `build_id + CodeSiteId`.
- Business code may use an explicit stable site name when it needs logical identity across refactors. The name is mapped at build time and does not enter runtime metrics. Existing plugins work without an explicit name.
- The site registry has a fixed limit. Once full, new sites use `unknown`; it never grows per request.

The source map is kept only in a controlled build/operations environment:

```text
build_id + CodeSiteId -> package / symbol / file / line
```

The host snapshot may contain an opaque ID at most; the product-user interface, ordinary plugin API, and wire messages cannot obtain the source map.

### D4: metric keys contain only fixed fields

The internal aggregate key is:

```text
(operation_id, phase, code_site_id, outcome_code)
```

A bounded host-assigned `component_id` may be added if necessary. Outcomes are fixed values only: `ok`, `error`, `cancelled`, `timeout`, and `unknown`.

The following are forbidden as keys, labels, source sites, or error fields:

- event payloads, service arguments, and results;
- user IDs, session IDs, tokens, cookies, IP addresses, and URLs;
- dynamic event names, dynamic service names, file paths, and raw error text;
- arbitrary backtraces or default correlation IDs.

The observability snapshot is best-effort and non-atomic. It cannot change runtime state or call user code. Every container has a fixed capacity.

### D5: two-layer off guarantee

Off must hold at two layers:

1. **Compile-time off:** `#[cfg(feature = "observability")]` covers fields, updates, and read APIs together. `cfg!`, empty no-op stubs, and always-present observability fields are not acceptable substitutes for zero cost.
2. **Runtime off:** after the feature is enabled, read the mode once at `EventBus::snapshot_with`, dispatch public boundaries, and service lookup; pass the result into `Inv`/`OwnedInv` instead of reading it for every listener. The `off` path does not read `Instant`, allocate, or enter a histogram.

The state belongs to each root's shared state, not to a mutable process-global switch, so multiple roots in one process remain independent. The mode is set before root creation; runtime mode hot-switching is not part of the first version.

### D6: host-only reading

With the feature enabled, `CtxHost` provides host-internal mode setting and snapshot reading; these APIs are compiled only with the `observability` feature. The snapshot contains aggregate values and opaque IDs, never payloads, arguments, results, source paths, or raw errors.

This design adds no observability fields to `rutis-host` text output, ordinary plugin APIs, language SDKs, or product-facing interfaces. Prometheus, JSON exporters, alerts, and persistence require separate designs.

## 3. Rules

### 3.1 Recording boundaries

- `EventDispatch/Admission` records once after an `emit` is admitted; a rejected `emit` records fixed `error` without event data. Admission for `parallel`, `serial`, and `waterfall` is not wired yet.
- `EventDispatch/Selection` records aggregate selection latency and outcome only.
- `EventDispatch/Listener` records listener start/end boundaries; panic, error, and cancellation map to fixed outcomes.
- `ServiceCall/Lookup` records only the lookup outcome category; the internal `TypeKey` is not exposed in a snapshot.
- `FiberLifecycle/Apply` and `Cleanup` record the lifecycle phase and fixed outcome; cleanup names are not dynamic labels.

`QueueWait`, `ServiceCall/Invoke`, and `BridgeRoundtrip` keep their enum values but are not wired in the first version; they will use the same fixed keys and privacy rules.

Each boundary uses fixed-capacity counters, gauges, and histograms. No span, string, or ring-buffer item is allocated per call.

### 3.2 Mode behaviour

| mode | counters | gauges | histogram | bounded internal samples | background tasks |
| --- | --- | --- | --- | --- | --- |
| `off` | no | no | no | no | no |
| `metrics` | yes | yes | yes, fixed buckets | no | no |
| `sampled` | yes | yes | yes, fixed buckets | yes, fixed capacity | no |

Bucket boundaries and the sample limit are fixed in the API; users cannot create them dynamically. An invalid mode is rejected by the configuration adapter rather than silently downgraded.

### 3.3 Code-site lifetime

The registration site is obtained and stored in the internal entry; dispatches copy only the opaque ID. When an entry is withdrawn, its counts remain in the same site's aggregate or `unknown`; the system does not retain unlimited records for withdrawn instances.

Repeated creation of a listener at one registration site does not create unlimited sites. `build_id` distinguishes builds; a missing source map affects only ID interpretation, never execution.

### 3.4 Privacy and access boundary

- No upload, disk write, or observability TCP/Unix endpoint by default.
- After an explicit host read, the host decides what to do; Rutis does not know the product user and does not accept user identity as an observability field.
- Errors use fixed outcome codes only; raw errors continue through the existing error sink and are not copied into metrics.
- Snapshot reads add no business lock and call no listener, service, or formatter.

### 3.5 Performance acceptance

Performance numbers follow the quality standard and are labelled as “guarantees” or “reference values”:

- **Guarantee:** a build without `observability` contains no observability fields or call sites. Verify with feature-off compilation, symbol/disassembly checks, and existing event/runtime benchmarks.
- **Guarantee:** feature enabled with mode=`off` creates no observability allocation, task, lock contention, or persistent file; `close_memory` and `close_cpu` must pass.
- **Reference value (2026-12-01, baseline a311eeac, Linux, `taskset -c 2`, 7 alternating same-process rounds, 200k `serial` calls):** feature-off is -1.5% to -0.2% versus the baseline, within noise; feature enabled with mode=`off` is +1.7% to +2.4%, **missing the 1% acceptance target**. The first version therefore does not promise “mode=off within 1%”; the planned off/metrics dual entry points remain a follow-up.
- **Reference value:** `metrics` and `sampled` overhead has not been measured yet and must be reported separately; never present it as zero cost. Cross-process latency is reference-only.

Tests must not gate on absolute nanoseconds across machines. Performance and allocator tests follow the existing exclusive-process rules.

## 4. What developers see

### 4.1 Plugin authors

**When it works:** existing plugin code is unchanged and needs no new import, site call, or configuration. With the feature off there is no new output; with the host using `metrics` or `sampled`, plugin behaviour and error text stay unchanged and no payload is logged.

**When it fails:** observability cannot change plugin business behaviour. The host supplies the mode; plugin authors receive no observability error. When the registry is full, sites are internally mapped to `unknown` without a plugin warning.

**Concepts to learn:** +0. Plugin authors do not learn operation, phase, `CodeSiteId`, or source maps.

### 4.2 Host owners

With the `observability` feature enabled, the host sets the mode when creating a root with `Ctx::root_with_instrument_mode` or `Ctx::root_with_sink_and_instrument_mode`, and reads a snapshot with `CtxHost::observability_snapshot()`; `CtxHost::instrument_mode()` returns the root's fixed mode. The types live under `rutis::host::observability`. The snapshot contains fixed enums, counts, the active-listener gauge, fixed buckets, bounded internal samples under `sampled`, and opaque site IDs; it contains no event content, call arguments, results, user identifiers, file paths, or raw errors.

The first version has fixed limits: 512 `(operation, phase, site)` aggregate keys per root, 256 dynamic listener registration sites, and 64 internal `sampled` records. Records beyond a limit are dropped or mapped to `unknown`; nothing grows.

Without the feature, the APIs do not exist, so host code cannot assume that metrics were collected. With the feature enabled but mode=`off`, the snapshot is empty and no observability task or file exists. `metrics` exposes aggregates only; `sampled` has a fixed sample limit and is for controlled troubleshooting.

**When it fails:** an unknown configuration value is rejected by the host configuration layer with only the configuration field and fixed value category; no downgrade occurs. An update failure cannot propagate to a user call; fixed-capacity storage drops it or maps it to `unknown`.

**Concepts to learn:** +2: `mode` and the boundary that only controlled environments interpret source maps. The host still cannot read payloads or call plugins through the observability API.

### 4.3 Deployers and product users

Deployers see no change without explicitly enabling anything. Rutis starts no exporter, listens on no new port, writes no observability file, and does not connect to the network automatically.

Product users have no observability API and cannot see operation, phase, `CodeSiteId`, source maps, payloads, arguments, results, user identifiers, or raw errors. If the product host turns aggregate data into a health alert, that is the product's own redacted interface, not a Rutis output contract.

## 5. Compatibility and migration

- `observability` is a new feature with no default; default builds, existing plugin code, existing protocols, and `PLUGIN_API` do not change.
- A host built without the feature cannot call the observability API. A host that needs it must explicitly enable the feature and rebuild.
- Rust SDKs, dylib bundles, and the six language SDKs do not change their protocol or closure ABI for this first version; cross-process observability is out of scope.
- Existing `OperationId` values are never reused; `CodeSiteId` is interpreted only within its `build_id`. Removing a source map affects interpretation only.
- `rutis-host status`, plugin output, and existing diagnostic text remain unchanged. A future JSON/Prometheus output requires a compatibility design; the internal snapshot is not silently made into a user interface.

## 6. Implementation

1. **Types and feature:** done. The `observability` feature, `OperationId`, `Phase`, `CodeSiteId`, `OutcomeCode`, and `InstrumentMode`; feature-off builds add no public API or internal field.
2. **Aggregate backend:** done. Fixed-capacity counters/active gauge/fixed-bucket histograms, root shared state, and a host-only snapshot; `off`/`metrics`/`sampled` semantics are covered by tests.
3. **Event boundaries:** the first version covers `emit` admission, selection, and listeners; a site is stored at listener registration. `QueueWait` and admission for `parallel`/`serial`/`waterfall` are not wired yet.
4. **Service and lifecycle boundaries:** the first version covers lookup, apply, and cleanup; `Invoke` is not wired yet. Errors, panic, and cancellation map to fixed outcomes.
5. **Sites/source map:** the first version covers core sites and Rust listener registration sites, with 256 dynamic sites. Source-map tooling and stable business sites are not implemented.
6. **Performance and privacy acceptance:** feature-off build checks, snapshot deny-list tests, a CI feature-on test, and one same-process A/B reference measurement are in place; mode=off measured +2.4%, above the 1% target, so dual entry points, allocation/CPU, no-network/no-file, and `metrics` benchmarks still need work.
7. **Documentation and later exporters:** both design documents are updated; Prometheus/JSON, cross-process tracing, stable business sites, and product alerts need separate designs.

## 7. Out of scope

- OpenTelemetry, tracing subscribers, and tokio-console;
- Prometheus/JSON exporters and HTTP or socket metrics endpoints;
- payloads, arguments, results, user labels, and default correlation IDs;
- full spans, dynamic ring buffers, default persistence, and automatic upload;
- requiring plugin authors to write instrumentation;
- guessing finished asynchronous business calls from backtraces;
- changing the session protocol, `PLUGIN_API`, dylib ABI, or language error types.

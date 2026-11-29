# Test coverage audit and the 0.24 reduction close-out

[中文](testing-coverage-audit-2026-11-29.md)

Date: 2026-11-29. Scope: #1373, #1419–#1423, parents #1374/#1376. Conclusion: follow #1374's "never delete unique coverage for a number"; the ≥500 tests / ≥25,000 LOC target is not pursued further. Only duplicate wrappers of the same assertion were removed, and every removal names its retained source of truth.

## 1. Single ownership

| Layer | Source of truth | Owns | Does not own |
| --- | --- | --- | --- |
| Rust kernel contract | `crates/rutis/tests/core/contract.rs`, `load_window.rs`, `evicted_apply.rs`, `terminal_cleanup.rs` | lifecycle, cancellation, unload order, dependency gates, cleanup errors | language SDK syntax/type maps |
| Cordis parity | `crates/rutis/tests/core/parity.rs` | the original Cordis specs, each case naming its spec line | repeated generic lifecycle (the contract suite owns it) |
| Formal models | `crates/rutis/src/fiber/shuttle_tests.rs`, `specs/**`, `tests/faults.json` | scheduler interleavings, TLA+/property evidence | end-to-end process/SDK behavior |
| Values and protocol | `crates/rutis-bridge/tests/lang/value_roundtrip.rs`, `crates/rutis-bridge/tests/session/sdk_protocol.rs` | seven-language value encoding, unknown fields, error codes, protocol boundaries | language-specific types (BigInt/Date, Decimal/dataclass, Codable, Go struct) |
| Runtime consistency | `crates/rutis-bridge/tests/platform/session_matrix.rs`, `crates/rutis-loader/tests/runtimes/**` | cross-language sessions, calls, cancellation, leases, object refs | one language's startup details |
| Loader rows | `crates/rutis-loader/tests/rows/**`, `tests/go/runtime_rows.rs`, `tests/bun/bun_rows.rs`, `tests/lang/multilang_*` | row parsing, gating, reloads, runtime-specific startup | language SDK self-tests |
| Events | `crates/rutis-loader/tests/events_conformance.rs` + `rutis-bridge/src/runtime/testing/events.expected.json` | all 92 event cases; `sampled` placements nightly, `all` manual deep check only | one language's event API syntax |
| SDK surface | each language's `public-api.*` and public-api test; Node/Bun/Python package tests | exports, type declarations, language-specific behavior, test tool | cross-language protocol (owned above) |
| Host CLI | `crates/rutis-host/tests/config/**`, `process/**`, `dial/**` | fast CLI, config, error snapshots, signals, local platform | real ecosystem projects and cross-machine flows |
| E2E | `tests/e2e/tests/**` | real processes, crash recovery, nodes, dev loops, install/package | fast config/unit behavior reproducible in the host |

## 2. Removed (2026-11-29)

| Removed | Amount | Retained source | Why |
| --- | --- | --- | --- |
| six current/multi pairs in `load_window.rs` | 6 tests / 36 lines | multi-thread versions | same body and assertion, only the runtime wrapper changed |
| `contract.rs::apply_panics_complete_and_roll_back_current_thread` | 1 test / 5 lines | `::apply_panics_complete_and_roll_back_multi_thread` | same |
| `generation_registration.rs::rejects_late_registration_current_thread` | 1 test / 9 lines | the multi-thread runtime version | same |
| `parity.rs::inertia_lock_1/2/3` | 3 tests / about 180 lines | `contract.rs::eviction_order`, the gate cases in `load_window.rs` | generic load inertia/eviction is not Cordis-specific |
| `parity.rs::plugin_error` | 1 test / about 40 lines | `contract.rs::apply_failure_rolls_back`, `::emit_error_sink` | apply-failure rollback and StartFailed sink already covered by the contract suite |
| `TransitionLog`/`StatusLog` helpers left by the removals | 38 lines | none (unreferenced) | they served only the removed cases |

No event case was removed: `events-all` went from Monday `all` to nightly `sampled`; all 92 cases still run, only the placement combinations are sampled (#1421).

## 3. Kept and deviation

- The remaining Cordis parity cases stay: each names its original spec line and is the Cordis compatibility source.
- The current-thread-only restart/update cases in `load_window.rs` stay: no multi-thread counterpart exists, and deterministic scheduling is their point.
- `fiber/shuttle_tests.rs` stays: it is TLA+/shuttle evidence, not a duplicate.
- Language-specific types and SDK public surfaces for Node/Bun/Python/Go/Swift/Kotlin stay; they are not duplicates of the Rust contract.
- The `rutis-host/tests` and `tests/e2e` layers stay: the former is fast and runs on pull requests, the latter carries real processes, install/package and network evidence for the release gate.
- Deviation: this audit does not reach #1374's ≥500 tests / ≥25,000 LOC target. #1374 explicitly allows recording why instead of deleting unique coverage. About 12 tests and 300 lines were removed here; the larger suite retirements are recorded in #1386/#1393.

## 4. Verification

- `cargo test -p rutis --test core`: 354 tests, 0 failed.
- `cargo clippy -p rutis --all-targets --all-features -- -D warnings`: passes.
- `node tools/check-guarantees.mjs`: 0 problems.
- `node tools/check-md-links.mjs`: no new broken links.
- `events_conformance`: `sampled` still covers all 92 cases; `cargo test -p rutis-loader --all-features --test events_conformance --no-run` passes.

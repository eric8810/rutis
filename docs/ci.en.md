# Continuous integration (CI)

[中文](ci.md)

This document describes how CI runs today and what to do when changing it. The rules come from [quality standard](quality-standard.en.md) §12; timings are in [quality status](quality-status.en.md) §8.

## 1. Rules

1. A pull request runs only the jobs related to its change; a release runs every job; nightly runs full `ci.yml` and lighter `stress.yml`, while package installs, Windows dylib, `specs`, `sdk-repro`, fuzzing, 3-platform host soak, `cordis-latest`, and full events run by path or on Monday (§2); cross-version meetings run in the release gate. A merge to main runs no checks.
2. A new commit on a pull request cancels the older run; nightly runs and runs by hand are not cancelled.
3. Merging depends on one check: `ci-ok`.
4. macOS runners are few, so a run uses as few macOS jobs as possible, ideally one.
5. A check runs in one job only.
6. A pull request that changes `ci.yml` runs every job (changes to `nightly.yml` or `stress.yml` do not force all release-gate jobs on a pull request).
7. Rust build caches are saved only by runs on main (the nightly runs); pull requests read main's caches and save none of their own.
8. Time target: an ordinary code pull request gets its result within **≤ 10 minutes** of the push (#1375: Linux splits `rust` and `rust-runtimes` in parallel, and macOS/Windows run OS-sensitive subsets only on pull requests without building Kotlin fatJars or repeating full `rutis-host`/`rutis-e2e`). Tracked with `ci-stats` (#577).

## 2. Workflows

| Workflow | When it runs | What it does |
| --- | --- | --- |
| `ci.yml` | Every pull request; nightly, called by `nightly.yml` (`all=true`); in the release gate, called by `release.yml` (`all=true`); by hand (any branch, `all` on by default) | Tests and checks (below) |
| `nightly.yml` | Every day at 19:00 UTC, when main has new commits; by hand (`force`: run without new commits) | Calls `ci.yml` (`all=true`) and `stress.yml` (`weekly=false` on normal nights, `weekly=true` on Monday); on Monday (`weekly`) additionally runs `cordis-latest` (report only), `fuzz`, and 3-platform `soak-host`; calls five-platform `install.yml`, `dylib-windows.yml`, and `sdk-repro` on matching changes or Monday; `specs` runs only when `specs/**` changed; `netem.yml` is paused; opens an issue on failure (below, §7) |
| `dylib-windows.yml` | Nightly, called by `nightly.yml` when the dylib paths changed or on Monday; in the release gate, called by `release.yml` (no longer on `v*` tags of its own); by hand | Dylib tests on Windows |
| `stress.yml` | Nightly, called by `nightly.yml`; by hand | Kernel and multi-process tests repeated (default 5 rounds); shorter network soaks (default 300s); resource and CPU baselines (#979, #980); all 68 shuttle models across four crates (default 100,000 iterations); Linux S8 host soak (20m nightly; Monday and manual runs expand to 3 platforms for 30m plus all 9 fuzz targets for 600s each) (below) |
| `netem.yml` | Paused: no longer called nightly; by hand | S5 in containers (risk E12, #341): two Docker containers, a non-loopback address + TLS, netem delay, loss and an outage (below) |
| `ci-stats.yml` | Weekly; by hand | CI timings and failures |
| `deps.yml` | Weekly; by hand | Dependency vulnerability checks: `cargo deny check advisories` (without the example projects), `npm audit` of `@arcships/rutis-runtime`, `pip-audit` of the Python package. Not on pull requests and does not block merges; GitHub notifies the maintainer on failure |
| `install.yml` | Nightly, called by `nightly.yml` when the packaging paths changed or on Monday (five platforms); called by `release.yml` on a release (five platforms); by hand | Builds this commit's packages with `package.yml`, installs and runs them: npm, PyPI, the release binary. Five platforms before a release and on Monday (linux-x64, linux-arm64, darwin-x64, darwin-arm64, win32-x64); three by default when run by hand (linux-x64, darwin-arm64, win32-x64). On linux-x64 the developer-experience scenarios follow (`tests/e2e/tests/develop/devx.rs`, #690): a plugin written from the template in each language, tested, reloaded under `dev` and packed; plugins of two languages assembled, run, changed and stopped; a small Rust host opening an extension point, taking a plugin written from the template, and getting its errors structured, with their codes; runs whenever triggered and in the release gate, which they stop when they fail; a few minutes; the same leg also runs the guides' examples that install only npm and PyPI packages with this build's packages (`doc_examples.rs` runs those when `RUTIS_E2E_ARTIFACTS` is set, open-host §5 among them; see [function references](design-function-refs-2026-11-03.en.md) §6) |
| `release.yml` | `v*` tags; by hand (`dry-run`, on by default: the release gate only, nothing published) | Release gate (calls `ci.yml` with `all=true`, `package.yml`, `install.yml` on five platforms, `dylib-windows.yml`), publishing, checks after publishing ([release](release.en.md)) |
| `release-cli.yml` | `cli-v*` tags | Releases rutis-cli |

### The nightly `nightly.yml`

A merge to main runs no checks: the pull request already ran the jobs its change affects. Two kinds of problems a pull request does not catch are caught by the nightly run: a path table that misses a dependency, so a job the pull request needed did not run (Q12.3.3); and two pull requests that pass alone but fail together.

- When: every day at 19:00 UTC (03:00 in Beijing). The first job, `plan`, compares main's current commit with the commit of the last successful nightly run; when they are the same it skips, and no other job runs.
- What: it calls `ci.yml` (`all=true`, every job) and `stress.yml` (`weekly=false`, `host_soak_secs=1200` on ordinary nights; `weekly=true`, `host_soak_secs=1800` on Monday). `plan` uses `git diff` to see what changed between the last successful nightly run and this commit, and decides the rest (`plan` and `report` use only `curl`, `jq` and `git`, not `gh`: a self-hosted Linux runner carrying the label `ubuntu-24.04` can take them too, and it has no `gh`):
  - `install.yml` (builds this commit's packages and installs and runs them on five platforms; `darwin-arm64` on the self-hosted macOS runners, the other cells on GitHub's clean machines): runs all five platforms when the range touched packaging paths (`scripts/train.mjs`, `**/pyproject.toml`, `**/package.json`, `crates/*/Cargo.toml`, `node/rutis-host/scripts/**`) or on Monday; `release.yml` always runs the full five-platform install gate before publishing (#1375);
  - `dylib-windows.yml`: when the range touched the dylib paths or on Monday;
  - `ci.yml`'s `specs`: only when `specs/**` changed (even on Monday, #1372); `sdk-repro`: only when the SDK reproducibility paths changed or on Monday;
  - `cordis-latest`, `stress.yml`'s `fuzz`, and macOS/Windows `soak-host`: run on Monday (`weekly=true`) and manual runs (#1375);
  - `stress.yml`'s `events-all`: sampled every night (`RUTIS_EVENTS_PLACEMENTS=sampled`); `all` is a manual release/deep check only and no longer a recurring nightly path (#1421). Its `X` (the emitter's plugin language) is `node`, `node-leaf`, `bun`, `python` and `go` only: a Swift plugin builds only on macOS and cannot join this `ubuntu-24.04` matrix, and Kotlin would need a JDK 17 and `:rutis-conformance:fatJar` built in every shard. The `X` placements of both run in `ci.yml`'s `runtimes-swift` and `runtimes-kotlin` jobs (the written placements, sampled in full runs), and `events-all` takes no such columns (#624).

  `sampled` still runs every one of the 92 cases in `events.expected.json`; it samples the language/path placement combinations, while `all` enumerates about 22,000 placements. The recurring nightly therefore still covers the event core semantics, order, filter, unload and error cases; only combinatorial depth is dropped.

  A change to `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml` or a workflow file, or a last successful run whose commit is not in main's history (main rewritten), runs the rest of them (except `specs`, which runs only when `specs/**` changes). Every Monday (19:00 UTC) they run the same way (#576).
- On failure the `report` job opens an issue (§7).
- `cordis-latest` (risk F4, standard Q6.14.4): replaces the Cordis and dsh plugins of `node/baseline` with the newest published versions (for each package the newer of its `latest` and `next` dist-tags, `node/baseline/latest.mjs`; the lockfile is neither changed nor committed), then runs the checks that use them: the library mount against native Cordis (`dsh_baseline` in `rutis-bridge`), the generated bindings (`examples/dsh-baseline`, without the mounts' version pins) and S6 (`tests/e2e/tests/install/cordis.rs`). When the newest versions do not install together (peer dependency conflicts), that is reported, they are installed with `--legacy-peer-deps`, and the checks run anyway. **Report only**: an upstream release must not fail main's nightly run, so the job never fails (`continue-on-error`), `report` does not wait for it and no issue is opened; the job summary lists each package's pinned and newest version and each check's result, and a failed check shows as a warning on the run page. The maintainer decides from a warning: a rutis problem gets an issue and a fix, an upstream incompatibility is dealt with when the lockfile is upgraded.
- `netem` (risk E12, #341, **paused**: no longer called nightly, as self-hosted Linux runners may have no Docker; run it by hand when needed): calls `netem.yml`, which runs `tests/e2e/tests/soak/netem.rs`: two Docker containers on a bridge network of their own, B a Python runtime listening on `wss://0.0.0.0:7443` (its certificate signed by a CA made at test time), A `rutis-host run` dialing B and running a row there; `tc qdisc … netem` adds 200 ms delay + 5% loss, then an outage both ways, then lifts it, and B finally restarts with another token. The assertions are S5's: a call in flight fails explicitly and runs once, the link reconnects within the backoff bound, a refusal's category is readable, nothing is left in either container. On GitHub's `ubuntu-24.04` (it needs Docker and `NET_ADMIN`; the self-hosted Linux runners are containers without Docker, §11), with a release build of `rutis-host`, about 2 minutes. **Report only**, as `cordis-latest`: `netem.yml`'s `report-only` input makes the job `continue-on-error`, `report` does not wait for it and opens nothing; a failure shows as a warning on the run page, and the failed scenario's directory (every program's output) is uploaded as the artifact `e2e-netem`. By hand: `gh workflow run netem.yml --ref <branch>` (a failure is then a failure); the command for a local Linux machine with Docker is at the top of `netem.rs`.
- By hand: on the Actions page pick `nightly` and "Run workflow"; tick `force` to run without new commits, or `gh workflow run nightly.yml -f force=true`. Run by hand on another branch, it compares with that branch's last successful nightly run.
- To run only every CI job once (no install, dylib-windows or stress): `gh workflow run ci.yml --ref <branch>` (`all` is on by default).

### The nightly `stress.yml`

A test that fails only now and then, when it happens to fail on a pull request, blocks someone whose change has nothing to do with it. `stress.yml` runs such tests many times over every night, so that these failures show up at night first. It does not run on pull requests and does not add to their time. It also runs the checks that need many iterations or a fixed time: the shuttle models of all four crates and the fuzz targets (#179, #1372), the long-running host scenario S8 (#192), and the resource baseline and the CPU baseline of instances (#979, #980). Eight jobs run side by side:

| Job | What it does |
| --- | --- |
| `rutis` | The kernel tests, `rounds` times (default 5). Each round changes the number of test threads (1, 2, all cores), shuffles the order and takes a new seed; every fifth round is a release build. Stops at the first failure |
| `multiprocess` | The bridge and loader tests that start processes, open local channels or start runtime processes: every suite of both crates but `events_conformance` (it is too long and runs in `events-all`; §4; a new suite runs here too). `MACOS_SKIP_TESTS_*` and `WINDOWS_SKIP_TESTS_*` do not affect this job: those tests still start processes and are merely left off pull requests on macOS and Windows. The same runtimes as `rust-runtimes` (§9). The tests are built once, then run `rounds` times (default 5), each round with a different number of test threads, a shuffled order and a new seed. A failing round does not stop the others; the job fails at the end |
| `memory` | The resource baseline of instances (#979, `crates/rutis-loader/tests/close_memory.rs`): what one instance of eight rows holds while it runs, the peak of closing N of them at once (#977), and what closing leaves behind (live bytes, fibers, service bindings, event listeners, tasks). A release build, about a minute for 1000 instances; the thresholds and the measured distribution are in the test, and every run's numbers are in the job summary. Pull requests run the same test in a debug build in `ci.yml`'s `rust-runtimes` job (it is in the macOS and Windows skip lists); this job runs it in a release build nightly |
| `soak` | The bridge's long WebSocket and local-channel tests, `soak_secs` seconds each (default 300) |
| `cpu` | The CPU baseline of instances (#980, `crates/rutis-loader/tests/close_cpu.rs`): what creating N instances of eight rows costs (each row with a `FiberStatusChanged` listener, 8N listeners on one name, as a Dim session had on rutis 0.17.1), what closing them together costs — both taken until the status changes they queue are delivered — and what a host costs while nothing is called and no event is queued (the process's CPU time, not the wall time). Release build, where 1000 instances take about 24 seconds to create and 11 to close, with the numbers always in the job summary (local release after #1125: about 5.4 and 1.5 seconds; the runner's numbers are the job summary's). Thresholds: ten times the instances takes at most 300 times the CPU creating (measured 142 in release and 92 in debug; 150 and 124 before #980) and at most 200 times closing (104 and 81; 100 and 84 before) — ten times the instances is about a hundred times the listener calls anyway (every status change reaches 8N listeners), so these hold the growth against being faster than the calls themselves; an idle second is at most 5% CPU (measured 0.01%). The same job runs `queued_emits_memory`: with one emit's listener held, it registers and emits in a loop and holds the snapshot N queued emits share against being linear in N (about 1.9 KB each measured; a list kept per emit took 6.2 MB for 1024, growing with the square). Pull requests run the same tests in a debug build in `ci.yml`'s `rust-runtimes` job; the numbers are the process's CPU time (`clock_gettime`), so the CPU test is unix only, and Windows pull requests skip it (`WINDOWS_SKIP_TESTS_LOADER`). This job runs them in a release build every night |
| `shuttle` | All 68 shuttle models across four crates: the kernel's 28 (`crates/rutis/src/fiber/shuttle_tests.rs`), `rutis-bridge`'s 34 (nine `shuttle_tests.rs` files), `rutis-loader`'s 3 (`src/runtime/binary/shuttle_tests.rs`) and `rutis-host`'s 3 (`src/restart/shuttle_tests.rs`, `src/host_shuttle_tests.rs`), `shuttle_iterations` iterations of each scheduler per model (default 100,000; pull requests run 1000 in `rust`). `rutis` and `rutis-bridge` are each split into 4 shards by model-name checksum, and `rutis-loader` and `rutis-host` take 1 shard each — 10 jobs in parallel, each model in exactly one, with a 150-minute limit. A failure prints the failing schedule and seed; the log is uploaded as `shuttle-log-<crate>-<shard>`, and the summary says how to replay it (`RUTIS_SHUTTLE_REPLAY`) |
| `fuzz` | Runs on Monday (`weekly=true`) and manual runs only (#1375). The nine fuzz targets in `fuzz/` (cargo-fuzz, nightly Rust), one matrix entry each, `fuzz_secs` seconds each (default 600): `session_frame`, `session_frames`, `local_lines`, `websocket_upgrade`, `error_graph`, `dylib_meta`, `binary_manifest`, `dsh_profile_yaml`, `dsh_profile_expr`. Each starts from the corpus checked in (`fuzz/corpus/<target>`); what it adds is not kept. A crash, a hang (one input over 10 s), or a property that fails, fails the entry: the input and the log are uploaded as `fuzz-<target>`, and the summary has the command that reproduces it. On GitHub's Linux runners (`LINUX_RUNNER`, §11). Go's RFC 6455 frame parser uses Go's native fuzzing (`FuzzFrameParsing` in `go/rutis/internal/runtime`) |
| `soak-host` | The end-to-end scenario S8 (`tests/e2e/tests/soak/soak.rs`): Linux alone nightly (`host_soak_secs=1200`, 20 minutes); Linux, macOS and Windows on Monday (`weekly=true`, default 1800 s) and manual runs (#1375). Runs `rutis-host run` with seeded config reloads, `kill -9` runtime restarts and link cuts while bounding process/fd/thread/memory growth, then checks Ctrl-C / SIGTERM / `kill -9` termination and residue. On failure prints `RUTIS_S8_SEED` / `RUTIS_S8_OPS` replay info and uploads `soak-s8-<platform>`. Short local run: `cargo test -p rutis-e2e --test soak -- --ignored --nocapture`. Not on pull requests |

The slowest job sets the time of the workflow: `soak` takes about 11 minutes; `multiprocess` an estimated 15–20 minutes (about 10 minutes to build, 5 rounds at 1–1.5 minutes each); `memory` about 2–3 minutes (the build and about a minute); `cpu` about 3 minutes (the build and about a minute of measuring); each `fuzz` entry runs on Monday only, about 12–15 minutes (cargo-fuzz install and build, then 10 minutes); `shuttle` some 5–20 minutes a shard (10 in parallel, 100,000 iterations; a 150-minute limit); `soak-host` about 25–30 minutes on Linux nightly (build plus 20 minutes and exit checks) and 35–45 minutes across three platforms on Monday (30 minutes of running), with a limit of 90 minutes.

- Failures are not retried (standard Q7.3).
- Each round prints its thread count and seed in the log. The job summary has a table of every round's result, the failing tests and the rounds they failed in, and replay commands that rerun the test file with the same seed, thread count and order.
- When `multiprocess` fails, the output of every test file in every round is uploaded as the `multiprocess-logs` artifact, kept for 14 days.
- To run it by hand: on the Actions page pick `stress` and "Run workflow", where `rounds`, `soak_secs`, `shuttle_iterations`, `fuzz_secs`, `host_soak_secs` and `weekly` can be changed; or `gh workflow run stress.yml -f rounds=20 -f fuzz_secs=120 -f host_soak_secs=300`. With `weekly=true` (the default), all nine jobs run. How to run the shuttle models and a fuzz target locally is in [CONTRIBUTING](../CONTRIBUTING.md).
- A failure found at night is handled as in §7: open an issue, then find a way to reproduce it.

## 3. How a pull request picks its jobs

The first job of `ci.yml`, `changes`, looks at the files the pull request changed and sets the switches below. Each later job runs or not depending on a switch. In a full run (input `all` true: nightly, by hand) every switch is on; outside a pull request with `all` false every switch is off, and only `changes` and `ci-ok` run.

| Switch | On when these files change |
| --- | --- |
| `all` | `Cargo.lock`, the root `Cargo.toml`, `rust-toolchain.toml`, `.github/workflows/ci.yml`. Turns every other switch on too (changes to `nightly.yml` or `stress.yml` do not trigger `all`, #1375) |
| `code` | Any file except `docs/**` and `*.md` |
| `dylib` | The dylib crates: `rutis-dylib*`, `rutis-sdk`, `rutis-xtask`, and the files of `rutis-cli` that link the SDK and hold the dylib host tests (`build.rs`, `src/**`, `Cargo.toml`; its documentation and license do not reach the SDK); `tools/*dylib*`, `tools/build-dylib-bundle.sh`, `tools/test-sdk-bundle.sh`, `tools/lib/**`, `tests/dylib-fixtures/**`. **Not the kernel `crates/rutis`**: kernel changes reach the SDK too, but the dylib jobs have not failed in the last 88 runs, so kernel pull requests no longer wait 20 minutes for them; the nightly run checks them |
| `packaging` | `scripts/train.mjs`, every `pyproject.toml` and `package.json`, `crates/*/Cargo.toml`, `node/rutis-host/scripts/**` |
| `docs` | Any `.md` file |
| `bun` | `bun/**`, `node/rutis/**`, `crates/rutis-bridge`, `crates/rutis-loader`, `crates/rutis-host` |
| `go` | `go/**`, `crates/rutis-bridge`, `crates/rutis-loader`, `crates/rutis-host` |
| `kotlin` | `kotlin/**`, `crates/rutis-bridge`, `crates/rutis-loader`, `crates/rutis-host` |
| `repro` | `crates/rutis-sdk`, `crates/rutis-cli/build.rs`, `tools/test-dylib-repro.sh`, `tools/build-dylib-bundle.sh`, `tools/lib/**`. Kernel changes reach the SDK too, but its reproducibility check for them runs in full runs |
| `specs` | `specs/**` (the TLA+ models, their configurations, expected outcomes, and the READMEs that record the results) |
| `swift` | `Package.swift`, `swift/**`, the Swift runtime's own sources (`src/runtime/swift.rs` in the loader, `src/languages/swift.rs` in rutis-host), and the test files that run Swift runtimes: `swift_remote.rs` and `swift_runtime.rs` in the bridge, `swift_rows.rs`, `multilang_swift.rs` and `objects_cross.rs` in the loader, `swift.rs` and `swift_app.rs` in rutis-host, and `tests/e2e/tests/develop/dev_loop.rs`. Changes to other bridge, loader and host sources reach Swift too, but full runs check those (`rust` and `rust-runtimes` already run the same suites on Linux) |

## 4. Jobs

The "Pull requests" column says when a job runs on a pull request and what it runs there. In a full run (by hand, the release gate, and pull requests with `all` on) every job runs, in full. The nightly run skips a few heavy ones (`install`, `dylib-windows`, `specs`, `sdk-repro`) or samples the events placements, as §2 describes.

| Job | Runner | Pull requests | Added in full runs | What it does |
| --- | --- | --- | --- | --- |
| `links` | Linux | `code` or `docs` (every pull request) | — | Checks relative links in Markdown; renaming or removing a file breaks them too. Also checks that the core-promise register [guarantees](guarantees.en.md) lists only core promises, matches across both languages, and every test it lists exists (`tools/check-guarantees.mjs`), and checks the [fault acceptance summary](faults.en.md): every test it lists is still there, and the page is what `tests/faults.json` gives (`tools/check-faults.mjs`, #690) |
| `rust` | Linux | `code` | — | Workspace tests (excluding bridge, loader and `rutis-e2e`); `rutis-host dev --debug` under Delve (`RUTIS_TEST_DELVE=required`); all 68 shuttle models across `rutis`, `rutis-bridge`, `rutis-loader` and `rutis-host` (1000 iterations, `--cfg rutis_shuttle` in `target/shuttle`); `cargo check` of fuzz entry points and all nine fuzz targets (`--cfg fuzzing`). Runs in parallel with `rust-runtimes` without building Kotlin's jar (#1375). With the oldest supported versions (§9) |
| `rust-runtimes` | Linux | `code` | Kotlin conformance jar and the bridge Kotlin column; the rerun with runtimes started over loopback on Linux; sampled placements of `events_conformance` (`RUTIS_EVENTS_PLACEMENTS=sampled`) | Runs in parallel with `rust`: `rutis-loader --all-features` (every row kind and written `events_conformance` placements, `RUTIS_TEST_RUNTIMES=bun,go,node,python`) and `rutis-bridge --all-features` (on PRs `RUTIS_TEST_RUNTIMES=bun,go,node,python`, while PRs touching Kotlin/bridge/loader/host run the dedicated `runtimes-kotlin`; full runs include Kotlin). With the oldest supported versions (§9, #1375) |
| `e2e` | Linux | `code` | In the release gate (`release=true`) and on manual dispatch, adds cross-version meetings: `cargo test -p rutis-e2e --test cross_version -- --ignored` (#209, #1375) | The end-to-end scenarios, `cargo test -p rutis-e2e`, beside `rust` and `rust-runtimes`, with the oldest supported versions (§9). On failure uploads `e2e-linux`. Install scenarios run in `install.yml`. S7 (`embedding.rs`) `RUTIS_E2E_TENANT_CYCLES`: 20 on pull requests, 3000 in full runs |
| `js-py` | Linux | `code` | — | `scripts/train.mjs`; the Node packages' tests (`node/rutis`, `rutis-runtime`, `rutis-host`) and rutis-dsh's dsh tests, the SDK's test tool running plugins on the `rutis-host` built there (`RUTIS_HOST`); the Python unit tests (reusing the same `rutis-host` for `rutis.testing`). The public API of both SDKs (#692): `node/rutis/test/public-api.test.mjs` checks that `exports` has only `.`, `./advanced` and `./testing` and that each entry's runtime exports match its hand-written `.d.ts` (change the `.d.ts`); `python/rutis/tests/test_public_api.py` compares `rutis`, `rutis.advanced` and `rutis.testing` with `python/rutis/public-api.txt` (an intended change: run that test with `RUTIS_PUBLIC_API_WRITE=1`) |
| `lint` | Linux | `code` | — | `cargo fmt --check`; no `rutis::internal` in the guides, the READMEs and the examples (it is for rutis's own crates only, #617); every name in the test lists at the top has its test file (§4); `cargo clippy --workspace --all-targets --all-features -- -D warnings`. In parallel with the tests. No baseline: a warning is fixed in the PR that introduces it, and new lints from a toolchain upgrade in the upgrade PR |
| `public-api` | Linux | `code` | — | The kernel's public API (its root, `rutis::events` and `rutis::host`; the hidden `rutis::internal` does not count) against the snapshot in `crates/rutis/public-api.txt` (`tools/public-api.sh`: the `cargo-public-api` libraries (`tools/public-api`, not the CLI, which needs OpenSSL to build) reading rustdoc JSON with a nightly of a fixed date, about a minute). A new name changes the snapshot, so review sees it; an intended change updates it with `tools/public-api.sh --write` (#617) |
| `msrv` | Linux | Only with `all` (`Cargo.lock`, `Cargo.toml` and the like changed) | The whole job | Builds the libraries and binaries with the declared MSRV (`rust-version` in `Cargo.toml`) and the repository's `Cargo.lock` (`cargo +<version> check --workspace`, without the example projects `rutis-agent` and `rutis-cli`) |
| `checks` | Linux | Only with `all` | The whole job | Build checks of the bridge's features (none, `websocket`, `cordis`, `testing`) and the loader's (`runtimes`, `node`, `go`, `swift`), and that both crates' tests build (`--no-run`; the bridge has no language features, and which runtimes a test run uses is `RUTIS_TEST_RUNTIMES`, §4). The whole workspace's build is covered by `lint`'s clippy. They find rare feature-combination build errors and run no tests |
| `network-macos` | macOS | `code`: macOS OS-sensitive subset only (no Kotlin fatJar, no Swift compile, no duplicate `js-py` Node/Python package tests or `cargo check --workspace`, #1375) | Node/Python package tests on latest versions, full bridge (all 6 runtimes incl. Kotlin/Swift), loader, `rutis-host`, `rutis-e2e`, sampled `events_conformance`, workspace static build check | On pull requests, runs process start, inherited fds, Unix sockets, WebSocket, macOS signal/FSEvents reload subset and the two OS-critical E2E scenarios (`stray_runtime`, `runtime_crash`; uploads `e2e-macos` on failure) with latest Node/Python/Bun/Go; full runs cover the complete latest 6-runtime matrix |
| `runtimes-windows` | Windows | `code`: Windows OS-sensitive subset only (no Kotlin fatJar, no duplicate `cargo check --workspace`, Go SDK only when Go changed, #1375) | Kotlin fatJar + full bridge (with Kotlin), loader, `rutis-host`, `rutis-e2e`, Go SDK tests, workspace static build check | On pull requests, runs Windows loopback handover, WebSocket, process exit, Ctrl-Break/Job Objects and the two OS-critical E2E scenarios (`stray_runtime`, `runtime_crash`); full runs cover the complete Windows suites |
| `runtimes-bun` | Linux | `bun`: Bun 1.4.0 | Linux latest; macOS 1.4.0 | Every Bun runtime test, with the reruns over loopback |
| `runtimes-go` | Linux | `go`: Go oldstable; `gofmt`, `go vet`, `go test -race`, the Go SDK and rutis-host's Go tests | Linux stable; macOS oldstable; the reruns over loopback on Linux; the cargo suites `rust-runtimes` already ran (the Go runtime, the contract suites, the Go rows) | Every Go SDK and Go runtime test; among them `go/rutis/public_api_test.go` compares the exported declarations of `rutis`, `rutis/advanced` and `rutis/rutistest` with `go/rutis/public-api.txt` (#692; an intended change: `go test -run TestPublicAPI -update`) |
| `runtimes-kotlin` | Linux | `kotlin`: JDK 17 | — | The Kotlin SDK's (`kotlin/rutis`) Gradle build and tests (after `cargo build -p rutis-host`: the testing tool runs on `rutis-host test`, `RUTIS_HOST`): the jvm target's unit tests, the testing tool against both expectation files, and the `apiCheck` that `check` runs (the Binary Compatibility Validator; the public API is in `kotlin/rutis/rutis/api/`: the jvm target's in `api/jvm/`, with an Android SDK the android target's in `api/android/`; an intended change: `./gradlew apiDump`, #692); where the runner has an Android SDK, the android target and its AAR too. Then the Rust suites with Kotlin (`RUTIS_TEST_RUNTIMES` with `kotlin`: session and values, the runtime contract, the events conformance with Kotlin as X and as Y, `kotlin_runtime`, the multilang `multilang_kotlin`, the Kotlin cases of objects across processes `objects_cross`; remotely: the dial-out contract's Kotlin column, `kotlin_remote`, rutis-host's `--features kotlin --test kotlin`; the Kotlin columns of the lease suite `lease_e2e` and the host-gone suite `host_gone`), Gradle before cargo. The bridge's all-features runs in `rust-runtimes` and (in full runs) `network-macos` and `runtimes-windows` include `kotlin`: they install JDK 17 and build the conformance jar with Gradle first (`RUTIS_KOTLIN_JAR`) |
| `runtimes-swift` | macOS (self-hosted, §10) | `swift`: the toolchain of the runner's Xcode | — | The Swift SDK's own tests (`swift run RutisSelfTest`, `RutisTest` on the `rutis-host test` this checkout builds), the session's concurrent parts under ThreadSanitizer (`swift run --sanitize=thread --build-path .build/tsan RutisSelfTest <suite>` over the `PeerTests`, `WriterTests`, `EventsConformanceTests` and `AppTests` prefixes only: the reading and writing threads, calls and their cancellation, the event host's concurrent emitters, an app's start and stop; a race printed with both stacks, #630), the public API of `Rutis` and `RutisTest` against `swift/rutis/public-api.txt` (`tools/public-api-swift.sh`, from `swift package dump-symbol-graph`; an intended change: `--write`, #692), its library built for iOS where the runner has the iOS SDK, the Rust contract suites with the Swift session and runtimes, Swift rows with Node and Python ones (`swift_rows`, `multilang_swift`, caller rows, wait cycles, the Swift cases of objects across processes `objects_cross`, that command with `RUTIS_TRACE` set: every frame on a runtime's channel and how it ended goes to the log, so a runtime that goes mid-call shows which side went first, #1094), the Swift runtime remotely (`dial_conformance` and `swift_remote`), the Swift columns of the lease suite `lease_e2e` and the host-gone suite `host_gone`, `runtimes.swift` in rutis-host and the Swift plugin development loop (`rutis-host --test swift`, `rutis-e2e --test dev_loop`), apps hosting plugins with `RutisApp` (`rutis-host --test swift_app`, an executable standing in for the app), and `events_conformance` with X a Swift plugin (written placements on pull requests, sampled in full runs) |
| `semver-rutis` | Linux | `packaging` | The whole job | Whether the public API changed incompatibly since the last release (warning only) |
| `dylib-linux-launcher`, `dylib-linux-sdk-bundle` | Linux | `dylib` | — | Dylib tests, split into two jobs that run at the same time |
| `dylib-linux-repro` | Linux | `repro` | The whole job | Reproducible SDK builds (built twice on one machine, in two directories) |
| `dylib-macos` | macOS (self-hosted, §10) | `dylib` | The reproducible-build step | The same dylib tests, one after another in one job, sharing one bundle build; the reproducible-build step runs only when `repro` is on |
| `release-dry-run` | Linux | `packaging` | The whole job | The release packages build (crates, npm packages, Python packages). `install.yml` builds and installs the binaries and wheels of each platform nightly and before a release (§2); pull requests do not run it |
| `sdk-repro`, `sdk-repro-macos`, and their comparisons | Linux, macOS (self-hosted, §10) | In full runs, the `sdk-repro` switch (nightly runs it only when the SDK reproducibility paths changed or every Monday) | The whole jobs | Builds the SDK on two machines and checks the results are identical (both comparison jobs run on Linux so they never block macOS slots) |
| `specs` | Linux | `specs` | — | The TLA+ design models (`specs/`, quality standard §11.2): one entry per model (a matrix); installs Java 21 and the pinned, sha256-checked `tla2tools.jar` (v1.7.4), runs the model directory's `run.sh`, and compares each configuration's outcome (ok, deadlock, an invariant or liveness violated) with `expected.txt`. On failure the TLC logs (with the counterexamples) are uploaded as artifact `tlc-<model>`. `cross-runtime-sync` takes about 1 minute, `remote-lease` about 2–3, `event-close` about 30 seconds, `row-lifecycle` about 10, `call-lifecycle` about 5 seconds (16 cores; an estimated 5–8 on GitHub's 4-core machines) |
| `ci-ok` | Linux | Always | — | The summary (§5) |

### Tests that depend on the platform

On pull requests, macOS and Windows run both crates' unit tests (`--lib`) and the platform-specific test suites, leaving out the names in three groups of lists at the top of `ci.yml`:

- `PURE_TESTS_*`: tests that depend only on the Rust code. They start no process, open no socket, touch no file but fixtures they read, and depend on nothing of the operating system. Both lists are empty now: the former pure tests live in suites that start processes and the whole suite is skipped;
- `MACOS_SKIP_TESTS_*`, `WINDOWS_SKIP_TESTS_*`: runtime and event behavior that is the same on every platform and that the Linux `rust-runtimes` job already runs with every runtime. What is platform specific stays: process start, inherited sockets and loopback handover, signals, the network stack, and the Swift and Kotlin rows of their own platforms. The two platforms differ: Windows keeps the runtime rows that start through loopback, and skips the rows of runtimes it does not run.

`rutis-host` and `rutis-e2e` also run OS-sensitive subsets on macOS and Windows pull requests (`process` and `dial` suites, and `stray_runtime`/`runtime_crash` in the `crashes` suite); full runs run every suite on all three platforms (#1375). A new suite therefore runs on all three platforms without anyone remembering to register it; only a suite whose OS-independent part Linux already covers goes into a skip list. A name in any of the lists without its suite is an error of the script and fails the `lint` job, so a renamed or removed suite cannot leave a list silently stale.

`tools/platform-tests.sh` builds the `--lib --test <suite> ...` flags for `cargo test` when the job runs: every `tests/<suite>/main.rs` under `crates/<crate>/tests/` (and a file still standing alone as `tests/<name>.rs`), but the names passed to it. The `multiprocess` job of the nightly `stress.yml` uses the same script and leaves `events_conformance` out on its own (it is too long and runs in `events-all`); `PURE_TESTS_*` is empty, so the process-starting suites of the skip lists are still repeated at night (§2).

### Which runtimes the tests use

The tests of the bridge, the loader and the examples that start a language runtime run or not by the variable `RUTIS_TEST_RUNTIMES` (comma separated: `node`, `python`, `bun`, `go`, `swift`, `kotlin`), as `rutis-test-support`'s `runtimes` reads it: a test of a listed language whose toolchain is missing fails, saying what is missing; a test of a language not listed prints `skipped: <language> not in RUTIS_TEST_RUNTIMES` and returns. Each CI step sets it to the runtimes it installed, and cargo runs with `--all-features`: language features no longer pick the tests. It is a test convention, not a product setting. Set it when running locally too, for example `RUTIS_TEST_RUNTIMES=node,python cargo test -p rutis-loader --all-features`.

### Waits and `clock:` markers

A test waits for a thing by waiting until it happens: `rutis_test_support`'s `within` / `until` / `eventually` / `Guard` (each SDK has its equivalent), whose limits only guard against a hang and scale with `RUTIS_TEST_TIME_SCALE`. The rules and the three legal shapes are in the [test clocks design](design-test-clocks-2026-10-11.en.md) §3.

A fixed wait stays in two shapes only, and is marked where it stands (`// clock: …`, in every language):

- `// clock: weak-negative — <reason>`: it confirms that something did **not** happen within the time. It can only miss (on a slow machine nothing was seen), never misreport, and the same behavior has a deterministic test elsewhere;
- `// clock: widen — <reason>`: it widens a race window on purpose, and the assertions hold whether or not it is hit.

`grep -rn "clock: " crates tests node python kotlin swift go` lists them all; an unmarked fixed wait is either a fixture simulating a slow operation or one that was missed (#1399).

### When a test hangs

Every `cargo test` step that runs whole suites goes through `tools/test-watchdog.sh`: it prints the command's output to the job's log as it comes and, when nothing new has been printed for `RUTIS_TEST_STALL` seconds (300 by default), calls the run hung, prints the last 40 lines (libtest's `test <name> has been running for over 60 seconds` for the test still running among them) and ends the whole process group with 124. Without that gate a hang waits for the job's `timeout-minutes` (45 minutes) and the reason is never printed (#1402; #1386's `listener_scale` hung once like that).

Steps filtered to a single test or suite by `--test <suite> <name filter>` are not wrapped: their length is capped by the test's own `within`/`Guard`, and the watchdog cannot tell a slow test from a hung one; installation tests (the cross-version meetings) print nothing for minutes. A new step that runs whole suites writes `bash tools/test-watchdog.sh cargo test ...`. Tests that observe the process itself (`go_stop`, `local_soak`, `websocket_soak`) run alone, with the reason in their file header.

### The conformance matrix

Where bridge's conformance suites run: which implementations, which channels, which platforms (risk C10, #176). Kept by hand: a change to a cell or a skip reason changes this table too. A skipped cell is marked `ignore = "reason"` in its test, which `cargo test` prints; where a whole platform does not compile a test, the reason is a comment next to its `cfg`.

The session contract (`session::testing::session` and the malformed-frame checks `malformed`, `tests/runtime_conformance.rs`):

| Implementation | Channel | Linux | macOS | Windows |
| --- | --- | --- | --- | --- |
| Rust | memory | Runs | Runs | Runs |
| Node, Python | Unix socket | Runs | Runs | Skipped: no Unix sockets on Windows, where runtimes connect on loopback |
| Node, Python | loopback TCP (with a one-time token) | Runs | Runs | Runs |
| Go | Unix socket | Runs | Runs | Skipped: as above |
| Go | loopback TCP | Runs | Runs | Runs |
| Kotlin (jvm target) | Unix socket | Runs | Runs | Skipped: as above |
| Kotlin (jvm target) | loopback TCP | Runs | Runs | Runs |
| Node, Python | WebSocket (the fixture listens, Rust dials) | Runs | Runs | Runs |
| Go | WebSocket | Not run: the Go SDK's WebSocket listener is internal to the runtime (`package rutis`), out of reach of the session fixture, a separate program; the Go runtime's WebSocket column is in the runtime contract | As Linux | As Linux |
| Kotlin | WebSocket | Not run: as for Go, the Kotlin SDK's WebSocket listener is inside the runtime (`Rutis.serve`), which the separate session fixture does not use; Kotlin's WebSocket column is in the runtime contract | As Linux | As Linux |
| Bun | Unix socket, loopback TCP | Runs (malformed frames on the Unix socket only) | Runs | Not compiled: Bun on Windows is not a declared platform |
| Bun | WebSocket | Not run: the Bun runtime's WebSocket listener is in its supervising process (`src/remote.ts`), out of reach of the session fixture, a separate program; the Bun runtime's WebSocket column is in the runtime contract | As Linux | As Linux |

The runtime contract (`runtime::testing::runtime`, `tests/session_matrix.rs`):

| Implementation | Channel | Linux | macOS | Windows |
| --- | --- | --- | --- | --- |
| Node, Python, Go | inherited socket (`fd:3`) | Runs | Runs | Skipped: Windows hands no descriptor over, only loopback |
| Node, Python, Go | socket path dialed back | Runs | Runs | Skipped: as above |
| Node, Python, Go | loopback TCP (the local transport's `Handover::Loopback`, as `Launcher::start` starts runtimes, then a session on the channel) | Runs | Runs | Runs |
| Node, Python, Go | WebSocket (the runtime listens, Rust dials) | Runs | Runs | Runs |
| Bun | `fd:3`, socket path dialed back | Runs; `runtimes-bun` reruns with `RUTIS_LOCAL_HANDOVER=loopback` | Runs | Not compiled: as above |
| Bun | loopback TCP | No column of its own: the rerun of the row above covers it | As Linux | Not compiled: as above |
| Bun | WebSocket (the runtime listens, Rust dials) | Runs | Runs | Not compiled: as above |
| Swift | `fd:3`, socket path dialed back, loopback TCP, WebSocket (the runtime listens, Rust dials) | Not compiled: Swift plugin binaries are macOS only | Runs (`runtimes-swift`; its listener's and dialer's own rules, TLS included, in `tests/swift_remote.rs`) | Not compiled: as Linux |
| Kotlin (the jvm target's `Rutis.serve`, started by the generic `Launcher` as `java -jar`) | socket path dialed back | Runs | Runs | Skipped: Windows has loopback only |
| Kotlin | loopback TCP | Runs | Runs | Runs |
| Kotlin | `fd:3` | Not run: the JDK has no public API to wrap an inherited descriptor (design §4.3) | As Linux | As Linux |
| Kotlin | WebSocket (the runtime listens, Rust dials in) | Runs | Runs | Runs (the bridge's all-features run in `rust-runtimes` and full runs of `runtimes-windows`); the listener's and dialer's own rules (statuses, broken frames, heartbeat, takeover, TLS both ways) in `tests/kotlin_remote.rs` |
| A Node package without `fd` falls back to dialing back | — | Runs | Runs | Skipped: Windows has loopback only |

The first two columns and the last row start the process through the `Process` facade, and the contract also checks the exit status after the crash; the loopback and WebSocket columns attach to a channel and check only that the crash ends the session. On Windows, `python_runtime.rs`, `go_runtime.rs` and others cover the facade's loopback start.

Between two rutis kernels (nodes): `rutis-bridge/tests/session/session_plugin.rs` (sessions over a memory channel) and `rutis-host/tests/process/nodes.rs` (two hosts over a loopback WebSocket, `rutis-host/dial` and `rutis-host/listen`) run on the three platforms.

The dial-out contract (`tests/dial_conformance.rs`: rutis runs an access point, the runtime connects in with `dial:ws://…`):

| Implementation | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Python | Runs | Runs | Runs; the own-stop case is skipped: it sends SIGTERM, which Windows does not have |
| Go | Runs | Runs | Runs; the own-stop case is skipped: it sends SIGTERM, which Windows does not have |
| Node | Runs | Runs | Runs; the own-stop case is skipped: as above |
| Bun | Runs | Runs | Not compiled: Bun on Windows is not a declared platform |
| Swift | Not compiled: Swift plugin binaries are macOS only | Runs (`runtimes-swift`) | Not compiled: as Linux |
| Kotlin (jvm target, the same code as Android applications) | Runs (`runtimes-kotlin`) | Runs (`network-macos` full runs) | Runs (full runs); the stopping case is skipped: it sends SIGTERM, which Windows lacks |

Other bridge test files compiled on Unix only (each says why next to its `cfg`): `bun_runtime.rs`, `bun_channel.rs` (Bun); `local_spawn.rs` (the `fd:3` and dial-back handovers; `local_loopback.rs` covers Windows' loopback handover); `local_plugin.rs`, `value_roundtrip.rs` (Unix sockets); `local_stdio.rs` (`dup2`); `concurrent_launch.rs` (descriptors inherited across fork/exec); the two soaks on Linux only (they read `/proc`).

### What each kind of change runs on a pull request

| Change | Jobs | Expected time (push to result) |
| --- | --- | --- |
| Documentation only | `changes`, `links` | About 1 minute |
| Kernel `crates/rutis` | `rust`, `rust-runtimes`, `e2e`, `js-py`, `lint`, `network-macos`, `runtimes-windows` | About 6–10 minutes |
| Bridge, loader, host | Adds `runtimes-bun`, `runtimes-go` (one version each, Linux) and `runtimes-kotlin` | About 7–10 minutes |
| The Kotlin SDK only (`kotlin/**`) | `rust`, `rust-runtimes`, `e2e`, `js-py`, `lint`, `network-macos`, `runtimes-windows`, `runtimes-kotlin` | About 6–10 minutes |
| Python package only | `rust`, `rust-runtimes`, `e2e`, `js-py`, `lint`, `network-macos`, `runtimes-windows` | About 6–10 minutes |
| `package.json`, `pyproject.toml`, `crates/*/Cargo.toml` | Adds `release-dry-run` and `semver-rutis` | Unchanged; they run beside the tests |
| Dylib | Adds the dylib jobs; `dylib-windows.yml` | About 20–25 minutes (the dylib budget) |
| `ci.yml`, `Cargo.lock`, the root `Cargo.toml` | Everything, as in a full run | About 25–35 minutes |

## 5. Merge condition

- `ci-ok` is the only check required on main.
- `ci-ok` looks only at the jobs listed in its `needs`. It passes when each of them succeeded or was skipped, and fails when any of them failed or was cancelled.
- A job not listed in `ci-ok` does not stop a merge, even when it fails.

## 6. Changing CI

### Adding a CI check

CI gets slow one added check at a time. Before adding a check (a new job, a new step in a job, a new version or platform), answer these in order:

1. **What problem does it prevent, and in which tier does it run?** The tiers are pull requests, nightly (`nightly.yml`: the full run of `ci.yml`, `install.yml`, `dylib-windows.yml`, `stress.yml`) and weekly. The default is nightly; only problems that must be stopped before a merge go on pull requests. A nightly check still finds the problem, a little later, and a failure there is fixed first (§7).
2. **On pull requests, how much time does it take?** It must not make the critical path (the slowest job) longer: put it in a parallel Linux job, or replace something in an existing job. No new macOS or Windows jobs; macOS and Windows run only the tests that depend on the platform (§4).
3. **Replace rather than add.** For example, the oldest version of a support matrix: switch the Linux job to the oldest version and keep macOS on the latest, instead of adding a job for the oldest version.
4. **Target: an ordinary code pull request gets its result within ≤ 10 minutes of the push (hard one-in-one-out budget, Q12.2 / #1375).** Measure with `node tools/ci-stats.mjs [runs] [workflow] [--since date]` on the "ordinary code" row. When over budget, split work in parallel or demote lower-ROI checks to Tier 2 (weekly Monday / on-demand / release gate), and retire checks with zero catches or excessive noise.
5. **Checks whose result changes with outside data stay off pull requests.** Advisory databases and new releases can fail a PR whose code did not change; such checks run weekly (`deps.yml`).

Write the answers in the pull request description.

### Adding a job

1. First decide its tier with the steps above.
2. Give it `needs: changes` and `if: needs.changes.outputs.<switch> == 'true'` (`all` for a job that runs only in full runs). If no switch fits, add one to `changes` and to §3.
3. Add it to `ci-ok`'s `needs`.
4. Check whether an existing job already does the same check. If the work fits in an existing job, put it there instead of adding a job.
5. Before using macOS, see whether the work fits in `network-macos`. An ordinary change uses at most 1 macOS job; a dylib change at most 2.
6. Add it to §4.

### Adding a language runtime

1. Add a switch for the language to `changes`, covering its runtime directory and `crates/rutis-bridge`, `crates/rutis-loader`, `crates/rutis-host`.
2. Install the language in `rust`, `rust-runtimes` and `e2e` (the oldest supported version) and `network-macos` (the latest) (§9), and add it to the `RUTIS_TEST_RUNTIMES` of their existing bridge, loader and host test steps (and the language and its start command to `rutis-test-support`'s `runtimes`); its test files run on macOS and Windows by default (§4), with nothing to register.
3. To test several versions, add a `runtimes-<language>` job: it runs on the switch from step 1, is listed in `ci-ok`, and on pull requests runs only the oldest supported version on Linux. Other versions and macOS run only in full runs (see `runtimes-bun` and the `bun-matrix` output of `changes`).
4. Releases: add its package to `release-dry-run`, `scripts/train.mjs` and `release.yml`.
5. Update §3 and §4.

### Changing which files turn a switch on

- Changing `changes` changes `.github/workflows/ci.yml`, so that pull request runs every job.
- If a job was skipped on a pull request and then failed in a nightly run, a switch is missing some files. After fixing the failure, add those files to the switch.

### Changing the CI configuration

- Use a pull request of its own, with commit type `ci:`.
- A pull request that changes the CI configuration runs everything, so what runs only on pull requests (such as the macOS and Windows test subsets) does not run in it; check the next ordinary pull request's run after the merge.
- After it merges, run `nightly.yml` by hand (`gh workflow run nightly.yml -f force=true`), or check the next nightly run.

## 7. Failures

- When a nightly run fails, the `report` job of `nightly.yml` opens an issue: label `ci`, assigned to the maintainer, titled `nightly: <date> 失败`, naming the failed jobs and the commit range (from the last successful nightly run's commit to this run's, with a compare link). When a `nightly:` issue is still open, it comments there instead of opening another.
- Fix nightly failures first. Find the merge in the commit range that caused them; until they are fixed, do not merge changes they may affect. Close the issue once fixed.
- The nightly run compares with the last **successful** run: after a failure, the next night runs the same commits again even without new ones. To confirm a fix sooner, run `nightly.yml` by hand (`force`). A nightly run cancelled by hand does not count as successful either.
- A merge to main runs no checks. On a pull request, a new push cancels the run in progress. One nightly run at a time, never cancelled; runs by hand and the runs `nightly.yml` and `release.yml` call each have a concurrency group of their own and never cancel or replace one another.
- For tests that fail now and then, first find a way to reproduce the failure, then fix it. Do not hide it with automatic retries.

## 8. Build caches

- Every job uses `Swatinem/rust-cache` with `save-if: github.ref == 'refs/heads/main'`: only runs on main (the nightly runs, or runs by hand on main) save caches.
- A pull request can read only main's caches and its own. Pull requests save none, so that they do not fill the repository's 10 GB and push main's caches out.
- The self-hosted macOS runners use no `rust-cache` and keep their own target directory (§10).
- New jobs do the same (see the note at the `rust-cache` of the `rust` job in `ci.yml`).
- Checks that cannot use caches (reproducible SDK builds) run in full runs, and on pull requests only when `repro` is on.

## 9. Versions

Rule: for each language, Linux jobs use the oldest supported version, macOS and Windows jobs the latest. The minimum is verified on every pull request, the latest on macOS and Windows, with no job added just for a version.

| | Declared in | Linux (`rust`, `rust-runtimes`, `e2e`, `js-py`, `checks`, `lint`, `runtimes-go`, `runtimes-bun`, `stress.yml`'s `multiprocess` and `soak-host`) | `network-macos`, `runtimes-windows`, `stress.yml`'s `soak-host` |
| --- | --- | --- | --- |
| Node | `engines.node` in each npm package's `package.json` | The declared oldest major | The latest even major, bumped by hand |
| Python | `requires-python` in `python/rutis/pyproject.toml` | The declared oldest | `3.x`, follows automatically; when a new release fails a PR, pin the previous one temporarily and fix it in a separate PR |
| websockets | The `network` extra in `python/rutis/pyproject.toml` | `==<lower bound>.*` | `>=<lower bound>` |
| Bun | `engines.bun` in `bun/rutis-bun/package.json` | The declared oldest | `latest` |
| Go | `go/rutis/go.mod` | `oldstable` | `stable` |
| JDK | `jvmToolchain(17)` of the `kotlin/rutis` modules | 17 (`runtimes-kotlin`, and `rust-runtimes` in full runs) | 17 (full runs) |
| Rust toolchain | `rust-toolchain.toml` | Every workflow's `dtolnay/rust-toolchain@<version>` equals it | Same |
| MSRV | `rust-version` in the root `Cargo.toml` | The `msrv` job (full runs) | — |

The end-to-end scenarios (`rutis-e2e`) run on all three platforms: on Linux in `e2e` (oldest versions), on macOS in `network-macos` and on Windows in `runtimes-windows` (latest versions; on Windows only the scenarios not limited to Unix).

In the macOS entries of `runtimes-go` and `runtimes-bun` in full runs, Node and Python are only the far end of cross-language rows and use the oldest versions, as on Linux. The Node used for releases (`release.yml`, `package.yml` and `ci.yml`'s `release-dry-run`) is the release tooling's version and not part of the support matrix.

**Change CI versions in the same PR as a declaration**: a PR that changes `engines`, `requires-python`, the websockets lower bound or `rust-version` also changes the versions of the matching jobs in the table above; otherwise the declared minimum is unverified (Q10.3).

**Package dependencies**: the two npm packages each have their own lockfile, and a job installs one before using it: a job that starts the Node runtime runs `npm --prefix node/rutis-runtime ci` first; the SDK (`node/rutis`) has no dependencies, so a job that loads it or its testing tool installs nothing for it (its own tests still run `npm --prefix node/rutis ci`, which checks the lockfile); the Bun runtime (`bun/rutis-bun`) has no dependencies either, so a job that starts it installs nothing. The same holds locally ([CONTRIBUTING](../CONTRIBUTING.md)).

## 10. Self-hosted macOS runners

`ci.yml`'s `dylib-macos`, `sdk-repro-macos`, `runtimes-swift`, the macOS entries of `runtimes-go`/`runtimes-bun` on full runs, and `install.yml`'s `darwin-arm64` in nightly runs follow `MACOS_RUNNER` (self-hosted macOS runners or GitHub's `macos-15`); `network-macos` follows `NETWORK_MACOS_RUNNER`. **All OS-independent jobs** (`js-py`, `msrv`, `checks`, `release-dry-run`, `semver-rutis`, and both SDK comparison jobs) stay on Linux (`LINUX_RUNNER`, §11) so they never queue behind or starve scarce macOS runners (#1375). The other jobs stay on GitHub's runners: `darwin-x64` (it needs the Intel `macos-15-intel`), `package.yml`'s macOS builds (release files), `darwin-arm64` when `release.yml` calls `install.yml` or `install.yml` is run by hand (the pre-release gate uses `macos-15`); for the Linux and Windows jobs see §11.

**Back to GitHub's runners without a code change**: the repository variable `MACOS_RUNNER` (Settings → Secrets and variables → Actions → Variables) is the JSON value of `runs-on`; unset, it is `["self-hosted","macOS","ARM64"]`. Set it to `"macos-15"` (with the quotes) and every one of these jobs goes back to GitHub's macOS; delete it to come back. `gh variable set MACOS_RUNNER --body '"macos-15"'`. The orchestration jobs follow another variable, `GATE_RUNNER`: unset, they run on GitHub's `ubuntu-24.04`; set it to `'["self-hosted","macOS","ARM64"]'` to move them back to the self-hosted Mac.

A self-hosted machine keeps its state between jobs, and several instances run at once. These jobs run `tools/ci-self-hosted.sh` at their start and their end (`if: always()`):

- it ends the processes an earlier job of this instance left: those whose command line or working directory is under this instance's workspace, target directory or scenario directory; the runner itself and other instances' jobs are left alone;
- the scenario directory `RUTIS_E2E_DIR` is the instance's own `/tmp/rutis-e2e-<runner name>` (not `runner.temp`: a Unix socket path is at most 104 bytes on macOS, see `tests/e2e/src/lib.rs`), emptied at the start and the end;
- builds use no `rust-cache` (it would upload the cache to GitHub again); `CARGO_TARGET_DIR` is the instance's kept `~/.cache/rutis-ci/<runner name>/target`, emptied above 30 GB (`RUTIS_CI_TARGET_MAX_GB`); the jobs that build the dylib SDK (`dylib-macos`, `dylib-linux-*`, `dylib-windows`) are the exception and build in a temporary target directory of their own job (`RUTIS_CI_FRESH_TARGET=1`): a dylib's file name has no hash, so builds of `rutis-sdk` with other features or flags write the same file, and a kept directory once held an SDK that cargo took for up to date but that was built against another `serde_json` (E0308, #376); `release-dry-run` runs `cargo clean -p` on the train's crates before packaging (cargo rebuilds a registry package only when its version changes, so a kept target directory takes an older build of the same version for current; see the step's comment); when the machine's `cargo` is the shim of mbx (a build cache), `CARGO_TARGET_DIR` is not set and mbx keeps the target directory, and this directory is removed (used by both, one target directory came to hold a `rutis-sdk` and a `rutis-cli` built against two different `serde_json`); the caches of `setup-node` and `setup-go` are used on GitHub's runners only;
- Python comes not from `setup-python` (its macOS builds install only under `/Users/runner`) but from uv: the version the job needs, in a virtual environment with pip that each job makes in `runner.temp` and puts on `PATH`;
- `setup-bun` installs Bun into `~/.bun/bin`, which the instances of a machine share, while `network-macos`, `install` and a full run's `runtimes-bun` write it at the same time (with different versions): **every job that installs Bun on a self-hosted runner gives `setup-bun` a `HOME` under `runner.temp`, and no cache**. Without it, a job runs a `bun` another job is halfway through replacing and says `the Bun runtime needs Bun: bun does not run` (that held up 0.21's release gate on 2026-11-06);
- directories `tools/*.sh` leave in `/tmp/rutis-*` are removed after 12 hours;
- several instances compiling at once overload the machine (4 instances on 10 cores each running 10 rustc reached a load of 79): each job's `CARGO_BUILD_JOBS` and `RUST_TEST_THREADS` are the CPU count divided by the machine's instances (the `~/actions-runner*/` directories with a `.runner` file), at least 2; the start prints them and the load. When instances live elsewhere, or for another value, set the repository variable `RUTIS_CI_JOBS`. `sdk-repro-macos` is limited the same way, which does not change what it builds.
- the same load lengthens the tests' hang guards: each "self-hosted runner, start" step passes the repository variable for its runner's OS, `MACOS_TEST_TIME_SCALE` (macOS) or `LINUX_TEST_TIME_SCALE` (Linux, §11), `3` when neither is set, and `tools/ci-self-hosted.sh` puts it in the job's environment as `RUTIS_TEST_TIME_SCALE`. Every guard of `rutis-test-support` (`HANG_GUARD`, `Guard`, `within`, `eventually` and the rest, and a test's own waits through `scaled(...)`) is multiplied by it; it only lengthens guards, never what a test waits for, so a real hang still fails in bounded time (a 10 s guard becomes 30 s). Unset, locally, it is 1; on a slow machine set it locally too, as in `RUTIS_TEST_TIME_SCALE=2 cargo test`. Product deadlines do not follow it. With the macOS jobs of the release gate all running at once and these guards not lengthened, the events conformance once failed to see a row start within 20 s (#1003).
- the events conformance suite (`events_conformance`) has waits of its own: `RUTIS_EVENTS_SETTLE_SCALE` multiplies its settle windows (5 s for a log expectation or a step that `settles`, 300 ms more after a `logLacks`; `crates/rutis-bridge/src/runtime/testing/events.rs`), and it does not follow `RUTIS_TEST_TIME_SCALE`: both go up together. Every job that runs the suite passes `2` (`rust-runtimes` and `runtimes-kotlin` on Linux, `runtimes-swift` and `network-macos` on macOS, `runtimes-windows`). The suite is slow on a loaded machine too (the failure of #1003 was a row not starting on macOS), and the macOS steps now say `2` as Linux does.
- Go's build cache `GOCACHE` is each instance's own (`~/.cache/rutis-ci/<runner name>/go-build`; on Windows `_work/_rutis-ci/go-build`). After a failed job, the end step deletes the instance's Go cache: a job cancelled halfway can leave a half-written cache file, and every later build that reads it fails ("malformed elf file", #374). The next job builds Go's standard library again, about one minute more.

**Before adding an instance, the machine needs**:

1. The runner registered with `./config.sh --labels self-hosted,macOS,ARM64 --name macos-<n>` (a name unique on the machine: directories and caches go by it) and run as a service: `./svc.sh install && ./svc.sh start`.
2. A file descriptor limit of 10240: `SoftResourceLimits` and `HardResourceLimits`, each with `NumberOfFiles` = `10240`, in `~/Library/LaunchAgents/actions.runner.*.plist`, then `./svc.sh stop && ./svc.sh start`.
3. rustup (`dtolnay/rust-toolchain` installs the `rust-toolchain.toml` version with it): `curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain none`.
4. The Xcode command line tools (`xcode-select --install`): `cc`, `codesign`, `otool`, `lipo`. `sdk-repro-macos` prints the Xcode version, or the command line tools' when there is no Xcode.
5. At least 100 GB of free disk (up to 30 GB of target directory per instance, plus Node, Python, Go and Bun in `_work/_tool`).
6. No sleep: `sudo pmset -a sleep 0 disksleep 0` (or in System Settings).
7. No Homebrew: these jobs use only the system's `bash` (3.2), `perl`, `tar`, `shasum`, `lsof` and `jq` (`/usr/bin/jq` comes with macOS 15 and later; `ci-ok` uses it); Node, Go, Bun and uv come from their setup actions into `_work/_tool`, Python from uv into `~/.local/share/uv`.

## 11. Self-hosted Linux runners

Where `ci.yml`'s Linux jobs (`rust`, `rust-runtimes`, `e2e`, `js-py`, `links`, `lint`, `public-api`, `msrv`, `checks`, `release-dry-run`, `semver-rutis`, `runtimes-kotlin`, the Linux entries of `runtimes-go`/`runtimes-bun`, `dylib-linux-*`, `sdk-repro` and both comparison jobs, `specs`) run is the repository variable `LINUX_RUNNER` (the JSON value of `runs-on`): unset, GitHub's `"ubuntu-24.04"`; set to `["self-hosted","Linux"]`, the organization's self-hosted Linux runners; delete it to go back to GitHub. The other workflows (`package.yml`, which needs Docker containers, `install.yml`, `stress.yml` and the rest) are not affected, but for the `shuttle` and `fuzz` jobs of `stress.yml`, the Linux entry of its `soak-host` and `nightly.yml`'s `cordis-latest`, which follow the variable too (the macOS entry of `soak-host` follows `MACOS_RUNNER`, the Windows entry `WINDOWS_RUNNER`).

These runners are 4 Docker containers on one machine (32 cores, 60 GB of memory), one runner each, user `runner` with passwordless sudo, with Rust, Node, Go and Python installed and no `lsof`, Docker or Bun (`setup-bun` installs Bun). The jobs run `tools/ci-self-hosted.sh` at their start and their end as well (previous section), with these differences:

Packaging (`package.yml`, `release-cli.yml`) links the Linux binaries and wheels with zig on the runner itself (cargo-zigbuild, `maturin --zig`), with no container, so any Linux runner builds them, Docker or not. `netem.yml` needs Docker and is paused.

- a container has one runner and its own `/tmp`: the scenario directory is the shortest, `/tmp/rutis-e2e`;
- the processes' working directories come from `/proc` (there is no `lsof`);
- a container sees the whole machine's CPUs but not the other containers: each job's parallelism is the repository variable `LINUX_CI_JOBS` (`8` with 4 containers), or every CPU when it is unset;
- `setup-python` works on self-hosted Linux, and Python still comes from it.
- the machine is loaded (4 containers building at once, each starting several runtimes), and the tests' hang guards are lengthened the same way as on the self-hosted Macs (§10): each "self-hosted runner, start" step passes the repository variable `LINUX_TEST_TIME_SCALE`, `3` when it is unset. It only lengthens guards, never what a test waits for.

`runtimes-windows` and `dylib-windows.yml` likewise go by the repository variable `WINDOWS_RUNNER`: unset, `"windows-2025"`; set to `["self-hosted","Windows"]`, the organization's self-hosted Windows runners (4 instances on one 16-core machine, run as `NETWORK SERVICE`; Rust in `C:\Rust`, with the VS Build Tools, Git, Node, Go and Python). Its steps use Git's bash: the machine's system `PATH` needs `C:\Program Files\Git\bin` (restart the runner services after changing it). Self-hosted, each instance keeps its target and scenario directories under `_work/_rutis-ci/` (`checkout` cleans a `target` in the checkout), and a kept target over `RUTIS_CI_TARGET_MAX_GB` (60 GB by default on Windows) goes as a whole: nothing inside it is deleted file by file, because cargo still trusts the outputs of a build script whose inputs did not change, and a kept target with them deleted fails later builds (`couldn't read …/out/stdlib-symbols.txt`, #1029). A kept target carries a `.generation` marker: a change that makes kept builds unusable for another reason raises it, and the target of an older one is emptied once at the next job's start and then kept as before. Python comes not from `setup-python` (its Windows installer needs an administrator) but from the machine, in a virtual environment in `runner.temp`; and its parallelism is the CPU count divided by 4, or the repository variable `WINDOWS_CI_JOBS`. `dylib-windows` does not use that kept directory: it builds in its own `target` under `runner.temp` (`_work/_temp/target`, kept on a self-hosted runner too), emptied by the same `RUTIS_CI_TARGET_MAX_GB`; its scripts keep their temporary files in `mktemp -d /tmp/rutis-*` directories and leave them (the reproducibility check two source copies and two release builds); Git's bash maps `/tmp` to the service account's temporary directory, which all instances share and which `TMP` and `TEMP` do not change. So, as on the self-hosted Macs, the job removes the `rutis-*` directories there older than 12 hours at its start. The job object check of `tools/test-dylib-launcher.sh` looks for the host process by name across the machine, so its copy of the host gets a different name every time, and another instance running the check at once does not interfere. The machine needs long paths: `LongPathsEnabled` = 1 in the registry, and `git config --system core.longpaths true`.

## 12. Local tests

Tests that need system permission prompts, a device or a simulator are not run in CI: nobody answers the prompts on a CI machine, and permission state carries over between jobs. Run them locally when changing those parts, and say so in the pull request:

| Test | Command | Needs |
| --- | --- | --- |
| A Swift plugin's system access (EventKit, access belonging to the binary) | `cargo test -p rutis-e2e --test tcc` | macOS, Xcode; answer the prompt on the first run |
| Android app hosting (the SDK's device tests, the sample dialing in, two connections, the permission flow) | `tools/android-emulator.sh start`, then `./gradlew :rutis:connectedDebugAndroidTest` (in `kotlin/rutis`) and `cargo test -p rutis-host --features android --test android -- --test-threads 1` | Android SDK, JDK 17, Python 3.12+; see the [Kotlin README](../kotlin/README.md) |
| Debugging a Go project under Delve on macOS (`dev --debug`; CI installs `dlv` on Linux only, and on macOS the first debugging session asks to allow developer tools) | With `dlv` installed, `RUTIS_TEST_DELVE=required cargo test -p rutis-host --test debug` | macOS, the Xcode command line tools, `go install github.com/go-delve/delve/cmd/dlv@latest`; allow it in the prompt |
| iOS app hosting (the SDK's own tests inside a simulator; the sample app on two simulators against `rutis-host`: instances, background and foreground, HealthKit access) | `bash tools/ios-selftest.sh` and `cargo test -p rutis-e2e --test ios_app -- --ignored` | macOS, Xcode with an iOS simulator runtime (`xcodebuild -downloadPlatform iOS`), Python 3.12+ |

The real-device checklists are in the guides (Android: [Kotlin apps](guide/kotlin-app.en.md) §8; iOS: [Swift apps](guide/swift-app.en.md#8-the-sample-app) §8).

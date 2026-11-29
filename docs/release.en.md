# Releases

## Release train

Except for `rutis-cli` (`cli-v*`, `release-cli.yml`), these packages share a version and are released together (from 0.8.0, the core and the dylib toolchain included):

| Registry | Packages |
| --- | --- |
| crates.io | `rutis` (the core) and its macros `rutis-macros`, `rutis-bridge`, `rutis-loader`, `rutis-host`, the type generator `rutis-types`; the dylib toolchain `rutis-sdk`, `rutis-abi`, `rutis-dylib`, `rutis-dylib-meta`, `rutis-dylib-launcher` |
| npm | `@arcships/rutis`, `@arcships/rutis-runtime`, `@arcships/rutis-bun`, `@arcships/rutis-host` and `@arcships/rutis-host-{linux,darwin}-{x64,arm64}`, `@arcships/rutis-host-win32-x64` |
| PyPI | `rutis`, `rutis-host` (wheels for each platform) |
| Go | `github.com/arcships/rutis/go/rutis` (the tag `go/rutis/vX.Y.Z`, pushed by release.yml) |
| Maven Central | `io.github.arcships:rutis` (Kotlin Multiplatform: jvm, android), `io.github.arcships:rutis-ksp`, `io.github.arcships:rutis-testing` (skipped without credentials, see below) |
| GitHub Release | `rutis-host` binaries |

## Steps

1. Update versions in the Cargo.toml of every crate listed in `crates` in `scripts/train.mjs` (including the dependency versions between them and from other workspace crates); `node/rutis`, `node/rutis-runtime`, `bun/rutis-bun`, and `node/rutis-host` package.json files (including the runtime and platform package versions used by `@arcships/rutis-host`); `python/rutis/pyproject.toml` and `IMPLEMENTATION` in `python/rutis/rutis/peer.py`; `Version` in `go/rutis/internal/runtime/version.go`; `version` in `kotlin/rutis/gradle.properties` and `VERSION` in `kotlin/rutis/rutis/src/shared/kotlin/arcships/rutis/advanced/Versions.kt` (the Kotlin SDK, published to Maven Central); `sdkVersion` in `swift/rutis/Sources/Rutis/Version.swift` (the Swift SDK, published by the root `vX.Y.Z` tag); and the `rutis` range in `crates/rutis-host/pyproject.toml`. `node scripts/train.mjs` checks that they match, and CI runs it too. The versions written in the guides (`README.md`, `README.zh-CN.md`, and `rust-host`, `cordis`, `typescript-plugin`, `python-plugin`, `README` and others under `docs/guide/`; search for the previous version) change in this PR too, in both languages. The lower bound Python plugins write for `rutis` does not (`rutis>=0.17` in `python-plugin` and `plugin-api`, #672): it is raised only when the plugin API changes; the templates of `rutis-host new` write the version of the rutis-host that makes the project, with nothing to edit by hand. In the same PR, save this version's persisted samples (`tests/fixtures/persisted/`; see [Persisted samples](#persisted-samples) below), write the release notes `docs/releases/X.Y.Z.md` and `.en.md`, and add this version's row under the header of [CHANGELOG.md](../CHANGELOG.md) and [CHANGELOG.zh-CN.md](../CHANGELOG.zh-CN.md) (version, date, one sentence on what changed, links to both notes).
2. Merge the release PR (the CI `release-dry-run` passes on the pull request: all packages can be built). There is no need to wait for a run on main or a nightly run: after tagging, release.yml runs every CI job itself (step 5). To go through the whole release gate before tagging, run `gh workflow run release.yml --ref <branch> -f dry-run=true` on a branch (add `-f tag=vX.Y.Z` to check the version): every job of the gate runs; publishing, the GitHub Release and the checks after publishing are skipped, and no secret or environment is used.
3. Run the network smoke test on two machines before publishing (see below).
4. **An agent's trial before publishing** (once per minor version X.Y.0; it does not stop the release): have an agent follow [#663](https://github.com/arcships/rutis/issues/663)'s "evaluation method" from scratch: writing a plugin (in each language), assembling plugins with `rutis-host`, embedding in Rust, grading the 14 faults one by one, the host owner end to end. With this version's packages: those the release gate's rehearsal of step 2 built (the run's artifacts `packages`, `binary-*`, `wheels-*`), or `tools/install/local-artifacts.sh` locally; the Go SDK and the Rust crates are not on the proxy and registries yet, so from this checkout. Record each role's concepts to learn, number of commands, time, where it got stuck and where the docs disagree, against #663's concept budget; the results go in #663's evaluation records, and new problems into existing issues (a new issue only when none fits). The checks of writing a plugin, assembling plugins and a host owner are in the release gate already (`tests/e2e/tests/develop/devx.rs`, step 5); this step judges whether it is good to use.
5. Create and push a tag such as `vX.Y.Z`. `release.yml` checks versions → **release gate**, these start together and must all pass before anything is published: every CI job (calls `ci.yml` with `all=true` and `release=true`; each job runs where `ci.yml` puts it: the Linux jobs by the repository variable `LINUX_RUNNER`, GitHub's runners while it is unset, the macOS and Windows jobs as [CI](ci.en.md) §10 and §11 say; the cross-version tests meet only releases older than this one, see below), the acceptance tests of the 14 faults in each language among them ([fault acceptance summary](faults.en.md)); the binaries, wheels and npm packages built for five platforms (package.yml, the same build steps as the nightly run), then installed and run from those files on all five platforms (install.yml; on linux-x64 the developer-experience scenarios follow: writing a plugin in each language, assembling plugins, a host owner, `tests/e2e/tests/develop/devx.rs`, #690); the Windows dylib tests (dylib-windows.yml, with the reproducible-SDK check). If one fails, nothing is published → semver-checks the crates already on crates.io, publishes the crates in dependency order (`node scripts/train.mjs --crates`), then the npm and PyPI packages (exactly the files the gate installed; publishing and the checks after it name the official crates.io, npm, PyPI and Go module proxy explicitly, whatever mirrors a runner's configuration points at); the Go module tag `go/rutis/vX.Y.Z` also waits for the gate → creates a GitHub Release (its notes come from `docs/releases/X.Y.Z.en.md`, which must exist before tagging; `tools/release-notes.mjs` makes their relative links absolute, pointing at this tag) → **after publishing**: waits until the registries serve the version (every npm package `node scripts/train.mjs --npm` lists: `@arcships/rutis`, `@arcships/rutis-runtime`, `@arcships/rutis-bun`, `@arcships/rutis-host` and the five platform packages its optionalDependencies name; at most 15 minutes, after which it lists the packages still missing), then on Linux installs and runs the npm, PyPI and binary channels from them, `cargo install` and the Go module, and follows the guides' marked examples. Each step skips versions already present in its registry, so after fixing a mid-release failure you can run it again (re-run the failed jobs, or `gh workflow run release.yml --ref vX.Y.Z -f dry-run=false`: `dry-run=false` runs only on a tag). A run again may find this version published in part: the gate's cross-version tests (`tests/e2e/tests/install/cross_version.rs`) therefore set `RUTIS_E2E_ONLY_OLDER=1` and meet only earlier releases, never this version itself.
6. When any job fails after publishing began (including a partial publish, where `go` or `github` failed and the check after publishing was skipped), release.yml opens an issue (assigned to the maintainer; when the gate fails nothing was published, no issue is opened, and the failed run says why) whose body lists each job's result. Read the run's logs to tell a broken package from a problem of the check or a registry. For a broken package: on npm `npm deprecate @arcships/<package>@X.Y.Z "<reason>"`, on PyPI yank the version on the project page, on crates.io `cargo yank --version X.Y.Z <crate>`; then release the fix as X.Y.(Z+1). Published files are not withdrawn.

Required configuration: GitHub environment `release` with `CARGO_TOKEN` and `NPM_TOKEN`, and environments `pypi` and `pypi-host`. On PyPI, the trusted publisher of `rutis` points to `release.yml` with environment `pypi`, and that of `rutis-host` to environment `pypi-host`: the two must differ, or a release gets a token valid for only one of them.

The publishing jobs may land on a self-hosted Linux runner (its image carries the label `ubuntu-24.04` too, [CI](ci.en.md) §11). It has no `gh`, so the GitHub Release and the issue opened after a failure call the REST API with `github.token`; npm's provenance needs a GitHub-hosted runner, so there the packages are published without it and the run summary carries a warning; and `cargo package` uses a `CARGO_TARGET_DIR` of the job's own (on a self-hosted runner cargo is mbx's shim, and its kept target directory cannot stage the temporary registry).

Maven Central (release.yml's `maven` job, the vanniktech maven-publish plugin) uses four secrets of the GitHub environment `maven`; when any is missing, the job says which in the run summary and skips, and the rest of the train is published as usual. The maintainer sets them up once:

1. Sign in to the [Central Portal](https://central.sonatype.com) with GitHub, add the namespace `io.github.arcships` under Namespaces, and verify it by creating, in the arcships organization, an empty public repository named with the verification key the page gives (it can be deleted afterwards).
2. Under Account → Generate User Token, generate a user token: its username and password are `MAVEN_CENTRAL_USERNAME` and `MAVEN_CENTRAL_PASSWORD`.
3. Generate a PGP key for signing and publish its public half: `gpg --quick-gen-key "arcships rutis" rsa4096 sign 0`, `gpg --keyserver keyserver.ubuntu.com --send-keys <key id>`. The whole output of `gpg --armor --export-secret-keys <key id>` is `MAVEN_SIGNING_KEY`, its passphrase `MAVEN_SIGNING_KEY_PASSWORD`.
4. Store them in the environment: `gh secret set MAVEN_CENTRAL_USERNAME --env maven`, the other three likewise (`gh secret set MAVEN_SIGNING_KEY --env maven < key.asc`).

What is published is `io.github.arcships:rutis` (with `rutis-jvm` and `rutis-android`), `io.github.arcships:rutis-ksp` and `io.github.arcships:rutis-testing`, released automatically; the job waits until the deployment is published (an hour at most), and a module the Central Portal has published at this version is skipped (asked through the Portal's publisher API, not repo1.maven.org, which lags behind). The Portal says a version is published only once publishing finished (10 to 30 minutes after the upload), so before uploading the job records in the Actions cache that this version was uploaded: a rerun that finds an earlier upload and a module not published yet waits for it (45 minutes at most) instead of uploading it again, and uploads again only if it is still not published then (a failed deployment, or an upload that never happened). So a rerun is safe. Maven Central can take tens of minutes to show a version in its search; the checks after publishing do not wait for it.

Increment `PLUGIN_API` (present in both the SDK and runtime) only when the interface visible to plugins becomes incompatible. Python plugins depend on `rutis` with a lower bound only and share the host environment's one `rutis` with the runtime: a release that removes or moves a name plugins import says so in its migration guide, and plugins upgrade together with the host. When `PLUGIN_API` increases, the runtimes keep loading the older plugin API (as 0.13 kept loading API 2); where they cannot, the refusal says which SDK version to rebuild the plugin with. Increment the session protocol version (`rutisProtocol` and `rutis_bridge::session::PROTOCOL`) when the wire format becomes incompatible.

## Persisted samples

`tests/fixtures/persisted/<version>/` keeps the persisted data each released version wrote. The tests read every sample with the current code, and the result must be what that version read (risk J3):

| File | Content | Test |
| --- | --- | --- |
| `rutis.json` | A configuration using as many of that version's fields as possible | `cargo test -p rutis-host --test persisted` |
| `rutis.expected.json` | What that version read from it (normalized; paths under the sample's directory written as `<dir>`) | Same |
| `cordis.patch.yml` | A dsh user layer using as much of that version's format as possible | `cargo test -p rutis-dsh --test persisted` |
| `cordis.patch.expected.json` | The patch list that version read from it | Same |

When releasing:

1. Copy the previous version's directory to `tests/fixtures/persisted/X.Y.Z/`. If this version added fields or forms to `rutis.json` or the user layer, use them in the samples.
2. Regenerate this version's expectations with this version's code: `RUTIS_PERSISTED_WRITE=X.Y.Z cargo test -p rutis-host --test persisted` and `RUTIS_PERSISTED_WRITE=X.Y.Z cargo test -p rutis-dsh --test persisted` (only the expectation files under `X.Y.Z/` are written). Review the diff, then run both again without the variable.
3. Never change earlier versions' samples or expectations. An earlier sample that no longer reads as it did is an incompatible change ([quality standard](quality-standard.md) §9.3). When a format is no longer supported, move its sample to `rejected/<name>/` and put the error in `rutis.error` next to it; the error must say how to migrate.

`rutis.json` has a format version (top-level `format`, currently 1): when its meaning changes, increase `FORMAT` (`crates/rutis-host/src/config.rs`) and say so in the release notes. dsh's `cordis.patch.yml` is a Cordis configuration format and has no version; its compatibility rests on these samples alone.

## Smoke test

```text
# Listener (the certificate must match its hostname)
cargo run -p rutis-bridge --features websocket --example smoke -- \
    listen 0.0.0.0:7443 --cert server.pem --key server.key --token secret

# Dialer
cargo run -p rutis-bridge --features websocket --example smoke -- \
    dial wss://<listener-hostname>:7443/rutis --ca ca.pem --token secret
```

On one machine over loopback no certificate is needed: `listen 127.0.0.1:7443 --token secret` with `dial ws://127.0.0.1:7443/rutis --token secret`.

Expected behavior: the dialer prints `clock: <n> in <how long>` every second (`clock: not here` until the session is up), both sides print `session: started` once, and a link that ends prints `session: ended (<why>)`. A wrong token returns `dial: <host>: upgrade refused with 403 Forbidden: <the listener's reason>` (the example's is `not accepted here`); an untrusted CA returns `dial: <host>: TLS: invalid peer certificate: UnknownIssuer`. Killing the listener makes the dialer dial every second (`dial: <host>: Connection refused (os error 111)`), and within a second of the listener's return it prints `session: started` again and counts from `clock: 0` (the example redials on a fixed 1 s interval, and each session gets a new clock; the backoff belongs to a runtime's own rows, below).

The heartbeat timeout and recovery after an outage are not visible with this command: loopback cannot be cut, so `netem.yml` runs those two phases in two containers (200 ms delay, 5 % loss, a full outage and its recovery, `tests/e2e/tests/soak/netem.rs`), and the text to look for is there.

[Write a TypeScript plugin](guide/typescript-plugin.en.md) and [Write a Python plugin](guide/python-plugin.en.md) are both followed by the check after publishing (their marked examples, `tools/doc-examples.mjs`).

The nightly stress workflow also runs two soak tests (repeated link disconnect/reconnect and repeated process start/exit) and checks that file descriptor and thread counts do not grow and all processes are reaped.

## 0.25.0

0.25 keeps session protocol 5, plugin API 3 and `rutis.json` `format` 1 from 0.23. It adds the mobile SDKs' custom-link public entry, `sessions.open`'s `maxMessage`, and optional per-row unload budgets, an event mode catalog, managed timers and fuller dynamic wait diagnostics; default behavior is unchanged. Every package is 0.25.0; see the [release notes](releases/0.25.0.en.md) and [migrating to 0.25](migration-0.25.en.md).

The persisted sample is copied from 0.23.0 to `tests/fixtures/persisted/0.25.0/`; its `rutis.json` uses `events`, and `rutis.expected.json` is regenerated by the current code. The dsh user layer is unchanged. Samples and expectations before 0.23.0 are untouched; `rutis.json` `format` stays 1. The release gate and publication are recorded on the tag.

## 0.23.0

0.23 is the beta before 1.0: the session protocol goes from 4 to 5 (the `ack` frame, a cancel resolved exactly once by the callee; an asynchronous call says with `awaited` whether its result is waited for; arguments and returns over 16 MiB are split into `chunk` frames between the seven implementations), and a 0.22 or older end is refused at the handshake, so one deployment upgrades together. The plugin API is still 3, `rutis.json`'s `format` is still 1, and no public Rust API is removed or renamed. Events and the loader fix the withdrawal and delivery order around a row ending or unloading, the event hot path and `instance_rows` are faster, and a host can refuse or confine the service names a runtime did not declare with `UndeclaredPolicy`. All packages are at 0.23.0; see [the release notes](releases/0.23.0.en.md) and [migrating to 0.23](migration-0.23.en.md).

A minor version of 0.x may be incompatible: the `cargo semver-checks` comparison with 0.22.0 is left to the PR's `release-dry-run` (commands that change the public API snapshot are not run locally). No public Rust API is removed or renamed, and the kernel's `crates/rutis/public-api.txt` snapshot is unchanged; `rutis-bridge` gains `UndeclaredPolicy` and `rutis-loader`'s `Instance` gains the `rows` field. `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.22.0 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The session protocol goes from 4 to 5: the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet the 0.19–0.22 releases and only verify that the handshake is refused with the end to upgrade named. `rutis-abi` enters the train for the first time and the name is not on crates.io yet: `CARGO_TOKEN` must be able to publish a new crate. The Kotlin SDK takes the train's version like the other packages; Maven Central is published by the rules of `release.yml` (the four secrets of the environment `maven`; the `maven` job skips when one is missing).

The parts of the release gate a local machine can run were run (2026-11-19, Linux x86-64):

- `node scripts/train.mjs` prints 0.23.0; the train's 11 crates package and verify with `cargo package --locked --registry crates-io` (add `--allow-dirty` when the working tree has uncommitted changes); the four npm packages (`node/rutis`, `node/rutis-runtime`, `bun/rutis-bun`, `node/rutis-host`) all pack at 0.23.0 with `npm pack --dry-run`. The first two steps are part of CI's `release-dry-run` job.
- `cargo test -p rutis-host --test persisted` and `cargo test -p rutis-dsh --test persisted` pass: the 0.23.0 samples are byte-identical to 0.22.0's (this release adds no field or form to `rutis.json` or the user layer).
- `tools/check-guarantees.mjs` (219 rows, 1287 markers), `tools/formal-trace.mjs --check`, `tools/check-faults.mjs`, `tools/check-model-pr.mjs --self-test`, `tools/doc-examples.mjs --check` and `tools/check-md-links.mjs --base origin/main` all report 0 problems.

Not run locally: the `cargo semver-checks` comparison with 0.22.0 and `tools/install/local-artifacts.sh` with the install scenarios (both ran in `release.yml` on the tag), and the two-machine network smoke.

Release gate and publishing (2026-11-20, tag `v0.23.0` at `18a912a8`, run [44674248010](https://github.com/arcships/rutis/actions/runs/44674248010)):

- All 58 gate jobs passed: every CI job (including the cross-version tests and the 14 faults' acceptance tests in each language), the five platforms' binaries and wheels, the four npm packages, the five platforms' install scenarios, and the Windows dylib tests.
- `crates` (11, `rutis-abi` for the first time), `npm`, `pypi`, `pypi-host`, `go` (`go/rutis/v0.23.0`) and `github` all succeeded; `maven` skipped because the environment `maven` has none of its four secrets, which the summary names.
- Post-release verification first failed in `installed / install (linux-x64…)` at "download the released binary": the `github` job had uploaded only `aarch64-apple-darwin`. It asked `assets?name=<name>`, an endpoint that ignores the parameter and answers every asset, so after the first upload the rest were skipped. The nine missing assets were uploaded from this run's `binary-*` artifacts (checksums verified) and the job was rerun; attempt 2 passed and the run is a success. The check now reads the asset list once and matches by name ([#1371](https://github.com/arcships/rutis/issues/1371)).

Not run: the two-machine network smoke with its outage and recovery, and the pre-release agent trial ([#663](https://github.com/arcships/rutis/issues/663)).

## 0.22.0

0.22 folds the formal coverage into this release: the session protocol has a current specification (`docs/protocol-session.md`, 82 `SESS-*` rules), the 1368 current protocol rules were re-extracted against the 0.22 sources into the rule tracker, the TLA+ models and the kernel's shuttle models were reconciled with 0.22, event-listener close admission publishes a permanent marker when a subtree closes and `Entry::live` no longer walks the ancestor chain every call; edges of close, withdrawal, heartbeat and unknown fields are fixed too. All packages are at 0.22.0; see [the release notes](releases/0.22.0.en.md) and [migrating to 0.22](migration-0.22.en.md).

A minor version of 0.x may be incompatible: `cargo semver-checks` compares with 0.21.0, and 0.21.0 → 0.22.0 is a minor change, which the tool treats as major, so `rutis`, `rutis-bridge` and `rutis-loader` each report `0 checks: 0 pass, 260 skip`; with `--release-type minor`, forcing a minor comparison, each runs 202 lints and passes all of them, so the Rust public API has no breaking change. The snapshot in `crates/rutis/public-api.txt` is unchanged, but it has to be read with the nightly CI pins (`RUTIS_PUBLIC_API_TOOLCHAIN=nightly-2026-10-16 tools/public-api.sh`): the default `nightly` adds the `impl core::marker::Forget` lines a newer nightly writes, which is a rustdoc change, not an API change. `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.21.0 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The session protocol stays 4, there is no new capability, and the plugin API stays 3: the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.21.0, which speaks protocol 4 as well, and the meeting works as usual. The Kotlin SDK takes the train's version like the other packages; Maven Central is published by the rules of `release.yml` (the four secrets of the environment `maven`; the `maven` job skips when one is missing).

The parts of the release gate a local machine can run were run (2026-11-17, Linux x86-64):

- `cargo package --locked --registry crates-io` packaged the train's 10 crates and verified each; the four npm packages (`node/rutis`, `node/rutis-runtime`, `bun/rutis-bun`, `node/rutis-host`) all pack at 0.22.0 with `npm pack --dry-run`. These two steps are CI's `release-dry-run` job.
- `tools/install/local-artifacts.sh` built this platform's five npm packages, the `rutis` and `rutis-host` wheels and `rutis-host-0.22.0-x86_64-unknown-linux-gnu.tar.gz`; its sha256 checks out and the binary inside answers `rutis-host 0.22.0` to `--version`.
- With those files, `RUTIS_E2E_ARTIFACTS=<dir> cargo test -p rutis-e2e --test install -- --ignored --test-threads=1` passes all three scenarios: npm, PyPI (including `rutis[network]` serving a remote runtime) and the release binary (with a Go row). This machine's `/usr/bin/python3` has no `python3-venv`, so the `python3` first on `PATH` has to build a venv with pip in it (the one `uv python install 3.12` gives you does).
- `cargo test -p rutis-host --test persisted` and `cargo test -p rutis-dsh --test persisted` pass (the 0.22.0 samples read as their expectations).
- `tools/check-guarantees.mjs` (219 rows, 1232 markers), `tools/formal-trace.mjs --check`, `tools/check-faults.mjs`, `tools/check-model-pr.mjs --self-test` and `tools/doc-examples.mjs --check` all report 0 problems.

The whole gate passed as a CI dry run (2026-11-17, `gh workflow run release.yml --ref main -f dry-run=true`, run [44086850364](https://github.com/arcships/rutis/actions/runs/44086850364)): of its 70 jobs 59 succeeded and 11, which only run when publishing, were skipped (crates, npm, PyPI, `rutis-host`'s PyPI, Maven, Go, the GitHub release, the checks after publishing and the report); the five platforms (linux-x64, linux-arm64, darwin-x64, darwin-arm64, win32-x64) all packaged and installed, the Windows dylib tests ran on GitHub's `windows-2025`, and the macOS Swift cases and the rest of the macOS jobs ran on the self-hosted macOS runner (`macos-1`, label `rutis-release`; `install / plan` landed on `macos-2`). On the first attempt only `network-macos` failed, in `dev_follows_a_python_project` (`crates/rutis-host/tests/config/dev.rs:467`); the summarising `ci-ok` job failed with it, and the same commit passed on a rerun. The cause is not known.

The network smoke test ran on loopback only for this release (see [Smoke test](#smoke-test)): the clock, a certificate and its CA, a wrong token's 403, an untrusted CA's `UnknownIssuer` and the redial after the listener is killed were all seen; the two-machine half and the outage were not run, and `netem.yml`'s two containers run the heartbeat timeout and the recovery. The pre-release agent trial (#663) has not run either.

## 0.21.0

0.21 makes errors say what happened: a value that cannot cross carries a reason (`non-finite`, `cycle`, `too-deep`, `type`, `tag`, `limit`), a result that does not decode is the new code `bad-result`, a refused argument quotes the decoder, and a taken name, a wait or a synchronous wait cycle says the call the developer wrote (#932, #933, #936, #937). All packages are at 0.21.0; see [the release notes](releases/0.21.0.en.md) and [migrating to 0.21](migration-0.21.en.md).

A minor version of 0.x may be incompatible, so `cargo-semver-checks` compares with 0.20.1 and accepts Rust API changes (`FiberView::running` is new, `rutis::Error::Value` changed shape; the rest of the incompatible work is the six runtimes' behaviour, see the migration guide). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.20.1 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The session protocol stays 4, there is no new capability, and the plugin API stays 3: the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.20.1 and the meeting works as usual. The Kotlin SDK takes the train's version like the other packages; Maven Central is published by the rules of `release.yml` (the four secrets of the environment `maven`; the `maven` job skips when one is missing).

There is no network smoke test for this release (the maintainer's decision).

## 0.20.1

0.20.1 is a patch release: `rutis-host dev` reloads only the files a plugin loads, so a test file, a document, an image or a lockfile no longer restarts a row (#1046, #1047), the Node inspector's address can be changed with `RUTIS_NODE_INSPECT` (#1048), and `dev` no longer prints `services: none` (#1049); a row's cleanup can emit again, and the other rows hear it (#1041, #1050); and the release gate's two load-dependent failures are fixed (`dev` no longer calls a row on its way back `stopped`, and the remote runtimes' tests wait for the hello frame; #1044, #1051). All packages are at 0.20.1; see [the release notes](releases/0.20.1.en.md). There is nothing to migrate: no API is removed or renamed, and a plugin, `rutis.json` and `rutis.dev.json` need no change.

A patch release has to stay compatible with 0.20.0: `cargo-semver-checks` compares with 0.20.0 and accepts no breaking Rust API change (this release adds and removes no public API). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.20.0 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The session protocol stays 4, there is no new capability, and the plugin API stays 3: the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.20.0 and the meeting works as usual. The Kotlin SDK takes the train's version like the other packages; Maven Central is published by the rules of `release.yml` (the four secrets of the environment `maven`; the `maven` job skips when one is missing).

There is no network smoke test for this release (the maintainer's decision).

## 0.20.0

0.20 lets a plugin write optional dependencies (`optional` and `ctx.get`, #999), makes a row's `inject` count as that row's declaration in all six languages, gates a runtime's rows by it and leases them (#1000, #1001), hands out the object itself for a service in the same process in Go and Kotlin too (#1006, #1015), and has the test tools mount a plugin definition a double received (#1004); unloading runs cleanups and service withdrawals on one reverse stack (#1010), and the resident memory per instance is smaller (#979). All packages are at 0.20.0; see [the release notes](releases/0.20.0.en.md) and [Migration to 0.20](migration-0.20.en.md).

A 0.x minor version may make incompatible changes, so `cargo-semver-checks` compares with 0.19.3 and accepts Rust API changes (`Mount` gains the public field `greeting`, whose default is `rutis_bridge::runtime::GREETING`; the rest of what breaks is how the six languages' runtimes behave, as the migration guide says). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.19.3 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The session protocol stays 4, there is no new capability, and the plugin API stays 3: the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.19.3, which speaks protocol 4 as well, and the meeting works as usual. The Kotlin SDK takes the train's version like the other packages; Maven Central is published by the rules of `release.yml`: when the environment `maven` lacks any of its four secrets, the `maven` job says which in the run summary and skips, and the rest is published as usual (the repository cannot tell whether this environment has them).

There is no network smoke test for this release (the maintainer's decision).

## 0.19.3

0.19.3 is a patch release: it fixes a few bugs found after 0.19.2 (the cleanup errors of #983, the TypeScript test tools of #987 and #988, the guide example of #984), and renames rutis's own two services as the maintainers decided (#986: `loader` → `rutis/loader`, `sessions` → `rutis/sessions`). All packages are at 0.19.3; see [the release notes](releases/0.19.3.en.md). The rename is the only **breaking** change; how to change is in [Migration to 0.19](migration-0.19.en.md) "0.19.3". The rest stays compatible with 0.19.2: `cargo-semver-checks` compares with 0.19.2 and accepts no breaking Rust API change (no signature changes in this release). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.19.2 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The protocol is unchanged and there is no new capability; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.19.2. The Kotlin SDK, as in 0.19.0, is not published to Maven Central (the `maven` job skips as usual).

## 0.19.2

0.19.2 is a patch release: it fixes bugs that gave wrong results, hung or made memory blow up (the memory peak of #977, the loads cancelled early of #968, the third item of #934, the third and fourth items of #935, #938, #933, #932, #965, #922), and fills in what the 0.19.0 evaluation had to guess from the documentation (#939). All packages are at 0.19.2; see [the release notes](releases/0.19.2.en.md). There is no migration guide: no API is removed or renamed.

A patch release must stay compatible with 0.19.1: `cargo-semver-checks` compares with 0.19.1 and accepts no breaking Rust API change (this release adds and removes no public API). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.19.1 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The protocol is unchanged and there is no new capability; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.19.1. The Kotlin SDK, as in 0.19.0, is not published to Maven Central (the `maven` job skips as usual).

## 0.19.1

0.19.1 is a patch release: it fixes the places where the 0.19.0 developer-experience evaluation (#663) found that what the documentation says does not work (the first two items of #934, the first two items of #935, one item of #933, the documentation example of #932, the Swift guide), and adds the Rust API Dim needs to upgrade (#946, #941, #948). All packages are at 0.19.1; see [the release notes](releases/0.19.1.en.md). There is no migration guide: no API is removed or renamed.

A patch release must stay compatible with 0.19.0: `cargo-semver-checks` compares with 0.19.0 and accepts no breaking Rust API change (this release only adds API: `Waterfall::sync`, `Ctx::mark_scope`, `Loader::instance_rows`; `rutis::internal`, which `mark_scope` leaves, is `doc(hidden)` and promises no stability). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.19.0 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The protocol is unchanged and there is no new capability; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.19.0, which speaks protocol 4, for the first time. The Kotlin SDK, as in 0.19.0, is not published to Maven Central (the `maven` job skips as usual).

## 0.19.0

0.19.0 is for host owners (#694): remote connections rebuilt (#695, S1–S5), the platform cleanup (#694, #813), hosts writing plugins (#185), installing plugins (#691), the SDKs' default entry (#692), and the guides rewritten by layer (#671). All packages are at 0.19.0; see [the release notes](releases/0.19.0.en.md) and [migrating to 0.19](migration-0.19.en.md).

`rutis-types` (#844) is published to crates.io for the first time, before `rutis-host` in the train (`rutis-host` depends on it): `CARGO_TOKEN` must be able to publish a new crate. `rutis-migrate` leaves the train and stays at 0.18.0 on crates.io, not yanked (the migration guide still says `cargo install rutis-migrate --version 0.18.0`). The Kotlin SDK is not published to Maven Central in this release (the environment `maven` has no credentials, and the `maven` job skips as usual).

A minor version change of 0.x allows breaking changes, so `cargo-semver-checks` accepts the Rust API changes when it compares with 0.18.0 (the connection, session and local runtime API, and the names the platform cleanup removes; see the migration guide). The session protocol goes from 3 to 4: the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.18.0 and check only that the handshake refuses and says which end to upgrade. `format` of `rutis.json` stays 1, but this is the first exception in the persisted samples: the 0.8–0.18 samples drop `runtimes.remote`, `rutis-bridge/peer` rows and `peer:` rows (S4, S5), and files written with them are checked under `rejected/` for the refusal's text; the 0.19.0 sample is copied from 0.18.0 and adds the `installed` field (#805) and `rutis-host/dial` and `rutis-host/listen` rows; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is.

There is no network smoke test for this release (the maintainer's decision).

## 0.18.0

The theme of 0.18.0 is "errors you can understand" (#694): #677, #678, #679, #669, the second half of #676, #687, #688, #690, #702, #726, and the dependency security update #755. All packages are at 0.18.0; see [the release notes](releases/0.18.0.en.md) and [migrating to 0.18](migration-0.18.en.md).

A minor version change of 0.x allows breaking changes, so `cargo-semver-checks` accepts the Rust API changes when it compares with 0.17.2 (`session::Error::Binding`, the `stuck` field of `DisposeWaitError::TimedOut` and so on; see the migration guide). `format` of `rutis.json` stays 1 and the format does not change: the persisted sample is copied from 0.17.2 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. Checking configuration against the Schema (#669) only changes whether a configuration that does not pass can run; the samples' configuration passes. The protocol version is unchanged; it only adds the capability `objects` (objects with methods, used when both ends declare it), and error nodes gain two optional fields, `site` and `rethrown`. The release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.17.2: a 0.17.2 runtime cannot receive objects, and such a call fails with `bad-value`; under a 0.17.2 host, objects passed between 0.18 runtimes fail with 0.17.2's text. Either way only that call fails.

The run on Dim before release that section 10 of the [configuration Schema design](design-config-schema-2026-10-27.en.md) describes is skipped for this release, by the maintainer's decision.

## 0.17.2

0.17.2 is a patch release: it fixes the problems people using rutis run into that the developer-experience evaluation (#663) found: #665, #666, #667, #668, #672, #675, the first half of #676, #682 (its fourth item moved to 0.18) and #701 (#703–#707 and the fixes after acceptance). All packages are at 0.17.2; see [the release notes](releases/0.17.2.en.md). There is no migration guide: no API is removed or renamed.

A patch release must stay compatible with 0.17.1: `cargo-semver-checks` compares with 0.17.1 and accepts no breaking Rust API change (this release only adds API). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.17.1 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The protocol is unchanged and there is no new capability; the release gate's cross-version tests meet 0.17.1, and a new case, `plugins_of_a_previous_sdk_under_the_current_runtimes`, checks that a plugin built with the previous SDK runs under the current runtimes. From this release, Python plugins declare only a lower bound on `rutis` (#672): while the plugin API version stays the same, Python's `rutis` does not remove or rename names plugins import; the `rutis==<version>` that the guides install for the Python runtime is updated at each release as usual.

## 0.17.1

0.17.1 is a patch release: plugin definitions gain Python, Go, Swift and Kotlin (P2 and P3 of #642: #654, #653), and it fixes #619, #620 (#652) and #621 (#651); the occasional failure of the events conformance case `rutis/row` (#659, seen in a release gate) was the test not waiting long enough, fixed in the test runner by #661. All packages are at 0.17.1; see [the release notes](releases/0.17.1.en.md). There is no migration guide: no API is removed or renamed.

A patch release must stay compatible with 0.17.0: `cargo-semver-checks` compares with 0.17.0 and accepts no breaking Rust API change (this release's Rust changes are all internal). `format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.17.0 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The protocol is unchanged; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.17.0. A 0.17.0 host already declares `plugins`, so 0.17.1's Python, Go, Swift and Kotlin runtimes can hand over plugin definitions under a 0.17.0 host too; the cross-version tests have no plugin-definition scenario and only decide by `events-v2`, so they need no change. The list of samples the `persisted` tests require gains 0.16.0, 0.17.0 and 0.17.1 (the two previous releases missed it).

## 0.17.0

0.17.0 converges the public Rust API (#617, #643), removes the `build.rs` service list (#647) and adds plugin definitions (P1 of #642: Rust, Node, Bun). All packages are at 0.17.0; see [the release notes](releases/0.17.0.en.md) and [migrating to 0.17](migration-0.17.en.md).

The migration tool `rutis-migrate` is published to crates.io for the first time, last in the train (it depends on no other rutis crate): `CARGO_TOKEN` must be able to publish a new crate. A minor version change of 0.x allows breaking changes, so `cargo-semver-checks` accepts the Rust API changes when it compares with 0.16.0.

`format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.16.0 and its expectations are unchanged; dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The protocol only adds the capability `plugins`, used when both ends declare it; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.16.0, which does not declare `plugins`, and the session works as before, without plugin definitions.

## 0.16.0

The flat event bus of 0.15.1 stays; the source-compatibility shims that release carried are removed (`Dispatch::scope`, the SDK scope helpers and the testing tools' emitter scope). The release also carries the fixes ready since 0.15.1: cfg-gated service methods, generic alias arguments in exports, dev reload of mixed-language rows, and `Ctx::is_shutting_down()`. All packages are at 0.16.0; see [the release notes](releases/0.16.0.en.md) and [migrating to 0.16](migration-0.16.en.md).

`format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.15.1 and its expectations are unchanged. The event wire format is unchanged; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.15.1. An end still on 0.15.1 keeps its scope filtering, so upgrade all ends for flat delivery.

## 0.15.1

Events are one flat bus again (#604, #605): delivery selects listeners by name only; a scope is a descriptor for filters. This is a behaviour change from 0.13–0.15.0. `Dispatch::scope`, the SDK scope helpers and the testing tools' emitter scope stay source-compatible but are ignored. All packages are at 0.15.1; see [the release notes](releases/0.15.1.en.md) and [migrating to 0.15.1](migration-0.15.1.en.md).

`format` of `rutis.json` stays 1 and no configuration changes: the persisted sample is copied from 0.15.0 and its expectations are unchanged. dsh's user layer has not changed, so `cordis.patch.yml` is copied as is. The event wire format is unchanged; the release gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.15.0 and the sessions work, but an end still on 0.15.0 keeps its scope filtering, so all ends should be upgraded for flat delivery.

## 0.15.0

`rutis-macros` (`#[rutis::service]`, #510) is published to crates.io for the first time, first in the train (`rutis` depends on it): `CARGO_TOKEN` must be able to publish new crates. The Kotlin SDK (`io.github.arcships:rutis`, `io.github.arcships:rutis-ksp`) is published to Maven Central for the first time; when the environment `maven` lacks a secret, that step is skipped and the run summary says so, and everything else is published. The Swift package has no registry: SwiftPM takes the `v0.15.0` tag (the first release with a root `Package.swift`). 0.14 was not released on its own; its work is in this release.

`format` of `rutis.json` stays 1. The persisted sample is copied from 0.13.0 and uses what was added since: `restart` of `runtimes.go` (`"on-failure"`), `runtimes.swift` (`binaries`, `idle`, `restart: "exit"`, the row `swift-MacKit:clipboard`), and a remote runtime's `language` as `"swift"`, `"kotlin"` (iPhone and Android apps that connect in, each with an instanced group) and `"kt"` (an app the host dials, with a node row). The persisted test's expectations still record `restart` only when it is not the default, and `swift` records the same fields as `go`, so the expectations of older samples are unchanged. dsh's user layer has not changed since 0.13.0, so `cordis.patch.yml` is copied as is. The gate's cross-version tests (`RUTIS_E2E_ONLY_OLDER=1`) meet 0.13.0; both ends declare `events-v2` and the meetings work (`bridge/cross-version-meetings`), while releases before 0.13 are still refused (`events/old-peer-refused`).

## 0.13.0

The first release with unified events (events-v2). `format` of `rutis.json` stays 1; the persisted sample is copied from 0.12.1, its node row `office` written the 0.13 way: `export` gains the event prefix `order/*`, and `import: ["stock/changed"]` is added (events and services share `export` / `import`, an item may be a prefix ending in `*`); a node row's config reaches the loader as written, so these two are what its expectations gain. dsh's user layer has not changed since 0.12.1, so `cordis.patch.yml` is copied as is. Unified events (#464) removed `events: { out, in }` from the config of node rows (`rutis-bridge/peer`): no sample of 0.12.1 or earlier writes it, so their expectations are unchanged; an old file writing it is refused by `rutis-host check` and at start, the message naming the rewrite (`the peer config field events was removed in rutis 0.13: …`, see [migrating to 0.13](migration-0.13.en.md#node-links)). This is the first time a removed way of writing puts a sample in `rejected/`: `rejected/peer-events/`, whose `rutis.json` has a node row with `events`, and the `rutis.error` beside it is that message. It is also the first release whose cross-version meetings only check refusals: 0.13 and every earlier release refuse each other at the handshake (`events/old-peer-refused`); the gate (`RUTIS_E2E_ONLY_OLDER=1`) meets 0.12.1, every meeting a refusal. From 0.13.1 the previous release declares `events-v2` too, and the meetings are expected to work again (`bridge/cross-version-meetings`).

## 0.12.0

The persisted `rutis.json` sample gains `restart`, added after 0.11: `"on-failure"` on `runtimes.node`, `"exit"` on `runtimes.py` and `"no"` (the default) on `runtimes.bun`; `format` stays 1. The persisted test's expectations record `restart` when it is not the default, so `"no"` does not appear in them and the older samples' expectations are unchanged. dsh's user layer has not changed since 0.11.0, so `cordis.patch.yml` is copied as is. This is also the first release whose gate runs the cross-version meetings (#426, CI's `e2e` job): the gate sets `RUTIS_E2E_ONLY_OLDER=1`, so they meet only earlier releases, here 0.11.0.

## 0.11.0

Released early so that leaf plugin events (#343) are available sooner. The persisted `rutis.json` sample gains the remote runtime fields added after 0.10: `listen` and `instances` on `runtimes.remote[]` (a runtime that connects in, with a top-level `instanced` group) and `"language": "bun"`; `format` stays 1. From this release the persisted test's expectations also record a remote runtime's `listen` and `instances` (when given), and it checks the runtime names and the configuration of runtimes that connect in; the older samples' expectations are unchanged.

## 0.10.0

The first release that saves its persisted samples in the release PR (the samples of 0.8.0–0.9.1 were added afterwards in #284), and the first in which `rutis.json` has a top-level `format`: an older file without `format` reads as 1, so the 0.10.0 expectations equal 0.9.1's and only the sample gains `"format": 1`. From this release the examples of [Write a Python plugin](guide/python-plugin.en.md) are followed by the check after publishing (#259) instead of by hand.

## 0.9.0

The Bun runtime `@arcships/rutis-bun` and the Go module `go/rutis` are released for the first time. `@arcships/rutis-bun` is a new name on npm: `NPM_TOKEN` must be able to publish new packages under `@arcships`. The Go module is released by the tag `go/rutis/v0.9.0`, which release.yml pushes and the Go module proxy serves from. Until then, projects made by `rutis-host new --lang bun|go` cannot install their dependencies. It is also the first release through the release gate and the check after publishing (#254): the linux-arm64 and darwin-x64 install cells have not run in CI before the tag.

## 0.8.0

From this release the core and the dylib toolchain are in the train: push only `v0.8.0`; the `rutis-v*` tags and publish-rutis.yml are retired. `rutis-sdk`, `rutis-dylib`, `rutis-dylib-meta` and `rutis-dylib-launcher` are published to crates.io for the first time.

## 0.7.0

0.7.0 is the train's first release and builds on core 0.6.1: push only `v0.7.0`, no `rutis-v*`. Apart from `rutis-loader` (0.1.0 before), every package is a new name on its registry: configure pending publishers for `rutis` and `rutis-host` on PyPI first. After the release succeeds, withdraw the old `rutis-interop` from crates.io and npm.

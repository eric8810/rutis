# Migrating to 0.25

[中文](migration-0.25.md)

0.25 was released on 2026-11-30; this guide records only the differences from 0.23. 0.25 removes and renames no plugin-visible API; session protocol 5 and `rutis.json` `format` 1 are unchanged; no migration is required.

## Added: custom links in the mobile SDKs (#1414–#1418)

Design: [Custom channels in the mobile SDKs](design-mobile-custom-channel-2026-11-29.en.md); guide: [Custom link](guide/custom-link.en.md).

### What changed

- Swift and Kotlin `RutisApp` gain an optional constructor: `RutisApp(plugins:configs:link:id:peer:maxTransfer:shutdownTimeout:log:)` (the Swift one `throws`).
- Public `RutisChannel` (`maxMessage`, `send`, `receive`, `close`) and `RutisLink` (`description`, `connect`), plus `RutisLinkError` / `RutisLinkException` and `RutisChannelError` / `RutisChannelException`.
- The custom-link constructor has no `token`, `trust` or `certificate`; admission, credentials, certificates, identity and E2E are the `RutisLink` implementation's.
- `maxMessage` is the channel's per-message limit; `maxTransfer` is the session's reassembly/transfer budget, nil reading `RUTIS_MAX_TRANSFER`, else 256 MiB.

### What to change

Nothing in an existing app:

- Keep using the built-in WebSocket through `connect:` / `listen:`: code, configuration and behavior are unchanged.
- To use your own connection layer (RCP, a private transport, your own relay): implement `RutisLink`/`RutisChannel` and pass `link:` to `RutisApp`; see [Custom link](guide/custom-link.en.md).
- Plugin authors: nothing changes; service names, events, `peer-gone` and reconnection semantics are the same.
- Host owners: no new configuration; the host still receives no app token or certificate.

### What developers see

**On success:**

```text
rutis: connected to my-link
```

(Swift `state == .connected`; Kotlin `state.value == RutisState.Connected("my-link")`.)

**On failure (verbatim):**

| Case | Output |
| --- | --- |
| `maxTransfer` is not positive | Swift: `RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`; Kotlin: `IllegalArgumentException("rutis: maxTransfer must be positive")` |
| `maxMessage` is too small | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame` |
| The link refuses | `rutis: refused: credentials revoked; stopping` |
| A retryable link failure | `rutis: cannot connect (relay unavailable); retrying in 0.5s` |
| The channel goes | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| The session protocol mismatches | `rutis: refused: incompatible (the far end speaks protocol 4, this side 5); stopping` |
| A call exceeds `maxTransfer` | `svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)` |

### Compatibility

- The new API is additive; the old `RutisApp(connect:)` / `listen:`, plugin API, session protocol and `rutis.json` are unchanged.
- 0.25 does not publish `Peer`/`PeerOptions`; a custom link uses sessions through `RutisApp`.
- 16 MiB single-frame and 17 MiB `chunked` are verified over the mobile custom link; a call over `maxTransfer` fails only that call.
- No migration is needed; the complete 0.25.0 release notes are authoritative before release.

## Other additions and opt-ins (#1411, #1323–#1326)

None requires a migration; without the config, environment variable or new API, 0.23 behavior is unchanged.

### `sessions.open`'s `maxMessage`

A connection plugin may pass the optional second argument `{ maxMessage }` to declare its channel's per-frame limit. When both ends declare `chunked`, values over 16 MiB are sliced into `chunk` frames and reassembled at the far end; an old host ignores the argument and an over-limit frame still breaks the channel as before. Plugin and host must upgrade together for transparent chunking. A call over `maxTransfer` fails only that call (`bad-value`).

### Per-row unload budget

With `RUTIS_ROW_UNLOAD_TIMEOUT` (seconds, unlimited when unset) or the runtime option, Node/Bun/Python time only a row's user cleanups. On expiry the runtime stops waiting for the stuck cleanup, skips the remaining user cleanups, finishes service/listener/exporter withdrawals, and writes one diagnostic line; the stuck old code may still run, and later reloads are allowed. Use a separate runtime instance when hard isolation is needed.

### Event mode catalog

`rutis.json` may declare optional `events`:

```json
{
  "format": 1,
  "events": {
    "message": { "mode": "bail" },
    "http/request": { "mode": "waterfall", "on_mismatch": "error" }
  }
}
```

`warn` (the default) keeps the dispatch and reports once; `error` rejects before calling any listener. `rutis-host check` compares the catalog with event modes a plugin volunteers; a malformed catalog (unknown mode/policy, empty name, `rutis/*`, `internal/*`) makes `check`/`run`/`dev` fail before start. Without `events`, nothing changes.

### Managed timers

Node leaf, Bun, Python and Rust provide `ctx.timeout(delay, callback)` / `ctx.interval(period, callback)`; the units are milliseconds, milliseconds, seconds and `Duration`. `interval` is fixed-delay: the next period starts only after the previous callback (including an async one) finishes, so ticks never overlap; unload cancels them, and the returned cancel handle is idempotent. Native Cordis plugins do not get these methods; bare timers/sockets/pools remain the author's responsibility.

### Dynamic wait diagnostics

Two-row cycle wording is unchanged; three or more rows get the full `CycleChain` path, and a wait chain that reaches a service nobody declares while an unstarted candidate row exists gets an `UnknownProvider` lead (explicitly not called a cycle). This changes diagnostics and adds `WaitReason` variants, not wait behavior.

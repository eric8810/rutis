# Custom link

[中文](custom-link.md)

Status: available from 0.25; the Swift and Kotlin public API is in the [design](../design-mobile-custom-channel-2026-11-29.en.md).
For: an app that already has its own connection layer (RCP, a private transport, its own relay) and wants rutis sessions, services and events over that channel.

## 1. What it solves

`RutisApp` normally dials or listens on the built-in WebSocket, with the token, certificates and identity as `RutisApp` parameters. A custom link moves the connection layer out:

```text
app business code
  └─ RutisApp(plugins, link)          ← plugins, services, events stay in the SDK
       └─ RutisLink.connect()         ← the app's admission, credentials, certificates, identity, E2E
            └─ RutisChannel           ← one admitted duplex message channel
```

- **link** owns admission, tokens, certificates, identity, end-to-end encryption, and its own reconnection/refresh.
- **channel** is one admitted, ordered, reliable duplex channel that keeps message boundaries.
- **`RutisApp`** still installs and unloads plugins, announces services and serves events; it receives no token, certificate or identity.
- **session** is the SDK's session on the channel; every connection is a new session and keeps no plugin instance or reference from the previous one.

## 2. Minimal example

### Swift

```swift
import Rutis

/// The app's own connection layer: admission happens here.
final class MyLink: RutisLink {
    let description = "my-link"

    func connect() async throws -> any RutisChannel {
        // Its own dial, admission and E2E; throw .refused or .retry on failure.
        let socket = try await MyTransport.connect()
        return MyChannel(socket, maxMessage: 16 << 20)
    }
}

let rutis = try RutisApp(
    plugins: [health, notify],
    link: MyLink(),
    id: "kim-iphone",
    maxTransfer: 256 << 20)
try await rutis.start()
// state: .connected; log: rutis: connected to my-link

await rutis.stop()
// log: rutis: stopped
```

`MyChannel` implements `RutisChannel`: `maxMessage`, `send`, `receive`, `close`. Messages are session frames; forward them unchanged, do not parse or modify them.

### Kotlin

```kotlin
import arcships.rutis.*

class MyLink : RutisLink {
    override val description = "my-link"

    override suspend fun connect(): RutisChannel {
        val socket = MyTransport.connect() // its own dial, admission and E2E
        return MyChannel(socket, maxMessage = 16 shl 20)
    }
}

val rutis = RutisApp(
    plugins = listOf(health, notify),
    link = MyLink(),
    id = "kim-pixel",
    maxTransfer = 256L shl 20,
)
rutis.start()
// state: Connected("my-link"); log: rutis: connected to my-link

rutis.stop()
// log: rutis: stopped
```

## 3. Channel rules

| Item | Rule |
| --- | --- |
| `maxMessage` | The most bytes one message on this channel takes; must be positive and fit this end's hello and one `chunk` frame. The SDK checks it before creating the session and installing plugins |
| `send` | One sender at a time; suspends under backpressure; preserves order; fails after close |
| `receive` | One receiver at a time; the next message, `nil` / `null` on a normal end, or an error; the SDK stops calling when its receive queue is full |
| `close` | Idempotent, callable from any task/thread; must wake a suspended `receive` |
| Cancellation | `stop()` cancels an in-flight `connect()`; the SDK closes a late channel; `CancellationError` / `CancellationException` mean a normal stop, not a retry |
| Threads | Swift's `RutisChannel` is `Sendable` and must not require the main thread; a Kotlin `suspend` implementation may switch dispatchers, and `close` may come from any thread |
| Lifetime | One channel belongs to one session; it must not be reused after the session ends; the next `connect()` returns a new channel |

The SDK's receive queue is bounded (64 messages); the send adapter has at most one message in flight. An app need not build an unbounded buffer.

## 4. Limits and errors

| Case | Result | Verbatim output / error |
| --- | --- | --- |
| `maxTransfer` is not positive | Construction fails, no connection | Swift: `RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`; Kotlin: `IllegalArgumentException("rutis: maxTransfer must be positive")` |
| `maxMessage` is not positive | Close the channel, stop, no retry | `rutis: channel maxMessage must be positive` |
| `maxMessage` cannot fit the greeting or one chunk frame | Close the channel, stop, no retry | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame` |
| The link refuses | Stop, no retry | `rutis: refused: <reason>; stopping`; state `stopped(reason)` |
| A retryable link failure | Retry with backoff | `rutis: cannot connect (<reason>); retrying in 0.5s` |
| The channel ends normally | Unload, retry with backoff | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| The channel's `receive` / `send` throws | Unload, retry with backoff | `rutis: connection lost (<reason>); retrying in 0.5s`; in-flight calls fail with `peer-gone` |
| The session handshake is incompatible | Stop, no retry | `rutis: refused: incompatible (<reason>); stopping` |
| One call or result exceeds `maxTransfer` | Only that call fails; the session goes on | Existing `bad-value`: `svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)` |
| `stop()` | Stop, no retry | `rutis: stopped` |

`<min>` is this end's real minimum and varies with the endpoint id, capabilities and implementation version; it is about 303 with the default capabilities and a one-character id, and a mobile SDK computes it from its own greeting.

## 5. 16 / 17 MiB

The defaults are `maxMessage` 16 MiB and `maxTransfer` 256 MiB:

- An encoded frame of at most `maxMessage` bytes is sent directly, including a frame exactly at the limit.
- A 16 MiB string plus its protocol envelope already exceeds a 16 MiB frame limit. When both peers declare `chunked`, they split oversized frames into chunks and reassemble the original frame before dispatch.
- The call runs once; the next call on the same connection still works.
- A call over `maxTransfer` fails only that call with `bad-value`; the session goes on.

The repository's interop tests (`CustomLinkInteropTest`, `CustomLinkInteropTests`) use a real Node peer. Swift checks a non-uniform 17 MiB echo followed by a small message on the same connection. Kotlin checks 16 MiB and 17 MiB echoes. Both require `count` to return 2.

## 6. Security boundary

- Admission, tokens, certificates, identity and E2E are all in `RutisLink`; the `RutisApp` custom-link constructor has none of them.
- `id` / `peer` are session handshake endpoint ids, not identity credentials; the link must ensure that the connection it admits may claim that id.
- A `RutisChannel` carries plaintext session frames; E2E is the link's business.
- `description` and a link/channel error's `reason` must contain no token, certificate, key, sensitive address part or plaintext; the SDK prints those strings unchanged.
- The SDK does not give the channel, link or credentials to plugins.

## 7. Relation to the built-in links

- The built-in `connect:` / `listen:` constructors are unchanged; a custom link is an optional third entry.
- Plugin authors see nothing new: services still mount as `<id>:<plugin>`, a lost connection still fails with `peer-gone`, and a reconnection is still a new session.
- Hosts have no new configuration: they see an ordinary session with a self-reported id.

## 8. References

- Design: [Custom channels in the mobile SDKs](../design-mobile-custom-channel-2026-11-29.en.md)
- Swift app guide: [swift-app.en.md](swift-app.en.md)
- Kotlin app guide: [kotlin-app.en.md](kotlin-app.en.md)
- Session protocol: [protocol-session.en.md](../protocol-session.en.md)
- 0.25 release notes: [0.25.0](../releases/0.25.0.en.md)

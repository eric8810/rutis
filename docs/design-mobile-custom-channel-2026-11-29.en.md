# Custom channels in the mobile SDKs

[中文](design-mobile-custom-channel-2026-11-29.md)

Status: final, implemented (0.25; Swift and Kotlin in #1415, #1416). Date: 2026-11-29.
Issue: [#1414](https://github.com/arcships/rutis/issues/1414), parent [#1412](https://github.com/arcships/rutis/issues/1412).

## 1. What it is like now

A mobile app connects through `RutisApp`: it dials or listens on the built-in WebSocket, then installs the plugins compiled into the app and announces their services. There is no entry for an app that wants its own connection layer (RCP, direct TCP, a private relay or transport) and its own credentials: `RutisApp` only takes `connect:` / `listen:` addresses and treats the token, certificates and identity as `RutisApp` parameters; the session `Channel` is `package` (Swift) or `internal` (Kotlin), and `Peer` / `PeerOptions` are not public.

The RCP mobile link in rutis-network (#46) can already establish an admitted, end-to-end encrypted, message-framed duplex connection; mounting it in a mobile host and calling the far end's services is still blocked on a public entry (rutis-network #42, #43). At the same time, the Swift and Kotlin sessions hard-code a 16 MiB per-message channel limit and take `max_transfer` only from the environment or an internal default; an app cannot declare the limit of its own transport.

The requirement: an app hands over an already admitted duplex channel; the SDK creates a session on it, installs plugins, and serves services and events; admission, tokens, certificates, identity and end-to-end encryption stay in the app's link; the session API never sees credentials.

## 2. Decisions

| # | Decision | Why |
| --- | --- | --- |
| D1 | Public `RutisChannel` (duplex message channel) and `RutisLink` (connector); do not make `Peer` / `PeerOptions` / the internal `Channel` public | `Peer` exposes `Value`, references, the wait graph and `Runtime`, freezing the whole session interior. What an app needs is "an admitted channel + a host entry". `RutisApp` is already the app's plugin-hosting entry; a custom link is just another connection mode. A public `Peer` for non-app hosts can be designed separately if that need appears |
| D2 | Add a custom-link constructor to `RutisApp`; it has no `token`, `trust` or `certificate` parameters | Admission, credentials, certificates, identity and E2E live in the `RutisLink` implementation. The SDK only receives an already admitted channel; it never stores, passes or logs a credential |
| D3 | `maxMessage` belongs to `RutisChannel`; `maxTransfer` belongs to the `RutisApp` custom-link configuration | The per-message limit is the transport's rule and only the link knows it; the session's total transfer budget is the app's choice, 256 MiB by default, with an explicit value overriding `RUTIS_MAX_TRANSFER` |
| D4 | Public channel methods are `async` / `suspend`; the SDK adapts them to the session's blocking reader/writer threads | RCP and modern mobile connection layers are asynchronous; the session still asks only for "one sender, one receiver, close from anywhere". The adapter is inside the SDK and does not impose the SDK's threading model on the app |
| D5 | Link failures split into `refused` (stop) and retryable (reuse the existing backoff); protocol failures after a channel exists are classified by the session itself | Only the link knows why admission failed. Protocol version, id and capability incompatibility stay with the session handshake, as with the built-in links and every other runtime |
| D6 | Add public API only; do not change the built-in `connect:` / `listen:` behavior; a 0.25 minor, with public API snapshots, R8 and reproducibility checks | A custom link is an optional extension point. Old apps, plugin API and session protocol 5 do not change |

**Dropped:** making `Peer` public. That would freeze `Endpoint`, `PeerOptions`, `Value` and `Runtime` into public contracts and let an app bypass `RutisApp`'s plugin installation and service announcement; it is not the entry #1412 needs.

**Dropped:** putting the token or certificates into the custom-link `RutisApp` constructor. They belong to the link; that would make the SDK their holder again and could not support link-owned credential refresh.

**Dropped:** publishing a built-in `Channel` implementation for apps to subclass. An app may use an actor, coroutines or its own threads; only the protocol/interface is public.

## 3. Public API

The names, parameter order, defaults and error types in this section are the frozen shape for #1415 and #1416; implementation may add docs, tests and internal adapters, but not change the shape.

### 3.1 Swift

```swift
/// One admitted, ordered, reliable duplex channel that keeps message
/// boundaries. Messages are session frames; an app must not modify or
/// reorder them.
public protocol RutisChannel: AnyObject, Sendable {
    /// The most bytes one message on this channel takes. The session's hello
    /// and every chunk frame must fit.
    var maxMessage: Int { get }

    /// Sends one message; suspends under backpressure. The SDK calls one
    /// send at a time.
    func send(_ message: [UInt8]) async throws

    /// The next message; nil when the far end ended normally. The SDK calls
    /// one receive at a time.
    func receive() async throws -> [UInt8]?

    /// Ends the channel; idempotent, callable from any task, wakes a
    /// suspended receive.
    func close()
}

/// The app's own connection layer: admission, credentials, certificates,
/// identity and E2E live here.
public protocol RutisLink: Sendable {
    /// A short name for status lines and state; no credentials, keys or
    /// plaintext. Defaults to "custom".
    var description: String { get }

    /// Establishes and hands over one admitted channel; called once per
    /// connection attempt. Throwing RutisLinkError.refused stops; any other
    /// error is retryable.
    func connect() async throws -> any RutisChannel
}

public extension RutisLink {
    var description: String { "custom" }
}

public enum RutisLinkError: Error, Sendable {
    /// Retrying cannot fix it: RutisApp stops with stopped(reason:).
    case refused(reason: String)
    /// Retryable: the SDK calls connect() again with the existing backoff.
    case retry(reason: String)
}

/// A close reason thrown from a channel's receive, so a link can give a
/// stable, credential-free reason.
public struct RutisChannelError: Error, Sendable {
    public let reason: String
    public init(_ reason: String) { self.reason = reason }
}

public extension RutisApp {
    /// Connects to rutis through the app's own link.
    /// - Parameters:
    ///   - maxTransfer: the session's reassembly/transfer cap; nil reads
    ///     RUTIS_MAX_TRANSFER, else 256 MiB.
    ///   - The others: as the built-in constructors.
    convenience init(
        plugins: [Rutis.Definition],
        configs: [String: any Encodable] = [:],
        link: any RutisLink,
        id: String,
        peer: String? = nil,
        maxTransfer: Int? = nil,
        shutdownTimeout: Double = 10,
        log: @escaping @Sendable (String) -> Void = RutisApp.standardError
    ) throws
}
```

`maxTransfer` is checked at construction: a non-positive value throws `RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")` and no connection is made. `id` and `peer` are checked as by the built-in constructors (their existing errors at `start()`).

### 3.2 Kotlin

```kotlin
/** One admitted, ordered, reliable duplex channel that keeps message boundaries. */
interface RutisChannel {
    /** The most bytes one message on this channel takes. */
    val maxMessage: Int

    /** Sends one message; suspends under backpressure. The SDK calls one send at a time. */
    suspend fun send(message: ByteArray)

    /** The next message; null when the far end ended normally. The SDK calls one receive at a time. */
    suspend fun receive(): ByteArray?

    /** Ends the channel; idempotent, callable from any thread, wakes a suspended receive. */
    fun close()
}

/** The app's own connection layer: admission, credentials, certificates, identity and E2E live here. */
interface RutisLink {
    /** A short name for status lines and state; no credentials, keys or plaintext. Defaults to "custom". */
    val description: String get() = "custom"

    /** Establishes and hands over one admitted channel; called once per connection attempt. */
    suspend fun connect(): RutisChannel
}

sealed class RutisLinkException(message: String) : Exception(message) {
    /** Retrying cannot fix it: RutisApp stops with Stopped(reason). */
    class Refused(val reason: String) : RutisLinkException(reason)
    /** Retryable: the SDK calls connect() again with the existing backoff. */
    class Retry(val reason: String) : RutisLinkException(reason)
}

/** A close reason thrown from a channel's receive, so a link can give a stable, credential-free reason. */
class RutisChannelException(val reason: String) : Exception(reason)

class RutisApp {
    /** Connects to rutis through the app's own link. A null maxTransfer reads RUTIS_MAX_TRANSFER, else 256 MiB. */
    constructor(
        plugins: List<Plugin>,
        configs: Map<String, Any?> = emptyMap(),
        link: RutisLink,
        id: String,
        peer: String? = null,
        maxTransfer: Long? = null,
        shutdownTimeout: Duration = 10.seconds,
        log: (String) -> Unit = { System.err.println("rutis: $it") },
    )
}
```

The Kotlin constructor throws `IllegalArgumentException("rutis: maxTransfer must be positive")` for a non-positive `maxTransfer` and makes no connection. `id` and `peer` are checked as by the existing constructors.

### 3.3 What is public, what is not

| Name | Swift | Kotlin | Meaning |
| --- | --- | --- | --- |
| `RutisChannel` | public protocol | public interface | duplex messages; implemented by the app |
| `RutisLink` | public protocol | public interface | admission and connection; implemented by the app |
| `RutisLinkError` / `RutisLinkException` | public enum | public sealed class | classification of `connect()` only |
| `RutisChannelError` / `RutisChannelException` | public struct | public class | stable `receive()` reason |
| `RutisApp` custom init | public | public | additive |
| `Peer`, `PeerOptions`, internal `Channel` | not public | not public | not promised in 0.25 |

## 4. Rules

### 4.1 The channel

- Messages are opaque bytes: the session's UTF-8 JSON frames. An app only forwards them; it must not parse, modify or reorder them. Empty messages may occur (session frames are never empty, but an implementation must not reject an empty byte array).
- `maxMessage` is fixed when read and does not change during a session. It must be positive and must fit:
  - the local session's hello frame; and
  - one `chunk` frame's metadata for its real `transfer`, `seq` and `last`, plus one base64 quartet (the same lower bound as #1411's `sessions.open`).
- The SDK checks `maxMessage` before installing any plugin. When it is not enough, the channel is closed and there is no retry; state becomes `stopped` and the log line is exactly:
  - `rutis: channel maxMessage must be positive`
  - `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame`
  `<min>` is this end's real minimum and varies with the endpoint id, capabilities and implementation version; it is about 303 with the default capabilities and a one-character id, and a mobile SDK computes it from its own greeting.
- `send` is called only by the SDK's writer thread/task, one at a time; it suspends until the channel takes the message, carrying backpressure into the session. An implementation preserves order and never silently drops or merges messages.
- `receive` is called only by the SDK's reader thread/task, one at a time; it suspends until the next message, a normal end (`nil`) or an error. The SDK's receive queue is bounded like `sessions.open` (64 messages); when it is full, the SDK stops calling `receive`, so an app need not build an unbounded buffer. The send adapter has at most one message in flight.
- `close` is idempotent and callable from any thread/task; it must wake a suspended `receive`. After `close`, `send` and `receive` end with an error and deliver no more messages.
- Cancellation: Swift's `CancellationError` and Kotlin's `CancellationException` during `stop()` or session end mean a normal stop, not a retryable link failure; other errors follow 4.4. `RutisLink.connect()` must honor the caller's task/coroutine cancellation: `stop()` cancels an in-flight connection, and the SDK closes a channel that arrives late.
- Threads/actors: Swift's `RutisChannel` is `Sendable` and must not require the main thread; a Kotlin implementation must be safe to call from the SDK's threads and may switch dispatchers in its `suspend` functions. The SDK does not require an actor or a single thread.
- One channel belongs to one session. It must not be reused after the session ends, normally or with an error; the next connection returns a new channel from `RutisLink.connect()`.

### 4.2 The link

- `connect()` is called once per connection attempt. It must wait until admission has finished; no business call may cross before it returns. Transport retries inside one `connect()` are the link's decision: it either returns a channel after admission or throws `Retry` for `RutisApp` to back off; the SDK does not add another retry loop inside `connect()`. After a channel ends, the SDK calls `connect()` again.
- `RutisLink` owns admission, the token, certificates, identity, E2E and its own reconnection/refresh logic; the SDK neither reads nor stores them. After `connect()` returns, the bytes on the channel are plaintext session frames.
- `RutisLinkError.refused` / `RutisLinkException.Refused` means retrying cannot fix it (revoked credential, identity not allowed, misconfiguration): `RutisApp` stops, does not retry, state is `stopped(reason)`.
- `RutisLinkError.retry` / `RutisLinkException.Retry`, and any other error thrown by the implementation, are retryable: `RutisApp` follows the built-in backoff (0.5 s doubling to 30 s; reset after a stable 60 s) and calls `connect()` again.
- `description` is used only in status lines and `RutisState.Connected`; it must contain no credentials and no sensitive part of an address. The default is `"custom"`. The SDK does not parse it.
- If `connect()` returns after `stop()` has finished, the SDK closes that late channel and creates no session.

### 4.3 `RutisApp` lifecycle

The same `start` / `stop` order as the built-in links:

1. `start()` checks the plugins, `id` and `maxTransfer`, sets state to `connecting`, and calls `link.connect()`.
2. `connect()` throws `Refused`: state `stopped(reason)`, log `rutis: refused: <reason>; stopping`, no more retries.
3. `connect()` throws another error: state `connecting(retrying: <reason>)`, log `rutis: cannot connect (<reason>); retrying in 0.5s`, retry with backoff.
4. A channel arrives: check `maxMessage`; when invalid, close it, state `stopped(reason)`, no retry.
5. Create the session, handshake, install the app's plugins in `plugins` order, announce services; state `connected`, log `rutis: connected to <description>`.
6. The channel ends (`receive` returns `nil` or throws), the session is replaced or the far end goes: unload plugins in reverse, withdraw services, then close the channel; state `connecting(retrying: <reason>)`, retry with backoff. Every reconnection is a **new session**; it does not keep the previous channel's plugin instances, references or state.
7. The session handshake refuses (protocol version, id or capabilities): state `stopped(reason)`, log `rutis: refused: incompatible (<reason>); stopping`, no retry, as with the built-in links.
8. `stop()`: cancel an in-flight `connect()`; when connected, unload plugins in reverse and withdraw services while the session still hears them, then close the channel; state `stopped`, log `rutis: stopped`, no retry. `start()` may follow.

`start()` / `stop()` ordering is the same as the built-in links: a `start()` during a stop waits for it; a `stop()` during a start undoes it, and no connection continues in the background.

### 4.4 Limits and error matrix

| Case | Result | Verbatim output / error |
| --- | --- | --- |
| `maxTransfer` is not positive | Construction fails, no connection | Swift: `RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")`; Kotlin: `IllegalArgumentException("rutis: maxTransfer must be positive")` |
| `maxTransfer` is nil and `RUTIS_MAX_TRANSFER` is invalid | The existing startup error | `RUTIS_MAX_TRANSFER "abc": expected a positive number of bytes` |
| `maxMessage` is not positive | Close the channel, stop, no retry | `rutis: channel maxMessage must be positive`; state `stopped(reason: "channel maxMessage must be positive")` |
| `maxMessage` cannot fit the greeting or one chunk frame | Close the channel, stop, no retry | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame` (`<min>` is this end's real minimum) |
| The link refuses | Stop, no retry | `rutis: refused: <reason>; stopping`; state `stopped(reason)` |
| A retryable link failure | Retry with backoff | `rutis: cannot connect (<reason>); retrying in 0.5s`; state `connecting(retrying: <reason>)` |
| The channel ends normally | Unload, retry with backoff | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| The channel's `receive` / `send` throws | Unload, retry with backoff | `rutis: connection lost (<reason>); retrying in 0.5s`; in-flight calls fail with `peer-gone` |
| The session handshake is incompatible | Stop, no retry | `rutis: refused: incompatible (<reason>); stopping` |
| One call or result exceeds `maxTransfer` | Only that call fails; the session goes on | Existing `bad-value`: `svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)` |
| A service call after the end | The call fails | `the host disconnected`, code `peer-gone` |
| `stop()` | Stop, no retry | `rutis: stopped` |

`maxMessage` is checked before plugins are installed; `maxTransfer` is checked at construction/start. Neither puts a credential into an error.

## 5. Security boundary

- Admission and identity are in `RutisLink`: the token, certificates, keys, E2E session, peer identity check, credential refresh and revocation are all done by the link. The `RutisApp` custom-link constructor has no such parameters; neither the session layer nor `RutisChannel` accepts them.
- `id` / `peer` are session handshake endpoint ids, not identity credentials. The SDK checks only their format; the link must ensure that the connection it admits may really claim that id (or bind the id to the identity inside the link). This matches the built-in links and nodes: the session does not verify ids.
- A `RutisChannel` carries plaintext session frames; E2E encryption is the link's business. If an app records or forwards channel bytes, it must meet the session data's confidentiality requirements itself; the SDK does not log message contents.
- Logs contain only `description`, the `reason` given by the link/channel, and the existing status lines. Implementations of `RutisLink` / `RutisChannelError` must not put tokens, certificates, keys, sensitive address parts or plaintext into `description` / `reason`; the SDK prints those strings as they are.
- `RutisApp` does not give the channel, link or credentials to plugins; plugins still see only the session, services and events.

## 6. What developers see

### 6.1 App developers (Swift)

```swift
final class RCPLink: RutisLink {
    let description = "rcp"
    private let endpoint: URL
    private let credentials: Credentials

    func connect() async throws -> any RutisChannel {
        // Its own admission, relay, E2E and refresh; throw .refused or .retry.
        let socket = try await RCP.connect(endpoint, credentials)
        return RCPChannel(socket, maxMessage: 16 << 20)
    }
}

let rutis = try RutisApp(
    plugins: [health, notify],
    link: RCPLink(endpoint: url, credentials: credentials),
    id: "kim-iphone")
try await rutis.start()
// state: .connected; log: rutis: connected to rcp
await rutis.stop()
// log: rutis: stopped
```

On success the app sees only `connected` / `stopped` and the existing plugin states; business code never needs `Peer`, `Channel` or a token.

On failure:

| Trigger | Output |
| --- | --- |
| The link refuses a credential | `rutis: refused: credentials revoked; stopping`; `state == .stopped(reason: "credentials revoked")` |
| The relay is temporarily unavailable | `rutis: cannot connect (relay unavailable); retrying in 0.5s`; `state == .connecting(retrying: "relay unavailable")` |
| The far end closes the channel | `rutis: connection lost (the host disconnected); retrying in 0.5s` |
| The channel declares too small a limit | `rutis: channel maxMessage 100 is too small: at least <min> bytes, the session's greeting and one chunk frame`; `state == .stopped(reason: ...)` |
| One call exceeds `maxTransfer` | `svc.take: argument 1 cannot be sent: the message would be 300000000 bytes, over the limit of 268435456 bytes (256 MiB)`, `code == "bad-value"`; the session goes on |

### 6.2 App developers (Kotlin / Android)

```kotlin
class RcpLink(
    private val endpoint: Url,
    private val credentials: Credentials,
) : RutisLink {
    override val description = "rcp"

    override suspend fun connect(): RutisChannel {
        val socket = Rcp.connect(endpoint, credentials) // its own admission, relay, E2E
        return RcpChannel(socket, maxMessage = 16 shl 20)
    }
}

val rutis = RutisApp(
    plugins = listOf(health, notify),
    link = RcpLink(url, credentials),
    id = "kim-pixel",
)
rutis.start()
// state: Connected("rcp"); log: rutis: connected to rcp
rutis.stop()
// log: rutis: stopped
```

Failure lines are the same as Swift; in Kotlin a non-positive `maxTransfer` throws `IllegalArgumentException("rutis: maxTransfer must be positive")` at construction, and an invalid `maxMessage` sets `state` to `Stopped(...)` and prints the same line.

### 6.3 Link implementers

- Implement `RutisLink.connect()`: perform admission, credentials, certificates, identity and E2E, and return a `RutisChannel` only after admission; classify failures as `Refused` or other errors.
- Implement `RutisChannel`: `maxMessage` is the real per-message limit; `send` / `receive` each have one caller and preserve order with backpressure; `close` is idempotent and wakes `receive`. Do not block the main thread, swallow errors, or put credentials into `reason`.
- Close reasons: `receive` throws `RutisChannelError` / `RutisChannelException` and the SDK uses its `reason`; any other error uses its `description`. A normal end returns `nil`.
- The Swift and Kotlin RCP adapters implement these two protocols/interfaces; RCP's own reconnection, encryption and message framing do not enter the SDK.

### 6.4 Plugin authors and hosts

- Plugin authors see no new API: services and events still mount as `<far id>:<plugin>`, a lost connection still fails with `peer-gone`, and a reconnection is still a new session.
- Hosts have no new configuration: they see an ordinary session with a self-reported id; whether the app uses RCP or a custom link is irrelevant to the host. The host still receives no app token or certificate.

**Concepts to learn:** app developers learn `RutisChannel`, `RutisLink`, `maxMessage` and `maxTransfer`; plugin authors learn nothing new.

## 7. Compatibility, semver and checks

- Additive only: `RutisChannel`, `RutisLink`, `RutisLinkError` / `RutisLinkException`, `RutisChannelError` / `RutisChannelException`, and the `RutisApp` custom-link constructor. The built-in `connect:` / `listen:` constructors and existing `RutisApp` behavior are unchanged; plugin API, session protocol 5 and `rutis.json` are unchanged.
- 0.25 is a minor: the new names are additive; nothing is removed, renamed or given a new meaning. The 0.25 release notes list them as additive, with no migration.
- Public API snapshots:
  - Swift `swift/rutis/public-api.txt` gains the protocols, enums and constructor in #1415;
  - Kotlin `kotlin/rutis/rutis/api/jvm/rutis.api` and `api/android/rutis.api` gain the interfaces/classes/constructor descriptors in #1416;
  - CI's `public-api`, Kotlin `apiDump`/`apiCheck` write the snapshot before the change, and review reads every added line.
- R8/minify: the new types use no reflection and no serialization names; Kotlin `suspend` methods generate a `Continuation` parameter, and R8 keeps public methods; Swift protocols/enums are visible to clients. If consumer rules are needed, keep only the public API, not implementations. #1415/#1416 each add a minified release build/run check.
- SDK reproducibility: no new native/FFI dependency and no new external package; Swift Package and Gradle inputs are unchanged, and the existing reproducibility scripts apply.
- No `PLUGIN_API` bump, no protocol 6, no change to the shape of `Endpoint` / `Peer`.

## 8. Implementation

| Issue | Content | Done when |
| --- | --- | --- |
| #1415 Swift | `RutisChannel`, `RutisLink`, error types, `RutisApp` custom init, internal async→blocking adapter, `maxMessage`/`maxTransfer` wired into `Peer`, real chunk metadata sizing | Public API snapshot; R8/minify; fake-link unit tests; one service call over a real RCP link |
| #1416 Kotlin | As above, plus Kotlin/Android API snapshots and R8 | As above |
| #1417 interop | Swift/Kotlin custom link ↔ TS/Go services; Swift echoes 17 MiB then a small message, Kotlin echoes 16 and 17 MiB; slow consumer, cancellation, disconnect, version mismatch, remote errors; the next call on the same connection | Interop matrix and error classification green |
| #1418 docs | App guide, RCP example, migration boundary, release checks | Bilingual docs and runnable examples |

This issue (#1414) only freezes the API and lifecycle; Swift and Kotlin implementation starts in #1415 and #1416.

## 9. Explicitly not done

- Do not make `Peer` / `PeerOptions` / the internal `Channel` public; 0.25 promises no session-level public API.
- Do not add a built-in transport; RCP, TCP, Bluetooth and the rest are the app's own links.
- Do not accept tokens, certificates, identity or E2E keys in the session layer.
- Do not change the behavior, defaults or error classification of the built-in `connect:` / `listen:`.
- Do not define an app identity protocol, credential storage, pairing or revocation; those belong to the link / a management service.
- Do not put background handling, keep-alive or push wake-up into `RutisApp`.

import Foundation

/// One admitted, ordered, reliable duplex channel that keeps message
/// boundaries. Messages are session frames: an app only forwards them.
///
/// The SDK calls `send` from one writer thread at a time and `receive` from
/// one reader thread at a time; `close` may come from any task. The
/// implementation suspends under backpressure and must not require the main
/// thread.
public protocol RutisChannel: AnyObject, Sendable {
    /// The most bytes one message on this channel takes; at least the
    /// session greeting and one chunk frame.
    var maxMessage: Int { get }

    /// Sends one message; suspends under backpressure.
    func send(_ message: [UInt8]) async throws

    /// The next message; nil when the far end ended normally.
    func receive() async throws -> [UInt8]?

    /// Ends the channel; idempotent, wakes a suspended `receive`.
    func close()
}

/// The app's own connection layer: admission, credentials, certificates,
/// identity and end-to-end encryption live here. The SDK only receives an
/// already admitted channel.
public protocol RutisLink: Sendable {
    /// A short name for status lines and state; no credentials, keys or
    /// plaintext.
    var description: String { get }

    /// Establishes and hands over one admitted channel; called once per
    /// connection attempt.
    func connect() async throws -> any RutisChannel
}

public extension RutisLink {
    var description: String { "custom" }
}

/// How `RutisLink.connect()` failed, for `RutisApp`'s retry rules.
public enum RutisLinkError: Error, Sendable {
    /// Retrying cannot fix it: the app stops with this reason.
    case refused(reason: String)

    /// A retryable failure: the app backs off and calls `connect()` again.
    case retry(reason: String)
}

/// A close reason thrown from `RutisChannel.receive`, without credentials.
public struct RutisChannelError: Error, Sendable {
    public let reason: String
    public init(_ reason: String) { self.reason = reason }
}

/// The session's blocking view of an app's `RutisChannel`: the session's
/// reader and writer threads call `receive` and `send`, each one at a time,
/// and wait for the suspending implementation. Backpressure is the
/// channel's own: no queue is added here.
package final class LinkChannel: Channel, @unchecked Sendable {
    private let channel: any RutisChannel

    package init(_ channel: any RutisChannel) {
        self.channel = channel
    }

    package func send(_ message: [UInt8]) throws {
        try bridge { [channel] in try await channel.send(message) }
    }

    package func receive() throws -> [UInt8]? {
        try bridge { [channel] in try await channel.receive() }
    }

    package func close() {
        channel.close()
    }

    private func bridge<T>(_ body: @escaping @Sendable () async throws -> T) throws -> T {
        let result = AsyncResult<T>()
        Task.detached {
            do { result.finish(.success(try await body())) } catch { result.finish(.failure(error)) }
        }
        return try result.wait()
    }
}

/// A blocking wait for one async result, from a session thread.
private final class AsyncResult<T>: @unchecked Sendable {
    private let lock = Lock()
    private var result: Result<T, Error>?
    private let done = DispatchSemaphore(value: 0)

    func finish(_ result: Result<T, Error>) {
        lock.withLock { self.result = result }
        done.signal()
    }

    func wait() throws -> T {
        done.wait()
        return try lock.withLock { result! }.get()
    }
}

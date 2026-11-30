// `dial:ws://…` / `dial:wss://…`: the runtime connects out to a rutis
// access point and stays connected, by the rules every runtime follows
// (docs/design-remote-runtime-dial-2026-10-14.md §六; Go's dial.go):
//
// A failure is retryable (backoff from 0.5 s, doubling up to 30 s, ± 20 %,
// reset by a session that lasted 60 s), an authentication failure (again
// every 30 s: 401 / 403 at the upgrade, a server certificate this side
// refuses, the access point rejecting this id with close code 4003 after
// the hello, or greeting as another endpoint), or incompatible (stop, exit
// status 1: 400 / 404 / 405 / 426 at the upgrade, another session
// protocol, a greeting this side cannot speak). Every session is new: its
// rows go when it ends. SIGTERM and Ctrl-C unload the rows, close, and end
// with status 0. The connection is URLSession's WebSocket task (design
// §17.3 #12): the status of a refused upgrade is its response's.
#if canImport(Network)
import Foundation
import Security

/// What a failed dial or an ended session means for retrying.
enum DialFailure: String {
    case retryable
    case authRejected = "auth-rejected"
    case incompatible
}

struct DialError: Error, CustomStringConvertible {
    let failure: DialFailure
    let reason: String
    var description: String { reason }
}

/// Reconnection: rutis-bridge's `Retry` defaults.
struct Retry {
    var initial = 0.5
    var max = 30.0
    var jitter = 0.2
    var stable = 60.0
    var rejected = 30.0
    var handshake = 10.0

    /// The defaults, unless tests shorten them
    /// (`RUTIS_RETRY=<initial ms>,<max ms>,<stable ms>,<rejected ms>`).
    init(_ configured: String? = ProcessInfo.processInfo.environment["RUTIS_RETRY"]) {
        guard let configured else { return }
        let parts = configured.split(separator: ",").map { Int($0.trimmingCharacters(in: .whitespaces)) }
        guard parts.count == 4, parts.allSatisfy({ ($0 ?? -1) >= 0 }) else { return }
        let ms = parts.map { Double($0!) / 1000 }
        (initial, max, stable, rejected) = (ms[0], ms[1], ms[2], ms[3])
    }
}

/// Exponential backoff with jitter.
struct Backoff {
    let retry: Retry
    private(set) var next: Double
    var random: () -> Double = { Double.random(in: 0..<1) }

    init(_ retry: Retry) {
        self.retry = retry
        next = retry.initial
    }

    mutating func reset() { next = retry.initial }

    /// The next wait: the current step ± jitter; the step doubles up to the
    /// maximum.
    mutating func wait() -> Double {
        let base = next
        next = Swift.min(next * 2, retry.max)
        return base * (1 + retry.jitter * (2 * random() - 1))
    }
}

/// `wait` for a state line: 0.5s, 1s, 30s.
func stateSeconds(_ wait: Double) -> String {
    let tenths = (wait * 10).rounded() / 10
    return tenths == tenths.rounded() ? "\(Int(tenths))s" : "\(tenths)s"
}

/// The host of `spec`, an access point to dial: an error unless it is a
/// ws:// or wss:// address; a non-loopback one needs wss://.
func dialHost(_ spec: String) throws -> String {
    guard let url = URLComponents(string: spec), let scheme = url.scheme, scheme == "ws" || scheme == "wss",
          var host = url.host, !host.isEmpty
    else {
        throw ChannelError("\(spec) is not a ws:// or wss:// address")
    }
    if host.hasPrefix("["), host.hasSuffix("]") { host = String(host.dropFirst().dropLast()) }
    if scheme == "ws", !isLoopback(host) { throw ChannelError("\(spec): a non-loopback address needs wss://") }
    return host
}

func isLoopback(_ host: String) -> Bool {
    if host == "localhost" || host == "::1" { return true }
    let parts = host.split(separator: ".")
    return parts.count == 4 && parts[0] == "127" && parts.allSatisfy { UInt8($0) != nil }
}

/// The CA certificates in the PEM file `path` (RUTIS_CA).
func caCertificates(_ path: String) throws -> [SecCertificate] {
    guard let text = try? String(contentsOfFile: path, encoding: .utf8) else {
        throw ChannelError("RUTIS_CA \(path): cannot read it")
    }
    var certificates: [SecCertificate] = []
    var rest = Substring(text)
    while let begin = rest.range(of: "-----BEGIN CERTIFICATE-----"),
          let end = rest.range(of: "-----END CERTIFICATE-----", range: begin.upperBound..<rest.endIndex)
    {
        let body = rest[begin.upperBound..<end.lowerBound].filter { !$0.isWhitespace }
        if let data = Data(base64Encoded: String(body)), let certificate = SecCertificateCreateWithData(nil, data as CFData) {
            certificates.append(certificate)
        }
        rest = rest[end.upperBound...]
    }
    guard !certificates.isEmpty else { throw ChannelError("RUTIS_CA \(path): no PEM certificate in it") }
    return certificates
}

/// A dialed WebSocket: URLSession's task as the session's channel.
///
/// `@unchecked Sendable`: `task`, `session`, `host`, `anchors` and
/// `closeCode` are fixed at init; `lock` guards `pending` and `untrusted`,
/// which the task's delegate callbacks (on URLSession's queue) and the
/// reading thread both touch. The heartbeat is a `Sendable` timer, and the
/// optional socket observer keeps its state under one lock.
final class DialedSocket: NSObject, Channel, URLSessionWebSocketDelegate, @unchecked Sendable {
    /// What dialed sockets hold that their `close()` lets go: URLSessions
    /// not yet invalidated (each holds its socket as its delegate) and
    /// heartbeat timers running. A stopped app leaves none (#542).
    final class Live: Sendable {
        private struct State {
            var sessions: Set<UUID> = []
            var heartbeats: Set<UUID> = []
            var waiters: [UUID: CheckedContinuation<Void, Never>] = [:]
            var quiet: Bool { sessions.isEmpty && heartbeats.isEmpty }
        }
        private let state = Locked(State())

        var remaining: String { state.read { "URLSessions \($0.sessions), heartbeats \($0.heartbeats)" } }

        /// Reserve the session before scheduling the dial. Even a dial that
        /// loses the race with stop before it starts belongs to this app.
        func dialing() -> Activity {
            let id = UUID()
            state.withLock { _ = $0.sessions.insert(id) }
            return Activity(id: id, live: self)
        }

        func waitUntilQuiet() async {
            let id = UUID()
            await withTaskCancellationHandler {
                await withCheckedContinuation { continuation in
                    let now = state.withLock { state in
                        if state.quiet || Task.isCancelled { return true }
                        state.waiters[id] = continuation
                        return false
                    }
                    if now { continuation.resume() }
                }
            } onCancel: {
                state.withLock { $0.waiters.removeValue(forKey: id) }?.resume()
            }
        }

        private func stopped(_ id: UUID, in field: WritableKeyPath<State, Set<UUID>>) {
            let waiters = state.withLock { state -> [CheckedContinuation<Void, Never>] in
                state[keyPath: field].remove(id)
                guard state.quiet else { return [] }
                defer { state.waiters.removeAll() }
                return Array(state.waiters.values)
            }
            for waiter in waiters { waiter.resume() }
        }

        struct Activity: Sendable {
            let id: UUID
            let live: Live
            func invalidated() { live.stopped(id, in: \.sessions) }
            func heartbeatStarted() { live.state.withLock { _ = $0.heartbeats.insert(id) } }
            func heartbeatStopped() { live.stopped(id, in: \.heartbeats) }
        }
    }

    private let activity: Live.Activity?
    private let lock = Lock()
    private var session: URLSession!
    private var task: URLSessionWebSocketTask!
    private let host: String
    private let anchors: [SecCertificate]
    private var opened: CheckedContinuation<Void, Error>?
    private var untrusted = false
    private var shut = false
    private var lastSeen = Date()
    private var heart: DispatchSourceTimer?
    /// The code of the far end's close frame, once it closed with one.
    private var farCode: Int?
    private var farReason = ""

    private init(host: String, anchors: [SecCertificate], activity: Live.Activity?) {
        self.activity = activity
        self.host = host
        self.anchors = anchors
    }

    /// Dials the access point at `spec`, presenting `token` and speaking
    /// `protocol`; a failure is a `DialError`, classified by its status or
    /// type, never its text.
    static func dial(_ spec: String, protocol protocolName: String, token: String, anchors: [SecCertificate],
                     timeout: Double, activity: Live.Activity? = nil) async throws -> DialedSocket
    {
        let host: String
        do {
            host = try dialHost(spec)
        } catch {
            activity?.invalidated()
            throw DialError(failure: .incompatible, reason: "\(error)")
        }
        let socket = DialedSocket(host: host, anchors: anchors, activity: activity)
        let configuration = URLSessionConfiguration.ephemeral
        configuration.timeoutIntervalForRequest = timeout
        socket.session = URLSession(configuration: configuration, delegate: socket, delegateQueue: nil)
        var request = URLRequest(url: URL(string: spec)!, timeoutInterval: timeout)
        if !token.isEmpty { request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization") }
        request.setValue(protocolName, forHTTPHeaderField: "Sec-WebSocket-Protocol")
        let task = socket.session.webSocketTask(with: request)
        task.maximumMessageSize = maxMessage
        socket.task = task
        do {
            try await withTaskCancellationHandler {
                try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
                    socket.lock.withLock { socket.opened = continuation }
                    task.resume()
                }
            } onCancel: {
                task.cancel()
                socket.close("dial cancelled")
            }
        } catch {
            socket.session.invalidateAndCancel()
            throw error
        }
        socket.startHeartbeat()
        return socket
    }

    func urlSession(_: URLSession, webSocketTask _: URLSessionWebSocketTask, didOpenWithProtocol chosen: String?) {
        let continuation = lock.withLock { () -> CheckedContinuation<Void, Error>? in
            defer { opened = nil }
            return opened
        }
        let protocolName = task.originalRequest?.value(forHTTPHeaderField: "Sec-WebSocket-Protocol") ?? ""
        if chosen == protocolName {
            continuation?.resume()
            return
        }
        task.cancel(with: .protocolError, reason: Data("no session protocol".utf8))
        let said = chosen.map { "the access point chose the protocol \"\($0)\", which this process does not speak" }
            ?? "the access point chose no protocol: it speaks none this process speaks"
        continuation?.resume(throwing: DialError(failure: .incompatible, reason: "\(host): \(said)"))
    }

    /// The session let go of its delegate, this socket.
    func urlSession(_: URLSession, didBecomeInvalidWithError _: Error?) {
        activity?.invalidated()
    }

    func urlSession(_: URLSession, webSocketTask _: URLSessionWebSocketTask, didCloseWith code: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        lock.withLock {
            farCode = code.rawValue
            farReason = reason.map { String(decoding: $0, as: UTF8.self) } ?? ""
        }
    }

    func urlSession(_: URLSession, task completed: URLSessionTask, didCompleteWithError error: Error?) {
        let continuation = lock.withLock { () -> CheckedContinuation<Void, Error>? in
            defer { opened = nil }
            return opened
        }
        guard let continuation else { return }
        continuation.resume(throwing: classify(completed, error))
    }

    /// Why the upgrade failed, for retrying.
    private func classify(_ task: URLSessionTask, _ error: Error?) -> DialError {
        if let response = task.response as? HTTPURLResponse, response.statusCode != 101 {
            let reason = "\(host): upgrade refused with \(response.statusCode)"
            switch response.statusCode {
            case 401, 403: return DialError(failure: .authRejected, reason: reason)
            case 400, 404, 405, 426: return DialError(failure: .incompatible, reason: reason)
            default: return DialError(failure: .retryable, reason: reason)
            }
        }
        let nsError = error as NSError?
        let certificate = [NSURLErrorServerCertificateUntrusted, NSURLErrorServerCertificateHasBadDate,
                           NSURLErrorServerCertificateHasUnknownRoot, NSURLErrorServerCertificateNotYetValid,
                           NSURLErrorSecureConnectionFailed]
        if lock.withLock({ untrusted }) || (nsError.map { $0.domain == NSURLErrorDomain && certificate.contains($0.code) && $0.code != NSURLErrorSecureConnectionFailed } ?? false) {
            return DialError(failure: .authRejected, reason: "\(host): TLS: the access point's certificate is not trusted")
        }
        return DialError(failure: .retryable, reason: "\(host): \(nsError?.localizedDescription ?? "the connection failed")")
    }

    /// RUTIS_CA: trusted besides the system's roots.
    func urlSession(_: URLSession, didReceive challenge: URLAuthenticationChallenge,
                    completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void)
    {
        guard challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = challenge.protectionSpace.serverTrust
        else {
            return completionHandler(.performDefaultHandling, nil)
        }
        if !anchors.isEmpty {
            SecTrustSetAnchorCertificates(trust, anchors as CFArray)
            SecTrustSetAnchorCertificatesOnly(trust, false)
        }
        if SecTrustEvaluateWithError(trust, nil) {
            completionHandler(.useCredential, URLCredential(trust: trust))
        } else {
            lock.withLock { untrusted = true }
            completionHandler(.cancelAuthenticationChallenge, nil)
        }
    }

    private func startHeartbeat() {
        let (ping, timeout) = heartbeat()
        // A socket closed before its heartbeat started (the dial was
        // cancelled as it returned) gets none. Made and resumed under the
        // lock, so `close()` sees it: a timer let go unresumed would trap.
        lock.withLock {
            if shut { return }
            let timer = DispatchSource.makeTimerSource(queue: .global())
            timer.schedule(deadline: .now() + ping, repeating: ping)
            timer.setEventHandler { [weak self] in
                guard let self else { return }
                if Date().timeIntervalSince(lock.withLock { self.lastSeen }) > timeout {
                    close("the far end stopped answering")
                    return
                }
                task.sendPing { [weak self] error in
                    if error == nil { self?.lock.withLock { self?.lastSeen = Date() } }
                }
            }
            heart = timer
            activity?.heartbeatStarted()
            timer.resume()
        }
    }

    /// The far end's close code, once it closed with one.
    var closeCode: Int? { lock.withLock { farCode } }

    func send(_ message: [UInt8]) throws {
        if message.count > maxMessage {
            close("message too big")
            throw ChannelError("message of \(message.count) bytes exceeds the limit of \(maxMessage)")
        }
        guard let text = String(data: Data(message), encoding: .utf8) else { throw ChannelError("a message is not UTF-8") }
        let done = DispatchSemaphore(value: 0)
        let failure = ErrorBox()
        task.send(.string(text)) { error in
            if let error { failure.set(ChannelError("\(error.localizedDescription)")) }
            done.signal()
        }
        if done.wait(timeout: .now() + 60) == .timedOut { throw ChannelError("the far end stopped reading") }
        if let error = failure.get() { throw error }
    }

    func receive() throws -> [UInt8]? {
        let done = DispatchSemaphore(value: 0)
        let result = SentBox<URLSessionWebSocketTask.Message>()
        task.receive { received in
            result.set(received)
            done.signal()
        }
        done.wait()
        lock.withLock { lastSeen = Date() }
        switch try result.get() {
        case let .success(.string(text)):
            return Array(text.utf8)
        case .success(.data):
            close("binary messages are reserved for a binary encoding", code: .unsupportedData)
            throw ChannelError("received a binary message")
        case .success:
            throw ChannelError("an unknown message")
        case let .failure(error):
            if lock.withLock({ shut }) { return nil }
            // The far end's close frame says why, when it sent one.
            let (code, reason) = lock.withLock { (farCode ?? task.closeCode.rawValue, farReason) }
            let said = reason.isEmpty ? (task.closeReason.map { String(decoding: $0, as: UTF8.self) } ?? "") : reason
            switch code {
            case CloseCode.normal, CloseCode.goingAway: return nil
            case CloseCode.replaced: throw ChannelError("replaced by a new connection")
            case CloseCode.rejected: throw ChannelError("rejected: \(said)")
            case 0: throw ChannelError(error.localizedDescription)
            default: throw ChannelError("closed (\(code)): \(said)")
            }
        }
    }

    func close() { close("") }

    func close(_ reason: String, code: URLSessionWebSocketTask.CloseCode = .goingAway) {
        let first: Bool = lock.withLock {
            if shut { return false }
            shut = true
            return true
        }
        guard first else { return }
        if let heart = lock.withLock({ heart }) {
            heart.cancel()
            activity?.heartbeatStopped()
        }
        task.cancel(with: code, reason: Data(reason.utf8.prefix(123)))
        session.finishTasksAndInvalidate()
    }
}

/// Becomes true once, when the runtime is told to stop; tasks wait for it.
///
/// `Sendable` without an escape hatch: the flag and the waiters are one
/// `Locked` state.
final class StopSignal: Sendable {
    private struct State {
        var stopped = false
        var waiters: [UUID: CheckedContinuation<Void, Never>] = [:]
    }

    private let state = Locked(State())

    var isStopped: Bool { state.read { $0.stopped } }

    func stop() {
        let waiting: [CheckedContinuation<Void, Never>] = state.withLock { state in
            guard !state.stopped else { return [] }
            state.stopped = true
            defer { state.waiters = [:] }
            return Array(state.waiters.values)
        }
        for waiter in waiting { waiter.resume() }
    }

    /// Returns once stopped, or once the waiting Task is cancelled.
    func wait() async {
        let id = UUID()
        await withTaskCancellationHandler {
            await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                let now = state.withLock { state -> Bool in
                    if state.stopped || Task.isCancelled { return true }
                    state.waiters[id] = continuation
                    return false
                }
                if now { continuation.resume() }
            }
        } onCancel: {
            state.withLock { $0.waiters.removeValue(forKey: id) }?.resume()
        }
    }

    /// The first of `operation` and the stop: nil when the stop came first.
    /// The loser is cancelled, and not waited for. A result `operation`
    /// still returns after the stop won goes to `discard` (a dialed socket
    /// is closed there), since nobody else will see it.
    func race<T: Sendable>(_ operation: @escaping @Sendable () async throws -> T,
                           discard: @escaping @Sendable (T) -> Void = { _ in }) async throws -> T?
    {
        let decided = Locked(false)
        func first() -> Bool {
            decided.withLock { done in
                defer { done = true }
                return !done
            }
        }
        return try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<T?, Error>) in
            let other = Locked<Task<Void, Never>?>(nil)
            let work = Task {
                let result: Result<T, Error>
                do { result = .success(try await operation()) } catch { result = .failure(error) }
                guard first() else {
                    if case let .success(value) = result { discard(value) }
                    return
                }
                other.withLock { $0 }?.cancel()
                continuation.resume(with: result.map { Optional($0) })
            }
            let stopped = Task {
                await self.wait()
                guard !Task.isCancelled, first() else { return }
                work.cancel()
                continuation.resume(returning: nil)
            }
            other.withLock { $0 = stopped }
            if decided.read({ $0 }) { stopped.cancel() }
        }
    }
}

/// SIGTERM and Ctrl-C stop `stop`.
func onTermination(_ stop: StopSignal) -> [DispatchSourceSignal] {
    [SIGTERM, SIGINT].map { number in
        signal(number, SIG_IGN)
        let source = DispatchSource.makeSignalSource(signal: number, queue: .global())
        source.setEventHandler { stop.stop() }
        source.resume()
        return source
    }
}

/// What a session's end means for retrying: the access point rejecting
/// this id (4003), or greeting as another endpoint, is an authentication
/// failure; a greeting this side cannot speak is incompatible; anything
/// else, being replaced (4002) too, is retryable.
func sessionFailure(_ error: Error, closeCode: Int?) -> DialFailure {
    if closeCode == CloseCode.rejected { return .authRejected }
    if let ended = error as? SessionEnded {
        switch ended.kind {
        case .incompatible, .refused: return .incompatible
        case .mismatch: return .authRejected
        default: break
        }
    }
    return .retryable
}
#endif

// An app hosting plugins (design §7): the plugins are compiled into the
// app, which installs them, each with its configuration, once connected,
// and announces the services they provide to rutis
// (docs/design-remote-session-2026-10-28.md §2.6, decision 2); the app only
// starts and stops the connection. `RutisApp` dials out to rutis
// (recommended) or listens for rutis to dial in, by the rules every runtime
// follows (dialing: docs/design-remote-runtime-dial-2026-10-14.md §六;
// listening: design §6.1). A binary's `dial:` and `listen:` channels run on
// it too, their settings read from the environment instead (Serve.swift):
// that is a runtime, whose plugins rutis runs by its rows.
#if canImport(Network)
import Foundation
import Network
import Observation
import Security

/// Plugins compiled into an app, installed while connected to rutis.
///
/// ```swift
/// let rutis = RutisApp(
///     plugins: [health, device],
///     configs: ["device": DeviceConfig(installation: id)],
///     connect: "wss://rutis.example.com:7443/rutis",
///     id: "kim-iphone",
///     token: secrets.rutisToken)
/// try await rutis.start()   // connects; then installs the plugins, in order
/// await rutis.stop()        // every plugin cleans up, latest first; then it disconnects
/// ```
///
/// Once connected it offers rutis the `services` family and installs its
/// plugins in order, each with its configuration (`configs`, by plugin
/// name; without one, its schema's defaults) once every service it injects
/// is there (its own plugins' or rutis's); the services they provide reach
/// rutis, as `<id>:<plugin>`, once rutis offers `services`. While started
/// it reconnects by itself whenever the connection is lost, until `stop()`;
/// every connection is new: the plugins clean up when it is lost, latest
/// first, and are installed again on the next. `state` says where it is, for the app to show: nothing here acts
/// on it, nor on the app going to the background (the app's business).
///
/// `@unchecked Sendable`: `lock` guards every mutable field below it
/// (`current`, `watchers`, `run`, `latest`, `tail`, `stops`, `boundListen`);
/// every access is inside `lock` and no section awaits. The stored
/// configuration (`plugins`, `configs`, `mode`, `id`, `peer`, `token`,
/// `project`, `settings`, `heartbeatTiming`) is `let` after `init`; the
/// observation registrar is `Sendable`.
public final class RutisApp: Observable, @unchecked Sendable {
    /// Where the connection is.
    public enum State: Equatable, Sendable, CustomStringConvertible {
        /// Not started, stopped, or stopped by itself: `reason` says why
        /// then (rutis is incompatible, and retrying cannot fix that).
        case stopped(reason: String?)
        /// Dialing rutis, or waiting before dialing again; listening, rutis
        /// not connected.
        case connecting
        /// Connected: the plugins are installed, and rutis uses them.
        case connected

        public var description: String {
            switch self {
            case .stopped(reason: nil): return "stopped"
            case let .stopped(reason: reason?): return "stopped (\(reason))"
            case .connecting: return "connecting"
            case .connected: return "connected"
            }
        }
    }

    enum Mode {
        case dial(String, trust: [SecCertificate])
        case listen(String, identity: @Sendable () throws -> sec_identity_t)
        case link(any RutisLink, maxTransfer: Int?)
    }

    /// How a run of the connection ended.
    enum Ending {
        /// `stop()`.
        case stopped
        /// rutis is incompatible: stopped by itself.
        case refused(String)
        /// Stopped, but the cleanups did not finish in time.
        case failed(Error)
    }

    /// A started connection.
    ///
    /// `@unchecked Sendable`: `task`, `wake` and `ending` are only read and
    /// written under `RutisApp.lock` (`begin`, `end`, `ended`), after the
    /// run was published there; `stop` is a `Sendable` `StopSignal`.
    final class Run: @unchecked Sendable {
        let stop = StopSignal()
        var task: Task<Ending, Never>?
        /// Wakes the listening loop, to see the stop.
        var wake: (() -> Void)?
        /// Its body returned (`lock`): it is publishing its last state.
        var ending = false
    }

    let plugins: [Rutis.Definition]
    /// An app's configurations of its plugins, by name: it installs them
    /// itself. Nil for a runtime binary (`dial:`, `listen:`), whose plugins
    /// rutis's rows run.
    let configs: [String: any Encodable]?
    var installs: Bool { configs != nil }
    private let dialedSockets: DialedSocket.Live?
    let mode: Mode
    let id: String
    let peer: String?
    let token: String
    let project: String
    let settings: Events.Settings
    /// The heartbeat of connections it accepts; nil: the environment's
    /// (tests shorten it).
    let heartbeatTiming: (ping: Double, timeout: Double)?

    private let lock = Lock()
    private let registrar = ObservationRegistrar()
    private var current: State = .stopped(reason: nil)
    private var watchers: [UUID: AsyncStream<State>.Continuation] = [:]
    /// The run going on, and the latest one (going on or ended).
    private var run: Run?
    private var latest: Run?
    /// The last `start()` or `stop()` called: each runs once the ones
    /// called before it are done.
    private var tail: Task<Void, Never>?
    /// How many times `stop()` was called: a start that sees it change
    /// while it waited or ran was stopped, and starts nothing.
    private var stops = 0
    /// A listening address with port 0: the address it bound first. Every
    /// later start (and a rebind after the listener failed) binds it again,
    /// so that the address rutis dials stays the same, as a device's does.
    private var boundListen: String?

    /// Dials the rutis access point at `connect` (`wss://…`; `ws://` only
    /// on loopback) as `id` (lower-case letters, digits and `-`), presenting
    /// `token`.
    ///
    /// - Parameters:
    ///   - plugins: the plugins it installs once connected, in order.
    ///   - configs: the configurations of plugins, by plugin name: values
    ///     of their configuration types (`Encodable`); a plugin without one
    ///     gets its schema's defaults.
    ///   - peer: the id rutis greets with; when given, another one is refused.
    ///   - trust: CA certificates trusted besides the system's.
    ///   - shutdownTimeout: how long the plugins' cleanups may take, in
    ///     seconds, once the connection ends.
    ///   - log: where the connection's and the plugins' lines go (stderr).
    public convenience init(plugins: [Rutis.Definition], configs: [String: any Encodable] = [:], connect: String, id: String,
                            token: String,
                            peer: String? = nil, trust: [SecCertificate] = [], shutdownTimeout: Double = 10,
                            log: @escaping @Sendable (String) -> Void = RutisApp.standardError)
    {
        self.init(plugins: plugins, configs: configs, mode: .dial(connect, trust: trust), id: id, peer: peer, token: token,
                  project: Bundle.main.bundlePath,
                  settings: Events.Settings(log: log, shutdownTimeout: shutdownTimeout))
    }

    /// Listens on `listen` (`wss://0.0.0.0:7443/rutis`; `ws://` only on
    /// loopback) for rutis to dial in as `id`, presenting `token`; one
    /// connection at a time, a newer one taking over. For a device at a
    /// fixed address: dialing out is the usual way.
    ///
    /// - Parameters:
    ///   - certificate: the TLS identity of a `wss://` address.
    ///   - The others: as dialing.
    public convenience init(plugins: [Rutis.Definition], configs: [String: any Encodable] = [:], listen: String, id: String,
                            token: String,
                            certificate: SecIdentity? = nil, peer: String? = nil, shutdownTimeout: Double = 10,
                            log: @escaping @Sendable (String) -> Void = RutisApp.standardError)
    {
        // A SecIdentity is a CF object: immutable after creation, but not
        // `Sendable`; `Immutable` carries it into the closure.
        let certificate = Immutable(certificate)
        let identity: @Sendable () throws -> sec_identity_t = {
            guard let certificate = certificate.value, let identity = sec_identity_create(certificate) else {
                throw ChannelError("\(listen): wss needs a certificate (RutisApp's certificate:)")
            }
            return identity
        }
        self.init(plugins: plugins, configs: configs, mode: .listen(listen, identity: identity), id: id, peer: peer, token: token,
                  project: Bundle.main.bundlePath,
                  settings: Events.Settings(log: log, shutdownTimeout: shutdownTimeout))
    }

    /// Connects through the app's own `link`. Admission, credentials,
    /// certificates and identity stay in the link; `maxTransfer` is the
    /// session's reassembly/transfer cap, nil reading `RUTIS_MAX_TRANSFER`
    /// or 256 MiB.
    public convenience init(plugins: [Rutis.Definition], configs: [String: any Encodable] = [:],
                            link: any RutisLink, id: String, peer: String? = nil, maxTransfer: Int? = nil,
                            shutdownTimeout: Double = 10,
                            log: @escaping @Sendable (String) -> Void = RutisApp.standardError) throws
    {
        if let maxTransfer, maxTransfer <= 0 {
            throw RutisError(name: "Error", message: "maxTransfer must be positive", code: "bad-argument")
        }
        self.init(plugins: plugins, configs: configs, mode: .link(link, maxTransfer: maxTransfer), id: id, peer: peer,
                  token: "", project: Bundle.main.bundlePath,
                  settings: Events.Settings(log: log, shutdownTimeout: shutdownTimeout))
    }

    init(plugins: [Rutis.Definition], configs: [String: any Encodable]?, mode: Mode, id: String, peer: String?, token: String,
         project: String, settings: Events.Settings, heartbeat: (ping: Double, timeout: Double)? = nil,
         dialedSockets: DialedSocket.Live? = nil)
    {
        self.plugins = plugins
        self.configs = configs
        self.dialedSockets = dialedSockets
        self.mode = mode
        self.id = id
        self.peer = peer
        self.token = token
        self.project = project
        self.settings = settings
        heartbeatTiming = heartbeat
    }

    /// Writes `line` on stderr: the default `log`.
    @Sendable public static func standardError(_ line: String) {
        Events.standardError(line)
    }

    // ── State ────────────────────────────────────────────────────────

    /// Where the connection is: observable (`@Observable`'s observation,
    /// SwiftUI), and as `states`.
    public var state: State {
        registrar.access(self, keyPath: \.state)
        return lock.withLock { current }
    }

    /// The state now, then every change, until the stream is dropped.
    public var states: AsyncStream<State> {
        AsyncStream { continuation in
            let key = UUID()
            lock.withLock {
                watchers[key] = continuation
                continuation.yield(current)
            }
            continuation.onTermination = { [weak self] _ in
                guard let self else { return }
                _ = lock.withLock { self.watchers.removeValue(forKey: key) }
            }
        }
    }

    private func publish(_ state: State) {
        guard lock.withLock({ current != state }) else { return }
        registrar.withMutation(of: self, keyPath: \.state) {
            lock.withLock {
                current = state
                for watcher in watchers.values { watcher.yield(state) }
            }
        }
    }

    private func say(_ line: String) { settings.log("rutis: \(line)") }

    // ── Start, stop ──────────────────────────────────────────────────

    /// Starts serving the plugins: dialing rutis, or listening for it.
    /// Returns once dialing has started or the address is bound, and
    /// throws what retrying cannot fix (an invalid id or address, no
    /// certificate for `wss://`, an address taken); a connection that
    /// fails is retried, as `state` shows. Nothing when started already.
    ///
    /// `start()` and `stop()` take effect in the order they are called: a
    /// start called while a stop is under way starts once it is done, and a
    /// stop called while a start is under way undoes it.
    public func start() async throws {
        let stopsBefore = lock.withLock { stops }
        try await inOrder { [self] in try await begin(unlessStoppedSince: stopsBefore) }
    }

    /// Stops: every plugin cleans up (latest first, rutis still connected
    /// to hear it), then the connection closes, and nothing reconnects.
    /// Returns once done; `start()` may follow.
    public func stop() async {
        _ = await stopped()
    }

    /// Stops; how the run ended (nil: not started).
    func stopped() async -> Ending? {
        lock.withLock { stops += 1 }
        return try? await inOrder { [self] in await end() }
    }

    /// Runs `operation` once every `start()` and `stop()` called before
    /// has returned.
    private func inOrder<T: Sendable>(_ operation: @escaping @Sendable () async throws -> T) async throws -> T {
        let task: Task<T, Error> = lock.withLock {
            let previous = tail
            let task = Task.detached { () async throws -> T in
                await previous?.value
                return try await operation()
            }
            tail = Task.detached { _ = try? await task.value }
            return task
        }
        return try await task.value
    }

    private func begin(unlessStoppedSince stopsBefore: Int) async throws {
        if let current = lock.withLock({ run }) {
            // Ended by itself, and still saying so: started once it did.
            guard lock.withLock({ current.ending }) else { return }
            _ = await current.task?.value
        }
        if lock.withLock({ stops != stopsBefore }) { return }
        try Rutis.check(plugins)
        let installing = try configured()
        guard validEndpointID(id) else {
            throw RutisError(name: "Error", message: "invalid endpoint id \(id): use lower-case letters, digits and -")
        }
        let started = Run()
        let body: @Sendable () async -> Ending
        var undo: () -> Void = {}
        switch mode {
        case let .dial(spec, trust):
            do {
                _ = try dialHost(spec)
            } catch {
                throw RutisError(name: "Error", message: "\(error)")
            }
            // `[SecCertificate]` is not `Sendable`: the list is made once
            // here and read by the connection's task.
            let anchors = Immutable(spec.hasPrefix("wss:") ? trust : [])
            body = { [self] in await dial(spec, anchors: anchors, installing, stop: started.stop) }
        case let .link(link, maxTransfer):
            body = { [self] in
                await custom(link, maxTransfer: maxTransfer, installing, stop: started.stop)
            }
        case let .listen(spec, identity):
            let (events, continuation) = AsyncStream<ListenEvent>.makeStream()
            let bind: @Sendable () throws -> WebSocketListener = { [token] in
                let address = self.lock.withLock { self.boundListen } ?? spec
                let listener = try WebSocketListener(address, protocol: "rutis.\(endpointProtocol)", token: token, identity: identity,
                                                     timing: self.heartbeatTiming)
                let failing = ObjectIdentifier(listener)
                let bound = try listener.start(failed: { error in continuation.yield(.failed(failing, error)) }) { socket in
                    continuation.yield(.accepted(socket))
                }
                if listener.address.port == 0 { self.lock.withLock { self.boundListen = bound } }
                // The address with the port bound: what rutis dials (`:0`
                // asks for a free port).
                self.say("listening on \(bound)")
                return listener
            }
            let listener = try bind()
            started.wake = { continuation.yield(.stop) }
            undo = {
                listener.stop()
                continuation.finish()
            }
            body = { [self] in await listen(listener, bind, events, continuation, installing, stop: started.stop) }
        }
        // A stop called meanwhile: this start is undone.
        let committed: Bool = lock.withLock {
            guard stops == stopsBefore else { return false }
            run = started
            latest = started
            return true
        }
        guard committed else { return undo() }
        publish(.connecting)
        lock.withLock {
            started.task = Task.detached { [self] in
                let ending = await body()
                lock.withLock { started.ending = true }
                // Its last state, before a start may follow and say its own.
                if case let .refused(reason) = ending {
                    publish(.stopped(reason: reason))
                } else {
                    publish(.stopped(reason: nil))
                }
                lock.withLock { if run === started { run = nil } }
                return ending
            }
        }
    }

    /// Stops the run going on, if any; how it ended.
    private func end() async -> Ending? {
        guard let started = lock.withLock({ run }) else { return nil }
        started.stop.stop()
        started.wake?()
        return await started.task?.value
    }

    /// Waits for the latest run to end by itself or be stopped; how it
    /// ended (nil: never started).
    func ended() async -> Ending? {
        guard let started = lock.withLock({ latest }) else { return nil }
        return await started.task?.value
    }

    // ── Dialing ──────────────────────────────────────────────────────

    /// Dials `spec` and stays connected, by the rules, until stopped or
    /// refused as incompatible.
    private func dial(_ spec: String, anchors: Immutable<[SecCertificate]>,
                      _ installing: [(definition: Rutis.Definition, config: Value)],
                      stop: StopSignal) async -> Ending
    {
        let endpoint = Endpoint(local: id, expected: peer, declare: ["runtime"])
        let retry = Retry()
        var backoff = Backoff(retry)
        let address = "\(spec) as \(id)"
        let protocolName = "rutis.\(endpointProtocol)"
        while true {
            var failure = DialFailure.retryable
            var reason = ""
            var lost = "cannot connect"
            publish(.connecting)
            do {
                let activity = dialedSockets?.dialing()
                guard let socket = try await stop.race({ [token] in
                    try await DialedSocket.dial(spec, protocol: protocolName, token: token, anchors: anchors.value,
                                                timeout: retry.handshake, activity: activity)
                }, discard: { $0.close("stopped") }) else { return .stopped }
                let started: (Peer, Runtime)
                do {
                    started = try Rutis.startSession(channel: socket, project: project, served, endpoint: endpoint,
                                                     settings: settings)
                } catch {
                    socket.close("starting the session failed")
                    throw error
                }
                let (peer, runtime) = started
                let session = ControllerSession(peer: peer, runtime: runtime, socket: socket)
                // The greeting, within the handshake's time.
                let late = StopSignal()
                DispatchQueue.global().asyncAfter(deadline: .now() + retry.handshake) { late.stop() }
                let greeted = try await stop.race({ () -> Bool in
                    try await late.race({ await peer.ready(); return true }) ?? false
                })
                guard let greeted else { return await Self.stop(session) }
                if !greeted {
                    peer.close(ChannelError("the access point did not greet in time"))
                    socket.close("no greeting")
                } else if peer.error == nil {
                    say("connected to \(address)")
                    publish(.connected)
                    install(runtime, installing)
                    let since = Date()
                    guard try await stop.race({ await peer.closed(); return true }) != nil else {
                        return await Self.stop(session)
                    }
                    if Date().timeIntervalSince(since) >= retry.stable { backoff.reset() }
                }
                await peer.closed()
                publish(.connecting)
                let ended = peer.error ?? ChannelError("the host disconnected")
                (failure, reason, lost) = (sessionFailure(ended, closeCode: socket.closeCode), "\(ended)", "connection lost")
                if let refused = session.refused { failure = .incompatible; reason = refused.reason }
                await session.end()
            } catch let error as DialError {
                (failure, reason) = (error.failure, error.reason)
            } catch {
                reason = "\(error)"
            }
            let wait: Double
            switch failure {
            case .incompatible:
                say("\(Refused(reason: reason))")
                return .refused(reason)
            case .authRejected:
                wait = retry.rejected
                say("refused: auth-rejected (\(reason)); retrying in \(stateSeconds(wait))")
            case .retryable:
                wait = backoff.wait()
                say("\(lost) (\(reason)); retrying in \(stateSeconds(wait))")
            }
            let slept: Bool?? = try? await stop.race { try await Task.sleep(nanoseconds: UInt64(wait * 1e9)); return true }
            guard slept == .some(.some(true)) else { return .stopped }
        }
    }

    /// Connects through the app's own link and stays connected, by the
    /// rules, until stopped or refused.
    private func custom(_ link: any RutisLink, maxTransfer: Int?,
                        _ installing: [(definition: Rutis.Definition, config: Value)],
                        stop: StopSignal) async -> Ending
    {
        let endpoint = Endpoint(local: id, expected: peer, declare: ["runtime"])
        let retry = Retry()
        var backoff = Backoff(retry)
        let address = link.description
        let implementation = [("name", Rutis.Advanced.implementation), ("version", Rutis.Advanced.sdkVersion)]
        while true {
            var failure = DialFailure.retryable
            var reason = ""
            var lost = "cannot connect"
            publish(.connecting)
            do {
                guard let channel = try await stop.race({ try await link.connect() }, discard: { $0.close() }) else {
                    return .stopped
                }
                let limit = channel.maxMessage
                let minimum = max(
                    helloSize(endpoint: endpoint, implementation: implementation, capabilities: runtimeCapabilities),
                    chunkMinMessageLimit(transfer: "\(endpoint.local):1"))
                if limit <= 0 {
                    channel.close()
                    say("channel maxMessage must be positive")
                    return .refused("channel maxMessage must be positive")
                }
                if limit < minimum {
                    channel.close()
                    let line = "channel maxMessage \(limit) is too small: at least \(minimum) bytes, the session's greeting and one chunk frame"
                    say(line)
                    return .refused(line)
                }
                let socket = LinkChannel(channel)
                let started: (Peer, Runtime)
                do {
                    started = try Rutis.startSession(channel: socket, project: project, served, endpoint: endpoint,
                                                     settings: settings, maxMessage: limit, maxTransfer: maxTransfer)
                } catch {
                    socket.close()
                    throw error
                }
                let (peer, runtime) = started
                let session = ControllerSession(peer: peer, runtime: runtime, socket: socket)
                let late = StopSignal()
                DispatchQueue.global().asyncAfter(deadline: .now() + retry.handshake) { late.stop() }
                let greeted = try await stop.race({ () -> Bool in
                    try await late.race({ await peer.ready(); return true }) ?? false
                })
                guard let greeted else { return await Self.stop(session) }
                if !greeted {
                    peer.close(ChannelError("the access point did not greet in time"))
                    socket.close()
                } else if peer.error == nil {
                    say("connected to \(address)")
                    publish(.connected)
                    install(runtime, installing)
                    let since = Date()
                    guard try await stop.race({ await peer.closed(); return true }) != nil else {
                        return await Self.stop(session)
                    }
                    if Date().timeIntervalSince(since) >= retry.stable { backoff.reset() }
                }
                await peer.closed()
                publish(.connecting)
                let ended = peer.error ?? ChannelError("the host disconnected")
                (failure, reason, lost) = (sessionFailure(ended, closeCode: 0), "\(ended)", "connection lost")
                if let refused = session.refused { failure = .incompatible; reason = refused.reason }
                await session.end()
            } catch let error as RutisLinkError {
                switch error {
                case let .refused(why):
                    say("refused: \(why); stopping")
                    return .refused(why)
                case let .retry(why):
                    reason = why
                }
            } catch {
                reason = "\(error)"
            }
            let wait: Double
            switch failure {
            case .incompatible:
                say("\(Refused(reason: reason))")
                return .refused(reason)
            case .authRejected:
                wait = retry.rejected
                say("refused: auth-rejected (\(reason)); retrying in \(stateSeconds(wait))")
            case .retryable:
                wait = backoff.wait()
                say("\(lost) (\(reason)); retrying in \(stateSeconds(wait))")
            }
            let slept: Bool?? = try? await stop.race { try await Task.sleep(nanoseconds: UInt64(wait * 1e9)); return true }
            guard slept == .some(.some(true)) else { return .stopped }
        }
    }

    /// The plugins rows of rutis's may run: a runtime binary's; none of
    /// an app's, which installs them itself.
    private var served: [Rutis.Definition] { installs ? [] : plugins }

    /// An app's plugins installed on a session rutis greeted, in order; a
    /// stop or a lost connection unloads them, latest first.
    private func install(_ runtime: Runtime, _ installing: [(definition: Rutis.Definition, config: Value)]) {
        guard installs else { return }
        runtime.install(installing)
    }

    /// The plugins with their configurations, encoded; a configuration of
    /// no plugin, or one that cannot be encoded, is an error.
    private func configured() throws -> [(definition: Rutis.Definition, config: Value)] {
        let configs = configs ?? [:]
        let names = Set(plugins.map(\.name))
        if let stray = configs.keys.sorted().first(where: { !names.contains($0) }) {
            throw RutisError(name: "Error", message: "configs names \(stray), which is not one of the plugins: \(names.sorted().joined(separator: ", "))")
        }
        return try plugins.map { plugin in
            guard let config = configs[plugin.name] else { return (plugin, .undefined) }
            do {
                return (plugin, try ValueCodec.encodeAny(config))
            } catch {
                throw RutisError(name: "Error", message: "the configuration of \(plugin.name) cannot be encoded: \(error)")
            }
        }
    }

    /// Stops `session` for good: its rows go while rutis still hears.
    private static func stop(_ session: ControllerSession) async -> Ending {
        do {
            try await session.stop()
            return .stopped
        } catch {
            return .failed(error)
        }
    }

    // ── Listening ────────────────────────────────────────────────────

    /// Serves one controller at a time on `first`, until stopped or a
    /// controller is refused (an old host). A listener that fails (the
    /// network went away, …) is bound again by `bind`, with backoff; the
    /// session going on, if any, stays.
    private func listen(_ first: WebSocketListener, _ bind: @escaping () throws -> WebSocketListener,
                        _ events: AsyncStream<ListenEvent>, _ continuation: AsyncStream<ListenEvent>.Continuation,
                        _ installing: [(definition: Rutis.Definition, config: Value)], stop: StopSignal) async -> Ending
    {
        let endpoint = Endpoint(local: id, expected: peer, declare: ["runtime"])
        let retry = Retry()
        var backoff = Backoff(retry)
        var listener: WebSocketListener? = first
        defer {
            listener?.stop()
            continuation.finish()
        }
        if stop.isStopped { return .stopped }
        var current: (id: Int, session: ControllerSession)?
        var next = 0
        func failed(_ error: Error) {
            listener?.stop()
            listener = nil
            let wait = backoff.wait()
            say("listening failed (\(error)); listening again in \(stateSeconds(wait))")
            DispatchQueue.global().asyncAfter(deadline: .now() + wait) { continuation.yield(.rebind) }
        }
        for await event in events {
            switch event {
            case .stop:
                guard let (_, session) = current else { return .stopped }
                return await Self.stop(session)
            case let .accepted(socket):
                if stop.isStopped {
                    socket.closeWith(CloseCode.goingAway, "the runtime stopped")
                    continue
                }
                if let (_, session) = current {
                    (session.socket as? WebSocket)?.closeWith(CloseCode.replaced, "replaced by a new connection")
                    await session.end()
                    current = nil
                    publish(.connecting)
                }
                do {
                    let (peer, runtime) = try Rutis.startSession(channel: socket, project: project, served, endpoint: endpoint,
                                                                 settings: settings)
                    // The session's hello went out: from here silence counts,
                    // not from the accept (#1182).
                    socket.startHeartbeat()
                    next += 1
                    let id = next
                    current = (id, ControllerSession(peer: peer, runtime: runtime, socket: socket))
                    let handshake = retry.handshake
                    Task {
                        // Connected once rutis greeted, within the
                        // handshake's time, as dialing.
                        let late = StopSignal()
                        DispatchQueue.global().asyncAfter(deadline: .now() + handshake) { late.stop() }
                        let greeted = try? await late.race { await peer.ready(); return true }
                        if greeted == nil {
                            peer.close(ChannelError("rutis did not greet in time"))
                            socket.closeWith(CloseCode.goingAway, "no greeting")
                        } else if peer.error == nil {
                            continuation.yield(.greeted(id))
                            self.install(runtime, installing)
                        }
                        await peer.closed()
                        continuation.yield(.closed(id))
                    }
                } catch {
                    socket.closeWith(CloseCode.goingAway, "\(error)")
                }
            case let .greeted(id):
                guard let (currentID, _) = current, currentID == id, !stop.isStopped else { continue }
                backoff.reset()
                publish(.connected)
            case let .closed(id):
                guard let (currentID, session) = current, currentID == id else { continue }
                await session.end()
                current = nil
                publish(.connecting)
                if let refused = session.refused {
                    say("\(refused)")
                    return .refused(refused.reason)
                }
            case let .failed(failing, error):
                guard let bound = listener, ObjectIdentifier(bound) == failing else { continue }
                failed(error)
            case .rebind:
                guard !stop.isStopped, listener == nil else { continue }
                do {
                    listener = try bind()
                } catch {
                    failed(error)
                }
            }
        }
        return .stopped
    }
}

enum ListenEvent {
    case accepted(WebSocket)
    /// The session of that number: rutis greeted, or it closed.
    case greeted(Int)
    case closed(Int)
    /// That listener failed after it was bound; and the time to bind again.
    case failed(ObjectIdentifier, Error)
    case rebind
    case stop
}
#endif

// The app's own link: a channel over the test's in-process pair (#1415).
import Foundation
@testable import Rutis

private final class TestChannel: RutisChannel, @unchecked Sendable {
    private let channel: Channel
    let maxMessage: Int

    init(_ channel: Channel, maxMessage: Int = 16 << 20) {
        self.channel = channel
        self.maxMessage = maxMessage
    }

    func send(_ message: [UInt8]) async throws { try channel.send(message) }
    func receive() async throws -> [UInt8]? { try channel.receive() }
    func close() { channel.close() }
}

private struct TestLink: RutisLink {
    let channel: RutisChannel
    let description = "test"
    func connect() async throws -> any RutisChannel { channel }
}

private final class RefusingLink: RutisLink, @unchecked Sendable {
    func connect() async throws -> any RutisChannel {
        throw RutisLinkError.refused(reason: "credentials revoked")
    }
}

private final class HangingLink: RutisLink, @unchecked Sendable {
    let started = Event()
    func connect() async throws -> any RutisChannel {
        started.fire()
        try await Task.sleep(nanoseconds: 30_000_000_000)
        throw RutisLinkError.retry(reason: "unreachable")
    }
}

private func waitFor(_ state: @escaping @Sendable () -> RutisApp.State, timeout: Double = 5) async throws {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if state() != .connecting { return }
        try await Task.sleep(nanoseconds: 10_000_000)
    }
    throw Required(description: "the app stayed connecting")
}

private func waitForStopped(_ app: RutisApp, timeout: Double = 5) async throws -> String? {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if case let .stopped(reason) = app.state { return reason }
        try await Task.sleep(nanoseconds: 10_000_000)
    }
    throw Required(description: "the app did not stop")
}

struct CustomLinkTests {
    func aCustomLinkConnectsAndStops() async throws {
        let (ours, theirs) = try Channels.pair()
        var options = PeerOptions(endpoint: Endpoint(local: "main", expected: "pad"))
        options.host = true
        let host = try Peer(channel: theirs, options: options)
        try host.start()
        let app = try RutisApp(
            plugins: [Rutis.define(Plugin(name: "nothing") { _ in })],
            link: TestLink(channel: TestChannel(ours)),
            id: "pad",
            log: { _ in })
        try await app.start()
        try await waitFor { app.state }
        if case .connected = app.state {} else { throw Required(description: "not connected: \(app.state)") }
        await app.stop()
        host.close()
    }

    func aRefusedLinkStopsWithItsReason() async throws {
        let app = try RutisApp(
            plugins: [Rutis.define(Plugin(name: "nothing") { _ in })],
            link: RefusingLink(),
            id: "pad",
            log: { _ in })
        try await app.start()
        let reason = try await waitForStopped(app)
        expect(reason == "credentials revoked", "reason: \(String(describing: reason))")
    }

    func stoppingCancelsAConnectInProgress() async throws {
        let link = HangingLink()
        let app = try RutisApp(
            plugins: [Rutis.define(Plugin(name: "nothing") { _ in })],
            link: link,
            id: "pad",
            log: { _ in })
        try await app.start()
        await link.started.wait()
        await app.stop()
        _ = try await waitForStopped(app)
    }
}

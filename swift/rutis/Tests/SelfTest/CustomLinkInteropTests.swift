// A real Node host on the far end of the Swift app's custom link (#1417):
// the host calls the app's echo service with 17 MiB then a small message and checks both
// values byte for byte, then asks how many calls ran.
import Foundation
#if canImport(Darwin)
import Darwin
#elseif canImport(Glibc)
import Glibc
#endif
@testable import Rutis

@RutisService
final class EchoService: @unchecked Sendable {
    private let lock = NSLock()
    private var calls = 0

    func echo(_ value: String) -> String {
        lock.withLock { calls += 1 }
        return value
    }

    func count() -> Int { lock.withLock { calls } }
}

private func nodePath() -> String? {
    for directory in (ProcessInfo.processInfo.environment["PATH"] ?? "").split(separator: ":") {
        let candidate = String(directory) + "/node"
        if FileManager.default.isExecutableFile(atPath: candidate) { return candidate }
    }
    return nil
}

private func socketError(_ what: String) -> ChannelError {
    ChannelError("\(what): \(String(cString: strerror(errno)))")
}

private func listenUnix(_ path: String) throws -> Int32 {
    #if canImport(Darwin)
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    #else
    let fd = socket(AF_UNIX, Int32(SOCK_STREAM.rawValue), 0)
    #endif
    guard fd >= 0 else { throw socketError("socket") }
    unlink(path)
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8)
    guard bytes.count < MemoryLayout.size(ofValue: address.sun_path) else {
        close(fd)
        throw ChannelError("socket path too long: \(path)")
    }
    withUnsafeMutableBytes(of: &address.sun_path) { raw in
        raw.copyBytes(from: bytes)
        raw[bytes.count] = 0
    }
    #if canImport(Darwin)
    address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
    #endif
    let bound = withUnsafePointer(to: &address) { pointer in
        pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
        }
    }
    guard bound == 0 else {
        let error = socketError("bind \(path)")
        close(fd)
        throw error
    }
    guard listen(fd, 1) == 0 else {
        let error = socketError("listen \(path)")
        close(fd)
        throw error
    }
    return fd
}

private func acceptUnix(_ fd: Int32, seconds: Int32 = 20) throws -> Int32 {
    var ready = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
    guard poll(&ready, 1, seconds * 1000) > 0 else { throw ChannelError("the Node host did not connect") }
    let client = accept(fd, nil, nil)
    guard client >= 0 else { throw socketError("accept") }
    return client
}

private final class Output: @unchecked Sendable {
    private let lock = NSLock()
    private var data = Data()
    private let finished = Event()

    private func hasDone(_ text: String) -> Bool {
        text.components(separatedBy: "\n").dropLast().contains("done")
    }

    func add(_ chunk: Data) {
        let ended = lock.withLock {
            data.append(chunk)
            return chunk.isEmpty || hasDone(String(decoding: data, as: UTF8.self))
        }
        if ended { finished.fire() }
    }

    func waitForDone(seconds: Double = 120) async throws -> String {
        _ = await finished.wait(seconds: seconds)
        let text = lock.withLock { String(decoding: data, as: UTF8.self) }
        guard hasDone(text) else { throw Required(description: "the Node host did not say done: \(text)") }
        return text
    }
}

struct CustomLinkInteropTests {
    func aNodeHostEchoes17MiBThenASmallMessage() async throws {
        guard let node = nodePath() else { return }
        let repo = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent() // SelfTest
            .deletingLastPathComponent() // Tests
            .deletingLastPathComponent() // rutis
            .deletingLastPathComponent() // swift
            .deletingLastPathComponent() // the repository
        let fixture = repo.appendingPathComponent("kotlin/rutis/rutis/src/jvmTest/fixtures/custom-link-host.mjs")
        guard FileManager.default.fileExists(atPath: fixture.path) else { throw Required(description: "missing Node fixture: \(fixture.path)") }
        let socket = "/tmp/rutis-custom-\(getpid())-\(UUID().uuidString.prefix(8)).sock"
        let listener = try listenUnix(socket)
        defer {
            close(listener)
            unlink(socket)
        }
        let process = Process()
        let output = Output()
        let pipe = Pipe()
        process.executableURL = URL(fileURLWithPath: node)
        process.arguments = [fixture.path, socket, "large-then-small"]
        process.standardOutput = pipe
        process.standardError = pipe
        try process.run()
        defer {
            if process.isRunning { process.terminate() }
            process.waitUntilExit()
        }
        let reading = pipe.fileHandleForReading
        let reader = Thread {
            while true {
                let chunk = reading.availableData
                output.add(chunk)
                if chunk.isEmpty { break }
            }
        }
        reader.start()

        let channel = TestChannel(LineChannel(fd: try acceptUnix(listener)))
        let echo = EchoService()
        let plugin = Rutis.define(Plugin(name: "echo") { ctx in
            ctx.provide("echo", echo)
        })
        let app = try RutisApp(
            plugins: [plugin],
            link: BigLink(channel: channel),
            id: "pad",
            log: { _ in })
        try await app.start()
        defer { Task { await app.stop() } }
        let text = try await output.waitForDone()
        expect(text.components(separatedBy: "\n").contains("small:ok"), "the small echo: \(text)")
        expect(text.contains("echo17:"), "the 17 MiB echo: \(text)")
        expect(text.components(separatedBy: "\n").contains("count:2"), "one call each: \(text)")
    }
}

private struct BigLink: RutisLink {
    let channel: any RutisChannel
    let description = "node"
    func connect() async throws -> any RutisChannel { channel }
}

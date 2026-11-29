package arcships.rutis

import arcships.rutis.internal.peer.Channel
import arcships.rutis.internal.peer.LocalChannels
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import java.io.ByteArrayOutputStream
import java.io.File
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.channels.ServerSocketChannel
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.CompletableFuture
import java.util.concurrent.TimeUnit
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/** A real Node host on the far end of the Kotlin app's own channel. */
class CustomLinkInteropTest {
    @RutisService
    class Greeting {
        fun say(): String = "hello from Kotlin"
    }

    @RutisService
    class Echo {
        private var calls = 0

        fun echo(value: String): String {
            calls += 1
            return value
        }

        fun count(): Int = calls
    }

    private class TestChannel(private val channel: Channel) : RutisChannel {
        override val maxMessage = 16 * 1024 * 1024
        override suspend fun send(message: ByteArray) = withContext(Dispatchers.IO) { channel.send(message) }
        override suspend fun receive(): ByteArray? = withContext(Dispatchers.IO) { channel.recv() }
        override fun close() = channel.close("closed")
    }

    @Test
    fun aNodeHostCarries16And17MiBBothWays() {
        val root = repoRoot()
        val fixture = root?.resolve("kotlin/rutis/rutis/src/jvmTest/fixtures/custom-link-host.mjs")
        val node = onPath("node")
        if (fixture == null || !Files.isRegularFile(fixture) || node == null) return

        val dir = Files.createTempDirectory(Path.of("/tmp"), "rutis-custom-link-big-")
        val socket = dir.resolve("s")
        val server = ServerSocketChannel.open(StandardProtocolFamily.UNIX)
        server.bind(UnixDomainSocketAddress.of(socket))
        var process: Process? = null
        var app: RutisApp? = null
        val output = ByteArrayOutputStream()
        try {
            process = ProcessBuilder(node.toString(), fixture.toString(), socket.toString())
                .directory(root.toFile())
                .redirectErrorStream(true)
                .start()
            val running = process
            Thread { runCatching { running.inputStream.copyTo(output) } }.apply { isDaemon = true }.start()
            val accepted = CompletableFuture.supplyAsync { server.accept() }.get(10, TimeUnit.SECONDS)
            val channel = TestChannel(LocalChannels.of(accepted))
            val greeting = Rutis.define<Rutis.NoConfig>(name = "greeting") { ctx, _ ->
                ctx.provide("greeting", Greeting())
            }
            val echo = Rutis.define<Rutis.NoConfig>(name = "echo") { ctx, _ ->
                ctx.provide("echo", Echo())
            }
            app = RutisApp(
                plugins = listOf(greeting, echo),
                link = object : RutisLink {
                    override val description = "node"
                    override suspend fun connect(): RutisChannel = channel
                },
                id = "pad",
                log = {},
            ).also { it.start() }

            runBlocking { withTimeout(10_000) { app.state.first { it is RutisState.Connected } } }
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30)
            while (System.nanoTime() < deadline && !output.toString(Charsets.UTF_8).contains("done")) {
                Thread.sleep(20)
            }
            val text = output.toString(Charsets.UTF_8)
            assertTrue(text.contains("echo16:"), "the 16 MiB echo: $text")
            assertTrue(text.contains("echo17:"), "the 17 MiB echo: $text")
            assertTrue(text.contains("count:2"), "one call each: $text")
        } finally {
            app?.stop()
            runCatching { server.close() }
            process?.let {
                if (it.isAlive) {
                    it.waitFor(5, TimeUnit.SECONDS)
                    if (it.isAlive) it.destroyForcibly()
                }
            }
            dir.toFile().deleteRecursively()
        }
    }

    @Test
    fun aNodeHostCallsTheAppsService() {
        val root = repoRoot()
        val fixture = root?.resolve("kotlin/rutis/rutis/src/jvmTest/fixtures/custom-link-host.mjs")
        val node = onPath("node")
        if (fixture == null || !Files.isRegularFile(fixture) || node == null) return

        val dir = Files.createTempDirectory(Path.of("/tmp"), "rutis-custom-link-")
        val socket = dir.resolve("s")
        val server = ServerSocketChannel.open(StandardProtocolFamily.UNIX)
        server.bind(UnixDomainSocketAddress.of(socket))
        var process: Process? = null
        var app: RutisApp? = null
        val output = ByteArrayOutputStream()
        try {
            process = ProcessBuilder(node.toString(), fixture.toString(), socket.toString())
                .directory(root.toFile())
                .redirectErrorStream(true)
                .start()
            val running = process
            Thread { runCatching { running.inputStream.copyTo(output) } }.apply { isDaemon = true }.start()
            val accepted = try {
                CompletableFuture.supplyAsync { server.accept() }.get(10, TimeUnit.SECONDS)
            } catch (e: Exception) {
                error("the Node host did not connect: ${output.toString(Charsets.UTF_8)} (${e.message})")
            }
            val channel = TestChannel(LocalChannels.of(accepted))
            val plugin = Rutis.define<Rutis.NoConfig>(name = "greeting") { ctx, _ ->
                ctx.provide("greeting", Greeting())
            }
            app = RutisApp(
                plugins = listOf(plugin),
                link = object : RutisLink {
                    override val description = "node"
                    override suspend fun connect(): RutisChannel = channel
                },
                id = "pad",
                log = {},
            ).also { it.start() }

            runBlocking { withTimeout(10_000) { app.state.first { it is RutisState.Connected } } }
            val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(10)
            while (System.nanoTime() < deadline && !output.toString(Charsets.UTF_8).contains("service:hello from Kotlin")) {
                Thread.sleep(20)
            }
            assertTrue(
                output.toString(Charsets.UTF_8).contains("service:hello from Kotlin"),
                "the Node host's output: ${output.toString(Charsets.UTF_8)}",
            )
        } finally {
            app?.stop()
            runCatching { server.close() }
            process?.let {
                if (it.isAlive) {
                    it.waitFor(5, TimeUnit.SECONDS)
                    if (it.isAlive) it.destroyForcibly()
                }
            }
            dir.toFile().deleteRecursively()
        }
    }

    private fun repoRoot(): Path? {
        var at: Path? = Path.of(System.getProperty("user.dir")).toAbsolutePath()
        while (at != null) {
            if (Files.isRegularFile(at.resolve("kotlin/rutis/rutis/src/jvmTest/fixtures/custom-link-host.mjs"))) return at
            at = at.parent
        }
        return null
    }

    private fun onPath(name: String): Path? =
        System.getenv("PATH")?.split(File.pathSeparator)?.asSequence()
            ?.map { Path.of(it, name) }
            ?.firstOrNull { Files.isExecutable(it) }
}

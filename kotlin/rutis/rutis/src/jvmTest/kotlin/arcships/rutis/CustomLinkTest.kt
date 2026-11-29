package arcships.rutis

import arcships.rutis.internal.peer.Channel
import arcships.rutis.internal.peer.Endpoint
import arcships.rutis.internal.peer.MemoryChannel
import arcships.rutis.internal.peer.Options
import arcships.rutis.internal.peer.Peer
import arcships.rutis.internal.peer.SESSION_CAPABILITIES
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.test.AfterTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

/** The app's own link: an admitted channel over the test's memory pair. */
class CustomLinkTest {
    private var far: Peer? = null
    private var app: RutisApp? = null

    private val plugin = Rutis.define<Rutis.NoConfig>(name = "nothing") { _, _ -> }

    private class TestChannel(
        private val channel: Channel,
        override val maxMessage: Int = 16 * 1024 * 1024,
    ) : RutisChannel {
        override suspend fun send(message: ByteArray) {
            withContext(Dispatchers.IO) { channel.send(message) }
        }

        override suspend fun receive(): ByteArray? = withContext(Dispatchers.IO) { channel.recv() }

        override fun close() = channel.close("closed")
    }

    private fun host(): Pair<Peer, Channel> {
        val (ours, theirs) = MemoryChannel.pair()
        val peer = Peer(
            theirs,
            Options(
                endpoint = Endpoint("main", "pad"),
                capabilities = SESSION_CAPABILITIES,
                dispatch = { _, method, _ -> throw IllegalArgumentException("no method $method") },
            ),
        )
        peer.start()
        far = peer
        return peer to ours
    }

    private fun app(link: RutisLink): RutisApp = RutisApp(
        plugins = listOf(plugin),
        link = link,
        id = "pad",
        log = {},
    ).also { app = it }

    private fun awaitConnected(app: RutisApp) = runBlocking {
        withTimeout(5_000) { app.state.first { it is RutisState.Connected } }
    }

    private fun awaitStopped(app: RutisApp) = runBlocking {
        withTimeout(5_000) { app.state.first { it !is RutisState.Connected && it is RutisState.Stopped } }
    }

    @AfterTest
    fun stop() {
        app?.stop()
        far?.shutdown("done")
    }

    @Test
    fun aCustomLinkConnectsInstallsAndStops() {
        val (_, ours) = host()
        val link = object : RutisLink {
            override val description = "test"
            override suspend fun connect(): RutisChannel = TestChannel(ours)
        }
        val app = app(link)
        app.start()
        assertEquals(RutisState.Connected("test"), awaitConnected(app))
        app.stop()
        assertTrue(awaitStopped(app) is RutisState.Stopped)
    }

    @Test
    fun aRefusedLinkStopsWithoutRetry() {
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel =
                throw RutisLinkException.Refused("credentials revoked")
        }
        val app = app(link)
        app.start()
        val stopped = runBlocking {
            withTimeout(5_000) { app.state.first { it is RutisState.Stopped } } as RutisState.Stopped
        }
        assertEquals("credentials revoked", stopped.reason)
    }

    @Test
    fun aSlowChannelBackpressuresTheWriter() {
        val sent = AtomicInteger(0)
        val gate = CompletableDeferred<Unit>()
        val channel = object : RutisChannel {
            override val maxMessage = 16 * 1024 * 1024
            override suspend fun send(message: ByteArray) {
                sent.incrementAndGet()
                gate.await()
            }
            override suspend fun receive(): ByteArray? = awaitCancellation()
            override fun close() { gate.complete(Unit) }
        }
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel = channel
        }
        val app = app(link)
        app.start()
        runBlocking {
            withTimeout(5_000) {
                while (sent.get() == 0) kotlinx.coroutines.delay(10)
            }
        }
        assertEquals(1, sent.get(), "one frame is in flight, not a queue of them")
        app.stop()
        assertTrue(awaitStopped(app) is RutisState.Stopped)
    }

    @Test
    fun aVersionMismatchStopsWithoutRetry() {
        val hello = """{"op":"hello","version":4,"endpoint":"main","implementation":{},"capabilities":[]}"""
            .toByteArray(Charsets.UTF_8)
        val inbound = LinkedBlockingQueue<ByteArray>().apply { offer(hello) }
        val channel = object : RutisChannel {
            override val maxMessage = 16 * 1024 * 1024
            override suspend fun send(message: ByteArray) {}
            override suspend fun receive(): ByteArray? = inbound.take()
            override fun close() {}
        }
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel = channel
        }
        val app = app(link)
        app.start()
        val stopped = runBlocking {
            withTimeout(5_000) { app.state.first { it is RutisState.Stopped } } as RutisState.Stopped
        }
        assertTrue(stopped.reason!!.contains("incompatible"), "reason: ${stopped.reason}")
    }

    @Test
    fun aLostChannelIsReportedAndRetried() {
        val (far, ours) = host()
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel = TestChannel(ours)
        }
        val app = app(link)
        app.start()
        awaitConnected(app)
        far.shutdown("the host went away")
        val connecting = runBlocking {
            withTimeout(5_000) { app.state.first { it is RutisState.Connecting && it.retrying != null } }
        } as RutisState.Connecting
        assertTrue(connecting.retrying!!.contains("the host disconnected"), "retrying: ${connecting.retrying}")
        app.stop()
        assertTrue(awaitStopped(app) is RutisState.Stopped)
    }

    @Test
    fun aRetryableLinkFailureIsReported() {
        var attempts = 0
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel {
                attempts += 1
                throw RutisLinkException.Retry("relay unavailable")
            }
        }
        val app = app(link)
        app.start()
        val connecting = runBlocking {
            withTimeout(5_000) { app.state.first { it is RutisState.Connecting && it.retrying != null } }
        } as RutisState.Connecting
        assertTrue(connecting.retrying!!.contains("relay unavailable"), "retrying: ${connecting.retrying}")
        assertTrue(attempts >= 1)
        app.stop()
        assertTrue(awaitStopped(app) is RutisState.Stopped)
    }

    @Test
    fun aChannelLimitTooSmallStopsBeforePlugins() {
        val (_, ours) = host()
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel = TestChannel(ours, maxMessage = 100)
        }
        val app = app(link)
        app.start()
        val stopped = runBlocking {
            withTimeout(5_000) { app.state.first { it is RutisState.Stopped } } as RutisState.Stopped
        }
        assertTrue(
            stopped.reason!!.contains("channel maxMessage 100 is too small"),
            "reason: ${stopped.reason}",
        )
    }

    @Test
    fun stoppingCancelsAConnectInProgress() {
        val started = CompletableDeferred<Unit>()
        val link = object : RutisLink {
            override suspend fun connect(): RutisChannel {
                started.complete(Unit)
                awaitCancellation()
            }
        }
        val app = app(link)
        app.start()
        runBlocking { started.await() }
        app.stop()
        assertTrue(awaitStopped(app) is RutisState.Stopped)
    }
}

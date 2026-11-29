package arcships.rutis.internal

import arcships.rutis.RutisChannel
import arcships.rutis.internal.remote.Connection
import kotlinx.coroutines.runBlocking

/**
 * The session's blocking view of an app's [RutisChannel]: the session's
 * reader and writer threads call [recv] and [send], each one at a time, and
 * wait for the suspending implementation. Backpressure is the channel's own:
 * no queue is added here.
 */
internal class LinkConnection(private val channel: RutisChannel) : Connection {
    override val farClose: Int = 0

    override val maxMessage: Int get() = channel.maxMessage

    override fun send(message: ByteArray) {
        runBlocking { channel.send(message) }
    }

    override fun recv(): ByteArray? = runBlocking { channel.receive() }

    override fun close(reason: String) {
        channel.close()
    }
}

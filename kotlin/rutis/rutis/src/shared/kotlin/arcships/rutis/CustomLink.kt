package arcships.rutis

/**
 * One admitted, ordered, reliable duplex channel that keeps message
 * boundaries. Messages are session frames: an app only forwards them.
 *
 * The SDK calls [send] from one writer thread at a time and [receive] from
 * one reader thread at a time; [close] may come from any thread. The
 * implementation suspends under backpressure and must not require the main
 * thread.
 */
interface RutisChannel {
    /** The most bytes one message on this channel takes; at least the session greeting and one chunk frame. */
    val maxMessage: Int

    /** Sends one message; suspends under backpressure. */
    suspend fun send(message: ByteArray)

    /** The next message; null when the far end ended normally. */
    suspend fun receive(): ByteArray?

    /** Ends the channel; idempotent, wakes a suspended [receive]. */
    fun close()
}

/**
 * The app's own connection layer: admission, credentials, certificates,
 * identity and end-to-end encryption live here. The SDK only receives an
 * already admitted channel.
 */
interface RutisLink {
    /** A short name for status lines and state; no credentials, keys or plaintext. */
    val description: String get() = "custom"

    /** Establishes and hands over one admitted channel; called once per connection attempt. */
    suspend fun connect(): RutisChannel
}

/** How [RutisLink.connect] failed, for [RutisApp]'s retry rules. */
sealed class RutisLinkException(message: String) : Exception(message) {
    /** Retrying cannot fix it: the app stops with this reason. */
    class Refused(val reason: String) : RutisLinkException(reason)

    /** A retryable failure: the app backs off and calls connect again. */
    class Retry(val reason: String) : RutisLinkException(reason)
}

/** A close reason thrown from [RutisChannel.receive], without credentials. */
class RutisChannelException(val reason: String) : Exception(reason)

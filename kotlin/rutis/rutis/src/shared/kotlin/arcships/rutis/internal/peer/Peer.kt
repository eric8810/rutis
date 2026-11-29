package arcships.rutis.internal.peer

import arcships.rutis.HostGoneException
import arcships.rutis.Plugin
import arcships.rutis.advanced.RemoteFunction
import arcships.rutis.advanced.RemoteObject
import arcships.rutis.RutisException
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Job
import kotlinx.coroutines.future.await
import kotlinx.coroutines.runBlocking
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonNull
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.buildJsonObject
import kotlinx.serialization.json.put
import java.io.IOException
import java.lang.ref.ReferenceQueue
import java.lang.ref.WeakReference
import java.math.BigInteger
import java.util.IdentityHashMap
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ExecutionException
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.TimeoutException
import kotlin.coroutines.intrinsics.suspendCoroutineUninterceptedOrReturn
import kotlin.coroutines.jvm.internal.CoroutineStackFrame

// One session of the rutis protocol, in the endpoint format (version 4) every
// channel speaks, local or network.
//
// One thread reads frames and one writes them; every incoming call runs on a
// thread of its own (design K5), so a synchronous call blocks only the thread
// that made it and any incoming call can run at any time: the session is
// reentrant. The call chain (`path`) of a call is in CallChain: set on the
// call's thread, carried into coroutines, taken by outgoing calls.

const val ENDPOINT_PROTOCOL: Int = 5

/** How deep a value crossing a session may nest (#279): each list, record, map or set is a level. */
const val MAX_DEPTH: Int = 64

/**
 * The most one `chunk` frame carries before base64: 8 MiB, about 10.67 MiB on
 * the wire, inside the 16 MiB a process pipe or a WebSocket takes by default.
 */
internal const val CHUNK_SIZE: Int = 8 * 1024 * 1024

/**
 * The default most a chunked transfer carries once reassembled, and the
 * default most one frame may be on a session: 256 MiB. A host raises or lowers
 * it per session with `RUTIS_MAX_TRANSFER` (#1361).
 */
internal const val DEFAULT_MAX_TRANSFER: Long = 256L * 1024 * 1024

private const val MAX_TRANSFER_ENV = "RUTIS_MAX_TRANSFER"

/** The most digits a sequence number or a transfer number can take. */
private const val MAX_SEQ_DIGITS = 20

private val CHUNK_FIELDS = setOf("op", "transfer", "seq", "last", "data")

/**
 * The largest slice whose `chunk` frame, base64 included, fits `limit`
 * bytes; 0 when not even one byte does. The room is the frame as it is
 * serialized for [transfer], plus room for a longer sequence number, so a
 * long endpoint id cannot push a slice over the transport (#1411).
 */
private fun chunkRoom(transfer: String): Int {
    val empty = buildJsonObject {
        put("op", "chunk")
        put("transfer", transfer)
        put("seq", Long.MAX_VALUE)
        put("last", false)
        put("data", "")
    }
    return compact(empty).size + MAX_SEQ_DIGITS
}

private fun chunkSize(limit: Int, transfer: String): Int =
    minOf(maxOf((limit - chunkRoom(transfer)) / 4 * 3, 0), CHUNK_SIZE)

/** The least limit in which one chunk frame with [transfer] carries one base64 quartet (#1411). */
internal fun chunkMinMessageLimit(transfer: String): Int = chunkRoom(transfer) + 4

/** The greeting this endpoint sends, as it is written on the wire. */
private fun helloFrame(
    endpoint: Endpoint,
    implementation: Map<String, String>,
    capabilities: List<String>,
    plugins: Boolean,
): JsonObject = buildJsonObject {
    put("op", "hello")
    put("version", ENDPOINT_PROTOCOL)
    put("endpoint", endpoint.local)
    put("implementation", JsonObject(implementation.mapValues { JsonPrimitive(it.value) }))
    put("capabilities", JsonArray((capabilities + endpoint.declare + if (plugins) listOf("plugins") else emptyList()).map(::JsonPrimitive)))
}

/** The size of this side's hello, for checking a channel limit before the session starts (#1411). */
internal fun helloSize(
    endpoint: Endpoint,
    implementation: Map<String, String>,
    capabilities: List<String> = SESSION_CAPABILITIES,
    plugins: Boolean = false,
): Int = compact(helloFrame(endpoint, implementation, capabilities, plugins)).size

/** The session's reassembly cap: `RUTIS_MAX_TRANSFER` when set, else [DEFAULT_MAX_TRANSFER]. */
internal fun maxTransferFrom(value: String?): Long {
    if (value == null) return DEFAULT_MAX_TRANSFER
    val bytes = value.toLongOrNull()
    if (bytes == null || bytes <= 0) {
        val quoted = "\"" + value.replace("\\", "\\\\").replace("\"", "\\\"") + "\""
        throw IllegalArgumentException("$MAX_TRANSFER_ENV $quoted: expected a positive number of bytes")
    }
    return bytes
}

/**
 * How deep a frame this side reads may nest (#279, protocol §8): every JSON
 * array and object counts, as in [frameDeeperThan]. A frame within [MAX_DEPTH]
 * levels of values takes at most `3 * MAX_DEPTH + 6` on the wire; the rest is
 * margin, as in Rust's `MAX_FRAME_DEPTH`.
 */
const val MAX_FRAME_DEPTH: Int = 3 * MAX_DEPTH + 16

/** The reader thread's stack: room to parse and decode a frame [MAX_FRAME_DEPTH] deep (as Rust's `READER_STACK`). */
private const val READER_STACK: Long = 2L * 1024 * 1024

/** How long [Peer.shutdown] waits for the frames already queued to go out. */
private const val SHUTDOWN_FLUSH_NANOS: Long = 2_000_000_000

/**
 * What this side declares: `reentrant-sync` (a thread per incoming call);
 * not `sync-stack`; every `value-<tag>`.
 */
val SESSION_CAPABILITIES: List<String> = listOf("reentrant-sync", "chunked") + VALUE_CAPABILITIES

private val endpointId = Regex("^[a-z0-9-]+$")
private val endpointOrigin = Regex("^(s[0-9]+/)?[a-z0-9-]+:[1-9][0-9]*$")
private val sequence = Regex("^[1-9][0-9]*$")

/** Whether `id` is a valid endpoint id (`[a-z0-9-]+`). */
fun validId(id: String): Boolean = endpointId.matches(id)

/** The error of a call whose value nests deeper than [MAX_DEPTH]. */
fun tooDeep(): ValueException =
    ValueException("the value nests deeper than $MAX_DEPTH levels", reason = "too-deep")

/** The error of a value that holds itself (design D3): a cycle. */
fun cyclic(): ValueException =
    ValueException("the value holds itself (a cycle)", reason = "cycle")

/** The error of a number that is not finite (design §4.2). */
fun notFinite(value: Double): ValueException {
    val shown = if (value.isNaN()) "NaN" else if (value > 0) "Infinity" else "-Infinity"
    return ValueException("the number $shown is not finite", reason = "non-finite")
}

/** The far end greeted in a way this side cannot speak: retrying cannot fix it. */
open class IncompatibleException(message: String) : IOException(message)

/**
 * The far end greeted as another endpoint than the expected one, or as this
 * one: who it is was not accepted (a dialer waits and retries, as for
 * refused credentials).
 */
class EndpointMismatchException(message: String) : IncompatibleException(message)

/** The far end lacks a capability [Options.require] lists; the message is the reason alone. */
class RefusedException(val reason: String) : IncompatibleException(reason)

/** A frame not in the protocol's shape: the session ends. */
class ProtocolException(message: String) : IOException(message)

/** The endpoint format: this side's id, the far end's expected id (if known), capabilities to declare besides. */
class Endpoint(val local: String, val expected: String? = null, val declare: List<String> = emptyList())

class Options(
    /** Serves `invoke`: target "" is a control operation. Runs on the call's own thread. */
    val dispatch: (suspend (target: String, method: String, args: List<Any?>) -> Any?)? = null,
    /** This side's id and the far end's expected one. */
    val endpoint: Endpoint,
    /** Sent in the endpoint handshake. */
    val implementation: Map<String, String> = emptyMap(),
    /** Declared in the endpoint handshake. */
    val capabilities: List<String> = SESSION_CAPABILITIES,
    /** This side takes the far end's plugin definitions and declares `plugins`, as rutis does. */
    val plugins: Boolean = false,
    /** Capabilities the far end must declare: the session ends right after its handshake when it does not. */
    val require: List<String> = emptyList(),
    val refuse: ((String) -> String)? = null,
    /**
     * Sees each incoming control call (`invoke` with an empty target) on the
     * reading thread, before the next frame is read. It returns the rest of
     * the call, run on a thread of its own, or null to have [dispatch] serve
     * the call.
     */
    val arrive: ((method: String, args: List<Any?>) -> (suspend () -> Any?)?)? = null,
    /** The channel's per-message limit; null uses [MAX_MESSAGE]. */
    val channelLimit: Int? = null,
    /** The session's reassembly/transfer cap; null reads `RUTIS_MAX_TRANSFER` or 256 MiB. */
    val maxTransfer: Long? = null,
)

/** What the far end said of itself. */
class Greeting(val endpoint: String, val implementation: JsonElement?, val capabilities: List<String>)

internal class Outcome(val value: Any?, val error: Throwable?, val ended: Boolean = false)

private class Export(val value: Any, val kind: String, val origin: List<String>) {
    var grants = 0L
}

/** A reference granted by the far end. */
class Imported internal constructor(val id: Long, val kind: String, val origin: List<String>) {
    internal var grants = 1L
    internal var released = false
    internal var function: WeakReference<RemoteFunction>? = null
    internal var future: WeakReference<RemoteFuture>? = null
    internal var plugin: WeakReference<RemotePlugin>? = null
    internal var obj: WeakReference<RemoteObject>? = null
}

/** A plugin definition of the far end, held by a side that takes them (`plugins`): it can only be handed back. */
class RemotePlugin internal constructor(internal val peer: Peer, internal val record: Imported)

/** An asynchronous result of the far end. */
class RemoteFuture internal constructor(internal val peer: Peer, internal val record: Imported) {
    @Volatile
    internal var settled: Outcome? = null
}

/** The state of decoding one frame's value. */
private class Decoding(val call: String?) {
    val fresh = ArrayList<Imported>()
    var refused: Throwable? = null

    /** The value is a call's argument list, whose items keep undefined (#687 §七); only the outermost list. */
    var arguments = false

    fun refuse(error: Throwable) {
        if (refused == null) refused = error
    }
}

/** An incoming call running on its own thread. */
private class Running(val id: String, val job: Job) {
    @Volatile
    var thread: Thread? = null
}

/** Releases imported references whose proxies were collected. */
private object Collector {
    class Ref(referent: Any, val peer: Peer, val record: Imported, queue: ReferenceQueue<Any>) : WeakReference<Any>(referent, queue)

    val queue = ReferenceQueue<Any>()
    private val live = java.util.Collections.newSetFromMap(java.util.concurrent.ConcurrentHashMap<Ref, Boolean>())

    init {
        Thread({
            while (true) {
                val ref = try {
                    queue.remove() as Ref
                } catch (_: InterruptedException) {
                    continue
                }
                live.remove(ref)
                ref.peer.release(ref.record)
            }
        }, "rutis-release").apply { isDaemon = true }.start()
    }

    fun watch(proxy: Any, peer: Peer, record: Imported) {
        live.add(Ref(proxy, peer, record, queue))
    }
}

private val frameJson = Json { encodeDefaults = true }

private fun compact(frame: JsonElement): ByteArray =
    frameJson.encodeToString(JsonElement.serializer(), frame).toByteArray(Charsets.UTF_8)

/** The transfer a receiver is in the middle of (#1361). */
private class ChunkTransfer(val id: String) {
    var next = 0L
    val bytes = java.io.ByteArrayOutputStream()
    var size = 0L
}

class Peer(private val channel: Channel, private val opts: Options) {
    private val lock = Object()
    private val local: String
    private var remote: String

    private var next = 0L
    private var received = 0L
    private var ref = 0L
    private var handshake = false
    private var greeting: Greeting? = null
    private var declared: List<String> = emptyList()

    private val pending = HashMap<String, CompletableFuture<Outcome>>()
    private val exports = HashMap<Long, Export>()
    private val identities = IdentityHashMap<Any, Long>()
    private val imports = HashMap<Long, Imported>()

    private val running = HashMap<String, Running>()
    private val signals = HashMap<String, Signal>()
    // Calls this side gave up, until the callee resolves one: a late reply
    // or an ack takes the entry out (#1099). And the running calls a cancel
    // resolved: their result is dropped instead of written.
    private val cancelled = HashSet<String>()
    private val suppressed = HashSet<String>()

    private var active = 0
    private val draining = ArrayList<CompletableFuture<Unit>>()

    private val outbox = LinkedBlockingQueue<ByteArray>()

    /** Frames queued and not yet written (or given up): [shutdown] lets them go out first. */
    private val unsent = java.util.concurrent.atomic.AtomicInteger()

    /** The channel's message limit: a frame over it is carried in `chunk` frames (#1361). Tests lower it. */
    internal var channelLimit: Int = MAX_MESSAGE

    /** The reassembly cap and the most a chunked transfer may carry: `RUTIS_MAX_TRANSFER`, else 256 MiB. */
    @Volatile
    internal var maxTransfer: Long = maxTransferFrom(System.getenv(MAX_TRANSFER_ENV))

    /** The transfer a chunked frame is rebuilding, if one is in progress. */
    private var transfer: ChunkTransfer? = null

    /** This side's transfers, numbered from 1 (#1361). */
    private var transfers = 0L

    /** Keeps one frame's chunks together in the outbound order. */
    private val outLock = Any()

    private fun enqueue(data: ByteArray) {
        synchronized(outLock) {
            unsent.incrementAndGet()
            outbox.offer(data)
        }
    }

    private fun enqueueAll(frames: List<ByteArray>) {
        synchronized(outLock) {
            for (frame in frames) {
                unsent.incrementAndGet()
                outbox.offer(frame)
            }
        }
    }

    /**
     * Send one encoded frame: whole, or as `chunk` frames when it is over the
     * channel's message limit and the far end declared `chunked` (#1361). All
     * chunks of one transfer go out together, with no frame between them.
     */
    private fun transmit(data: ByteArray) {
        if (!chunking() || data.size <= channelLimit) {
            enqueue(data)
            return
        }
        val transfer = synchronized(lock) { local + (++transfers) }
        val size = chunkSize(channelLimit, transfer)
        if (size <= 0) {
            enqueue(data)
            return
        }
        val frames = ArrayList<ByteArray>((data.size + size - 1) / size)
        var at = 0
        var seq = 0L
        while (at < data.size) {
            val end = minOf(at + size, data.size)
            frames.add(compact(buildJsonObject {
                put("op", "chunk")
                put("transfer", transfer)
                put("seq", seq)
                put("last", end >= data.size)
                put("data", formatBytes(data.copyOfRange(at, end)))
            }))
            at = end
            seq++
        }
        enqueueAll(frames)
    }

    /** Whether the far end takes chunks and the channel leaves room for a chunk frame. */
    private fun chunking(): Boolean = synchronized(lock) {
        chunkSize(channelLimit, local + "1") > 0 && "chunked" in declaredHere() && supportsLocked("chunked")
    }

    /** The largest message this side may send: the channel's, or the reassembly cap when the far end takes chunks. */
    private fun sendLimit(): Long = if (chunking()) maxTransfer else minOf(channelLimit.toLong(), maxTransfer)

    private val ready = CompletableFuture<Unit>()
    private val closed = CompletableFuture<Unit>()

    @Volatile
    private var closeError: Throwable? = null

    init {
        require(endpointId.matches(opts.endpoint.local)) { "invalid endpoint id ${opts.endpoint.local}" }
        opts.channelLimit?.let {
            require(it > 0) { "channel maxMessage must be positive" }
            channelLimit = it
        }
        opts.maxTransfer?.let {
            require(it > 0) { "maxTransfer must be positive" }
            maxTransfer = it
        }
        local = opts.endpoint.local + ":"
        remote = ""
    }

    /** Sends the handshake and starts reading and writing. */
    fun start() {
        // The stack is set, not left to -Xss: a frame within [MAX_FRAME_DEPTH]
        // takes room to parse and decode.
        Thread(null, ::read, "rutis-reader", READER_STACK).apply { isDaemon = true }.start()
        Thread(::write, "rutis-writer").apply { isDaemon = true }.start()
        enqueue(compact(helloFrame(opts.endpoint, opts.implementation, opts.capabilities, opts.plugins)))
    }

    /** Completes once the far end greeted (or the session closed). */
    val readyFuture: CompletableFuture<Unit> get() = ready

    /** Completes once the session ended; [error] says why. */
    val closedFuture: CompletableFuture<Unit> get() = closed

    val error: Throwable? get() = closeError

    /** Whether the far end declared `capability`. */
    fun supports(capability: String): Boolean = synchronized(lock) { capability in declared }

    /** The plugin definition exported as `id`, while the far end holds it. */

    /** What the far end said of itself, once it greeted. */
    fun greeting(): Greeting? = synchronized(lock) { greeting }

    /** The number of incoming calls running now. */
    fun incoming(): Int = synchronized(lock) { running.size }

    /** The sizes of the reference tables: what this side exports, what it imports. */
    fun references(): Pair<Int, Int> = synchronized(lock) { exports.size to imports.size }

    // ── I/O ──────────────────────────────────────────────────────

    private fun write() {
        while (true) {
            val data = try {
                outbox.poll(1, TimeUnit.SECONDS)
            } catch (_: InterruptedException) {
                continue
            }
            if (data == null) {
                if (closeError != null && outbox.isEmpty()) return
                continue
            }
            try {
                if (closeError != null) return
                channel.send(data)
            } catch (e: Exception) {
                fault(HostGoneException(e.message ?: e.javaClass.simpleName, e))
                return
            } finally {
                unsent.decrementAndGet()
            }
        }
    }

    private fun read() {
        try {
            readFrames()
        } catch (e: StackOverflowError) {
            // A frame this side's stack cannot take ends the session: the
            // reader thread must not die with the session looking alive.
            fault(HostGoneException("the far end sent a frame this side cannot read (too deep)", e))
        }
    }

    private fun readFrames() {
        while (true) {
            val message = try {
                channel.recv()
            } catch (e: Exception) {
                close(HostGoneException(e.message ?: e.javaClass.simpleName, e))
                channel.close("the connection failed")
                return
            }
            if (message == null) {
                close(HostGoneException(null))
                return
            }
            try {
                val text = String(message, Charsets.UTF_8)
                // Checked before any parser recurses into it (#279, protocol §8).
                if (frameDeeperThan(text, MAX_FRAME_DEPTH)) {
                    tooDeep(text)
                    continue
                }
                val frame = parseFrame(text)
                // A chunked frame is the frame its chunks join (#1361):
                // buffered here, dispatched only once the last chunk completes it.
                if ((frame["op"] as? JsonPrimitive)?.takeIf { it.isString }?.content == "chunk") {
                    receiveChunk(frame)
                } else {
                    receive(frame)
                }
            } catch (e: Exception) {
                fault(
                    when (e) {
                        is ProtocolException -> HostGoneException(e.message, e)
                        is IOException -> e
                        else -> HostGoneException(e.message ?: e.javaClass.simpleName, e)
                    },
                )
                return
            }
        }
    }

    /**
     * One `chunk` of a frame over the channel's limit (#1361). A transfer is
     * taken in order, one at a time; nothing reaches the session until its last
     * chunk, and a broken transfer ends the session (there is no call to fail).
     */
    private fun receiveChunk(frame: JsonObject) {
        var joined: ByteArray? = null
        synchronized(lock) {
            if (closeError != null) return
            if (!handshake) throw ProtocolException("request before protocol handshake")
            if (!supportsLocked("chunked")) throw ProtocolException("chunk frame from a far end that did not declare chunked")
            if ("chunked" !in declaredHere()) throw ProtocolException("chunk frame while this side did not declare chunked")
            for (key in frame.keys) {
                if (key !in CHUNK_FIELDS) throw ProtocolException("invalid chunk frame: unknown field \"$key\"")
            }
            val transferId = (frame["transfer"] as? JsonPrimitive)?.takeIf { it.isString }?.content
            if (transferId.isNullOrEmpty()) throw ProtocolException("chunk frame without a transfer id")
            val seq = (frame["seq"] as? JsonPrimitive)?.takeIf { !it.isString }?.content?.toLongOrNull()
            if (seq == null || seq < 0 || seq > MAX_SAFE) throw ProtocolException("invalid chunk frame: invalid seq")
            val last = (frame["last"] as? JsonPrimitive)?.takeIf { !it.isString }?.content
            if (last != "true" && last != "false") throw ProtocolException("invalid chunk frame: invalid last")
            val data = (frame["data"] as? JsonPrimitive)?.takeIf { it.isString }?.content
                ?: throw ProtocolException("invalid chunk frame: invalid data")
            val current = transfer
            if (current != null && current.id != transferId) {
                throw ProtocolException("chunked transfer ${current.id}: transfer $transferId started before it ended")
            }
            val expected = current?.next ?: 0
            if (seq != expected) throw ProtocolException("chunked transfer $transferId: expected chunk $expected, got $seq")
            val part = try {
                parseBytes(data)
            } catch (e: ValueException) {
                throw ProtocolException("chunked transfer $transferId: ${e.message}")
            }
            val active = current ?: ChunkTransfer(transferId).also { transfer = it }
            if (active.size + part.size > maxTransfer) {
                val mib = if (maxTransfer % (1L shl 20) == 0L) " (${maxTransfer shr 20} MiB)" else ""
                throw ProtocolException("chunked transfer $transferId: over the limit of $maxTransfer bytes$mib")
            }
            active.bytes.write(part)
            active.size += part.size
            active.next += 1
            if (last == "false") return
            transfer = null
            joined = active.bytes.toByteArray()
        }
        val bytes = joined ?: return
        if (!validUtf8(bytes)) throw ProtocolException("received a message that is not valid UTF-8")
        val text = String(bytes, Charsets.UTF_8)
        if (frameDeeperThan(text, MAX_FRAME_DEPTH)) {
            tooDeep(text)
            return
        }
        val complete = parseFrame(text)
        // A chunk wraps one frame's bytes: it may not wrap another chunk.
        if ((complete["op"] as? JsonPrimitive)?.takeIf { it.isString }?.content == "chunk") {
            throw ProtocolException("chunk frame inside a chunked transfer")
        }
        receive(complete)
    }

    /**
     * A frame nested deeper than [MAX_FRAME_DEPTH] (protocol §8): the call it
     * names fails, and the session goes on; one that names none ends the
     * session. Its value is not read, so references in it stay granted until
     * the session ends.
     */
    private fun tooDeep(text: String) {
        val message = "frame nested deeper than $MAX_FRAME_DEPTH levels: a value crossing a session may nest at most $MAX_DEPTH levels"
        val head = frameHead(text) ?: throw ProtocolException(message)
        val id = head.id ?: throw ProtocolException(message)
        when (head.op) {
            "return", "throw" -> {
                val waiter: CompletableFuture<Outcome>?
                synchronized(lock) {
                    if (!handshake) throw ProtocolException("request before protocol handshake")
                    waiter = pending.remove(id)
                }
                if (waiter == null) {
                    // A late reply to a call of ours given up (cancelled, or a
                    // notification) is dropped; any other is a fault.
                    if (issued(id)) return
                    throw ProtocolException("response for unknown call")
                }
                waiter.complete(Outcome(null, ValueException(message, reason = "too-deep")))
            }
            "invoke", "call", "get", "await" -> {
                synchronized(lock) {
                    if (!handshake || !id.startsWith(remote)) throw ProtocolException(message)
                }
                enqueue(compact(buildJsonObject {
                    put("op", "throw")
                    put("id", id)
                    put("error", encodeError(ValueException(message, reason = "too-deep")))
                }))
            }
            else -> throw ProtocolException(message)
        }
    }

    private fun parseFrame(text: String): JsonObject {
        if (text.isNotEmpty() && text[0] == '\uFEFF') throw ProtocolException("the host sent a message with a byte order mark")
        val element = try {
            frameJson.parseToJsonElement(text)
        } catch (e: Exception) {
            throw ProtocolException("the host sent a message that is not JSON")
        }
        return element as? JsonObject ?: throw ProtocolException("the host sent a message that is not an object")
    }

    /** Ends the session with `error`. */
    fun close(error: Throwable?) {
        val waiting: Collection<CompletableFuture<Outcome>>
        val drains: List<CompletableFuture<Unit>>
        val cancelled: Collection<Running>
        val reason = error ?: HostGoneException.closed()
        synchronized(lock) {
            if (closeError != null) return
            closeError = reason
            waiting = ArrayList(pending.values)
            pending.clear()
            exports.clear()
            identities.clear()
            imports.clear()
            // A transfer that never reached its last chunk is never dispatched
            // (#1361): the buffer goes with the session.
            transfer = null
            drains = ArrayList(draining)
            draining.clear()
            cancelled = ArrayList(running.values)
        }
        ready.complete(Unit)
        for (waiter in waiting) waiter.complete(Outcome(null, reason, ended = true))
        for (drain in drains) drain.complete(Unit)
        for (call in cancelled) call.job.cancel()
        closed.complete(Unit)
    }

    private fun fault(error: Throwable) {
        close(error)
        channel.close(error.message ?: "fault")
    }

    /** Ends the session and its channel. */
    fun shutdown(reason: String) {
        // What this side said before (the withdrawals of a stop, say) goes
        // out first, while the connection works, within a short while.
        val deadline = System.nanoTime() + SHUTDOWN_FLUSH_NANOS
        while (unsent.get() > 0 && closeError == null && System.nanoTime() < deadline) Thread.sleep(2)
        close(IOException(reason))
        channel.close(reason)
    }

    // ── Values ───────────────────────────────────────────────────

    private fun check(record: Imported) {
        if (record.released) throw IllegalStateException("reference released")
    }

    /** Gives an imported reference back now instead of at collection. */
    fun release(record: Imported) {
        val count: Long
        synchronized(lock) {
            if (record.released || closeError != null) {
                record.released = true
                return
            }
            record.released = true
            if (imports[record.id] === record) imports.remove(record.id)
            count = record.grants
        }
        enqueue(compact(buildJsonObject {
            put("op", "release")
            put("reference", record.id)
            put("count", count)
        }))
    }

    private fun releaseAll(records: List<Imported>) {
        for (record in records) release(record)
    }

    private fun supportsLocked(capability: String) = capability in declared

    /** Whether `value` holds a reference, a tagged value or undefined, so it crosses as a list or record. */
    /**
     * Whether `value` holds a reference or a tagged value, so it crosses as
     * a list or record of parts rather than as data. `seen` is the
     * containers on the path by identity: one that holds itself is walked no
     * further here (its cycle is the refusal `plain` makes, design D3).
     */
    private fun marked(value: Any?, seen: MutableList<Any> = mutableListOf()): Boolean = when (value) {
        is JsonElement -> false
        is Exported, is ExportedObject, is RemoteFunction, is RemoteFuture, is RemoteObject, is Plugin, is RemotePlugin, SignalArgument, Undefined -> true
        is Long -> value > MAX_SAFE || value < -MAX_SAFE
        is List<*>, is Map<*, *> -> if (seen.any { it === value }) {
            false
        } else {
            seen.add(value as Any)
            try {
                if (value is List<*>) value.any { marked(it, seen) } else (value as Map<*, *>).values.any { marked(it, seen) }
            } finally {
                seen.removeAt(seen.lastIndex)
            }
        }
        else -> tagOf(value) != null
    }

    /**
     * The wire form of `value`; `lock` is held. `grants` collects the exports
     * it granted, for a rollback; `depth` counts the lists and records around
     * the value (an argument list starts at -1: it is not a level).
     */
    private fun encode(
        value: Any?,
        grants: MutableList<Long>,
        origin: List<String>,
        depth: Int,
        // The containers on this path, by identity: a list or map that holds
        // itself says so (design D3), and a value shared by two places is
        // not a cycle. Empty for a new value.
        seen: MutableList<Any> = mutableListOf(),
    ): JsonObject {
        // A container walked here (one that holds references or tagged
        // values) is put on the path: one already there holds itself, said
        // before the depth, which a cycle would otherwise reach as "too
        // deep". Plain data is walked by `plain`, which guards the same way.
        val guarded = value is WireMap || value is WireSet ||
            ((value is List<*> || value is Map<*, *>) && marked(value))
        if (guarded) {
            if (seen.any { it === value }) throw cyclic()
            seen.add(value!!)
        }
        try {
            return encodeInside(value, grants, origin, depth, seen)
        } finally {
            if (guarded) seen.removeAt(seen.lastIndex)
        }
    }

    private fun encodeInside(
        value: Any?,
        grants: MutableList<Long>,
        origin: List<String>,
        depth: Int,
        seen: MutableList<Any>,
    ): JsonObject {
        when (value) {
            is List<*>, is Map<*, *>, is Throwable, is WireMap, is WireSet -> if (depth >= MAX_DEPTH) throw tooDeep()
        }
        val tag = tagOf(value)
        if (tag != null && !supportsLocked("value-$tag")) {
            throw ValueException("cannot send ${describe(value)}: the far end does not take $tag values (it did not declare the capability value-$tag)")
        }
        return when (value) {
            is WireMap -> {
                checkKeys(value.entries.map { it.first }, "map key")
                wire("map", JsonArray(value.entries.map { (key, item) ->
                    JsonArray(listOf(encode(key, grants, origin, depth + 1, seen), encode(if (item === Undefined) null else item, grants, origin, depth + 1, seen)))
                }))
            }
            is WireSet -> {
                checkKeys(value.elements, "set element")
                wire("set", JsonArray(value.elements.map { encode(it, grants, origin, depth + 1, seen) }))
            }
            Undefined -> buildJsonObject { put("type", "undefined") }
            SignalArgument -> buildJsonObject { put("type", "signal") }
            is RemoteFunction -> {
                check(value.record)
                homeReference(value.record)
            }
            is RemoteFuture -> {
                check(value.record)
                homeReference(value.record)
            }
            is RemoteObject -> {
                check(value.record)
                homeReference(value.record)
            }
            is RemotePlugin -> {
                check(value.record)
                homeReference(value.record)
            }
            // A plugin definition, only to a far end that takes them; only
            // this call fails (plugin values §5).
            is Plugin -> {
                if (!supportsLocked("plugins")) {
                    throw ValueException("cannot send a plugin definition: the far end does not accept plugin definitions (it did not declare the capability plugins)")
                }
                exportValue(value, "plugin", value, grants, origin)
            }
            is Exported -> exportValue(value, "function", value.original, grants, origin)
            is ExportedObject -> {
                exportValue(value, "object", value.original, grants, origin)
            }
            is Long -> if (value > MAX_SAFE || value < -MAX_SAFE) {
                encode(BigInteger.valueOf(value), grants, origin, depth, seen)
            } else {
                data(JsonPrimitive(value), depth)
            }
            is List<*> -> if (marked(value)) {
                // Undefined inside a value is null (#687 §七); an argument
                // list (depth -1) keeps it, as an omitted argument.
                wire("list", JsonArray(value.map { encode(if (it === Undefined && depth >= 0) null else it, grants, origin, depth + 1, seen) }))
            } else {
                data(plain(value, seen), depth)
            }
            is Map<*, *> -> if (marked(value)) {
                wire("record", JsonObject(value.entries.associate { (key, item) ->
                    (key as? String ?: throw ValueException("a record key is not a string")) to encode(if (item === Undefined) null else item, grants, origin, depth + 1, seen)
                }))
            } else {
                data(plain(value, seen), depth)
            }
            is Throwable -> data(buildJsonObject {
                put("name", errorName(value))
                put("message", errorMessage(value))
            }, depth)
            else -> if (tag != null) {
                try {
                    wire(tag, JsonPrimitive(taggedText(value!!)))
                } catch (e: ValueException) {
                    throw e
                }
            } else {
                data(plain(value, seen), depth)
            }
        }
    }

    private fun wire(type: String, value: JsonElement) = buildJsonObject {
        put("type", type)
        put("value", value)
    }

    private fun data(value: JsonElement, depth: Int): JsonObject {
        if (depth + jsonDepth(value) > MAX_DEPTH) throw tooDeep()
        return wire("data", value)
    }

    private fun homeReference(record: Imported) = wire("reference", buildJsonObject {
        put("id", record.id)
        put("kind", record.kind)
        put("home", true)
        put("origin", JsonArray(record.origin.map(::JsonPrimitive)))
    })

    private fun exportValue(value: Any, kind: String, key: Any, grants: MutableList<Long>, origin: List<String>): JsonObject {
        var id = identities[key]
        var entry = id?.let { exports[it] }
        if (entry == null) {
            ref++
            id = ref
            entry = Export(value, kind, origin.toList())
            exports[id] = entry
            identities[key] = id
        }
        entry.grants++
        grants.add(id!!)
        return wire("reference", buildJsonObject {
            put("id", id)
            put("kind", entry.kind)
            put("home", false)
            put("origin", JsonArray(entry.origin.map(::JsonPrimitive)))
        })
    }

    private fun rollback(grants: List<Long>) {
        for (id in grants) {
            val entry = exports[id] ?: continue
            entry.grants--
            if (entry.grants == 0L) forget(id)
        }
    }

    private fun forget(id: Long) {
        exports.remove(id)
        identities.entries.removeIf { it.value == id }
    }

    /** Decodes a wire value; `lock` is held. A malformed value throws ProtocolException; one this side cannot take is in `d.refused`. */
    private fun decode(raw: JsonElement?, d: Decoding): Any? {
        if (raw == null) return Undefined
        val wire = raw as? JsonObject ?: throw ProtocolException("invalid wire value")
        val type = (wire["type"] as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw ProtocolException("invalid wire value")
        val value = wire["value"]
        return when (type) {
            "undefined" -> Undefined
            "data" -> value ?: JsonNull
            "list" -> {
                val items = value as? JsonArray ?: throw ProtocolException("invalid list")
                // Undefined inside a value is null, also from an older far
                // end (#687 §七); the items of an argument list keep it.
                val keep = d.arguments
                d.arguments = false
                items.map { decode(it, d).let { item -> if (item === Undefined && !keep) JsonNull else item } }
            }
            "record" -> {
                val items = value as? JsonObject ?: throw ProtocolException("invalid record")
                d.arguments = false
                LinkedHashMap<String, Any?>().apply { for ((k, v) in items) put(k, decode(v, d).let { item -> if (item === Undefined) JsonNull else item }) }
            }
            "signal" -> {
                val call = d.call ?: throw ProtocolException("a signal is only valid as a call argument")
                signals.getOrPut(call) { Signal() }
            }
            "reference" -> decodeReference(value, d)
            else -> if (type in TAGS) decodeTagged(type, value, d) else throw ProtocolException("invalid wire value")
        }
    }

    private fun decodeTagged(tag: String, raw: JsonElement?, d: Decoding): Any? {
        fun refuse(error: Throwable): Any? {
            d.refuse(error)
            return null
        }
        val undeclared = { ValueException("received a $tag value, which this side does not take (it did not declare the capability value-$tag)") }
        if (tag == "map" || tag == "set") {
            val items = raw as? JsonArray ?: throw ProtocolException("invalid $tag")
            val before = d.refused
            val out = ArrayList<Any?>()
            if (tag == "map") {
                for (item in items) {
                    val pair = item as? JsonArray
                    if (pair == null || pair.size != 2) throw ProtocolException("invalid map")
                    for (part in pair) out.add(decode(part, d))
                }
            } else {
                for (item in items) out.add(decode(item, d))
            }
            // Their entries are read even then, for the references in them.
            if ("value-$tag" !in declaredHere()) return refuse(undeclared())
            if (d.refused !== before) return null
            return try {
                if (tag == "set") {
                    checkKeys(out, "set element")
                    WireSet(out)
                } else {
                    val entries = (0 until out.size / 2).map { i ->
                        val item = out[2 * i + 1]
                        // Undefined is null in data (design V10).
                        out[2 * i] to (if (item === Undefined) JsonNull else item)
                    }
                    checkKeys(entries.map { it.first }, "map key")
                    WireMap(entries)
                }
            } catch (e: ValueException) {
                refuse(e)
            }
        }
        val text = (raw as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw ProtocolException("invalid $tag")
        if ("value-$tag" !in declaredHere()) return refuse(undeclared())
        return try {
            parseTagged(tag, text)
        } catch (e: ValueException) {
            refuse(e)
        }
    }

    private fun declaredHere(): List<String> =
        opts.capabilities + opts.endpoint.declare + if (opts.plugins) listOf("plugins") else emptyList()

    private fun decodeReference(raw: JsonElement?, d: Decoding): Any? {
        val value = raw as? JsonObject ?: throw ProtocolException("invalid reference")
        val invalid = { ProtocolException("invalid reference") }
        val idElement = value["id"] as? JsonPrimitive ?: throw invalid()
        val home = (value["home"] as? JsonPrimitive)?.takeIf { !it.isString }?.content
        val originElement = value["origin"] as? JsonArray ?: throw invalid()
        if (idElement.isString || home == null || (home != "true" && home != "false")) throw invalid()
        val id = idElement.content.toLongOrNull() ?: throw invalid()
        if (id <= 0 || id > MAX_SAFE) throw invalid()
        val kind = (value["kind"] as? JsonPrimitive)?.takeIf { it.isString }?.content
        if (kind != "function" && kind != "future" && kind != "object" && kind != "plugin") throw invalid()
        val origin = originElement.map {
            val text = (it as? JsonPrimitive)?.takeIf { p -> p.isString }?.content ?: throw invalid()
            if (!endpointOrigin.matches(text)) throw invalid()
            text
        }
        if (home == "true") {
            val entry = exports[id]
            if (entry == null || entry.kind != kind) throw ProtocolException("unknown, released or mismatched reference")
            return entry.value
        }
        // Only a test host takes the far end's plugin definitions; rutis
        // never sends one that is not this side's.
        if (kind == "plugin" && !opts.plugins) throw ProtocolException("plugin definitions from the far end are not supported")
        imports[id]?.let { record ->
            val proxy: Any? = when (record.kind) {
                "function" -> record.function?.get()
                "plugin" -> record.plugin?.get()
                "object" -> record.obj?.get()
                else -> record.future?.get()
            }
            if (proxy != null) {
                if (record.kind != kind || record.origin != origin) throw ProtocolException("invalid repeated grant")
                record.grants++
                return proxy
            }
        }
        val record = Imported(id, kind, origin)
        imports[id] = record
        d.fresh.add(record)
        if (kind == "plugin") {
            val proxy = RemotePlugin(this, record)
            record.plugin = WeakReference(proxy)
            Collector.watch(proxy, this, record)
            return proxy
        }
        if (kind == "object") {
            val proxy = RemoteObject(this, record)
            record.obj = WeakReference(proxy)
            Collector.watch(proxy, this, record)
            return proxy
        }
        return if (kind == "function") {
            val proxy = RemoteFunction(this, record)
            record.function = WeakReference(proxy)
            Collector.watch(proxy, this, record)
            proxy
        } else {
            val proxy = RemoteFuture(this, record)
            record.future = WeakReference(proxy)
            Collector.watch(proxy, this, record)
            proxy
        }
    }

    // ── Outgoing calls ───────────────────────────────────────────

    /** The frame fields of a synchronous call: `sync: true` (#228). */
    private fun waiting(fields: Map<String, JsonElement>, sync: Boolean): Map<String, JsonElement> =
        if (sync) fields + ("sync" to JsonPrimitive(true)) else fields

    private fun invokeFields(target: String, method: String) =
        mapOf("target" to JsonPrimitive(target), "method" to JsonPrimitive(method))

    /**
     * Sends a call now and returns its id and the wait for its result: frames
     * of successive requests go out in that order.
     */
    private fun request(
        op: String,
        fields: Map<String, JsonElement>,
        args: List<Any?>?,
        origin: List<String>,
        chain: List<String>,
        answered: ((Outcome) -> Unit)? = null,
    ): Pair<String, CompletableFuture<Outcome>> {
        synchronized(lock) {
            closeError?.let { throw it }
            if (!handshake) throw IOException("protocol handshake incomplete")
            next++
            if (next > MAX_SAFE) throw IOException("call identifiers exhausted")
            val id = local + next
            val path = LinkedHashSet<String>().apply {
                addAll(chain)
                addAll(origin)
            }
            val frame = LinkedHashMap<String, JsonElement>()
            frame["op"] = JsonPrimitive(op)
            frame["id"] = JsonPrimitive(id)
            frame["path"] = JsonArray(path.map(::JsonPrimitive))
            frame.putAll(fields)
            val grants = ArrayList<Long>()
            // What cannot be sent fails only this call, here (#675).
            if (args != null) {
                try {
                    frame["args"] = encode(args, grants, chain, -1)
                } catch (e: Exception) {
                    rollback(grants)
                    throw if (e is ValueException) blame(e, args, chain, describe(op, fields)) else e
                }
            }
            val data = try {
                compact(JsonObject(frame))
            } catch (e: Exception) {
                rollback(grants)
                throw e
            }
            val limit = sendLimit()
            if (data.size > limit) {
                rollback(grants)
                throw tooLarge(data.size, frame["args"], describe(op, fields), limit)
            }
            val waiter = CompletableFuture<Outcome>()
            // Attached before the frame goes out: it runs on the thread that
            // completes the waiter, the reader as it takes the reply.
            if (answered != null) waiter.thenAccept(answered)
            pending[id] = waiter
            transmit(data)
            return id to waiter
        }
    }

    /** What an outgoing call is, for messages. */
    private fun describe(op: String, fields: Map<String, JsonElement>): String {
        fun field(name: String) = (fields[name] as? JsonPrimitive)?.takeIf { it.isString }?.content
        return when (op) {
            "invoke" -> invocation(field("target") ?: "", field("method") ?: "")
            "call" -> field("method")?.let { "the method $it" } ?: "a function"
            else -> "an awaited result"
        }
    }

    /**
     * A value error of a call's arguments as one of the argument it is in,
     * found by encoding each alone (granting nothing); `lock` is held.
     */
    private fun blame(error: ValueException, args: List<Any?>, chain: List<String>, call: String): ValueException {
        for ((index, arg) in args.withIndex()) {
            val scratch = ArrayList<Long>()
            val failed = try {
                encode(arg, scratch, chain, 0)
                false
            } catch (_: Exception) {
                true
            }
            rollback(scratch)
            if (failed) return ofArgument(error.message, index, call, why = error.reason)
        }
        return ValueException("the arguments of $call: ${error.message}")
    }

    /** A call's message over the limit, blamed on its largest argument. */
    private fun tooLarge(size: Int, args: JsonElement?, call: String, limit: Long): ValueException {
        val items = (args as? JsonObject)?.get("value") as? JsonArray
        val index = items?.indices?.maxByOrNull { compact(items[it]).size }
        return if (index != null) ofArgument(overLimit(size.toLong(), limit), index, call, limit, why = "limit") else ofArguments(overLimit(size.toLong(), limit), call, limit, why = "limit")
    }

    /** Gives up waiting for call `id`; an asynchronous one hears so. */
    private fun abandon(id: String, cancellable: Boolean) {
        val waiting = synchronized(lock) {
            val had = pending.remove(id) != null
            if (had && cancellable) cancelled.add(id)
            had
        }
        if (waiting && cancellable && closeError == null) {
            enqueue(compact(buildJsonObject {
                put("op", "cancel")
                put("id", id)
            }))
        }
    }

    private fun result(outcome: Outcome): Any? {
        outcome.error?.let {
            // A received error's frames are where it reaches the caller here,
            // what it crosses with when thrown on (its `rethrown`).
            if (it is RutisException && it.graph != null) it.fillInStackTrace()
            throw it
        }
        return outcome.value
    }

    private fun waitBlocking(id: String, waiter: CompletableFuture<Outcome>, cancellable: Boolean): Any? {
        val outcome = try {
            waiter.get()
        } catch (e: InterruptedException) {
            abandon(id, cancellable)
            Thread.currentThread().interrupt()
            throw CancellationException("interrupted").apply { initCause(e) }
        } catch (e: ExecutionException) {
            throw e.cause ?: e
        }
        return result(outcome)
    }

    private suspend fun waitSuspend(id: String, waiter: CompletableFuture<Outcome>, cancellable: Boolean): Any? {
        val outcome = try {
            waiter.await()
        } catch (e: CancellationException) {
            abandon(id, cancellable)
            throw e
        }
        val error = outcome.error
        if (error is RutisException && error.graph != null) {
            // Resumed, the thread's stack no longer holds the suspended
            // callers: the coroutine's own frames are where it reaches them.
            val frames = suspendedFrames()
            if (frames.isNotEmpty()) {
                error.stackTrace = frames.toTypedArray()
                throw error
            }
        }
        return result(outcome)
    }

    /** The frames of the suspend functions waiting on this one, innermost first. */
    private suspend fun suspendedFrames(): List<StackTraceElement> = suspendCoroutineUninterceptedOrReturn { continuation ->
        val frames = ArrayList<StackTraceElement>()
        var frame = continuation as? CoroutineStackFrame
        while (frame != null && frames.size < 256) {
            frame.getStackTraceElement()?.let(frames::add)
            frame = frame.callerFrame
        }
        frames
    }

    /**
     * Invokes `method` of `target` on the far end, blocking this thread:
     * synchronously (the far end may call back on this chain while it runs) or
     * as an asynchronous call, which an interrupt cancels.
     */
    fun call(target: String, method: String, args: List<Any?>, sync: Boolean): Any? {
        refuseOnMainThread("$method")
        val (id, waiter) = request("invoke", waiting(invokeFields(target, method), sync), args, emptyList(), CallChain.current())
        return settle(waitBlocking(id, waiter, !sync))
    }

    /** [call], suspending: cancelling the coroutine cancels an asynchronous call. */
    suspend fun callSuspend(target: String, method: String, args: List<Any?>, sync: Boolean): Any? {
        val (id, waiter) = request("invoke", waiting(invokeFields(target, method), sync), args, emptyList(), CallChain.current())
        return settleSuspend(waitSuspend(id, waiter, !sync))
    }

    /**
     * Sends a call now, and returns the wait for its result: frames sent by
     * successive sends go out in that order.
     */
    fun send(target: String, method: String, args: List<Any?>, sync: Boolean): suspend () -> Any? {
        val (id, waiter) = request("invoke", waiting(invokeFields(target, method), sync), args, emptyList(), CallChain.current())
        return { settleSuspend(waitSuspend(id, waiter, !sync)) }
    }

    /**
     * Sends a call nobody waits for, ahead of anything sent later, and tells
     * `answered` its reply as the reply's frame is taken, before the next
     * frame (or at the session's end): the reply's value, or why it failed.
     */
    fun sendAnswered(target: String, method: String, args: List<Any?>, answered: (Any?, Throwable?) -> Unit) {
        val fields = invokeFields(target, method) + ("awaited" to JsonPrimitive(false))
        request("invoke", fields, args, emptyList(), CallChain.current()) { outcome ->
            answered(outcome.value, outcome.error)
        }
    }

    /** Sends a call whose result nobody awaits, ahead of anything sent later. */
    fun notify(target: String, method: String, args: List<Any?>) {
        try {
            val fields = invokeFields(target, method) + ("awaited" to JsonPrimitive(false))
            val (id, _) = request("invoke", fields, args, emptyList(), emptyList())
            // Its reply, when it comes, is a late one: dropped.
            synchronized(lock) { pending.remove(id) }
        } catch (_: Exception) {
        }
    }

    /**
     * Sends a call as [notify] does, and returns a future completed once the
     * far end answered it (whatever the answer) or the session ended; `failed`
     * is told why when the far end refuses the call or it cannot be sent.
     */
    fun announce(target: String, method: String, args: List<Any?>, failed: ((Throwable) -> Unit)? = null): CompletableFuture<Unit> {
        val done = CompletableFuture<Unit>()
        val waiter = try {
            request("invoke", invokeFields(target, method), args, emptyList(), emptyList()).second
        } catch (e: Exception) {
            failed?.invoke(e)
            done.complete(Unit)
            return done
        }
        waiter.whenComplete { outcome, _ ->
            if (outcome != null && outcome.error != null && !outcome.ended) failed?.invoke(outcome.error)
            done.complete(Unit)
        }
        return done
    }

    /**
     * A call that waits for rutis is refused on an application's main
     * thread (design §11.3 #3): it would freeze the interface, and rutis may
     * need that thread to answer. A `suspend` function waits without it.
     */
    private fun refuseOnMainThread(what: String) {
        if (arcships.rutis.internal.onMainThread()) {
            throw IllegalStateException("$what waits for rutis: not on the main thread; call it as a suspend function or from another thread")
        }
    }

    /** Calls a function of the far end synchronously, blocking this thread. */
    fun callFunction(function: RemoteFunction, args: List<Any?>, sync: Boolean = true): Any? {
        refuseOnMainThread("a function of the far end")
        synchronized(lock) { check(function.record) }
        val fields = waiting(mapOf("reference" to JsonPrimitive(function.record.id)), sync)
        val (id, waiter) = request("call", fields, args, emptyList(), CallChain.current())
        return settle(waitBlocking(id, waiter, !sync))
    }

    /** Calls a function of the far end synchronously, suspending. */
    suspend fun callFunctionSuspend(function: RemoteFunction, args: List<Any?>, sync: Boolean = true): Any? {
        synchronized(lock) { check(function.record) }
        val fields = waiting(mapOf("reference" to JsonPrimitive(function.record.id)), sync)
        val (id, waiter) = request("call", fields, args, emptyList(), CallChain.current())
        return settleSuspend(waitSuspend(id, waiter, !sync))
    }

    /** Calls the method `method` of an object of the far end, blocking this thread. */
    fun callMethod(target: RemoteObject, method: String, args: List<Any?>, sync: Boolean = true): Any? {
        refuseOnMainThread("an object of the far end")
        synchronized(lock) { check(target.record) }
        val fields = waiting(mapOf("reference" to JsonPrimitive(target.record.id), "method" to JsonPrimitive(method)), sync)
        val (id, waiter) = request("call", fields, args, emptyList(), CallChain.current())
        return settle(waitBlocking(id, waiter, !sync))
    }

    /** Calls the method `method` of an object of the far end, suspending. */
    suspend fun callMethodSuspend(target: RemoteObject, method: String, args: List<Any?>, sync: Boolean = false): Any? {
        synchronized(lock) { check(target.record) }
        val fields = waiting(mapOf("reference" to JsonPrimitive(target.record.id), "method" to JsonPrimitive(method)), sync)
        val (id, waiter) = request("call", fields, args, emptyList(), CallChain.current())
        return settleSuspend(waitSuspend(id, waiter, !sync))
    }

    private fun awaitRequest(future: RemoteFuture): Pair<String, CompletableFuture<Outcome>> {
        synchronized(lock) { check(future.record) }
        return request("await", mapOf("reference" to JsonPrimitive(future.record.id)), null, future.record.origin, CallChain.current())
    }

    /** Waits for `value` while it is a future, blocking. */
    fun settle(value: Any?): Any? {
        if (value is RemoteFuture) refuseOnMainThread("a result of the far end")
        var current = value
        while (current is RemoteFuture) {
            val future = current
            future.settled?.let { current = result(it); continue }
            val (id, waiter) = awaitRequest(future)
            val outcome = try {
                Outcome(waitBlocking(id, waiter, true), null)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Throwable) {
                Outcome(null, e)
            }
            future.settled = outcome
            current = result(outcome)
        }
        return current
    }

    /** Waits for `value` while it is a future, suspending. */
    suspend fun settleSuspend(value: Any?): Any? {
        var current = value
        while (current is RemoteFuture) {
            val future = current
            future.settled?.let { current = result(it); continue }
            val (id, waiter) = awaitRequest(future)
            val outcome = try {
                Outcome(waitSuspend(id, waiter, true), null)
            } catch (e: CancellationException) {
                throw e
            } catch (e: Throwable) {
                Outcome(null, e)
            }
            future.settled = outcome
            current = result(outcome)
        }
        return current
    }

    /** Waits until no call that is the far end's business runs, at most `timeoutMillis`. */
    fun drain(timeoutMillis: Long) {
        val waiter = synchronized(lock) {
            if (active == 0 || closeError != null) return
            CompletableFuture<Unit>().also { draining.add(it) }
        }
        try {
            waiter.get(timeoutMillis, TimeUnit.MILLISECONDS)
        } catch (_: TimeoutException) {
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
    }

    private fun finish() {
        val drains = synchronized(lock) {
            active--
            if (active == 0) ArrayList(draining).also { draining.clear() } else emptyList()
        }
        for (drain in drains) drain.complete(Unit)
    }

    // ── Incoming frames ──────────────────────────────────────────

    private fun string(frame: JsonObject, field: String, error: String): String =
        (frame[field] as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw ProtocolException(error)

    private fun receive(frame: JsonObject) {
        val op = (frame["op"] as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw ProtocolException("invalid frame")
        // A field this side does not know fails by the frame's scope, never the
        // session (#635, protocol §9): the handshake for `hello`, the call for a
        // call or reply frame, nothing for `release`/`cancel`.
        val unknown = unknownFields(frame)
        synchronized(lock) {
            if (closeError != null) return
            if (op == "hello") {
                if (unknown.isNotEmpty()) throw IncompatibleException("incompatible session: unknown field ${quotedFields(unknown)} in hello")
                if (handshake) throw ProtocolException("duplicate protocol handshake")
                greet(frame)
                handshake = true
                ready.complete(Unit)
                return
            }
            if (!handshake) throw ProtocolException("request before protocol handshake")
        }
        when (op) {
            "return", "throw" -> {
                val id = string(frame, "id", "invalid response")
                var fresh: List<Imported> = emptyList()
                val waiter: CompletableFuture<Outcome>?
                val outcome: Outcome
                synchronized(lock) {
                    outcome = when {
                        // A reply carrying a field this side does not know fails
                        // only the call waiting for it (#635); its value is not
                        // read, as the value of a reply that cannot be taken is.
                        unknown.isNotEmpty() -> Outcome(null, badFrame(op, unknown))
                        op == "return" -> {
                            val d = Decoding(null)
                            val value = decode(frame["value"], d)
                            val refused = d.refused
                            if (refused != null) {
                                // A value this side cannot take fails the call
                                // waiting for it; the references it carried go back.
                                fresh = d.fresh
                                Outcome(null, refused)
                            } else {
                                Outcome(value, null)
                            }
                        }
                        else -> Outcome(null, decodeError(frame["error"]))
                    }
                    waiter = pending.remove(id)
                }
                releaseAll(fresh)
                if (waiter == null) {
                    // A late reply to a call of ours given up takes its
                    // cancelled entry with it (#1099); a notification's has
                    // none. Any other is a fault.
                    synchronized(lock) { cancelled.remove(id) }
                    if (issued(id)) return
                    throw ProtocolException("response for unknown call")
                }
                waiter.complete(outcome)
            }
            "cancel" -> {
                val id = string(frame, "id", "invalid cancel")
                val (call, signal, known) = synchronized(lock) {
                    val held = running[id]
                    val signal = signals[id]
                    val known = held != null || signal != null
                    if (known) {
                        // The call keeps running where it started; its result
                        // is dropped and the cancel acknowledged. The caller
                        // gets exactly one resolution: this ack or the reply
                        // written before the cancel was read (protocol 5,
                        // #1099).
                        suppressed.add(id)
                    }
                    Triple(held, signal, known)
                }
                signal?.cancel()
                if (call != null) {
                    call.job.cancel()
                    call.thread?.interrupt()
                }
                if (known) {
                    enqueue(compact(buildJsonObject {
                        put("op", "ack")
                        put("id", id)
                    }))
                }
            }
            "ack" -> {
                val id = string(frame, "id", "invalid ack")
                // The callee resolved the cancel; one whose entry is gone
                // crossed the reply that cleared it.
                synchronized(lock) { cancelled.remove(id) }
            }
            "release" -> synchronized(lock) {
                val reference = (frame["reference"] as? JsonPrimitive)?.takeIf { !it.isString }?.content?.toLongOrNull()
                    ?: throw ProtocolException("unknown, released or mismatched reference")
                val entry = exports[reference] ?: throw ProtocolException("unknown, released or mismatched reference")
                val count = (frame["count"] as? JsonPrimitive)?.takeIf { !it.isString }?.content?.toLongOrNull()
                if (count == null || count <= 0 || count > entry.grants) throw ProtocolException("invalid reference release count")
                entry.grants -= count
                if (entry.grants == 0L) forget(reference)
            }
            else -> invocation(op, frame, unknown)
        }
    }

    /** Whether `id` names a call this side made. */
    private fun issued(id: String): Boolean {
        if (!id.startsWith(local)) return false
        val rest = id.substring(local.length)
        if (!sequence.matches(rest)) return false
        val n = rest.toLongOrNull() ?: return false
        return synchronized(lock) { n <= next }
    }

    private fun versionMismatch(frame: JsonObject, localVersion: Int): String {
        val far = frame["version"]?.toString() ?: "none"
        val mismatch = "the far end speaks protocol $far, this side $localVersion"
        val version = (frame["version"] as? JsonPrimitive)?.takeIf { !it.isString }?.content?.toIntOrNull()
        if (version == null || version == localVersion) return mismatch
        if (version > localVersion) return "$mismatch: upgrade this side (io.github.arcships:rutis)"
        val implementation = frame["implementation"] as? JsonObject
        val name = (implementation?.get("name") as? JsonPrimitive)?.content
        val ver = (implementation?.get("version") as? JsonPrimitive)?.content
        if (name != null && ver != null) return "$mismatch: upgrade the far end ($name $ver)"
        return "$mismatch: upgrade the far end"
    }

    private fun capabilitiesOf(frame: JsonObject): List<String> =
        (frame["capabilities"] as? JsonArray)?.mapNotNull { (it as? JsonPrimitive)?.takeIf { p -> p.isString }?.content } ?: emptyList()

    /** Reads the far end's handshake; `lock` is held. */
    private fun greet(frame: JsonObject) {
        val version = (frame["version"] as? JsonPrimitive)?.takeIf { !it.isString }?.content?.toIntOrNull()
        val endpoint = opts.endpoint
        if (version != ENDPOINT_PROTOCOL) throw IncompatibleException("incompatible session: " + versionMismatch(frame, ENDPOINT_PROTOCOL))
        val far = (frame["endpoint"] as? JsonPrimitive)?.takeIf { it.isString }?.content
        if (far == null || !endpointId.matches(far)) throw IncompatibleException("incompatible session: the far end named no valid endpoint")
        if (endpoint.expected != null && endpoint.expected != far) {
            throw EndpointMismatchException("endpoint mismatch: the far end greeted as $far, but ${endpoint.expected} is the expected endpoint")
        }
        if (far == endpoint.local) throw EndpointMismatchException("endpoint mismatch: the far end greeted as this endpoint ($far)")
        remote = "$far:"
        val capabilities = capabilitiesOf(frame)
        greeting = Greeting(far, frame["implementation"], capabilities)
        declared = capabilities
        required()
    }

    /** Refuses a far end lacking a capability [Options.require] lists; `lock` is held. */
    private fun required() {
        for (capability in opts.require) {
            if (capability !in declared) {
                throw RefusedException(opts.refuse?.invoke(capability) ?: "the far end does not declare $capability")
            }
        }
    }

    /** Validates an incoming call and starts it on a thread of its own. */
    private fun invocation(op: String, frame: JsonObject, unknown: List<String>) {
        val invalid = { ProtocolException("invalid invocation") }
        if (op != "invoke" && op != "call" && op != "get" && op != "await") throw invalid()
        // `awaited`, when it is there, is a boolean (SESS-83, §8.1).
        frame["awaited"]?.let {
            val awaited = it as? JsonPrimitive
            if (awaited == null || awaited.isString || (awaited.content != "true" && awaited.content != "false")) {
                throw ProtocolException("invalid awaited")
            }
        }
        val id = (frame["id"] as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw invalid()
        val pathElement = frame["path"] as? JsonArray ?: throw invalid()
        val path = pathElement.map { (it as? JsonPrimitive)?.takeIf { p -> p.isString }?.content ?: throw invalid() }
        var args: List<Any?> = emptyList()
        var method: String? = null
        var target = ""
        var property = ""
        var entry: Export? = null
        var refused: Throwable? = null
        var fresh: List<Imported> = emptyList()
        val call: Running
        val business: Boolean
        synchronized(lock) {
            if (!id.startsWith(remote) || !sequence.matches(id.substring(remote.length))) throw invalid()
            if (id in path) throw invalid()
            val seq = id.substring(remote.length).toLongOrNull()
            if (seq == null || seq <= received || seq > MAX_SAFE) throw ProtocolException("invalid or repeated invocation identity")
            received = seq
            val methodElement = frame["method"]
            if (methodElement != null && methodElement != JsonNull) {
                method = (methodElement as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw ProtocolException("invalid method")
            }
            if (op == "get") property = string(frame, "property", "invalid property")
            // The kind of reference `call`/`get`/`await` names, looked up below
            // the unknown fields: a frame with an unknown field fails its call
            // before the reference is looked at.
            val kind = if (op == "invoke") {
                val targetElement = frame["target"] ?: throw invalid()
                target = (targetElement as? JsonPrimitive)?.takeIf { it.isString }?.content ?: throw invalid()
                if (method == null) throw invalid()
                null
            } else when {
                op == "await" -> "future"
                op == "get" || method != null -> "object"
                else -> "function"
            }
            // A call frame carrying a field this side does not know fails only
            // this call (#635): it is answered by a throw, and neither the
            // reference it names nor its arguments are read. Its id was taken
            // above, as a completed call's is, so a repeat does not run it.
            if (unknown.isNotEmpty()) refused = badFrame(op, unknown)
            business = when {
                op == "invoke" -> target != ""
                refused == null -> true
                else -> false
            }
            if (kind != null && refused == null) {
                val reference = (frame["reference"] as? JsonPrimitive)?.takeIf { !it.isString }?.content?.toLongOrNull()
                    ?: throw ProtocolException("unknown, released or mismatched reference")
                val found = exports[reference]
                if (found == null || found.kind != kind) throw ProtocolException("unknown, released or mismatched reference")
                entry = found
            }
            if ((op == "invoke" || op == "call") && refused == null) {
                val d = Decoding(id)
                d.arguments = true
                args = arguments(decode(frame["args"], d))
                // Arguments this side cannot take fail the call: it is
                // answered by a throw, and the references they carried go back.
                refused = d.refused
                fresh = d.fresh
            }
            if (business) active++
            call = Running(id, Job())
            running[id] = call
        }
        val chain = path + id
        // What it is, for a result that cannot be sent.
        val described = when (op) {
            "invoke" -> invocation(target, method ?: "")
            "call" -> method?.let { "the method $it" } ?: "a function"
            "get" -> "the property $property"
            else -> null
        }
        var then: (suspend () -> Any?)? = null
        val arrive = opts.arrive
        if (arrive != null && op == "invoke" && target == "" && refused == null) {
            try {
                then = CallChain.with(chain) { arrive(method!!, args) }
            } catch (e: Throwable) {
                then = { throw e }
            }
        }
        val runMethod = method
        val runEntry = entry
        val thread = Thread({
            try {
                execute(call, chain, refused, fresh, described) {
                    when {
                        then != null -> then!!.invoke()
                        op == "invoke" -> (opts.dispatch ?: throw IllegalStateException("no target $target"))(target, runMethod!!, args)
                        op == "await" -> throw IllegalStateException("this side exports no futures")
                        op == "get" -> (runEntry!!.value as ExportedObject).get(property)
                        runMethod != null -> (runEntry!!.value as ExportedObject).call(runMethod, args)
                        else -> (runEntry!!.value as Exported).body(args)
                    }
                }
            } finally {
                if (business) finish()
            }
        }, "rutis-call-$id")
        thread.isDaemon = true
        call.thread = thread
        thread.start()
    }

    /** A call's argument list. */
    private fun arguments(decoded: Any?): List<Any?> = when (decoded) {
        is List<*> -> decoded
        Undefined, null, JsonNull -> emptyList()
        is JsonArray -> decoded.toList()
        else -> listOf(decoded)
    }

    private fun execute(
        call: Running,
        chain: List<String>,
        refused: Throwable?,
        fresh: List<Imported>,
        described: String?,
        body: suspend () -> Any?,
    ) {
        CallChain.local.set(chain)
        if (refused != null) {
            releaseAll(fresh)
            respond(call.id, null, refused, chain, described)
            return
        }
        var value: Any? = null
        var failure: Throwable? = null
        try {
            value = runBlocking(call.job + CallChain.element(chain)) { body() }
        } catch (e: InterruptedException) {
            failure = CancellationException("cancelled").apply { initCause(e) }
        } catch (e: Throwable) {
            failure = e
        }
        Thread.interrupted()
        respond(call.id, value, failure, chain, described)
    }

    /**
     * Answers call `id`, a call of `described` (for messages): a result that
     * cannot be sent (a value the far end does not take, a message over the
     * limit) is answered with an error saying why instead (#675).
     */
    private fun respond(id: String, value: Any?, failure: Throwable?, chain: List<String>, described: String?) {
        val data: ByteArray
        synchronized(lock) {
            running.remove(id)
            signals.remove(id)
            val wasSuppressed = suppressed.remove(id)
            if (closeError != null) return
            if (wasSuppressed) {
                // The cancel was acknowledged already: the result is dropped
                // and no reply follows (#1099).
                return
            }
            var error = failure
            var encoded: ByteArray? = null
            if (error == null) {
                val grants = ArrayList<Long>()
                try {
                    val wire = try {
                        encode(value, grants, chain, 0)
                    } catch (e: ValueException) {
                        throw ofResult(e.message, described, why = e.reason)
                    }
                    val bytes = compact(buildJsonObject {
                        put("op", "return")
                        put("id", id)
                        put("value", wire)
                    })
                    val limit = sendLimit()
                    if (bytes.size > limit) throw ofResult(overLimit(bytes.size.toLong(), limit), described, limit, why = "limit")
                    encoded = bytes
                } catch (e: Throwable) {
                    rollback(grants)
                    error = e
                    encoded = null
                }
            }
            fun short(message: String) = compact(buildJsonObject {
                put("op", "throw")
                put("id", id)
                put("error", buildJsonObject {
                    put("name", "Error")
                    put("message", message)
                })
            })
            data = encoded ?: try {
                val thrown = compact(buildJsonObject {
                    put("op", "throw")
                    put("id", id)
                    put("error", encodeError(error!!))
                })
                // An error too large to send: a short one saying so.
                val limit = sendLimit()
                if (thrown.size > limit) {
                    val what = "the error ${errorName(error!!)}" + (described?.let { " of $it" } ?: "")
                    short("$what: ${overLimit(thrown.size.toLong(), limit)}")
                } else {
                    thrown
                }
            } catch (_: Exception) {
                short(error?.message ?: "")
            }
        }
        transmit(data)
    }
}

/** How deep lists and objects nest in a JSON value. */
fun jsonDepth(value: JsonElement): Int = when (value) {
    is JsonArray -> 1 + (value.maxOfOrNull(::jsonDepth) ?: 0)
    is JsonObject -> 1 + (value.values.maxOfOrNull(::jsonDepth) ?: 0)
    else -> 0
}

/** `write` of `value` once it is on the path, or the cycle that it is. */
private inline fun inside(value: Any, seen: MutableList<Any>, write: () -> JsonElement): JsonElement {
    if (seen.any { it === value }) throw cyclic()
    seen.add(value)
    try {
        return write()
    } finally {
        seen.removeAt(seen.lastIndex)
    }
}

/** A plain value as JSON data: undefined inside data becomes null (design V10). */
fun plain(value: Any?): JsonElement = plain(value, mutableListOf())

/**
 * `value` as data, `seen` being the containers on the path by identity: a
 * list or map that holds itself says so (design D3) instead of recursing.
 */
private fun plain(value: Any?, seen: MutableList<Any>): JsonElement = when (value) {
    null, Undefined -> JsonNull
    is JsonElement -> value
    is String -> JsonPrimitive(value)
    is Char -> JsonPrimitive(value.toString())
    is Boolean -> JsonPrimitive(value)
    is Double -> if (value.isNaN() || value.isInfinite()) throw notFinite(value) else JsonPrimitive(value)
    is Float -> if (value.isNaN() || value.isInfinite()) throw notFinite(value.toDouble()) else JsonPrimitive(value.toDouble())
    is Long -> if (value > MAX_SAFE || value < -MAX_SAFE) throw ValueException("the integer $value is beyond ±(2^53-1): it crosses as a bigint") else JsonPrimitive(value)
    is Int, is Short, is Byte -> JsonPrimitive(value as Number)
    is List<*> -> inside(value, seen) { JsonArray(value.map { plain(it, seen) }) }
    is Map<*, *> -> inside(value, seen) {
        JsonObject(value.entries.associate { (k, v) ->
            (k as? String ?: throw ValueException("a record key is not a string")) to plain(v, seen)
        })
    }
    is Throwable -> buildJsonObject {
        put("name", errorName(value))
        put("message", errorMessage(value))
    }
    else -> throw ValueException("${value.javaClass.name} cannot cross the boundary")
}

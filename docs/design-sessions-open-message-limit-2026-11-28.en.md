# The per-message limit of a `sessions.open` channel

[中文](design-sessions-open-message-limit-2026-11-28.md)

Status: final, implemented (0.24 not released); date: 2026-11-28.
Issue: [#1411](https://github.com/arcships/rutis/issues/1411).

## 1. What it is like now

Session protocol 5 (0.23) lets one call transparently exceed the transport's per-message limit (`SESS-84`–`SESS-88`): when an encoded frame is larger than the channel's limit, the sender cuts it into `chunk` frames and the receiver reassembles them into one ordinary message. But a channel a connection plugin hands to the host has nowhere to declare its limit: `FarSender`, made by `rutis/sessions.open(far)`, does not implement `Sender::max_message()`, so it returns `None`.

So protocol 5 works between a Rust host and a language runtime, but not across a connection plugin's transport. rutis-network's Go TCP bridge is the concrete case: its `far.send` frames with a four-byte length prefix and takes at most 16 MiB per frame; a 17 MiB encoded frame is handed to it whole, the bridge ends the connection with `frame-too-large`, and the caller sees `peer-gone`. The plugin knows its limit is 16 MiB but has no argument to tell `sessions.open`; raising the bridge's limit to 32 MiB made the same round trip succeed. What is missing is the declaration, not chunking itself (rutis-network PR #16).

## 2. Decisions

**D1 `sessions.open` gains an optional second argument, `options = { maxMessage? }`.** `maxMessage` is the limit on one message this channel carries, in bytes: the most `far.send` takes. The call shape:

```ts
interface Options { maxMessage?: number }
open(far: Far, options?: Options): Near
```

**Dropped:** putting `maxMessage` in the `far` record. Node passes `far` as an object with methods, by object reference; `open` is synchronous and cannot read a data field off that reference. A second argument parses synchronously for both record callers (Python, Go) and object callers (Node), and leaves old calls untouched.

**Dropped:** having each plugin slice large values itself. That pushes slicing, retry and reassembly into every connection plugin and business call, while protocol 5 already has them.

**D2 The declaration is wired only into the existing `Sender::max_message()`.** `open` keeps `maxMessage` on `FarSender`; when the session opens, it still calls `Sender::max_message()`. Slicing, reassembly and capability negotiation stay as protocol 5 defines them: no wire change, no new capability, no change to `chunk` frames.

**D3 An invalid declaration fails fast; nothing is silently truncated.** `maxMessage` must fit the session's own greeting and at least one `chunk` frame (the latter measured from the actual serialized metadata of its `transfer`, not a fixed margin). The larger of the two is the minimum; with the default capabilities and a one-character endpoint it is 303 bytes. Zero, a negative number, a fraction, a non-number, and a value beyond the host's `usize` all fail that `open` with `bad-argument`, naming the value and the accepted range. `{}` and `null` mean the same as leaving it out.

**D4 `maxMessage` is only the channel's per-message limit; `max_transfer` remains the session's total budget.** The first is declared by the connection plugin; the second is set by the host with `SessionOptions::max_transfer` or `RUTIS_MAX_TRANSFER` (256 MiB by default). Declaring `maxMessage` neither raises nor lowers `max_transfer`.

**D5 Without negotiated `chunked`, the old behavior stands.** Declaring `maxMessage` does not let an over-limit frame skip capability negotiation: when both sides did not declare `chunked`, a call over `maxMessage` still fails with `bad-value` and no frame is written; no message over the declared limit is sent.

**D6 Old calls are unchanged.** `open(far)` still makes a channel whose `max_message()` is `None`; transports with no limit, such as a memory channel, behave as before.

## 3. Rules

- The argument is only a record, as `Value::Data` or `Value::Record`; a second argument that is not a record, or that has fields other than `maxMessage`, fails `open`. `null`, or no second argument, declares nothing.
- A record `far` (Python, Go, …) that carries its own `maxMessage` field fails `open` with a pointer to the second argument, rather than being silently ignored.
- A third argument fails `open`.
- A valid declaration is kept as `Some(bytes)`; `FarSender::max_message()` returns it. It does not change after the session opens.
- When both sides declared `chunked`, a frame over `maxMessage` is cut by `Chunk::frames` into slices of at most `min(8 MiB, (maxMessage - room) / 4 * 3)` bytes; `room` is the serialized metadata of that `chunk` frame with its real `transfer`, `seq` and `last` (not a constant 256), so a long endpoint id shrinks the slice and every `chunk` frame still fits `maxMessage`. If an encoded `chunk` would still be over the limit (a safeguard; it should not happen), the writer does not hand it to `far.send`; the session ends with a transport error naming the frame's size and the limit.
- When the whole frame is over the session's `max_transfer`, the sender fails only that call before slicing, as `SESS-71` says, with `limit` set to `max_transfer`; this takes precedence over `maxMessage`.
- A receiver whose own `max_transfer` is exceeded ends the session as `SESS-87` says; `maxMessage` is only the sender's declaration about this end's transport and does not change the reassembly cap.
- Protocol version, capability strings and the `chunk` frame format are unchanged; the change is only in the Rust host's `rutis/sessions` service.

### 3.1 Errors

| Case | Code | Text (verbatim) |
| --- | --- | --- |
| `maxMessage` is not a number | `bad-argument` | `rutis/sessions.open maxMessage must be a number of bytes` |
| A negative integer | `bad-argument` | `rutis/sessions.open maxMessage -1 must be a positive number of bytes` |
| A fraction | `bad-argument` | `rutis/sessions.open maxMessage must be a whole number of bytes` |
| Below the minimum (0–302 with the default capabilities and a one-character id) | `bad-argument` | `rutis/sessions.open maxMessage 0 is too small: at least 303 bytes, the session's greeting and one chunk frame` |
| Beyond the host's `usize` (64-bit shown) | `bad-argument` | `rutis/sessions.open maxMessage is too large for this host: at most 18446744073709551615 bytes` |
| Another field in the options | `bad-argument` | `rutis/sessions.open options have no field "max_transfer": only maxMessage` |
| The second argument is not a record | `bad-argument` | `rutis/sessions.open options are a record: { maxMessage }` |
| A record `far` carrying `maxMessage` | `bad-argument` | `rutis/sessions.open: maxMessage goes in the second argument, { maxMessage }` |
| A third argument | `bad-argument` | `rutis/sessions.open takes far = { send, close } and, optionally, { maxMessage }` |

Without negotiated `chunked`, a frame over the declared limit fails only that call and the session goes on, with the text `SESS-71` gives, for example:

```text
svc.take: argument 2 cannot be sent: the message would be 17825803 bytes, over the limit of 16777216 bytes (16 MiB)
```

`data` is `{"argument":2,"limit":16777216,"part":"argument"}`, code `bad-value`. That frame is never handed to `far.send`.

A `chunk` that would still be over the declared limit after slicing by its real metadata (a safeguard; it should not happen) is not handed to `far.send`: the session ends with a transport error whose reason is `a chunk frame would be <n> bytes, over the channel's limit of <limit> bytes`.

## 4. What developers see

### Connection plugin authors

**Success.** Declare what `send` takes in `open`'s second argument; nothing else changes:

```ts
const near = ctx.use('rutis/sessions').open({
  send: m => socket.send(m),
  close: why => socket.close(),
}, { maxMessage: 16 * 1024 * 1024 })
```

With 0.24 on both ends, a 17 MiB value is cut into three `chunk` frames (8 MiB, 8 MiB, 1 MiB), about 10.67 MiB each in base64; `send` never sees a message over 16 MiB, and the business code at the far end still writes one call. Returning the same 17 MiB value works the same path in reverse, and `send` again never sees more than 16 MiB. Python passes the options as a second dictionary: `sessions.open({"send": send, "close": close}, {"maxMessage": 16 << 20})`. Go's service interface gains the second argument:

```go
type Options struct {
    MaxMessage int `json:"maxMessage,omitempty"`
}

type Sessions struct {
    Open func(context.Context, Far, Options) (Near, error)
}
```

**Failure.** `open` fails while the plugin loads, with code `bad-argument`; if the plugin does not handle it, its row fails and the host prints that row's state. The developer fixes `maxMessage` within the range in the table, or drops the second argument.

**Concepts to learn:** one more, `maxMessage`: the most bytes one message on this channel may be. Slicing and reassembly remain between the runtimes.

### Host authors and deployers

- No required configuration and no new environment variable. The connection plugin writes `maxMessage` in its code; the session's total budget is still `max_transfer` / `RUTIS_MAX_TRANSFER`.
- With a plugin declaring 16 MiB and a far end runtime declaring `chunked`, a 17 MiB call succeeds, with no new output line beyond the normal business output.
- With an older far end that does not declare `chunked`, a 17 MiB call fails with `bad-value`, and the session and other calls go on; declaring the limit does not make `chunk` frames go out.
- If the plugin declares more than its `send` really takes, or the far end does not follow the protocol, an over-limit message ends the channel and the session fails with `peer-gone`; that is a wrong declaration, and the host cannot correct it.
- If the receiver's own `max_transfer` is smaller, reassembly over it ends the session with `chunked transfer <id>: over the limit of <n> bytes`.

**Concepts to learn:** none new; know that a connection plugin's `maxMessage` is the channel's per-message limit and `RUTIS_MAX_TRANSFER` is the session's total budget.

### Runtime authors

The wire format and the `chunked` capability are unchanged. There is no new field, frame or rule on the runtime side; it keeps declaring `chunked` and takes `chunk` frames as protocol 5 says.

## 5. Compatibility and migration

- Calls of `open(far)` keep their shape, return value and errors; a 0.24 host still accepts a one-argument call.
- A 0.24 connection plugin on a 0.23 or earlier host: the old `sessions.open` ignores the second argument, so the declaration has no effect, and a whole frame over the channel's limit still breaks the channel as before. Plugin and host must move to 0.24 together for transparent chunking. This is listed under "not guaranteed" in the release notes.
- Protocol 5 is unchanged, so no migration guide is needed; the 0.24 release notes list the new optional argument.

## 6. Implementation

- Rust: `crates/rutis-bridge/src/session/plugin/open.rs` parses the second argument, checks it against the larger of the actual local greeting (`greeting_min`, reusing `Greet`'s endpoint encoding) and `chunks::MIN_MESSAGE_LIMIT` (260), and gives it to `FarSender`; `Connection::open_with` checks the greeting once more before sending it, and `write_bytes_locked` never hands a frame over the declared limit and not chunked to the plugin.
- Docs: the `sessions.open` section of `docs/guide/plugin-api.md`/`.en.md`; `SESS-70` in `docs/protocol-session.md`/`.en.md`.
- Tests: unit tests in `open.rs` cover valid and invalid values, the greeting minimum, `FarSender::max_message`, a 17 MiB value in chunks and the next call, no negotiated `chunked`, and exceeding `max_transfer`; `crates/rutis-loader/tests/rows/sessions_open.rs` runs real Node and Python connection plugins, and a real TCP + Go connection plugin (four-byte length prefix, 16 MiB per frame), through a 17 MiB argument, the same 17 MiB returned whole, and the per-frame limit.
- Follow-up (rutis-network, outside this repository): the TCP bridge declares `maxMessage: 16 << 20` in `sessions.open` and adds a real-TCP 17 MiB call. The Go TCP fixture in this repository already runs the same path.

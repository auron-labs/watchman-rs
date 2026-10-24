# Additional Java and Ruby SDK contracts

This document covers the Java client/transport/BSER libraries and the Ruby
native BSER extension in the pinned modern snapshot
(`765774121ba10a0d4bd8c458a8a76ab44af2dfa5`) and the Watchman 4.9 baseline
(`8e0ba724d85de2c89f48161807e878667b9ed089`). Public Java declarations are
enumerated individually in [additional-sdks.inventory.json](additional-sdks.inventory.json).
Implementation-only/package-private helpers are distinguished from exposed
types. Claims are source inspection, not runtime qualification.

## Java client API

Java API names below use their source declaration signatures. API calls return
Guava `ListenableFuture` where stated; command errors complete those futures
exceptionally as `WatchmanException`, retaining the full response map when the
server supplied an `error` response. Call `start()` once to begin the connection's
incoming reader before relying on responses or subscriptions, and call `close()`
to stop processing and close the output stream and attached transport.

### `com.facebook.watchman.WatchmanClient`

The interface declares `clock(Path)` and `clock(Path, Number syncTimeout)`,
`watch(Path)`, `watchDel(Path)`, `subscribe(Path, Map<String,Object>, Callback)`,
`unsubscribe(SubscriptionDescriptor)`, `unsubscribeAll()`, `version()`,
`version(List<String> optionalCapabilities, List<String> requiredCapabilities)`,
`run(List<Object>)`, `start()`, and `close() throws IOException`. The paths are
made absolute and converted to strings by `WatchmanClientImpl`. `watch` uses
`watch-project`, gated by a memoized required capability check for
`cmd-watch-project`; a missing capability fails its future with
`WatchmanException`. The version overload sends the supplied optional and
required capability lists in an options object. `run` forwards a caller-formed
command array.

`SubscriptionDescriptor` is a nested immutable abstract value type with
`root(): String`, `name(): String`, and a root/name-based `hashCode()` override.
Its generated implementation is private by the Immutables style. `subscribe`
allocates names `sub-0`, `sub-1`, …, substitutes an empty map when `query` is
null, registers the listener, and returns the descriptor after the initial
command response. Notifications are routed by `root` and `subscription` to the
registered `Callback`. `unsubscribe` returns false immediately for an unknown
descriptor and otherwise returns the server `deleted` value. `unsubscribeAll`
returns the implementation's aggregate boolean (true when any result was
false); do not treat it as an exact count. Sources: [WatchmanClient.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanClient.java#L27)
and [WatchmanClientImpl.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanClientImpl.java#L46).

`WatchmanClientImpl` publicly exposes `WatchmanClientImpl(WatchmanTransport) throws IOException`;
its other public methods are the interface implementations just described. Its
test constructor taking a `Callable`, `OutputStream`, and capability supplier is
package-private and not part of the exposed API.

### `WatchmanConnection`, callbacks, and errors

`WatchmanConnection` constructors are:

| Signature | Meaning |
|---|---|
| `(WatchmanTransport) throws IOException` | Transport-backed connection; no unilateral or command listener. |
| `(WatchmanTransport, Optional<Collection<String>> unilateralLabels, Optional<Callback> unilateralCallback) throws IOException` | Transport-backed connection with event-label matching and callback. |
| `(WatchmanTransport, Optional<Collection<String>>, Optional<Callback>, Optional<WatchmanCommandListener>) throws IOException` | Same with command lifecycle listener. |
| `(Callable<Map<String,Object>> incomingMessageGetter, OutputStream outgoingMessageStream)` | Stream adapter without owned transport or callbacks. |
| `(Callable<Map<String,Object>>, OutputStream, Optional<WatchmanCommandListener>)` | Stream adapter with send/receive lifecycle listener. |
| `(Callable<Map<String,Object>>, OutputStream, Optional<Collection<String>>, Optional<Callback>)` | Stream adapter with unilateral event routing. |
| `(Callable<Map<String,Object>>, OutputStream, Optional<Collection<String>>, Optional<Callback>, Optional<WatchmanCommandListener>, Optional<WatchmanTransport>)` | Full injection constructor; optional transport is owned and closed. |

The remaining public methods are `run(Object command): ListenableFuture<Map<String,Object>>`,
`start(): void`, and `close() throws IOException`. `run` queues a command and
serializes it as BSER; calls are serialized on a single outgoing executor.
Incoming messages matching any configured unilateral label are sent to the
callback and do not dequeue a command. Other messages satisfy the oldest queued
command; a response containing `error` produces `WatchmanException`, whose
`getResponse(): Map<String,Object>` returns that response (constructors without
a response return null). A unilateral message with no callback fails queued
commands. The `WatchmanCommandListener` event methods are `onStart()`,
`onSent()`, and `onReceived()`: invoked when a queued call starts, after its
serialized output is written, and after the matching response is received.
`Callback.call(Map<String,Object>) throws Exception` handles asynchronous
messages. `Deserializer.deserialize(InputStream): Map<String,Object> throws
IOException` defines the connection's decoder contract. Sources:
[WatchmanConnection.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanConnection.java#L49),
[Callback.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/Callback.java#L12),
[Deserializer.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/Deserializer.java#L14),
and [WatchmanException.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanException.java#L20).

`WatchmanTransport` extends `Closeable` and declares `getInputStream()` and
`getOutputStream()`; implementations must also close. `WatchmanTransportUnavailableException`
has public no-argument, message, and message-plus-cause constructors. The public
`CapabilitiesStrategy.checkWatchProjectCapability(WatchmanClient)` blocks on
the version future, returns whether `cmd-watch-project` is true, and returns
false for missing capability data or `InterruptedException`/`ExecutionException`
(it does not reinterrupt the thread). Sources: [WatchmanTransport.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanTransport.java#L14),
[WatchmanTransportUnavailableException.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanTransportUnavailableException.java#L19),
and [CapabilitiesStrategy.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/CapabilitiesStrategy.java#L28).

### Discovery and native transports

`WatchmanTransportBuilder()` and `CapabilitiesStrategy()` have implicit public
no-argument constructors; their useful methods are static. `WatchmanTransportBuilder.discoverTransport()` searches `PATH` for `watchman`
and waits forever (`0, TimeUnit.SECONDS`). The overload
`discoverTransport(long duration, TimeUnit unit)` uses that same executable and
the caller timeout; `discoverTransport(Path watchmanPath, long duration,
TimeUnit unit)` uses the explicit executable. Each invokes
`watchman --output-encoding=bser get-sockname`, decodes the `sockname` result,
then opens a Windows named pipe on Windows or Unix domain socket otherwise.
It throws `WatchmanTransportUnavailableException` for missing executable,
process-start failure, interruption, timeout (`Integer.MIN_VALUE` process
result), nonzero status, output/BSER decoding failure, or transport creation
failure. A decoded object missing `sockname` reaches a Guava precondition and
raises `IllegalArgumentException`; a decoded non-map top-level value can raise
`ClassCastException` from `Deserializer`. Source: [WatchmanTransportBuilder.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanTransportBuilder.java#L77).

`UnixDomainSocket.createSocketWithPath(Path)` creates/connects a native AF_LOCAL
stream socket and throws `IOException` on native errors; its public overrides
are `getInputStream`, `getOutputStream`, `shutdownInput`, `shutdownOutput`,
`close`, `read()`/`read(byte[],int,int)`, and `write(int)`/`write(byte[],int,int)`.
Callers own and should close the exposed streams as well as the socket. Reads
map native zero-byte EOF to `-1`; writes require the full requested byte count.
The JNA bridge and reference-counted fd classes are package-private despite
public members and are not externally accessible SDK types. `WindowsNamedPipe(String)`
opens the named pipe for overlapped I/O; it implements `WatchmanTransport` with
`getInputStream`, `getOutputStream`, and `close`. Its stream reads/writes wait
for an exact requested length and raise `IOException` on Windows API failure or
short transfer. `WindowsNamedPipeLibrary` is a public JNA interface extending
JNA's `WinNT`; it declares wrappers `GetOverlappedResult`, `ReadFile`,
`CreateFile`, `CreateEvent`, `CloseHandle`, `WriteFile`, and `GetLastError`, plus
the public `INSTANCE` binding. Inherited `WinNT` members are supplied by JNA,
not defined by Watchman. Sources: [UnixDomainSocket.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/unixsocket/UnixDomainSocket.java#L52),
[WindowsNamedPipe.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/windowspipe/WindowsNamedPipe.java#L28),
and [WindowsNamedPipeLibrary.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/windowspipe/WindowsNamedPipeLibrary.java#L18).

### Java BSER and environment helpers

`BserSerializer()` exposes `serializeToStream(Object, OutputStream)` and
`serializeToBuffer(Object, ByteBuffer)`. The accepted recursive values are
Boolean, null, String, Double, Byte/Short/Integer/Long, maps with String
keys, and lists; other types fail. String encoding is strict UTF-8. The output
is BSER v1 and uses native byte order. The stream serializer closes the channel
it creates over the supplied stream after writing. `serializeToBuffer` advances
the buffer position and may return a newly allocated larger buffer.

Although the serializer's type branch checks both `Float` and `Double`, it
casts to `Double`; a `Float` therefore raises `ClassCastException` in this
source. Java decodes strings as strict UTF-8 and cannot preserve arbitrary
non-UTF-8 filename bytes.

`BserDeserializer(KeyOrdering)` exposes `deserializeBserValue(InputStream)`
returning String/Number/List/Map/null, and
`deserialize(InputStream): Map<String,Object>`, which casts the decoded top
level value and therefore fails for non-map roots. `KeyOrdering` values are
`UNSORTED` (linked insertion-order map) and `SORTED` (natural key order).
`BserEofException` extends `IOException` and has message and message/cause
constructors. The decoder accepts BSER v1 framing only, rejects invalid,
negative, incomplete, or > `Integer.MAX_VALUE` payload lengths and malformed
UTF-8, and preserves object insertion order in unsorted mode. The public opcode
constants are `BSER_ARRAY=0x00`, `BSER_OBJECT=0x01`, `BSER_STRING=0x02`,
`BSER_INT8=0x03`, `BSER_INT16=0x04`, `BSER_INT32=0x05`, `BSER_INT64=0x06`,
`BSER_REAL=0x07`, `BSER_TRUE=0x08`, `BSER_FALSE=0x09`, `BSER_NULL=0x0a`,
`BSER_TEMPLATE=0x0b`, `BSER_SKIP=0x0c`. Java has no BSER v2 header or Unicode
string opcode constant in this API. Sources: [BserSerializer.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/bser/BserSerializer.java#L36),
[BserDeserializer.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/bser/BserDeserializer.java#L42),
and [BserConstants.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/bser/BserConstants.java#L14).

`FileFinder` exposes `EXISTS`, `IS_EXECUTABLE`, and `IS_REGULAR_FILE` path
predicates; `combine(prefixes, base, suffixes)` returns every prefix/base/suffix
combination as an immutable set (null/empty prefix or suffix sets mean no
prefix/suffix); and four `getOptionalFile` overloads for one name or a set of
possible names, each with optional `Function<Path,Boolean>` filter. It searches
directories in order, then names in order, and returns the first match or
`Optional.absent()`. `ExecutableFinder` exposes `getExecutable(Path, ImmutableMap<String,String>)`,
`getOptionalExecutable(Path, ImmutableMap<String,String>)`, and
`getOptionalExecutable(Path, ImmutableCollection<Path>, ImmutableCollection<String>)`.
The apparent public `apply` methods in its source belong to private anonymous
`Function` adapters, not the public class. The finder searches platform
paths/suffixes and executable predicate; the required form throws
`RuntimeException` when absent. `ExecutableFinder()` has an implicit public
no-argument constructor. Sources: [FileFinder.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/environment/FileFinder.java#L23)
and [ExecutableFinder.java](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/environment/ExecutableFinder.java#L31).

## Ruby native extension

The Ruby API exposes three native module methods: `RubyWatchman.load(serialized)`,
`RubyWatchman.dump(serializable)`, and `RubyWatchman.query(query, socket)`;
the packaged Ruby wrapper also defines `RubyWatchman::VERSION`. Both pinned
trees report gem version `0.0.2`; the Java POM identifies
`com.facebook.watchman:watchman-lib:1.0-SNAPSHOT` in both trees. The Ruby
gemspec derives its version from the constant, and the extension is
built from `ext/ruby-watchman/watchman.c`. Source links: [modern C extension](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/ruby/ruby-watchman/ext/ruby-watchman/watchman.c#L466),
[modern module exports](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/ruby/ruby-watchman/ext/ruby-watchman/watchman.c#L660),
[modern version constant](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/ruby/ruby-watchman/lib/ruby-watchman/version.rb#L7),
[legacy version constant](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/ruby/ruby-watchman/lib/ruby-watchman/version.rb#L4),
[modern Java POM](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/pom.xml#L5),
[legacy Java POM](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/java/pom.xml#L5),
and [gemspec](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/ruby/ruby-watchman/ruby-watchman.gemspec#L5).

`load` accepts a Ruby string/coercible value (via Ruby `StringValue`) containing exactly one
BSER v1 PDU. It returns arrays, hashes, strings, integers, floats, booleans, or
nil; templates become arrays of hashes and the skip marker omits a hash key.
Decoded strings are `ASCII-8BIT` byte strings; file path/string bytes are not UTF-8
normalized. `StringValue` type failures raise `TypeError`. It raises `ArgumentError` for undersized/bad headers, wrong binary
marker, empty payload, payload-length/termination mismatch, malformed integer,
truncated string/array/hash/template/double data, or bad marker; unsupported
value opcodes raise `TypeError`. The decoder requires exact PDU length and
doesn't accept trailing bytes after that PDU.

`dump` accepts Array, Hash, String, signed 64-bit Integer, Float, true, false,
and nil recursively; hash keys are coerced with `StringValue`. Unsupported Ruby
types raise `TypeError`; integer conversion outside signed 64-bit range raises
Ruby conversion errors. It returns an `ASCII-8BIT` string containing a BSER v1 PDU,
with binary marker `00 01`, an int64 payload-size header, and native-endian
integer/double/length payloads. String bytes are copied as-is. There is no
BSER v2 header support.

`query` serializes its first argument with `dump`, obtains a file descriptor by
calling `socket.fileno`, writes one whole PDU with `send`, peeks the response
header, reads the framed PDU with `recv`, and returns the decoded payload. It
does not close the socket. When the descriptor was already blocking, it sets
the existing flags with `O_NONBLOCK` cleared and restores them; when the
descriptor was nonblocking, this code leaves it nonblocking. Restore failure
raises `RuntimeError`. System calls raise `SystemCallError`; short-send, header,
allocation, or receive failures raise `RuntimeError` (OOM allocation uses
`NoMemoryError`). Invalid decoded payload values can separately raise the
decoder's `ArgumentError`/`TypeError`. The socket must support `fileno`; this helper
does not add reconnect, retry, or multi-frame queue management. These details
are visible in [query implementation](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/ruby/ruby-watchman/ext/ruby-watchman/watchman.c#L552)
and [decoder/encoder](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/ruby/ruby-watchman/ext/ruby-watchman/watchman.c#L20).

## Version and source differences

The Java public declarations and command behavior are equivalent in both
snapshots; modern `WatchmanConnection` marks incoming and outgoing executor
threads as daemon threads, while legacy creates non-daemon threads ([modern](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/java/src/com/facebook/watchman/WatchmanConnection.java#L139),
[legacy](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/java/src/com/facebook/watchman/WatchmanConnection.java#L147)). The Java
Maven coordinates/version and Ruby gem version are
also equal. Dependency versions differ in the POM (modern JUnit 4.13.1 versus
legacy 4.12; production dependencies are unchanged). Ruby packaging metadata,
license text, native build files, and specs changed, but the four exported
methods, version constant, BSER v1 encodings, and their C-level implementation
contract remain the same. The pinned legacy source paths are under `java/src/`
and `ruby/ruby-watchman/`; modern paths have the `watchman/` prefix.

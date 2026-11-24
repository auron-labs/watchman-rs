# API reference

## `watchman-client`

The `watchman-client` crate is the main Rust integration point for Watchman.
Use the import name `watchman_client`. The daemon crate temporarily re-exports
this API through `watchman` for existing callers, but new code should depend on
`watchman-client` directly.

### Key exports

Use `watchman_client::prelude::*` for the common entry points:

- `Connector`
- `Client`
- `ResolvedRoot`
- `CanonicalPath`
- `expr::*`
- `fields::*`
- `pdu::*`
- `query_result_type!`

`watchman_client::Value` re-exports `serde_bser::value::Value`.

### Connection discovery

`Connector::new()` (also `Connector::default()`) captures `WATCHMAN_SOCK` at
construction. An endpoint set with `Connector::endpoint(...)` or the platform
builders below takes precedence over the captured value. Without either, it
runs:

```sh
watchman --output-encoding bser-v2 get-sockname
```

Builder methods can override those defaults with:

- `Connector::watchman_cli_path(...)`
- `Connector::endpoint(...)`
- `Connector::unix_domain_socket(...)`
- `Connector::named_pipe_path(...)`

The public transport uses Unix domain sockets on Unix and named pipes on Windows.

### Errors

`watchman_client::Error` carries no third-party types: serialization and
deserialization failures hold a boxed `std::error::Error + Send + Sync`, and a
failed connection is `Error::Connect { endpoint, source }` on every platform.
`Display` and `Debug` omit protocol bytes, server messages and endpoint paths;
those stay available as fields.

### Common `Client` methods

The crate exposes ergonomic wrappers around the main Watchman commands, including:

- `version()`
- `watch_list()`
- `state_enter()` / `state_leave()`
- `resolve_root()`
- `query()`
- `subscribe()`
- `glob()`
- `clock()`
- `get_config()`
- `register_trigger()` / `remove_trigger()` / `list_triggers()`
- `get_asserted_states()`

`query()` and `subscribe()` set the request's `fields` from the result type and
its `relative_root` from the `ResolvedRoot`, replacing any value in the request
they are given.

`generic_request()` (hidden from the rendered docs) sends any request and turns
a server error response into `Error::WatchmanServerError`, except when the
response type is `Value`, which returns the response unchanged.

`resolve_root()` is the usual first step: it takes a `CanonicalPath` (from `CanonicalPath::canonicalize`), asks Watchman to resolve the project root, and returns a `ResolvedRoot` containing the project root plus any relative path inside it.

### Typed query results

Use `query_result_type!` with the field types in `watchman_client::fields` to define typed query results. The crate documents fields such as `NameField`, `ModeAndPermissionsField`, `MTimeField`, `SizeField`, and `InodeNumberField`.

Example from the crate docs:

```rust
use watchman_client::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut client = Connector::new().connect().await?;
    let resolved = client.resolve_root(CanonicalPath::canonicalize(".")?).await?;
    let files = client.glob(&resolved, &["**/*.rs"]).await?;
    println!("files: {files:#?}");
    Ok(())
}
```

### PDU types

`watchman_client::pdu` contains request/response types such as:

- `GetSockNameResponse`
- `GetConfigResponse`
- `WatchProjectResponse`
- `QueryRequestCommon`
- `SubscribeRequest`
- `ClockRequest`
- `SyncTimeout` and `DEFAULT_SYNC_TIMEOUT_MS`

## `serde_bser`

The `serde_bser` crate provides BSER support for serde-based code. It reports
failures with its own `serde_bser::Error`; it does not depend on `anyhow`.

Public API from `crates/serde_bser/src/lib.rs`:

- `from_slice()` / `from_reader()` decode one BSER v1 or v2 frame within
  `frame::Limits::REQUEST`. `from_slice_with_header()` also returns the frame's
  `FrameHeader` (`version`, `capabilities`, `total_len`) for callers that need
  the header negotiation, and `from_slice_with_limits()` does the same within
  the `Limits` the caller passes.
- `serialize()` (v2), `serialize_v1()`, and `serialize_with_options()` with
  `SerializerOptions::v1()`, `v2(capabilities)`, and `v2_error(capabilities)`
  encode a frame.
- `value::Value` and `bytestring::ByteString` represent dynamic values and byte
  paths without UTF-8 decoding.
- `frame::FrameHeader::parse()` and `frame::complete_frame_len()` size a frame
  from its header before it is buffered; `complete_frame_len()` returns the
  frame size only once the whole frame is in the buffer. Both take a
  `frame::Limits` (`max_frame_bytes`, the largest frame and string, and
  `max_items`, the largest array, object or template and template expansion).
  `Limits::REQUEST` (`MAX_FRAME_BYTES`, 16 MiB, and `MAX_REQUEST_ITEMS`, 1,000,000)
  is what a daemon applies to the requests it reads. `Limits::RESPONSE` imposes
  no size or item limit, which is what `watchman-client`, the CLI and
  `unison-fsmonitor` use for responses: a query result can exceed 16 MiB or
  1,000,000 files. Nesting depth is limited to 128 levels under either, and no
  buffer is sized from a length or count before the bytes that back it arrive.
- `BSER_CAP_DISABLE_UNICODE`, `BSER_MAGIC`, `BSER_VERSION_1`, `BSER_VERSION_2`,
  and the `BSER_*` opcode constants are the wire constants shared by the daemon,
  the client, and tests.

## `unison-fsmonitor`

`unison-fsmonitor` is an executable protocol helper, rather than a Rust API
that applications should embed. It implements Unison's V1 stdin/stdout
filesystem-monitor protocol and keeps stdout protocol-only. Its library target
(`unison_fsmonitor`) exposes the protocol codec, monitor state, backend trait,
and the runtime and Watchman backends to the executable and its tests.

Use `UNISON_FSMONITOR_BACKEND=auto` (default), `watchman`, or `notify` to
select the backend. `auto` chooses only once at the first watch and never
silently replaces the active backend.

## Notes

- `watchman` accepts `--named-pipe-path` on Unix for CLI compatibility and ignores it; Unix domain socket startup uses `--unix-listener-path` or the default per-user runtime socket path when omitted.
- The public API surface is larger than listed here; this page covers the entry points most useful for application integration.

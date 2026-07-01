# API reference

## `watchman`

The `watchman` crate is the main Rust integration point for Watchman.

### Key exports

Use `watchman::prelude::*` for the common entry points:

- `Connector`
- `Client`
- `ResolvedRoot`
- `CanonicalPath`
- `expr::*`
- `fields::*`
- `pdu::*`
- `query_result_type!`

`watchman::Value` re-exports `serde_bser::value::Value`.

### Connection discovery

`Connector::new()` uses `WATCHMAN_SOCK` if it is present. Otherwise it runs:

```sh
watchman --output-encoding bser-v2 get-sockname
```

You can override discovery with:

- `Connector::watchman_cli_path(...)`
- `Connector::unix_domain_socket(...)`

The current public transport implementation is Unix domain sockets only.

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

`resolve_root()` is the usual first step: it canonicalizes the path, asks Watchman to resolve the project root, and returns a `ResolvedRoot` containing the project root plus any relative path inside it.

### Typed query results

Use `query_result_type!` with the field types in `watchman::fields` to define typed query results. The crate documents fields such as `NameField`, `ModeAndPermissionsField`, `MTimeField`, `SizeField`, and `InodeNumberField`.

Example from the crate docs:

```rust
use watchman::prelude::*;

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

`watchman::pdu` contains request/response types such as:

- `GetSockNameResponse`
- `GetConfigResponse`
- `WatchProjectResponse`
- `QueryRequestCommon`
- `SubscribeRequest`
- `ClockRequest`
- `SyncTimeout`

## `serde_bser`

The `serde_bser` crate provides BSER support for serde-based code.

Public API from `crates/serde_bser/src/lib.rs`:

- `from_slice()`
- `from_reader()`
- `ser`
- `value`

## Notes

- `watchman` accepts `--named-pipe-path` on Unix for CLI compatibility and ignores it; Unix domain socket startup uses `--unix-listener-path` or the default per-user runtime socket path when omitted.
- The public API surface is larger than listed here; this page covers the entry points most useful for application integration.

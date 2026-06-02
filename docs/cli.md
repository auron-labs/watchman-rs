# CLI reference

The `watchman` binary now carries both the daemon entrypoint and the currently implemented diagnostic subcommands.

## `watchman`

The binary in `crates/watchman/src/main.rs` exposes two diagnostic subcommands in addition to daemon startup flags:

- `audit`
- `rage`

## `watchman audit`

Defined in `crates/watchman/src/audit.rs`.

```sh
watchman audit /path/to/repo
```

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. |
| `--settle_period=<ms>` | unset | Wait this many milliseconds for filesystem notifications to settle. |
| `--settle_timeout=<ms>` | unset | Fail if the settle period is not reached before this timeout. |
| `--sync_timeout=<secs>` | `120` | Seconds to wait for the Watchman query result. |

### Behavior

- Resolves the target root through `watchman::Connector`.
- Connection precedence is `--socket`, then `WATCHMAN_SOCK`, then `watchman --output-encoding bser-v2 get-sockname`.
- Skips `.watchman-cookie-*` entries when comparing filesystem state.
- Prints a diff between Watchman results and the filesystem.

### Exit codes

- `0` — no differences were found.
- `1` — filesystem differences were found.
- `2` — the Watchman query failed, including timeout-style failures.

## `watchman rage`

Defined in `crates/watchman/src/rage/mod.rs`.

```sh
watchman rage
```

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. |

`rage` collects diagnostic output and waits for the helper commands to finish. It shells out to `watchman`, including `get-sockname`, `debug-status`, `debug-get-subscriptions`, and `debug-get-asserted-states`.

## Notes

- If the first argument is not `audit` or `rage`, `watchman` falls back to the daemon startup parser in `crates/watchman/src/args.rs`.

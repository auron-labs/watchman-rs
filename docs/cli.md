# CLI reference

The `watchman` binary carries the daemon entrypoint, diagnostic subcommands, and a compatibility request mode for direct Watchman socket commands.

## `watchman`

The binary in `crates/watchman/src/main.rs` exposes diagnostic subcommands in addition to daemon startup flags:

## `unison-fsmonitor`

The `unison-fsmonitor` binary takes no normal command-line arguments. Unison
finds it by executable name and sends V1 commands on stdin. Do not invoke it
through a shell wrapper that writes stdout: its stdout is reserved for
protocol replies, while all diagnostics use stderr.

- `diag`
- `audit`
- `rage`

It also accepts direct request-style invocations such as:

```sh
watchman --output-encoding bser get-sockname
watchman --server-encoding json --output-encoding bser-v2 get-sockname
watchman --no-spawn --output-encoding bser get-sockname
watchman --sockname=/tmp/watchman-rs.sock
watchman --pretty debug-status
watchman --pretty --no-pretty get-sockname
watchman --named-pipe-path \\\\.\\pipe\\watchman-test get-sockname
watchman --sockname=/tmp/watchman-rs.sock debug-get-subscriptions /path/to/repo
watchman -U /tmp/watchman-rs.sock get-sockname
printf '["get-sockname"]\n' | watchman -j --sockname=/tmp/watchman-rs.sock
printf '<bser request>' | watchman -j --sockname=/tmp/watchman-rs.sock
printf '["query","/path/to/repo",{"fields":["name"]}]\\n' | watchman -j --no-spawn
```

Daemon startup also supports upstream-style inherited-listener mode:

```sh
watchman --foreground --inetd --unix-listener-path=/tmp/watchman.sock
watchman -f -u /tmp/watchman.sock -o /tmp/watchman.log --log-level=0
```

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

- Resolves the target root through `watchman_client::Connector` (re-exported by the daemon crate for compatibility).
- Connection precedence is `--socket`, then `WATCHMAN_SOCK`, then `watchman --output-encoding bser-v2 get-sockname`.
- Skips `.watchman-cookie-*` entries when comparing filesystem state.
- Prints a diff between Watchman results and the filesystem.

### Exit codes

- `0` — no differences were found.
- `1` — filesystem differences were found.
- `2` — the Watchman query failed, including timeout-style failures.

## `watchman diag`

Defined in `crates/watchman/src/diag.rs`.

```sh
watchman diag
```

Use `watchman diag` when collecting diagnostics to share with a support or
development team. It reports daemon discovery, client connection, watcher,
query, and failure summaries while withholding endpoint and repository paths,
configuration and environment values, command output, and state or log file
contents.

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. The path is not printed in the report. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. The path is not printed in the report. |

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

`rage` is a legacy diagnostic entry point for Facebook builds. In non-Facebook
builds it does not inspect local state; it prints a short redirect to
`watchman diag` instead. Use `watchman diag` for the supported shareable
diagnostic report in all builds.

## Notes

- `watchman --foreground` runs the daemon in the current terminal; Ctrl-C
  stops it. A request-mode invocation without `--foreground` can auto-spawn a
  background daemon. Stop a running daemon without spawning one with
  `watchman --no-spawn shutdown-server`; set `WATCHMAN_SOCK` first for a custom
  listener.
- If the first argument is not `audit`, `diag`, or `rage`, `watchman` falls back to the daemon startup parser in `crates/watchman/src/args.rs`.
- In Unix compatibility request mode, socket resolution is `--sockname`, then
  `WATCHMAN_SOCK`, then the published discovery file
  `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sockname` (or
  `${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sockname` when
  `XDG_RUNTIME_DIR` is unset), then the default socket at the matching path
  with `.sock` in place of `.sockname` when it exists. The discovery file is
  an owner-only regular text file containing one socket path. If none connect,
  the CLI background auto-spawns at the selected explicit/environment endpoint
  or default socket unless `--no-spawn` is present.
- Invoking `watchman` with no command now follows the upstream null-command behavior: it connects to the daemon, spawning it if needed, and exits successfully without printing a response.
- The upstream short aliases `-U` / `-u` / `-o` / `-f` are accepted for compatibility alongside `--sockname`, `--unix-listener-path`, `--logfile`, and `--foreground`.
- `--log-level=0|1|2` is accepted for daemon startup compatibility and currently maps to `off`, `error`, and `debug`.
- `--named-pipe-path` is accepted as a compatibility flag on Unix and ignored by the current Unix-domain transport implementation.
- When `--sockname` or `--unix-listener-path` is supplied to a compatibility request and no daemon is reachable there, the CLI now also auto-spawns against that explicit socket path unless `--no-spawn` is present.
- When `--no-spawn` is set and no daemon is reachable, the CLI matches upstream by trying local client mode for the supported subset (`query`, `find`, `version`, `list-capabilities`, `get-sockname`) unless `--no-local` is also present.
- `--inetd` adopts an inherited listening socket on stdin instead of binding its own Unix listener, matching the upstream inherited-listener mode used by socket activation supervisors.
- `--output-encoding=bser` matches upstream CLI behavior and uses legacy BSER v1 framing.
- `--output-encoding=bser-v2` uses explicit BSER v2 framing.
- `--output-encoding=bser-v1` is rejected in compatibility request mode, matching the upstream CLI.
- `--server-encoding=json|bser|bser-v2` controls the CLI<->daemon wire format independently of stdout encoding.
- Without `--persistent`, request mode returns after complete response envelopes arrive instead of waiting for socket close; `--persistent` remains attached until the server closes the connection.
- Positional compatibility request arguments stay stringly typed like upstream; use `-j` / `--json-command` for structured JSON payloads such as query objects.
- `-j` and `--json-command` accept a single JSON array or BSER request on stdin instead of parsing positional argv request arguments.
- BSER `-j` input preserves the incoming BSER framing version on stdout unless `--output-encoding` explicitly selects something else.
- `--no-pretty` is accepted and overrides `--pretty`, forcing compact JSON output.

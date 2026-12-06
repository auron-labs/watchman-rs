# CLI reference

The `watchman` binary carries the daemon entrypoint, diagnostic subcommands, and a compatibility request mode for direct Watchman socket commands.

## `watchman`

The binary in `crates/watchman/src/main.rs` exposes diagnostic subcommands in addition to daemon startup flags:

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

Defined in `crates/watchman/src/cli/audit.rs`.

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
- Crawls the filesystem with the daemon's own ignore rules, so `ignore_dirs` entries at any depth and paths matching `ignore_globs` are left out, as are the version control directories.
- Prints a diff between Watchman results and the filesystem.

### Exit codes

- `0` — no differences were found.
- `1` — filesystem differences were found.
- `2` — Watchman could not be audited: it was unreachable, the root could not be resolved, or the query failed, including timeout-style failures.

## Background logging and `debug-status`

On Unix, a background daemon started by request-mode auto-spawn writes a log by
default. The default path is derived from the selected statefile by replacing
its final extension with `.log`; for the default runtime socket this is
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.log` (or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.log` when `XDG_RUNTIME_DIR` is
unset). With `--no-save-state`, the selected socket path becomes the base
instead, with its final extension replaced by `.log`. See
the [configuration reference](configuration.md#daemon-logging-and-health) for
custom-path examples, rotation, and log-level precedence. If the derived log or
its `.1` rotated sibling would equal the selected statefile or listener path,
`.log` is appended to the log filename until both paths are distinct; for
example, a statefile named `watchman.log` uses `watchman.log.log`.

`debug-status` returns a live diagnostic snapshot. Its daemon-wide fields are:

| Field | Meaning and units |
| --- | --- |
| `version` | Protocol version. |
| `connections` | Number of client handlers currently serving accepted connections. |
| `threads` | Linux process thread count, read from `/proc/self/task`; JSON `null` when unavailable. |
| `thread_count_source` | `procfs` when the count was read, otherwise `unavailable`. No estimated fallback is used. |
| `current_global_lock_hold_ms` | Age in milliseconds of the currently held global protocol-state lock, as a floating-point number; `0.0` when it is not held. This is not a historical maximum. |
| `roots` | Array of active root records, described below. |
| `clients` | The requesting session only, with `state` (always `idle`), `owner` and `subscriptions`; this is not a list of all daemon connections. |

Each root record includes `path`, `cancelled` and its compatibility alias
`canceled`, `fstype`, `watcher`, `uptime` (seconds), `crawl_status`,
`done_initial`, `health`, `pending_watcher_events`, `warning`,
`failure_reason`, and `recrawl_info`. `recrawl_info` is `null` or contains a
reason, a clock `at_tick`, and a warning. `watcher` is the root's watcher
backend selection after resolving `auto` (for example, `inotify` on Linux); it
does not by itself mean the backend is attached.

`crawl_status` is `pending`, `crawling`, `recrawling`, or `idle`; `done_initial`
is boolean. `health` is `unhealthy` for a canceled root or one with a failure
reason; otherwise it is `starting` until the initial crawl finishes, `degraded`
when a warning is present, `healthy` when the watcher is attached with no
warning, or `unknown` when the initial crawl is done but no watcher is
attached. `pending_watcher_events` counts queued watcher-channel messages
(including queued error notifications), not individual paths, view changes, or
debug history. It decreases as messages are consumed and is a count, not a
queue limit.

The lock duration is measured from acquisition. Holds of 100 ms or longer are
logged at error level when the configured log level allows errors. Status is a
snapshot and may change between requests; it is not an alpha-readiness claim.

## `watchman diag`

Defined in `crates/watchman/src/cli/diag.rs`.

```sh
watchman diag
```

Use `watchman diag` when collecting diagnostics to share with a support or
development team. It reports daemon discovery, client connection, watcher,
query, and failure summaries while withholding endpoint and repository paths,
configuration and environment values, command output, and state or log file
contents.

The `debug-status` section summarizes the daemon's connection, thread and root
counts from a `debug-status` request. The `state-log` section reports whether
the state and log files the daemon writes beside its socket (see
[Background logging](#background-logging-and-debug-status)) exist; it never
reads them.

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. The path is not printed in the report. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. The path is not printed in the report. |

## `watchman rage`

Defined in `crates/watchman/src/cli/diag.rs`.

```sh
watchman rage
```

### Flags

| Flag | Default | Meaning |
| --- | --- | --- |
| `--socket=PATH` | unset | Connect to this Unix socket instead of using `WATCHMAN_SOCK` or CLI discovery. |
| `--watchman-cli-path=PATH` | unset | Use this `watchman` binary for `get-sockname` fallback discovery. |

`rage` is a legacy diagnostic entry point. It accepts its flags but ignores
them, does not inspect local state, and prints a short redirect to
`watchman diag`. Use `watchman diag` for the supported shareable diagnostic
report.

## Notes

- `watchman --foreground` runs the daemon in the current terminal; Ctrl-C
  stops it. A request-mode invocation without `--foreground` can auto-spawn a
  background daemon. Stop a running daemon without spawning one with
  `watchman --no-spawn shutdown-server`; set `WATCHMAN_SOCK` first for a custom
  listener.
- A first argument of `audit`, `diag`, or `rage` runs that subcommand and takes only its own flags. Anything else is a daemon startup or a request, parsed by the one grammar in `crates/watchman/src/cli/args.rs`; `--` ends option parsing, so `watchman trigger /r name -- echo -v` registers the trigger instead of printing the version. Errors in the value of a request or daemon flag, and invalid combinations of request and daemon flags (such as `-j` with words, `--foreground` with words or client options, `--pretty` with BSER output, or conflicting listener aliases), exit with status 64 (`EX_USAGE`); other usage errors use clap's status 2, including `audit` or `rage` placed after an option. `watchman help` is sent to the daemon as a request; `--help` and `-h` print usage. `-v` and `--version` print the version.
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
- Without `--persistent`, request mode returns after complete response envelopes arrive instead of waiting for socket close. With `--persistent`, decoded responses are written and flushed as they arrive while the connection remains open; server EOF is reported as an unsuccessful exit. JSON, BSER v1, and BSER v2 output retain their selected encoding.
- Positional compatibility request arguments stay stringly typed like upstream; use `-j` / `--json-command` for structured JSON payloads such as query objects.
- `-j` and `--json-command` accept a single JSON array or BSER request on stdin instead of parsing positional argv request arguments.
- Client request flags are listed in `watchman --help`. The stdin flag is lowercase `-j`.
- Stdin request mode sends the request as soon as one complete JSON array or BSER frame arrives; callers can keep stdin open while reading responses, including with `--persistent`.
- BSER `-j` input preserves the incoming BSER framing version on stdout unless `--output-encoding` explicitly selects something else.
- `--no-pretty` is accepted and overrides `--pretty`, forcing compact JSON output.

## `unison-fsmonitor`

The `unison-fsmonitor` binary takes no normal command-line arguments. Unison
finds it by executable name and sends V1 commands on stdin. Do not invoke it
through a shell wrapper that writes stdout: its stdout is reserved for
protocol replies, while all diagnostics use stderr.

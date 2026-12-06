# Configuration

## Configuration sources and precedence

### Daemon startup arguments

`watchman` parses these command-line arguments in `crates/watchman/src/cli/args.rs`:

## `unison-fsmonitor`

`unison-fsmonitor` has no normal command-line flags because Unison starts it
and controls it over stdin/stdout. Its stdout is reserved for the V1 protocol;
set `RUST_LOG` only for diagnostics written to stderr.

| Variable | Values | Default | Meaning |
| --- | --- | --- | --- |
| `UNISON_FSMONITOR_BACKEND` | `auto`, `watchman`, `notify` | `auto` | Select or require a backend. |
| `UNISON_FSMONITOR_WATCHMAN` | executable path | unset | Watchman discovery executable. |
| `WATCHMAN_SOCK` | endpoint path | unset | Direct daemon endpoint. |
| `RUST_LOG` | tracing filter | `warn` | Send helper diagnostics to stderr. |

Selection is delayed until the first `START`: `auto` tries the endpoint,
explicit executable, sibling `watchman`, and then `PATH`; it uses recursive
native notifications only when that initial Watchman selection fails. An
active backend is never replaced at runtime.

The helper bounds a protocol line to 64 KiB, an individual decoded argument
to 16 KiB, its backend event queue to 256 events, and its pending-path set to
4,096 entries. Exceeding an event or pending-path limit schedules a whole
replica rescan rather than dropping a change. Every Watchman connection
attempt, including the first, is bounded to 2 s. A lost Watchman connection marks
the replica dirty, retries after 100 ms, 500 ms, and 2 s, and exits with a V1
protocol error only if recovery is exhausted. Recovery retains each validated
canonical watch target; if a watched directory was deleted during the outage,
the helper resubscribes from its nearest existing directory ancestor. The
connection gap still schedules a whole-replica rescan, and failed watch
restoration remains subject to the same bounded retries.

| Argument | Required | Purpose |
| --- | --- | --- |
| `--foreground` | no | Keep the daemon in the foreground instead of starting a background daemon. |
| `--unix-listener-path=PATH` | no | Unix socket path the daemon binds to. If omitted, defaults to the per-user runtime socket path (see below). |
| `--logfile=PATH` | no | Write daemon logs to this file; Unix background mode otherwise derives a default logfile. |
| `--log-level` | no | Set the log filter: `0` for `off`, `1` for `error`, or `2` for `debug`. |
| `--verbose` | no | Also write enabled log messages to stderr. |
| `--statefile=PATH` | no | Override the listener-derived protocol-state path. Unusable state is skipped with a warning and is not overwritten during that daemon run. |
| `--no-save-state` | no | Disable statefile restore and persistence. |
| `--pidfile=PATH` | no | Write the daemon PID through a process lock file. |
| `--named-pipe-path=PATH` | no (no-op on Unix) | Windows named-pipe path. It is accepted on Unix for CLI compatibility and ignored by the Unix-domain transport. |

When `--unix-listener-path` is omitted for daemon startup, `watchman` binds the default per-user runtime socket path constructed by `default_socket_path()` in `crates/watchman/src/daemon/paths.rs`: `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock` (falling back to `${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sock` when `XDG_RUNTIME_DIR` is unset). An explicit `--unix-listener-path` or `--sockname` always wins over the default.

Unless `--no-save-state` is supplied, Unix daemon startup persists state adjacent
to its selected listener. The normal default listener
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock` therefore uses
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.state`; when `XDG_RUNTIME_DIR` is
unset, the corresponding fallback is
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state`. A custom listener `/path/name`
uses `/path/name.state`, including `/path/name.sock.state` for a listener named
`/path/name.sock`.

### Daemon logging and health

On Unix, a background daemon started by request-mode auto-spawn writes a log by
default; `--logfile=PATH` (or `-o PATH`) selects an explicit path instead. When
no explicit path is given, the default logfile is the selected statefile with
its final extension replaced by `.log`: `.state` becomes `.log`,
`/path/name.state` becomes `/path/name.log`, and `/path/name.sock.state`
becomes `/path/name.sock.log`.
With `--no-save-state`, no statefile is selected and the daemon uses the
selected listener path with its final extension replaced by `.log` instead
(for example, `/path/name.sock` becomes `/path/name.log`). An explicit
`--statefile` supplies the base for the derived log unless `--no-save-state`
disables state handling.

The daemon avoids aliasing the selected statefile or listener with either the
active log or its rotated sibling (`<logfile>.1`). If the normal `.log` path
collides, it appends `.log` to the log filename until both paths are distinct.
For example, a statefile `/path/state.log` uses `/path/state.log.log`, and a
statefile `/path/state.log.1` also uses `/path/state.log.log` because the normal
`/path/state.log` rotation sibling would overwrite the statefile. With
`--no-save-state`, a listener `/path/watchman.log` uses
`/path/watchman.log.log`.

The active logfile and its single rotated sibling (`<logfile>.1`) are each
limited to 10 MiB; a new rotation replaces the previous `.1` file. An explicit
`--logfile` takes precedence over the derived path. Unless a level is supplied,
the filter is `error`, except that Unix background mode selects `debug` when it
has just derived the default logfile. Thus an explicit `--log-level` overrides
that background default, and an explicit logfile without a level remains at
`error`. `--log-level` values `0`, `1`, and `2` mean `off`, `error`, and
`debug`; foreground mode does not derive a logfile and sends enabled
error-level messages to stderr even when a logfile is configured. `--verbose`
mirrors enabled messages to stderr; in foreground mode without a logfile it
selects `debug` regardless of `--log-level`.

Daemon log verbosity is not read from the global JSON config. The runtime
`log-level` and `global-log-level` protocol commands accept `off`, `error`, or
`debug` and change the process-wide filter. Debug-level entries record crawl
and recrawl start/finish. Error-level entries record watcher errors, client
disconnect failures, and slow global lock holds; the ordinary peer-closed
message is debug-level. `debug-status` also reports
`connections` (active client handlers), `threads`
and `thread_count_source` (Linux `/proc/self/task` count, or unavailable with
JSON `null` and no estimate fallback), `current_global_lock_hold_ms` (current
hold age in milliseconds; zero when idle), and each active root's `crawl_status`,
`health`, and `pending_watcher_events` (queued watcher-channel messages, not view
changes). See the [CLI reference](cli.md#background-logging-and-debug-status)
for the exact fields, units, and health states.

Clean same-version restarts restore watched roots and trigger registrations.
Persistence is best-effort, not crash-durable, and does not provide backups or
transactional mutation rollback. Unusable, corrupt, unreadable, or unsupported
state starts conservatively and is not overwritten for that daemon run. A root
that cannot be restored is skipped with a warning and dropped from the
statefile at the next save. Upstream state import and
byte-identical statefile compatibility are not supported or claimed.

### Global and local Watchman config

Configuration is loaded by `crates/watchman/src/config.rs`:

1. Global config: the path in `WATCHMAN_CONFIG_FILE`, if set.
2. Otherwise, `/etc/watchman.json`.
3. Per-root `.watchmanconfig` supplies root-local settings when the root is
   watched.

The qualified compatibility profile does not support `~/.watchman.json` or a
`<global-config>.default` fallback. They are deliberately not loaded, so an
ambient home-directory or fallback file cannot change daemon behavior.

Selected global config must be a valid JSON object. At daemon startup, a
malformed selected global file is logged and the daemon continues with an empty
global config. A malformed selected-global reload reports failure and retains
the previously loaded global config. Malformed JSON in `.watchmanconfig` is
ignored for that root; non-object root-local files still reject the affected
`watch` or `watch-project` request. A missing supported global config is an
empty global config. There is no fallback to another file.

### Client discovery

`watchman_client::Connector::new()` in `crates/watchman-client/src/client.rs` uses `WATCHMAN_SOCK` first. If unset, it shells out to:

```sh
watchman --output-encoding bser-v2 get-sockname
```

`watchman audit` and `watchman diag` add per-command overrides:

- `--socket=PATH` overrides `WATCHMAN_SOCK`.
- `--watchman-cli-path=PATH` overrides the fallback CLI path without changing `PATH`.

Unix compatibility request mode in the `watchman` binary does not shell out
for its own daemon discovery. It reads the owner-only, single-line socket-path
file at `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sockname` (or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sockname` when `XDG_RUNTIME_DIR` is
unset), then tries the corresponding default `.sock` path if it exists. The
daemon writes this file when it starts, including when it adopts an inherited
`--inetd` listener. `--sockname` and `WATCHMAN_SOCK` take precedence over the
file; an unavailable selected endpoint is where request-mode auto-spawn binds.

The daemon exports its own socket path as `WATCHMAN_SOCK` to every trigger
command it runs, so a trigger can call back into the daemon that started it.

### Support environment variables

| Variable | Where used | Effect |
| --- | --- | --- |
| `WATCHMAN_TROUBLE_URL` | `crates/watchman/src/poison.rs` | Overrides the help URL in poison-state messages. |

## Global config keys

### Root admission and filesystem policy

`crates/watchman/src/root/admission.rs` consumes these keys:

| Key | Type | Default / fallback | Used for |
| --- | --- | --- | --- |
| `illegal_fstypes` | array of strings | unset | Reject roots on matching filesystem types. |
| `illegal_fstypes_advice` | string | `relocate the dir to an allowed filesystem type` | Extra text in the rejection message. |
| `enforce_root_files` | boolean | `false` | Require a root marker file before allowing a watch. |
| `root_files` | array of strings | `['.watchmanconfig', '.hg', '.git', '.svn']` | Marker files used to admit a root. |
| `root_restrict_files` | array of strings | legacy fallback | Same as `root_files`, but also forces enforcement. |

`root_files` and `root_restrict_files` are normalized so `.watchmanconfig` is always first.
On Linux, the pinned Watchman 4.9 compatibility profile reports `unknown` for
the filesystem label used by `illegal_fstypes` admission and protocol root
status (including the profiled ext4 and tmpfs roots). Native filesystem
detection remains available to non-contract Rust callers; it is not the label
exposed through these compatibility surfaces.

### Housekeeping timers

`crates/watchman/src/root/mod.rs` also reads these values, with legacy fallbacks. Each is a
non-negative integer number of seconds; a negative or non-integer value is
rejected with `Expected config value <name> to be a non-negative integer`:

| Key | Legacy key | Default |
| --- | --- | --- |
| `gc_age_seconds` | `gc_age` | `43200` |
| `gc_interval_seconds` | `gc_interval` | `86400` |
| `idle_reap_age_seconds` | `idle_reap_age` | `0` |

### Root-local settings

| Key | Type | Default | Scope and timing |
| --- | --- | --- | --- |
| `ignore_dirs` | array of strings | `[]` | Root-relative directories ignored when the root is created. |
| `ignore_globs` | array of strings | `[]` | Glob patterns for root-relative paths ignored when the root is created; not read by upstream Watchman. See below. |
| `ignore_vcs` | array of strings | `['.git', '.svn', '.hg', '.jj']` | Root-relative VCS directories ignored when the root is created. The first one that exists also holds the root's sync cookie files. |
| `settle` | non-negative integer | `20` ms | `.watchmanconfig` only; read when the root is created. |
| `idle_reap_age_seconds` | non-negative integer | `0` | Global value is read during idle reaping; a root-local value overrides it. |

Changing `.watchmanconfig` does not alter an active root. Use `watch-del` and
watch again to load its new root-local configuration.

`ignore_globs` patterns use the `match` query term's wholename syntax: `*`
and `?` stay within one path component, `**/` spans any number of components,
and `*` also matches names that start with a `.`. A matching path is ignored
together with everything below it. For example, `["**/node_modules",
"**/*.log"]` ignores every `node_modules` directory and every `.log` file in
the root, at any depth.

On Linux the daemon adds one inotify watch per tracked directory. Directories
under `ignore_dirs` or matching `ignore_globs`, and those below the first level of a root-level
`ignore_vcs` directory, take no watch. Symlinks are not followed. A directory
below the root that cannot be read is skipped; if it becomes readable later,
use `watch-del` and watch again. `SIGHUP` reloads the
global file at the daemon's next runtime poll (the global file is otherwise read once, on first use); dynamically read global values,
including idle reaping, then affect active roots.

## Validation and failure modes

- `load_optional_config_object()` rejects malformed JSON with `failed to parse ...`.
- Non-object config files fail with `config ... must be a JSON object`.
- Wrong value types fail with `Expected config value <name> to be <type>`.
- Root admission can fail when:
  - the root is on a filesystem listed in `illegal_fstypes`, or
  - `enforce_root_files` is enabled and none of the configured root markers are present.

## Examples

### Minimal global config

```json
{
  "ignore_dirs": ["node_modules"]
}
```

### Enforcing root markers

```json
{
  "enforce_root_files": true,
  "root_files": [".watchmanconfig", ".git"]
}
```

## Where settings are consumed

- `crates/watchman/src/config.rs` — load and merge config.
- `crates/watchman/src/root/` — root admission (`admission.rs`), ignore settings (`ignore.rs`), GC timers and idle reaping (`mod.rs`).
- `crates/watchman/src/daemon/` — startup arguments and persisted state paths (`paths.rs`).
- `crates/watchman-client/src/client.rs` — platform transport discovery via `WATCHMAN_SOCK` or `watchman` CLI.
- `crates/watchman/src/cli/audit.rs` — uses `ignore_dirs` and `ignore_globs` while comparing Watchman state with the filesystem.

# Configuration

## Configuration sources and precedence

### Daemon startup arguments

`watchman` parses these command-line arguments in `crates/watchman/src/args.rs`:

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
replica rescan rather than dropping a change. A lost Watchman connection marks
the replica dirty, retries after 100 ms, 500 ms, and 2 s, and exits with a V1
protocol error only if recovery is exhausted. Recovery retains each validated
canonical watch target; if a watched directory was deleted during the outage,
the helper resubscribes from its nearest existing directory ancestor. The
connection gap still schedules a whole-replica rescan, and failed watch
restoration remains subject to the same bounded retries.

| Argument | Required | Purpose |
| --- | --- | --- |
| `--foreground` | no | Keep the daemon in the foreground instead of double-forking. |
| `--unix-listener-path=PATH` | no | Unix socket path the daemon binds to. If omitted, defaults to the per-user runtime socket path (see below). |
| `--logfile=PATH` | no | Write daemon logs to this file. |
| `--statefile=PATH` | no | Override the listener-derived protocol-state path. Unusable state is skipped with a warning and is not overwritten during that daemon run. |
| `--pidfile=PATH` | no | Write the daemon PID through a process lock file. |
| `--named-pipe-path=PATH` | no (no-op on Unix) | Windows named-pipe path. It is accepted on Unix for CLI compatibility and ignored by the Unix-domain transport. |

When `--unix-listener-path` is omitted for daemon startup, `watchman` binds the default per-user runtime socket path constructed by `default_socket_path()` in `crates/watchman/src/args.rs` and `crates/watchman/src/daemon.rs`: `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock` (falling back to `${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sock` when `XDG_RUNTIME_DIR` is unset). An explicit `--unix-listener-path` or `--sockname` always wins over the default.

Unless `--no-save-state` is supplied, Unix daemon startup persists state adjacent
to its selected listener. The normal default listener
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock` therefore uses
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.state`; when `XDG_RUNTIME_DIR` is
unset, the corresponding fallback is
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state`. A custom listener `/path/name`
uses `/path/name.state`, including `/path/name.sock.state` for a listener named
`/path/name.sock`.

Clean same-version restarts restore watched roots and trigger registrations.
Persistence is best-effort, not crash-durable, and does not provide backups or
transactional mutation rollback. Unusable, corrupt, unreadable, unsupported,
or partially restored state starts conservatively and is not overwritten for
that daemon run. Upstream state import and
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

### Test-only / support environment variables

| Variable | Where used | Effect |
| --- | --- | --- |
| `WATCHMAN_TROUBLE_URL` | `crates/watchman/src/poison.rs` | Overrides the help URL in poison-state messages. |
| `WATCHMAN_RUST_EXIT_AFTER_BIND` | `crates/watchman/src/daemon.rs` | Exits immediately after binding the socket. Used as a test hook. |

## Global config keys

### Root admission and filesystem policy

`crates/watchman/src/root.rs` consumes these keys:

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

`crates/watchman/src/root.rs` also reads these values, with legacy fallbacks:

| Key | Legacy key | Default |
| --- | --- | --- |
| `gc_age_seconds` | `gc_age` | `43200` |
| `gc_interval_seconds` | `gc_interval` | `86400` |
| `idle_reap_age_seconds` | `idle_reap_age` | `0` |

### Root-local settings

| Key | Type | Default | Scope and timing |
| --- | --- | --- | --- |
| `ignore_dirs` | array of strings | `[]` | Root-relative directories ignored when the root is created. |
| `ignore_vcs` | array of strings | `['.git', '.svn', '.hg', '.jj']` | Root-relative VCS directories ignored when the root is created. |
| `settle` | non-negative integer | `20` ms | `.watchmanconfig` only; read when the root is created. |
| `idle_reap_age_seconds` | non-negative integer | `0` | Global value is read during idle reaping; a root-local value overrides it. |

Changing `.watchmanconfig` does not alter an active root. Use `watch-del` and
watch again to load its new root-local configuration. `SIGHUP` reloads the
global file at the daemon's next runtime poll; dynamically read global values,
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
- `crates/watchman/src/root.rs` — root admission, GC timers, idle reaping.
- `crates/watchman/src/daemon.rs` — startup arguments and persisted state paths.
- `crates/watchman-client/src/client.rs` — platform transport discovery via `WATCHMAN_SOCK` or `watchman` CLI.
- `crates/watchman/src/audit.rs` — uses `ignore_dirs` while comparing Watchman state with the filesystem.

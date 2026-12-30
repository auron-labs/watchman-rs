# Troubleshooting

## The daemon cannot bind the socket

**Symptom:** Startup fails while binding the listener.

**Likely causes:**

- the parent directory of the socket path does not exist,
- the daemon cannot write to the target directory,
- an existing socket file is in the way.

When `--unix-listener-path` is omitted, the default path is
`$XDG_RUNTIME_DIR/watchman/watchman-<euid>.sock` (or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.sock` when
`XDG_RUNTIME_DIR` is unset). Ensure that directory exists and is writable.

**Fix:** Use an existing writable directory, either by setting `XDG_RUNTIME_DIR` or by passing an explicit path:

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

**Related code:** `crates/watchman/src/main.rs`, `crates/watchman/src/cli/args.rs`, `crates/watchman/src/daemon/`.

## `watchman` subcommands connect to the wrong server

**Symptom:** CLI commands talk to an unexpected Watchman instance.

**Cause:** `watchman_client::Connector::new()` uses `WATCHMAN_SOCK` first; otherwise it shells out to `watchman --output-encoding bser-v2 get-sockname`. `audit` and `diag` also accept explicit `--socket` and `--watchman-cli-path` overrides.

**Fix:** Prefer the most specific override for your use case:

```sh
watchman audit --socket=/tmp/watchman-rs.sock /path/to/repo
watchman diag --watchman-cli-path=/path/to/watchman
WATCHMAN_SOCK=/tmp/watchman-rs.sock watchman audit /path/to/repo
```

## Unison cannot find `unison-fsmonitor`

Install the helper on every machine hosting a replica and put it beside
`unison` or on `PATH`. Unison may attempt a versioned name first, then falls
back to `unison-fsmonitor`.

For a missing Watchman daemon, leave `UNISON_FSMONITOR_BACKEND` at `auto` to
fall back before the first watch, or force native notifications with `notify`.
Forced `watchman` mode intentionally returns an error rather than silently
changing an active backend; set `UNISON_FSMONITOR_WATCHMAN=/path/to/watchman`
when discovery needs an explicit executable.

## Watchman recovery is exhausted

**Symptom:** Unison receives `ERROR backend%20error` after an established
Watchman-backed helper loses its daemon connection.

**Cause:** The helper does not silently switch a live watch to native
notifications. It first queues a conservative root rescan and retries the
same Watchman endpoint after 100 ms, 500 ms, and 2 s.

**Fix:** Restore the daemon and restart the helper/Unison invocation. To run
without a daemon, start a new invocation with
`UNISON_FSMONITOR_BACKEND=notify`; `auto` performs that fallback only before
the first watch is activated.

## Daemon flags cannot be mixed with subcommands

**Symptom:** `watchman audit ...` or `watchman diag ...` fails with `daemon flags cannot be combined with subcommands`.

**Cause:** `crates/watchman/src/cli/args.rs` rejects invocations that combine daemon flags such as `--foreground` or `--unix-listener-path` with a subcommand.

**Fix:** Use one mode per invocation:

- daemon mode: `watchman --foreground` (or `watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock`)
- command mode: `watchman audit /path/to/repo`

## Shareable diagnostics are unavailable

**Symptom:** `watchman diag` cannot complete one or more report sections.

**Cause:** The report keeps going when a daemon or diagnostic probe fails, but
some sections require a reachable service or the `watchman` executable for
discovery.

**Fix:** Start a compatible Watchman service and ensure `watchman` is on
`PATH`, or pass `--socket=PATH` and `--watchman-cli-path=PATH` explicitly.
Share the resulting `watchman diag` report rather than raw logs, state files,
configuration, environment values, command arguments, or local paths.

**Related code:** `crates/watchman/src/cli/diag.rs`.

## Stop, remove, or downgrade

Press Ctrl-C to stop a daemon started with `watchman --foreground`. To stop a
background daemon without starting one when none is running, use:

```sh
watchman --no-spawn shutdown-server
```

For a custom listener, set its endpoint for the same command:

```sh
WATCHMAN_SOCK=/tmp/watchman-rs.sock watchman --no-spawn shutdown-server
```

After it has stopped, optional saved state can be removed safely. The default
state path is `$XDG_RUNTIME_DIR/watchman/watchman-<euid>.state`, or
`${TMPDIR:-/tmp}/watchman-<euid>/watchman-<euid>.state` when
`XDG_RUNTIME_DIR` is unset. A custom `/path/name.sock` listener defaults to
`/path/name.sock.state`; use the exact `--statefile` path when one was set.
Removing state drops restored watches and triggers, not watched files:

```sh
if [ -n "${XDG_RUNTIME_DIR:-}" ]; then
  rm -f "$XDG_RUNTIME_DIR/watchman/watchman-$(id -u).state"
else
  rm -f "${TMPDIR:-/tmp}/watchman-$(id -u)/watchman-$(id -u).state"
fi
```

For a Homebrew installation, run `brew uninstall --cask watchman`.
For a checkout installation, run `cargo uninstall watchman unison-fsmonitor`.
For an archive installation, remove its extracted top-level directory after
stopping its daemon. To replace binaries with another release, stop the daemon
and remove optional state first, then replace both `watchman` and
`unison-fsmonitor` together. Only the latest release is supported.

## Root resolution fails

**Symptom:** `audit` or root discovery cannot resolve the target directory.

**Likely causes:**

- the root is missing a marker file,
- global config requires root markers via `enforce_root_files`,
- the path is on a filesystem listed in `illegal_fstypes`.

**Fixes:**

- add a `.watchmanconfig` file to the root,
- adjust `root_files` / `root_restrict_files` / `enforce_root_files`,
- move the root to an allowed filesystem.

Recent protocol errors also mention the requested path, suggest `watch-project`, and list the configured root markers.

## Config file parsing errors

**Symptom:** Messages such as `failed to parse ...`, `config ... must be a JSON object`, or `Expected config value ...`.

**Cause:** The config loader only accepts JSON objects, and typed getters reject mismatched value types.

**Fix:** Validate the JSON structure and value types in the config file.

## Poisoned-state errors keep repeating

**Symptom:** Requests keep failing with the poison message.

**Cause:** The daemon has entered a non-recoverable state and will keep returning the same message until the underlying issue is fixed.

**Fix:** Resolve the underlying filesystem or daemon issue and restart if needed. If you need to point users at different support docs, set `WATCHMAN_TROUBLE_URL`.

## `watchman audit` exit codes are confusing

**Symptom:** The command exits non-zero.

**Meaning:**

- `1` — the filesystem and Watchman disagreed.
- `2` — the Watchman query failed or timed out.

**Related code:** `crates/watchman/src/cli/audit.rs`.

## When source does not explain the failure

If a failure mode is not covered by the code or these docs, capture the output
of `watchman diag`. Do not attach raw configuration, environment values, logs,
state files, command arguments, or full local paths; the diagnostic report is
the supported shareable representation.

# Troubleshooting

## `watchman` will not start

**Symptom:** The daemon exits immediately with `missing --unix-listener-path`.

**Cause:** The argument parser in `crates/watchman/src/args.rs` requires `--unix-listener-path=...`.

**Fix:** Start the daemon with a socket path:

```sh
watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock
```

**Related code:** `crates/watchman/src/main.rs`, `crates/watchman/src/args.rs`, `crates/watchman/src/daemon.rs`.

## The socket path is invalid

**Symptom:** Startup fails while binding the listener.

**Likely causes:**

- the parent directory does not exist,
- the daemon cannot write to the target directory,
- an existing socket file is in the way.

**Fix:** Use an existing writable directory for `--unix-listener-path`.

## `--named-pipe-path` is rejected

**Symptom:** Startup fails with `--named-pipe-path is not supported in this build`.

**Cause:** The current daemon/client transport is Unix domain sockets only.

**Fix:** Start the daemon with `--unix-listener-path=...` instead.

## `watchman` subcommands connect to the wrong server

**Symptom:** CLI commands talk to an unexpected Watchman instance.

**Cause:** `watchman::Connector::new()` uses `WATCHMAN_SOCK` first; otherwise it shells out to `watchman --output-encoding bser-v2 get-sockname`. `audit` and `rage` also accept explicit `--socket` and `--watchman-cli-path` overrides.

**Fix:** Prefer the most specific override for your use case:

```sh
watchman audit --socket=/tmp/watchman-rs.sock /path/to/repo
watchman rage --watchman-cli-path=/path/to/watchman
WATCHMAN_SOCK=/tmp/watchman-rs.sock watchman audit /path/to/repo
```

## Daemon flags cannot be mixed with subcommands

**Symptom:** `watchman audit ...` or `watchman rage ...` fails with `daemon flags cannot be combined with subcommands`.

**Cause:** `crates/watchman/src/args.rs` rejects invocations that combine daemon flags such as `--foreground` or `--unix-listener-path` with a subcommand.

**Fix:** Use one mode per invocation:

- daemon mode: `watchman --foreground --unix-listener-path=/tmp/watchman-rs.sock`
- command mode: `watchman audit /path/to/repo`

## `watchman rage` cannot gather diagnostics

**Symptom:** `rage` fails while running helper commands.

**Cause:** The command shells out to `watchman` and expects the CLI to be available.

**Fix:** Install a compatible `watchman` CLI or adjust `PATH`.

**Related code:** `crates/watchman/src/rage/mod.rs`.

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

**Related code:** `crates/watchman/src/audit.rs`.

## When source does not explain the failure

If a failure mode is not covered by the code or these docs, capture:

- the exact command,
- the full error text,
- the relevant config files,
- whether `WATCHMAN_SOCK` or `WATCHMAN_CONFIG_FILE` was set.

That information is the best starting point for debugging the next issue.

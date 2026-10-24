# Upstream command contract

This chapter inventories the registered daemon command union in the immutable
modern snapshot (`765774121ba10a0d4bd8c458a8a76ab44af2dfa5`, resolved
2026-10-18) and Watchman 4.9 (`8e0ba724d85de2c89f48161807e878667b9ed089`).
Registration is the source of truth, including commands absent from the public
manual and commands compiled only for a platform. The machine-readable union is
in [commands.inventory.json](commands.inventory.json). Source links below use
the corresponding pinned GitHub commit, so they are stable evidence rather
than claims based on executing a daemon.

## Request and response conventions

Every request is a JSON array whose element zero is the exact command name;
handlers below describe the following elements. Unless noted, daemon command
responses are JSON objects that include `version` (the daemon package version)
through `UntypedResponse`; typed responses also include `version`. Errors are
serialized as protocol error responses by the dispatcher and may include
`error` metadata depending on the failure path; successful
handler fields are listed below. `w_cmd_realpath_root` validates and canonicalizes
the root argument for registrations that use it. `CMD_DAEMON`, `CMD_CLIENT`,
and `CMD_ALLOW_ANY_USER` are dispatcher flags, not wire fields. Version and
capability negotiation does not change `PROTOCOL_VERSION`.

The source-level response types and handlers govern optionality: fields described
as conditional are absent unless their stated condition holds. Unknown object
members are not universally rejected; per-command validation is noted where
handlers enforce it. Query-language terms, expression grammar, and shared
query options are specified in [queries.md](queries.md).

## Root lifecycle and read commands

| Command | Request after name | Success response / effects |
|---|---|---|
| `watch` | `root: string` | `watch: string`, `watcher: string`; may add root warnings. Creates or reuses the root and waits for readiness. |
| `watch-project` | `path: string` | `watch: string`, `watcher: string`; optional `relative_path`, `warning`, and failure `error`. Finds the nearest project marker, creates/reuses its root, and waits for readiness. |
| `watch-del` | `root: string` | `watch-del: bool`, `root: string`; stops that root. |
| `watch-del-all` | no arguments | `roots: array`; stops all roots. Poison-immune. |
| `watch-list` | no arguments | `roots: array<string>`; lists roots. |
| `clock` | `root: string`, optional options object `{sync_timeout?: integer}` | `clock: string`; synchronizes the root first when a timeout is supplied. |
| `query` | `root: string`, `query: object` | `is_fresh_instance: bool`, `clock`, `files: array`, `debug`; conditional `saved-state-info`; possible root warnings. |
| `find` | `root: string`, then zero or more legacy pattern tokens (all strings) | `clock`, `files: array`; rows use the fixed legacy field list below. |
| `since` | `root: string`, `clockspec: string`, then zero or more legacy pattern tokens (all strings) | `is_fresh_instance: bool`, `clock`, `files: array`, `debug`; conditional `saved-state-info`; possible root warnings. Rows use the fixed legacy field list below. |

The legacy token parser shared by `find`, `since`, and the old `trigger`
syntax accepts `-X` (subsequent patterns excluded), `-I` (subsequent patterns
included), `!` (negates the next pattern), `-P` (next pattern uses `ipcre`),
`-p` (next pattern uses `pcre`), and `--` (stop parsing pattern tokens; for
`trigger`, all remaining strings are the command argv).
Other strings are patterns, interpreted relative to `wholename`; default mode
is included `match`. The include/exclude groups become `allof(not anyof(excluded),
anyof(included))` when both exist; with no patterns the expression is absent
(match all). The query uses the legacy default fields in order: `name`, `exists`,
`size`, `mode`, `uid`, `gid`, `mtime`, `ctime`, `ino`, `dev`, `nlink`, `new`,
`cclock`, `oclock`. `since` takes its clockspec as a string at position two and
sets query `since`; invalid/missing strings fail. The parser validates each
pattern token is a string. This translation is implemented in [modern parse.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/query/parse.cpp#L338)
and [legacy parse.cpp](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/query/parse.cpp#L338).

`clock`, `query`, `find`, and `since` require an already watched/resolvable root;
`watch` and `watch-project` create one. `watch-del` requires the named root.
Modern and legacy registrations are in [modern watch.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/watch.cpp#L97)
and [legacy watch.cpp](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/cmds/watch.cpp#L74);
the exact query handlers are in [query.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/query.cpp#L20),
[find.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/find.cpp#L20),
and [since.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/since.cpp#L20).
The query result row shape is determined by the selected fields; do not treat
`files` entries as having one fixed object schema.

## Version, capabilities, and daemon information

| Command | Request after name | Success response / effects |
|---|---|---|
| `version` | optional object `{required?: string[], optional?: string[]}` | `version`; optional `buildinfo`; `capabilities` map when requested capabilities are supplied; optional `error` when a required capability is missing. A capability is reported as boolean. Available in daemon and CLI client. |
| `list-capabilities` | none | `capabilities: string[]`. Available in daemon and CLI client. |
| `get-sockname` | none | `sockname: string` (daemon endpoint information); available in daemon and CLI client. |
| `get-pid` | none | `pid: integer`. |
| `get-config` | `root: string` | `config: object` effective root configuration. |

The version option arrays default empty and are omitted when empty in typed
encoding. Unknown required capability names are reported in `error`; optional
unknown names report `false`. See [info.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/info.cpp#L20)
and legacy [info.cpp](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/cmds/info.cpp#L70).

## Subscriptions and persistent triggers

| Command | Request after name | Success response / effects |
|---|---|---|
| `subscribe` | `root: string`, `name: string`, `query: object` | Manually enqueues a response with `subscribe: string`, `clock`, `asserted-states: string[]`, optional root `warning` and conditional `saved-state-info`; also enqueues initial results if available. Subsequent asynchronous result objects are delivered to that client session. |
| `unsubscribe` | `root: string`, `name: string` | `unsubscribe: string`, `deleted: bool`; removes that session's subscription if present. |
| `flush-subscriptions` | `root: string`, options object `{sync_timeout: integer, subscriptions?: string[]}` | `synced: string[]`, `no_sync_needed: string[]`, `dropped: string[]`; synchronizes the root and flushes this client's matching subscriptions. `sync_timeout` is required in the options object. |
| `trigger` (object definition form) | Both snapshots: `root: string`, definition object `{name: string, command: string[], expression?: query-expression, relative_root?: string, append_files?: bool, stdin?: string[] or "/dev/null" or "NAME_PER_LINE", max_files_stdin?: integer, stdout?: ">path" or ">>path", stderr?: ">path" or ">>path"}` | `triggerid: string`, `disposition` is `"created"`, `"replaced"`, or `"already_defined"`. Name and nonempty command array are required. `append_files` defaults false; `stdin` defaults `/dev/null`; `max_files_stdin` defaults 0 (unlimited) and must be nonnegative. Redirection values must start `>` or `>>`; append redirection is unsupported on Windows. Definition query/relative-root parsing is delegated to the shared query parser. |
| `trigger` (legacy positional form) | Both snapshots: `root: string`, `name: string`, legacy pattern tokens, `--`, then one or more command strings | `triggerid: string`, `disposition` is `"created"`, `"replaced"`, or `"already_defined"`; parser builds `{name, append_files:true, stdin:[name,exists,new,size,mode], expression, command}`. A command is required and every command token must be a string. |
| `trigger-del` | `root: string`, `name: string` | `deleted: bool`, `trigger: string`; removes the persistent trigger and saves daemon state when deleted. |
| `trigger-list` | `root: string` | `triggers: array<object>` configured trigger definitions. |

Subscription ownership belongs to the requesting client connection; reconnecting
does not restore its subscriptions. Triggers belong to the daemon/root and
persist across client sessions subject to daemon trigger persistence/config.
The [protocol and sessions chapter](protocol-and-sessions.md) documents asynchronous delivery, trigger
execution, and flush timing in depth. Command sources: [subscribe.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/subscribe.cpp#L430),
[trigger.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/trigger.cpp#L60)
and [legacy trigger.cpp](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/cmds/trigger.cpp#L110). Trigger definition validation and defaults are implemented in [TriggerCommand.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/TriggerCommand.cpp#L298); legacy token translation uses [query/parse.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/query/parse.cpp#L338).

## State and logging

| Command | Request after name | Success response / effects |
|---|---|---|
| `state-enter` | `root: string`, state argument accepted by `parse_state_arg` (name plus optional metadata) | `root: string`, `state-enter: string`; asynchronously syncs before broadcasting entry. The assertion belongs to this client session. |
| `state-leave` | `root: string`, state argument accepted by `parse_state_arg` | `root: string`, `state-leave: string`; asynchronously syncs before vacating the state. Only the asserting session may leave it. |
| `log-level` | `level: string` (`off`, `debug`, or `error`) | `log_level: string`; subscribes this client to selected log streams for the session. |
| `global-log-level` | `level: string` (`off`, `debug`, or `error`) | Modern-only; `log_level: string`; changes daemon stderr logging threshold. |
| `log` | `level: string`, `message: string` | `logged: true`; adds a daemon log entry. Modern permits any local user under command policy. |
| `get-log` | no arguments | Modern-only; `log: string` containing the configured log path. |

State requests require an existing root. Logging commands without root arguments
are daemon-wide. See [state.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/state.cpp#L130)
and [log.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/log.cpp#L45).

## Debug and administrative commands

These are registered wire commands even when omitted from the public manual.
Use them only as diagnostics/administrative surfaces; several mutate daemon
state. Exact backend-specific result values are opaque where the source delegates
to a watcher or view implementation.

| Command | Request after name | Result / effect |
|---|---|---|
| `shutdown-server` | none | Requests daemon shutdown; no normal success object is guaranteed before disconnect. |
| `debug-recrawl` | `root: string` | Requests root recrawl; returns operation status. |
| `debug-show-cursors` | `root: string` | `cursors: object<string, integer>` current root cursor ticks. |
| `debug-ageout` | `root: string`, `min_age_seconds: integer` | `ageout: true`; runs root age-out using the supplied minimum age. |
| `debug-poison` | `root: string` | `poison: string`; poisons root with a synthetic ENOMEM failure. |
| `debug-drop-privs` | none | Sets current client's owner flag false; returns `owner: false`. Session-local. |
| `debug-set-subscriptions-paused` | object `{subscription_name: bool, ...}` | `paused: object` mapping names to `{old: bool, new: bool}`; rejects unknown subscriptions/non-booleans; affects current client only. |
| `debug-get-subscriptions` | `root: string` | `subscriptions: array<object>` with `name`, `client_id`, and `last_responses`; response also includes unilateral response debug fields. |
| `debug-get-asserted-states` | `root: string` | `root: string`, `states: array` asserted-state diagnostics. |
| `debug-set-parallel-crawl` | `root: string`, `enabled: bool` | `enable_parallel_crawl: bool`; changes root crawl mode. |
| `debug-status` | none | `roots: array<root status>` and `clients: array<client status>`; CLI also pretty-prints it. Root status fields: `path`, `fstype`, `watcher`, `uptime: integer`, `case_sensitive: bool`, `cookie_prefix`, `cookie_dir`, `cookie_list` string arrays, `recrawl_info`, `queries`, `done_initial: bool`, `cancelled: bool`, `crawl-status: string`, `enable_parallel_crawl: bool`. Client status has `state: string`, optional `peer: {pid: integer, name: string}`, and optional `since: integer`. This command is explicitly available to any local user. |
| `debug-root-status` | `root: string` | `root_status` has the same root status fields as `debug-status`. |
| `debug-watcher-info` | `root: string` | `watcher-debug-info` backend-provided JSON. |
| `debug-watcher-info-clear` | `root: string` | Clears watcher debug information; response otherwise only has common `version`. |
| `debug-contenthash` | `root: string` | Cache counters `cacheHit`, `cacheShare`, `cacheMiss`, `cacheEvict`, `cacheStore`, `cacheLoad`, `cacheErase`, `clearCount`, and `size` (integers); errors if root view is not `InMemoryView`. |
| `debug-symlink-target-cache` | `root: string` | Same integer cache counters as `debug-contenthash`; errors if root view is not `InMemoryView`. |
| `debug-prof-dump` | none | `prof.dump: string`; compiled only with jemalloc and errors when jemalloc profiling is unavailable. |
| `debug-fsevents-inject-drop` | `root: string` | `last_good: integer`; injects a synthetic stream drop. Requires the FSEvents watcher and `fsevents_try_resync` enabled. |
| `debug-kqueue-and-fsevents-recrawl` | `root: string`, `path: string` | Requests backend recrawl; only compiled with kqueue+FSEvents watcher support and errors on other watcher types. |

Within each root status, `recrawl_info` has `count: integer`,
`should-recrawl: bool`, `reason: string`, and optional `warning: string`,
`started: integer`, `completed: integer`, and `stats: integer`. Each `queries`
entry has integer duration fields `elapsed-milliseconds`,
`cookie-sync-duration-milliseconds`, `generation-duration-milliseconds`,
`render-duration-milliseconds`, and `view-lock-wait-duration-milliseconds`,
plus `state: string`, `client-pid: integer`, optional `request-id: string`, and
optional `query: object`. The raw `watcher-debug-info` payload remains delegated
to the active watcher implementation.
The typed fields are defined in [Root.h](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/root/Root.h#L117)
and [Client.h](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/Client.h#L184).

All these names, including platform-gated registration, are in the inventory.
Handlers and flags: [modern debug.cpp](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/cmds/debug.cpp#L35),
[modern watcher registrations](https://github.com/facebook/watchman/blob/765774121ba10a0d4bd8c458a8a76ab44af2dfa5/watchman/watcher/fsevents.cpp#L900),
[legacy debug.cpp](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/cmds/debug.cpp#L20),
and [legacy content hash registration](https://github.com/facebook/watchman/blob/8e0ba724d85de2c89f48161807e878667b9ed089/InMemoryView.cpp#L790).

## Availability and acceptance obligations

`watch`, `query`, `find`, and `since` are client-CLI runnable in addition to
daemon dispatch where their registration flags include `CMD_CLIENT`; most other
commands are daemon-only. `version`, `list-capabilities`, and `get-sockname` are
explicitly both. The CLI may provide a local implementation for a command and
its behavior can differ from a socket request; the registry inventory records
the daemon/CLI flags as observed in source. Platform-specific registrations
exist only when the associated watcher source is built. `debug-prof-dump` is
also build/configuration dependent.

Debug commands above are daemon commands. `debug-status` carries
`CMD_ALLOW_ANY_USER`; other debug commands use normal daemon ownership checks,
except that `debug-drop-privs` deliberately clears the calling session's owner
bit. The explicit poison-immune commands in the union are `watch-del-all` and
`shutdown-server`.

The modern snapshot contains 41 string-literal `W_CMD_REG` registrations and
four typed registrations (`version`, `debug-set-parallel-crawl`, `debug-status`,
and `debug-root-status`), for 45 commands. The legacy tree registers 34; its
names are all present in the modern set. This count comes from scanning all
`.cpp` and `.h` files in both snapshots, not just `watchman/cmds/`.

Compatibility acceptance should cover: every command in the modern/legacy
union; required and extra/malformed positional arguments; wrong JSON types;
unknown roots and root canonicalization; exact success field presence and JSON
types; optional/conditional fields; command errors and access flags; CLI versus
daemon invocation; client disconnect behavior for session-owned subscriptions;
trigger persistence and process execution; and platform/build-gated command
presence. A command appearing in this inventory records source registration,
not proof that a particular binary was built with that backend.

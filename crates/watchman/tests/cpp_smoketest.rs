/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use watchman::Connector;
use watchman::Value as BserValue;

const SMOKE_CAPABILITIES: &[&str] = &[
    "bser-v2",
    "cmd-clock",
    "cmd-get-config",
    "cmd-get-pid",
    "cmd-get-sockname",
    "cmd-list-capabilities",
    "cmd-query",
    "cmd-shutdown-server",
    "cmd-trigger",
    "cmd-trigger-del",
    "cmd-trigger-list",
    "cmd-version",
    "cmd-watch-list",
    "cmd-watch-project",
];

#[tokio::test]
#[ignore = "requires WATCHMAN_CPP_BIN and a local upstream Watchman binary"]
async fn cpp_and_rust_daemons_match_on_smoke_scenario() {
    let Some(cpp_bin) = std::env::var_os("WATCHMAN_CPP_BIN") else {
        return;
    };

    let rust_bin = std::env::var_os("CARGO_BIN_EXE_watchman")
        .map(PathBuf::from)
        .expect("cargo should provide CARGO_BIN_EXE_watchman for integration tests");

    let rust_snapshot = run_smoke_scenario(Implementation::Rust { bin: rust_bin }).await;
    let cpp_snapshot = run_smoke_scenario(Implementation::Cpp {
        bin: PathBuf::from(cpp_bin),
    })
    .await;

    assert_eq!(
        rust_snapshot,
        cpp_snapshot,
        "normalized smoke snapshots differed\nRust: {}\nC++: {}",
        serde_json::to_string_pretty(&rust_snapshot).unwrap(),
        serde_json::to_string_pretty(&cpp_snapshot).unwrap()
    );
}

#[derive(Clone)]
enum Implementation {
    Rust { bin: PathBuf },
    Cpp { bin: PathBuf },
}

impl Implementation {
    fn name(&self) -> &'static str {
        match self {
            Self::Rust { .. } => "rust",
            Self::Cpp { .. } => "cpp",
        }
    }

    fn bin(&self) -> &Path {
        match self {
            Self::Rust { bin } | Self::Cpp { bin } => bin.as_path(),
        }
    }

    fn daemon_args(&self, paths: &ScenarioPaths) -> Vec<String> {
        match self {
            Self::Rust { .. } => vec![
                "--foreground".to_string(),
                format!("--unix-listener-path={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
            Self::Cpp { .. } => vec![
                "--foreground".to_string(),
                format!("--sockname={}", paths.sock.display()),
                format!("--logfile={}", paths.log.display()),
                format!("--statefile={}", paths.state.display()),
                format!("--pidfile={}", paths.pid.display()),
            ],
        }
    }
}

struct ScenarioPaths {
    base: PathBuf,
    root: PathBuf,
    sock: PathBuf,
    log: PathBuf,
    state: PathBuf,
    pid: PathBuf,
}

struct ChildGuard {
    implementation: &'static str,
    log: PathBuf,
    child: Child,
}

impl ChildGuard {
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().expect("try_wait should succeed")
    }

    fn wait(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.try_wait().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.try_wait().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

async fn run_smoke_scenario(implementation: Implementation) -> serde_json::Value {
    let paths = scenario_paths(implementation.name());
    fs::create_dir_all(paths.root.join("nested")).unwrap();
    fs::write(paths.root.join(".watchmanconfig"), b"{}\n").unwrap();
    fs::write(paths.root.join("nested/existing.txt"), b"existing\n").unwrap();

    let mut daemon = spawn_daemon(&implementation, &paths);
    wait_for_socket(&mut daemon, &paths.sock);

    let client = Connector::new()
        .unix_domain_socket(&paths.sock)
        .connect()
        .await
        .unwrap_or_else(|err| panic!("{} client connect failed: {err}", implementation.name()));

    let version = request_json(&client, vec![json!("version")]).await;
    let sockname = request_json(&client, vec![json!("get-sockname")]).await;
    let pid = request_json(&client, vec![json!("get-pid")]).await;
    assert!(pid["pid"].as_i64().unwrap_or_default() > 0);

    let capabilities = request_json(&client, vec![json!("list-capabilities")]).await;
    let watch_project = request_json(
        &client,
        vec![json!("watch-project"), json!(paths.root.join("nested"))],
    )
    .await;
    let watch_root = PathBuf::from(
        watch_project["watch"]
            .as_str()
            .expect("watch-project response should contain watch path"),
    );
    let watch_list = request_json(&client, vec![json!("watch-list")]).await;
    let get_config = request_json(&client, vec![json!("get-config"), json!(watch_root)]).await;

    let initial_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({"fields": ["name"]}),
        ],
    )
    .await;
    let clock = request_json(&client, vec![json!("clock"), json!(watch_root), json!({})]).await;
    let since_clock = clock["clock"].clone();

    let trigger_create = request_json(
        &client,
        vec![
            json!("trigger"),
            json!(watch_root),
            json!({
                "name": "smoke-trigger",
                "command": ["/bin/true"],
            }),
        ],
    )
    .await;
    let trigger_list = request_json(&client, vec![json!("trigger-list"), json!(watch_root)]).await;

    fs::write(paths.root.join("nested/added.txt"), b"added\n").unwrap();
    wait_for_name_in_query(&client, &watch_root, "nested/added.txt").await;

    let since_query = request_json(
        &client,
        vec![
            json!("query"),
            json!(watch_root),
            json!({
                "fields": ["name"],
                "since": since_clock,
                "sync_timeout": 60000,
            }),
        ],
    )
    .await;

    let trigger_delete = request_json(
        &client,
        vec![
            json!("trigger-del"),
            json!(watch_root),
            json!("smoke-trigger"),
        ],
    )
    .await;
    let shutdown = request_json(&client, vec![json!("shutdown-server")]).await;
    drop(client);
    daemon.wait(Duration::from_secs(5));

    normalize_snapshot(
        json!({
            "version": version,
            "get_sockname": sockname,
            "get_pid": pid,
            "list_capabilities": capabilities,
            "watch_project": watch_project,
            "watch_list": watch_list,
            "get_config": get_config,
            "initial_query": initial_query,
            "clock": clock,
            "trigger_create": trigger_create,
            "trigger_list": trigger_list,
            "since_query": since_query,
            "trigger_delete": trigger_delete,
            "shutdown_server": shutdown,
        }),
        &paths,
    )
}

fn spawn_daemon(implementation: &Implementation, paths: &ScenarioPaths) -> ChildGuard {
    let child = Command::new(implementation.bin())
        .args(implementation.daemon_args(paths))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap_or_else(|err| {
            panic!(
                "failed to spawn {} watchman at {}: {err}",
                implementation.name(),
                implementation.bin().display()
            )
        });

    ChildGuard {
        implementation: implementation.name(),
        log: paths.log.clone(),
        child,
    }
}

fn wait_for_socket(daemon: &mut ChildGuard, sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if sock.exists() {
            return;
        }
        if let Some(status) = daemon.try_wait() {
            let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
            panic!(
                "{} daemon exited before socket bind with status {}. log {}:\n{}",
                daemon.implementation,
                status,
                daemon.log.display(),
                log
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let log = fs::read_to_string(&daemon.log).unwrap_or_else(|_| "<log unreadable>".into());
    panic!(
        "{} daemon did not create socket {} within timeout. log {}:\n{}",
        daemon.implementation,
        sock.display(),
        daemon.log.display(),
        log
    );
}

async fn request_json(
    client: &watchman::Client,
    request: Vec<serde_json::Value>,
) -> serde_json::Value {
    let response: BserValue = client
        .generic_request(request)
        .await
        .expect("watchman request should succeed");
    bser_value_to_json(response)
}

fn bser_value_to_json(value: BserValue) -> serde_json::Value {
    match value {
        BserValue::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(bser_value_to_json).collect())
        }
        BserValue::Object(entries) => serde_json::Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, bser_value_to_json(value)))
                .collect(),
        ),
        BserValue::ByteString(bytes) => {
            serde_json::Value::String(String::from_utf8_lossy(bytes.as_bytes()).into_owned())
        }
        BserValue::Utf8String(text) => serde_json::Value::String(text),
        BserValue::Integer(number) => serde_json::Value::Number(number.into()),
        BserValue::Real(number) => serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        BserValue::Bool(value) => serde_json::Value::Bool(value),
        BserValue::Null => serde_json::Value::Null,
    }
}

async fn wait_for_name_in_query(client: &watchman::Client, root: &Path, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_response = serde_json::Value::Null;
    while Instant::now() < deadline {
        let _ = request_json(client, vec![json!("clock"), json!(root), json!({})]).await;
        let response = request_json(
            client,
            vec![
                json!("query"),
                json!(root),
                json!({"fields": ["name"], "sync_timeout": 60000}),
            ],
        )
        .await;
        last_response = response.clone();
        let files = response["files"].as_array().cloned().unwrap_or_default();
        if files.iter().any(|entry| file_name(entry) == Some(wanted)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    panic!(
        "timed out waiting for {wanted} to appear in query results; last response: {}",
        serde_json::to_string_pretty(&last_response).unwrap()
    );
}

fn normalize_snapshot(value: serde_json::Value, paths: &ScenarioPaths) -> serde_json::Value {
    normalize_value(value, None, paths)
}

fn normalize_value(
    value: serde_json::Value,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut normalized = serde_json::Map::with_capacity(map.len());
            for (key, value) in map {
                if key == "unix_domain" {
                    continue;
                }
                let mut child = normalize_value(value, Some(&key), paths);
                if key == "debug" {
                    strip_cookie_debug_noise(&mut child);
                }
                if key == "capabilities" {
                    normalize_capabilities(&mut child);
                }
                if key == "files" {
                    normalize_files_array(&mut child, parent_key);
                }
                if key == "roots" {
                    sort_string_array(&mut child);
                }
                if key == "triggers" {
                    sort_triggers_array(&mut child);
                }
                if key == "capabilities" && child == json!({}) {
                    continue;
                }
                if key == "debug" && child == json!({}) {
                    continue;
                }
                normalized.insert(key, child);
            }
            serde_json::Value::Object(normalized)
        }
        serde_json::Value::Array(items) => serde_json::Value::Array(
            items
                .into_iter()
                .map(|item| normalize_value(item, parent_key, paths))
                .collect(),
        ),
        serde_json::Value::String(text) => normalize_string(text, parent_key, paths),
        serde_json::Value::Number(number) => {
            if matches!(parent_key, Some("pid")) {
                json!("<pid>")
            } else {
                serde_json::Value::Number(number)
            }
        }
        other => other,
    }
}

fn normalize_string(
    text: String,
    parent_key: Option<&str>,
    paths: &ScenarioPaths,
) -> serde_json::Value {
    if matches!(parent_key, Some("version")) {
        return json!("<version>");
    }
    if matches!(parent_key, Some("buildinfo")) {
        return json!("<buildinfo>");
    }
    if matches!(parent_key, Some("clock")) {
        return json!("<clock>");
    }
    if text.contains("/.watchman-cookie-") {
        return json!("<cookie>");
    }

    let path = Path::new(&text);
    if paths_match(path, &paths.sock) {
        return json!("<sockname>");
    }
    if paths_match(path, &paths.root) {
        return json!("<root>");
    }
    if let Some(relative) = strip_known_prefix(path, &paths.root) {
        let rendered = if relative.as_os_str().is_empty() {
            "<root>".to_string()
        } else {
            format!("<root>/{}", relative.display())
        };
        return json!(rendered);
    }
    if let Some(relative) = strip_known_prefix(path, &paths.base) {
        let rendered = if relative.as_os_str().is_empty() {
            "<scenario>".to_string()
        } else {
            format!("<scenario>/{}", relative.display())
        };
        return json!(rendered);
    }

    json!(text)
}

fn paths_match(candidate: &Path, expected: &Path) -> bool {
    candidate == expected || canonicalize_path(candidate) == canonicalize_path(expected)
}

fn strip_known_prefix(candidate: &Path, expected: &Path) -> Option<PathBuf> {
    candidate
        .strip_prefix(expected)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| strip_canonical_prefix(candidate, expected))
}

fn strip_canonical_prefix(candidate: &Path, expected: &Path) -> Option<PathBuf> {
    let candidate_text = canonicalize_path(candidate)?;
    let expected_text = canonicalize_path(expected)?;
    let suffix = candidate_text.strip_prefix(&expected_text)?;
    let suffix = suffix.strip_prefix('/').unwrap_or(suffix);
    Some(PathBuf::from(suffix))
}

fn canonicalize_path(path: &Path) -> Option<String> {
    fs::canonicalize(path)
        .ok()
        .map(|canonical| canonical.to_string_lossy().into_owned())
        .or_else(|| {
            path.to_str()
                .map(|text| text.strip_prefix("/private").unwrap_or(text).to_string())
        })
}

fn sort_string_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        left.as_str()
            .unwrap_or_default()
            .cmp(right.as_str().unwrap_or_default())
    });
}

fn normalize_capabilities(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.retain(|item| {
        item.as_str()
            .is_some_and(|capability| SMOKE_CAPABILITIES.contains(&capability))
    });
    sort_string_array(value);
}

fn normalize_files_array(value: &mut serde_json::Value, parent_key: Option<&str>) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    if matches!(parent_key, Some("initial_query" | "since_query")) {
        items.retain(|item| {
            file_name(item).is_some_and(|name| name == ".watchmanconfig" || name.contains('.'))
        });
    }
    sort_files_array(value);
}

fn sort_files_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        file_name(left)
            .unwrap_or_default()
            .cmp(file_name(right).unwrap_or_default())
    });
}

fn strip_cookie_debug_noise(value: &mut serde_json::Value) {
    let Some(debug) = value.as_object_mut() else {
        return;
    };
    debug.remove("cookie_files");
}

fn file_name(value: &serde_json::Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("name").and_then(serde_json::Value::as_str))
}

fn sort_triggers_array(value: &mut serde_json::Value) {
    let Some(items) = value.as_array_mut() else {
        return;
    };
    items.sort_by(|left, right| {
        left["name"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["name"].as_str().unwrap_or_default())
    });
}

fn scenario_paths(name: &str) -> ScenarioPaths {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let base = std::env::temp_dir().join(format!(
        "watchman-cpp-smoketest-{}-{}-{}",
        std::process::id(),
        name,
        id
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    ScenarioPaths {
        root: base.join("root"),
        sock: base.join("watchman.sock"),
        log: base.join("watchman.log"),
        state: base.join("state.json"),
        pid: base.join("watchman.pid"),
        base,
    }
}

#[test]
fn normalize_value_sorts_unordered_surfaces() {
    let paths = scenario_paths("normalize");
    let normalized = normalize_snapshot(
        json!({
            "capabilities": ["cmd-version", "unknown-capability", "bser-v2"],
            "roots": [paths.root.join("b"), paths.root.join("a")],
            "files": [{"name": "z"}, {"name": "a"}],
            "triggers": [{"name": "z"}, {"name": "a"}],
            "sockname": paths.sock,
            "version": "2026.01.01.00",
            "buildinfo": "abcdef123456",
            "pid": 42,
        }),
        &paths,
    );

    assert_eq!(
        normalized,
        json!({
            "capabilities": ["bser-v2", "cmd-version"],
            "roots": ["<root>/a", "<root>/b"],
            "files": [{"name": "a"}, {"name": "z"}],
            "triggers": [{"name": "a"}, {"name": "z"}],
            "sockname": "<sockname>",
            "version": "<version>",
            "buildinfo": "<buildinfo>",
            "pid": "<pid>",
        })
    );
}

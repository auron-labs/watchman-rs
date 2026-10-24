/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;

use serde_json::Value;

use crate::view::InMemoryView;
use crate::watcher::WatcherOutcome;

type TriggerStdinWriter = JoinHandle<io::Result<()>>;
type SpawnedTrigger = (Child, Option<TriggerStdinWriter>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TriggerRunOutcome {
    Completed,
    Deferred,
}

#[derive(Debug)]
struct TriggerEntry {
    definition: Value,
    since: Option<String>,
    running: Option<RunningTrigger>,
}

#[derive(Debug, Default)]
pub struct TriggerRegistry {
    roots: BTreeMap<PathBuf, BTreeMap<String, TriggerEntry>>,
    pending: BTreeMap<PathBuf, PendingTriggerWork>,
}

#[derive(Clone, Debug, Default)]
struct PendingTriggerWork {
    dirty: bool,
    deferred_until_watcher_outcome: bool,
}

#[derive(Debug)]
struct RunningTrigger {
    child: Child,
    stdin_writer: Option<TriggerStdinWriter>,
    previous_since: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TriggerDisposition {
    Created,
    Replaced,
    AlreadyDefined,
}

impl TriggerDisposition {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Replaced => "replaced",
            Self::AlreadyDefined => "already_defined",
        }
    }
}

impl TriggerRegistry {
    pub fn register(
        &mut self,
        root: &Path,
        trigger: Value,
        _current_clock: String,
    ) -> Result<(String, TriggerDisposition), String> {
        validate_trigger_definition(&trigger)?;
        let Some(name) = trigger
            .as_object()
            .and_then(|obj| obj.get("name"))
            .and_then(|value| value.as_str())
        else {
            return Err("invalid or missing name".to_string());
        };
        let name = name.to_string();

        let triggers = self.roots.entry(root.to_path_buf()).or_default();
        let disposition = match triggers.get(&name) {
            Some(existing) if existing.definition == trigger => TriggerDisposition::AlreadyDefined,
            Some(_) => TriggerDisposition::Replaced,
            None => TriggerDisposition::Created,
        };
        if disposition != TriggerDisposition::AlreadyDefined {
            triggers.insert(
                name.clone(),
                TriggerEntry {
                    definition: trigger,
                    since: None,
                    running: None,
                },
            );
            let pending = self.pending.entry(root.to_path_buf()).or_default();
            pending.dirty = true;
            pending.deferred_until_watcher_outcome = false;
        }
        Ok((name, disposition))
    }

    pub fn execute_matching(&mut self, root: &Path, view: Arc<InMemoryView>) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            return Ok(());
        };

        for entry in triggers.values_mut() {
            if reap_finished_trigger(entry)? {
                let pending = self.pending.entry(root.to_path_buf()).or_default();
                pending.dirty = true;
                pending.deferred_until_watcher_outcome = true;
                continue;
            }
            if entry.running.is_some() {
                continue;
            }
            if run_trigger(root, &view, entry)? == TriggerRunOutcome::Deferred {
                let pending = self.pending.entry(root.to_path_buf()).or_default();
                pending.dirty = true;
                pending.deferred_until_watcher_outcome = true;
            }
        }

        Ok(())
    }

    pub fn record_watcher_outcome(&mut self, root: &Path, outcome: &WatcherOutcome) {
        match outcome {
            WatcherOutcome::CancelRoot => {
                self.pending.remove(root);
            }
            WatcherOutcome::DesyncedRecrawl { .. } => {
                let pending = self.pending.entry(root.to_path_buf()).or_default();
                pending.dirty = true;
                pending.deferred_until_watcher_outcome = false;
            }
            WatcherOutcome::ApplyEvents(changes) => {
                if !changes.is_empty() {
                    let pending = self.pending.entry(root.to_path_buf()).or_default();
                    pending.dirty = true;
                    pending.deferred_until_watcher_outcome = false;
                }
            }
        }
    }

    pub fn execute_pending(&mut self, root: &Path, view: Arc<InMemoryView>) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            self.pending.remove(root);
            return Ok(());
        };

        let pending = self.pending.remove(root).unwrap_or_default();
        if !pending.dirty {
            return Ok(());
        }
        if pending.deferred_until_watcher_outcome {
            self.pending.insert(root.to_path_buf(), pending);
            return Ok(());
        }

        let mut keep_pending = false;
        let mut defer_pending = false;
        for entry in triggers.values_mut() {
            if reap_finished_trigger(entry)? {
                keep_pending = true;
                defer_pending = true;
                continue;
            }
            if entry.running.is_some() {
                keep_pending = true;
                continue;
            }
            if run_trigger(root, &view, entry)? == TriggerRunOutcome::Deferred {
                keep_pending = true;
                defer_pending = true;
            }
        }
        if keep_pending {
            self.pending.insert(
                root.to_path_buf(),
                PendingTriggerWork {
                    deferred_until_watcher_outcome: defer_pending,
                    ..pending
                },
            );
        }
        Ok(())
    }

    pub fn remove(&mut self, root: &Path, name: &str) -> bool {
        let Some(triggers) = self.roots.get_mut(root) else {
            return false;
        };
        let deleted = triggers.remove(name).is_some();
        if triggers.is_empty() {
            self.roots.remove(root);
        }
        deleted
    }

    pub fn remove_root(&mut self, root: &Path) {
        self.roots.remove(root);
        self.pending.remove(root);
    }

    pub fn remove_roots<I>(&mut self, roots: I)
    where
        I: IntoIterator<Item = PathBuf>,
    {
        for root in roots {
            self.roots.remove(&root);
            self.pending.remove(&root);
        }
    }

    pub fn list(&self, root: &Path) -> Vec<Value> {
        self.roots
            .get(root)
            .map(|triggers| {
                triggers
                    .values()
                    .map(|entry| entry.definition.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn snapshot(&self) -> Vec<(PathBuf, Vec<Value>)> {
        self.roots
            .iter()
            .map(|(root, triggers)| {
                (
                    root.clone(),
                    triggers
                        .values()
                        .map(|entry| entry.definition.clone())
                        .collect::<Vec<Value>>(),
                )
            })
            .collect()
    }

    pub fn has_pending(&self, root: &Path) -> bool {
        self.pending.get(root).is_some_and(|pending| pending.dirty)
    }

    pub fn has_running(&self, root: &Path) -> bool {
        self.roots
            .get(root)
            .is_some_and(|triggers| triggers.values().any(|entry| entry.running.is_some()))
    }

    pub fn reap_finished(&mut self, root: &Path) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            return Ok(());
        };
        let mut retry_pending = false;
        for entry in triggers.values_mut() {
            retry_pending |= reap_finished_trigger(entry)?;
        }
        if retry_pending {
            let pending = self.pending.entry(root.to_path_buf()).or_default();
            pending.dirty = true;
            pending.deferred_until_watcher_outcome = true;
        }
        Ok(())
    }
}

fn validate_trigger_definition(trigger: &Value) -> Result<(), String> {
    let Some(object) = trigger.as_object() else {
        return Err("invalid or missing name".to_string());
    };

    if object.get("name").and_then(Value::as_str).is_none() {
        return Err("invalid or missing name".to_string());
    }

    let Some(command) = object.get("command").and_then(Value::as_array) else {
        return Err("invalid command array".to_string());
    };
    if command.is_empty() || command.iter().any(|entry| !entry.is_string()) {
        return Err("invalid command array".to_string());
    }

    if let Some(stdin) = object.get("stdin") {
        if let Some(value) = stdin.as_str() {
            if value != "/dev/null" && value != "NAME_PER_LINE" {
                return Err(format!("invalid stdin value {value}"));
            }
        } else if !stdin.is_array() {
            return Err("invalid value for stdin".to_string());
        }
    }

    if let Some(max_files_stdin) = object.get("max_files_stdin").and_then(Value::as_i64) {
        if max_files_stdin < 0 {
            return Err("max_files_stdin must be >= 0".to_string());
        }
    }

    validate_redirect_prefix(object.get("stdout"), "stdout")?;
    validate_redirect_prefix(object.get("stderr"), "stderr")?;

    Ok(())
}

fn validate_redirect_prefix(value: Option<&Value>, label: &str) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let Some(path) = value.as_str() else {
        return Err(format!(
            "{label}: must be prefixed with either > or >>, got "
        ));
    };
    if path.starts_with(">>") || path.starts_with('>') {
        return Ok(());
    }
    Err(format!(
        "{label}: must be prefixed with either > or >>, got {path}"
    ))
}

fn run_trigger(
    root: &Path,
    view: &Arc<InMemoryView>,
    entry: &mut TriggerEntry,
) -> Result<TriggerRunOutcome, String> {
    let definition = &entry.definition;
    let previous_since = entry.since.clone();
    let name_query = build_trigger_query(
        definition,
        &previous_since,
        &[Value::String("name".to_string())],
    );
    let name_result =
        crate::query::execute_query(Arc::clone(view), &name_query, None, &[], None, false);
    let current_clock = name_result
        .get("clock")
        .and_then(Value::as_str)
        .ok_or_else(|| "trigger query did not return a clock".to_string())?
        .to_string();
    let files = extract_file_names(&name_result)?;
    if files.is_empty() {
        entry.since = Some(current_clock);
        return Ok(TriggerRunOutcome::Completed);
    }

    match spawn_trigger_command(
        root,
        definition,
        &previous_since,
        &current_clock,
        &files,
        view,
    ) {
        Ok((child, stdin_writer)) => {
            entry.running = Some(RunningTrigger {
                child,
                stdin_writer,
                previous_since,
            });
            entry.since = Some(current_clock);
            Ok(TriggerRunOutcome::Completed)
        }
        Err(err) => {
            let trigger_name = definition
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            let _ = crate::logging::write_log(
                crate::logging::LogLevel::Err,
                &format!("trigger {root:?}:{trigger_name} failed: {err}"),
            );
            Ok(TriggerRunOutcome::Deferred)
        }
    }
}

fn reap_finished_trigger(entry: &mut TriggerEntry) -> Result<bool, String> {
    let Some(running) = entry.running.as_mut() else {
        return Ok(false);
    };
    let Some(status) = running
        .child
        .try_wait()
        .map_err(|err| format!("failed to poll running trigger: {err}"))?
    else {
        return Ok(false);
    };
    let stdin_delivery_failed =
        running
            .stdin_writer
            .take()
            .is_some_and(|writer| match writer.join() {
                Ok(Ok(())) => false,
                Ok(Err(err)) => {
                    let _ = crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!("failed to write trigger stdin: {err}"),
                    );
                    true
                }
                Err(_) => {
                    let _ = crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        "trigger stdin writer panicked",
                    );
                    true
                }
            });
    if !status.success() {
        let trigger_name = entry
            .definition
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Err,
            &format!(
                "trigger {:?}:{} failed with status {status}",
                "<root>", trigger_name
            ),
        );
    }
    if stdin_delivery_failed {
        entry.since = running.previous_since.clone();
    }
    entry.running = None;
    Ok(stdin_delivery_failed)
}

fn build_trigger_query(definition: &Value, since: &Option<String>, fields: &[Value]) -> Value {
    let mut query = serde_json::Map::new();
    query.insert("fields".to_string(), Value::Array(fields.to_vec()));
    if let Some(since) = since {
        query.insert("since".to_string(), Value::String(since.clone()));
    }
    if let Some(relative_root) = definition.get("relative_root") {
        query.insert("relative_root".to_string(), relative_root.clone());
    }
    if let Some(expression) = definition.get("expression") {
        query.insert("expression".to_string(), expression.clone());
    }
    Value::Object(query)
}

fn extract_file_names(result: &Value) -> Result<Vec<PathBuf>, String> {
    let Some(files) = result.get("files").and_then(Value::as_array) else {
        return Err("trigger query did not return a files array".to_string());
    };
    files
        .iter()
        .map(|file| {
            crate::protocol_value::path_from_value(file)
                .ok_or_else(|| "trigger query returned a non-string file entry".to_string())
        })
        .collect()
}

fn spawn_trigger_command(
    root: &Path,
    definition: &Value,
    since: &Option<String>,
    current_clock: &str,
    files: &[PathBuf],
    view: &Arc<InMemoryView>,
) -> Result<SpawnedTrigger, String> {
    let command = definition
        .get("command")
        .and_then(Value::as_array)
        .ok_or_else(|| "trigger definition must include a command array".to_string())?;
    let Some(program) = command.first().and_then(Value::as_str) else {
        return Err("trigger command must begin with a string program name".to_string());
    };

    let trigger_name = definition
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "trigger definition must include a string name".to_string())?;
    let max_files_stdin = definition
        .get("max_files_stdin")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if max_files_stdin < 0 {
        return Err("max_files_stdin must be >= 0".to_string());
    }
    let overflow = max_files_stdin > 0 && files.len() > max_files_stdin as usize;
    let stdin_files: Vec<PathBuf> = if max_files_stdin > 0 {
        files
            .iter()
            .take(max_files_stdin as usize)
            .cloned()
            .collect()
    } else {
        files.to_vec()
    };

    let mut child = Command::new(program);
    for arg in &command[1..] {
        let Some(arg) = arg.as_str() else {
            return Err("trigger command arguments must be strings".to_string());
        };
        child.arg(arg);
    }
    if definition
        .get("append_files")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        child.args(files);
    }

    child.env("WATCHMAN_ROOT", root);
    if let Ok(sock) = std::env::var("WATCHMAN_SOCK") {
        child.env("WATCHMAN_SOCK", sock);
    }
    child.env("WATCHMAN_TRIGGER", trigger_name);
    child.env("WATCHMAN_CLOCK", current_clock);
    if max_files_stdin > 0 {
        child.env(
            "WATCHMAN_FILES_OVERFLOW",
            if overflow { "true" } else { "false" },
        );
    } else {
        child.env_remove("WATCHMAN_FILES_OVERFLOW");
    }
    if let Some(since) = since {
        child.env("WATCHMAN_SINCE", since);
    } else {
        child.env_remove("WATCHMAN_SINCE");
    }
    if let Some(relative_root) = definition
        .get("relative_root")
        .and_then(crate::protocol_value::path_from_value)
    {
        child.env("WATCHMAN_RELATIVE_ROOT", root.join(relative_root));
    }
    child.current_dir(resolve_working_dir(root, definition)?);

    if let Some(stdout) = definition.get("stdout") {
        child.stdout(open_redirect(stdout, "stdout")?);
    }
    if let Some(stderr) = definition.get("stderr") {
        child.stderr(open_redirect(stderr, "stderr")?);
    }

    let stdin_payload = build_stdin_payload(definition, &stdin_files, since, view)?;
    if let Some(payload) = stdin_payload {
        child.stdin(Stdio::piped());
        let mut child = child
            .spawn()
            .map_err(|err| format!("failed to spawn trigger command: {err}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "trigger stdin pipe was not created".to_string())?;
        let stdin_writer = match std::thread::Builder::new()
            .name("watchman-trigger-stdin".to_string())
            .spawn(move || write_trigger_stdin(stdin, payload))
        {
            Ok(writer) => writer,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed to start trigger stdin writer: {err}"));
            }
        };
        Ok((child, Some(stdin_writer)))
    } else {
        child.stdin(Stdio::null());
        child
            .spawn()
            .map(|child| (child, None))
            .map_err(|err| format!("failed to spawn trigger command: {err}"))
    }
}

fn write_trigger_stdin(mut stdin: std::process::ChildStdin, payload: Vec<u8>) -> io::Result<()> {
    stdin.write_all(&payload)
}

fn resolve_working_dir(root: &Path, definition: &Value) -> Result<PathBuf, String> {
    let base_dir = if let Some(relative_root) = definition
        .get("relative_root")
        .and_then(crate::protocol_value::path_from_value)
    {
        root.join(relative_root)
    } else {
        root.to_path_buf()
    };
    let Some(chdir) = definition.get("chdir") else {
        return Ok(base_dir);
    };
    let Some(chdir) = chdir.as_str() else {
        return Err("trigger chdir must be a string".to_string());
    };
    let path = PathBuf::from(chdir);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(base_dir.join(path))
    }
}

fn build_stdin_payload(
    definition: &Value,
    files: &[PathBuf],
    since: &Option<String>,
    view: &Arc<InMemoryView>,
) -> Result<Option<Vec<u8>>, String> {
    let stdin = definition.get("stdin");
    let Some(stdin) = stdin else {
        return Ok(None);
    };

    if stdin.as_str() == Some("/dev/null") {
        return Ok(None);
    }

    if stdin.as_str() == Some("NAME_PER_LINE") {
        let mut payload = Vec::new();
        for file in files {
            extend_with_path_bytes(&mut payload, file);
            payload.push(b'\n');
        }
        return Ok(Some(payload));
    }

    if let Some(fields) = stdin.as_array() {
        return render_structured_stdin(definition, fields, since, view).map(Some);
    }

    Err("unsupported trigger stdin configuration".to_string())
}

/// Appends a path's raw bytes. On Unix this keeps non-UTF-8 names exact;
/// other platforms keep the existing display rendering.
#[cfg(unix)]
fn extend_with_path_bytes(payload: &mut Vec<u8>, path: &Path) {
    use std::os::unix::ffi::OsStrExt;

    payload.extend_from_slice(path.as_os_str().as_bytes());
}

#[cfg(not(unix))]
fn extend_with_path_bytes(payload: &mut Vec<u8>, path: &Path) {
    payload.extend_from_slice(path.to_string_lossy().as_bytes());
}

fn render_structured_stdin(
    definition: &Value,
    fields: &[Value],
    since: &Option<String>,
    view: &Arc<InMemoryView>,
) -> Result<Vec<u8>, String> {
    let query = build_trigger_query(definition, since, fields);
    let result = crate::query::execute_query(Arc::clone(view), &query, None, &[], None, false);
    let mut files = result
        .get("files")
        .cloned()
        .ok_or_else(|| "trigger query did not return stdin payload".to_string())?;
    let max_files_stdin = definition
        .get("max_files_stdin")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if max_files_stdin > 0 {
        let Some(files_array) = files.as_array_mut() else {
            return Err("trigger query returned a non-array stdin payload".to_string());
        };
        files_array.truncate(max_files_stdin as usize);
    }
    serde_json::to_vec(&files).map_err(|err| format!("failed to encode trigger stdin: {err}"))
}

fn open_redirect(value: &Value, label: &str) -> Result<Stdio, String> {
    let Some(path) = value.as_str() else {
        return Err(format!("trigger {label} must be a string"));
    };
    let (append, path) = if let Some(path) = path.strip_prefix(">>") {
        (true, path)
    } else if let Some(path) = path.strip_prefix('>') {
        (false, path)
    } else {
        return Err(format!("trigger {label} must start with > or >>"));
    };
    let mut file = OpenOptions::new();
    file.create(true).write(true);
    if append {
        file.append(true);
    } else {
        file.truncate(true);
    }
    file.open(path)
        .map(Stdio::from)
        .map_err(|err| format!("failed to open trigger {label} redirection: {err}"))
}

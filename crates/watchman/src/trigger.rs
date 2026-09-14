/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::view::InMemoryView;
use crate::watcher::WatcherOutcome;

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
    changed_paths: BTreeSet<PathBuf>,
    dirty: bool,
}

#[derive(Debug)]
struct RunningTrigger {
    child: Child,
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
            self.pending.entry(root.to_path_buf()).or_default().dirty = true;
        }
        Ok((name, disposition))
    }

    pub fn execute_matching(&mut self, root: &Path, view: Arc<InMemoryView>) -> Result<(), String> {
        let Some(triggers) = self.roots.get_mut(root) else {
            return Ok(());
        };

        for entry in triggers.values_mut() {
            reap_finished_trigger(entry)?;
            let previous_since = entry.since.clone();
            let current_clock = run_trigger(root, &view, entry, &previous_since)?;
            entry.since = Some(current_clock);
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
            }
            WatcherOutcome::ApplyEvents(changes) => {
                let pending = self.pending.entry(root.to_path_buf()).or_default();
                for change in changes {
                    let relative = change
                        .path
                        .strip_prefix(root)
                        .ok()
                        .map(Path::to_path_buf)
                        .or_else(|| {
                            std::fs::canonicalize(&change.path)
                                .ok()
                                .and_then(|canonical| {
                                    canonical.strip_prefix(root).ok().map(Path::to_path_buf)
                                })
                        });
                    if let Some(relative) = relative {
                        if let Some(normalized) = normalize_relative_path(&relative) {
                            pending.changed_paths.insert(normalized);
                        }
                    }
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
        if pending.changed_paths.is_empty() && !pending.dirty {
            return Ok(());
        }

        for entry in triggers.values_mut() {
            reap_finished_trigger(entry)?;
            let previous_since = entry.since.clone();
            if !pending.dirty
                && !pending.changed_paths.is_empty()
                && !trigger_might_match_paths(&entry.definition, &pending.changed_paths)
            {
                entry.since = query_clock_without_spawning(&view, &previous_since);
                continue;
            }
            let current_clock = run_trigger(root, &view, entry, &previous_since)?;
            entry.since = Some(current_clock);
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
        self.pending
            .get(root)
            .is_some_and(|pending| pending.dirty || !pending.changed_paths.is_empty())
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
        for entry in triggers.values_mut() {
            reap_finished_trigger(entry)?;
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

fn trigger_might_match_paths(definition: &Value, changed_paths: &BTreeSet<PathBuf>) -> bool {
    let scoped_paths = scope_paths_by_relative_root(definition, changed_paths);
    if scoped_paths.is_empty() {
        return false;
    }
    let Some(expression) = definition.get("expression") else {
        return true;
    };
    expression_might_match(expression, &scoped_paths).unwrap_or(true)
}

fn scope_paths_by_relative_root(
    definition: &Value,
    changed_paths: &BTreeSet<PathBuf>,
) -> Vec<PathBuf> {
    let Some(relative_root) = definition
        .get("relative_root")
        .and_then(crate::protocol_value::path_from_value)
    else {
        return changed_paths.iter().cloned().collect();
    };
    let Some(relative_root) = normalize_relative_path(&relative_root) else {
        return Vec::new();
    };
    changed_paths
        .iter()
        .filter_map(|path| {
            if path == &relative_root {
                Some(PathBuf::new())
            } else {
                path.strip_prefix(&relative_root)
                    .ok()
                    .map(Path::to_path_buf)
            }
        })
        .collect()
}

fn expression_might_match(expression: &Value, scoped_paths: &[PathBuf]) -> Option<bool> {
    let terms = expression.as_array()?;
    let op = terms.first()?.as_str()?;
    match op {
        "suffix" => {
            let suffix = std::ffi::OsStr::new(terms.get(1)?.as_str()?);
            Some(
                scoped_paths
                    .iter()
                    .any(|path| path.extension().is_some_and(|ext| ext == suffix)),
            )
        }
        "match" => {
            let _needle = terms.get(1)?.as_str()?;
            // Conservative prefiltering: until we implement full Watchman match
            // semantics here, we must not suppress trigger execution.
            None
        }
        "anyof" => {
            let mut saw_unknown = false;
            for term in terms.iter().skip(1) {
                match expression_might_match(term, scoped_paths) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => saw_unknown = true,
                }
            }
            if saw_unknown { None } else { Some(false) }
        }
        "allof" => {
            let mut saw_unknown = false;
            for term in terms.iter().skip(1) {
                match expression_might_match(term, scoped_paths) {
                    Some(false) => return Some(false),
                    Some(true) => {}
                    None => saw_unknown = true,
                }
            }
            if saw_unknown { None } else { Some(true) }
        }
        _ => None,
    }
}

fn normalize_relative_path(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

fn run_trigger(
    root: &Path,
    view: &Arc<InMemoryView>,
    entry: &mut TriggerEntry,
    since: &Option<String>,
) -> Result<String, String> {
    let definition = &entry.definition;
    let name_query = build_trigger_query(definition, since, &[Value::String("name".to_string())]);
    let name_result =
        crate::query::execute_query(Arc::clone(view), &name_query, None, &[], None, false);
    let current_clock = name_result
        .get("clock")
        .and_then(Value::as_str)
        .ok_or_else(|| "trigger query did not return a clock".to_string())?
        .to_string();
    let files = extract_file_names(&name_result)?;
    if files.is_empty() {
        return Ok(current_clock);
    }

    if let Some(running) = entry.running.as_mut() {
        if running
            .child
            .try_wait()
            .map_err(|err| format!("failed to poll running trigger: {err}"))?
            .is_none()
        {
            let _ = running.child.kill();
            let _ = running.child.wait();
        }
        entry.running = None;
    }

    match spawn_trigger_command(root, definition, since, &current_clock, &files, view) {
        Ok(child) => entry.running = Some(RunningTrigger { child }),
        Err(err) => {
            let trigger_name = definition
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            eprintln!("trigger {root:?}:{trigger_name} failed: {err}");
        }
    }
    Ok(current_clock)
}

fn reap_finished_trigger(entry: &mut TriggerEntry) -> Result<(), String> {
    let Some(running) = entry.running.as_mut() else {
        return Ok(());
    };
    let Some(status) = running
        .child
        .try_wait()
        .map_err(|err| format!("failed to poll running trigger: {err}"))?
    else {
        return Ok(());
    };
    if !status.success() {
        let trigger_name = entry
            .definition
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        eprintln!(
            "trigger {:?}:{} failed with status {status}",
            "<root>", trigger_name
        );
    }
    entry.running = None;
    Ok(())
}

fn query_clock_without_spawning(
    view: &Arc<InMemoryView>,
    since: &Option<String>,
) -> Option<String> {
    let query = json!({
        "fields": ["name"],
    });
    let query = if let Some(since) = since {
        let mut query = query;
        query
            .as_object_mut()
            .unwrap()
            .insert("since".to_string(), Value::String(since.clone()));
        query
    } else {
        query
    };
    let result = crate::query::execute_query(Arc::clone(view), &query, None, &[], None, false);
    result
        .get("clock")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| since.clone())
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
) -> Result<Child, String> {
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
        if let Some(mut handle) = child.stdin.take() {
            handle
                .write_all(&payload)
                .map_err(|err| format!("failed to write trigger stdin: {err}"))?;
        }
        Ok(child)
    } else {
        child.stdin(Stdio::null());
        child
            .spawn()
            .map_err(|err| format!("failed to spawn trigger command: {err}"))
    }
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

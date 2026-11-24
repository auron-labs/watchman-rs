/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;

use serde_json::Value;
use watchman_client::pdu::{TRIGGER_STDIN_DEV_NULL, TRIGGER_STDIN_NAME_PER_LINE};

use crate::query::QueryTarget;
use crate::root::RootRegistry;
use crate::wire_value::path_to_bytes;

type TriggerStdinWriter = JoinHandle<io::Result<()>>;
type SpawnedTrigger = (Child, Option<TriggerStdinWriter>);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TriggerRunOutcome {
    Completed,
    Deferred,
}

/// What a trigger writes to its stdin.
#[derive(Clone, Debug)]
enum TriggerStdin {
    Null,
    NamePerLine,
    /// A JSON array of the listed query fields for every changed file.
    Fields(Vec<Value>),
}

/// A `>path` or `>>path` redirect of a trigger's stdout or stderr.
#[derive(Clone, Debug)]
struct Redirect {
    append: bool,
    path: PathBuf,
}

/// A trigger as registered, validated once. `raw` is the definition as the
/// client sent it, which `trigger-list` and the statefile return unchanged.
#[derive(Clone, Debug)]
struct TriggerDefinition {
    raw: Value,
    name: String,
    program: String,
    args: Vec<String>,
    append_files: bool,
    stdin: TriggerStdin,
    stdout: Option<Redirect>,
    stderr: Option<Redirect>,
    max_files_stdin: Option<usize>,
    chdir: Option<PathBuf>,
    /// Passed to the trigger's queries as the client wrote it.
    relative_root_value: Option<Value>,
    relative_root: Option<PathBuf>,
    expression: Option<Value>,
}

impl TriggerDefinition {
    fn parse(raw: Value) -> Result<Self, String> {
        let Some(object) = raw.as_object() else {
            return Err("invalid or missing name".to_string());
        };
        let Some(name) = object.get("name").and_then(Value::as_str) else {
            return Err("invalid or missing name".to_string());
        };

        let command = object
            .get("command")
            .and_then(Value::as_array)
            .filter(|command| !command.is_empty())
            .and_then(|command| {
                command
                    .iter()
                    .map(|entry| entry.as_str().map(ToOwned::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| "invalid command array".to_string())?;
        let (program, args) = command
            .split_first()
            .ok_or_else(|| "invalid command array".to_string())?;

        let stdin = match object.get("stdin") {
            None => TriggerStdin::Null,
            Some(Value::String(value)) if value == TRIGGER_STDIN_DEV_NULL => TriggerStdin::Null,
            Some(Value::String(value)) if value == TRIGGER_STDIN_NAME_PER_LINE => {
                TriggerStdin::NamePerLine
            }
            Some(Value::String(value)) => return Err(format!("invalid stdin value {value}")),
            Some(Value::Array(fields)) => TriggerStdin::Fields(fields.clone()),
            Some(_) => return Err("invalid value for stdin".to_string()),
        };

        let max_files_stdin = parse_max_files_stdin(object.get("max_files_stdin"))?;
        let relative_root_value = object.get("relative_root").cloned();
        let relative_root = crate::query::parse_relative_root(relative_root_value.as_ref())?;
        Ok(Self {
            name: name.to_string(),
            program: program.clone(),
            args: args.to_vec(),
            append_files: object
                .get("append_files")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            stdin,
            max_files_stdin,
            stdout: parse_redirect(object.get("stdout"), "stdout")?,
            stderr: parse_redirect(object.get("stderr"), "stderr")?,
            chdir: match object.get("chdir") {
                None => None,
                Some(Value::String(chdir)) => Some(PathBuf::from(chdir)),
                Some(_) => return Err("trigger chdir must be a string".to_string()),
            },
            relative_root,
            relative_root_value,
            expression: object.get("expression").cloned(),
            raw,
        })
    }

    /// The directory the trigger's files and working directory are relative to.
    fn base_dir(&self, root: &Path) -> PathBuf {
        match &self.relative_root {
            Some(relative_root) => root.join(relative_root),
            None => root.to_path_buf(),
        }
    }

    fn working_dir(&self, root: &Path) -> PathBuf {
        let base_dir = self.base_dir(root);
        match &self.chdir {
            Some(chdir) if chdir.is_absolute() => chdir.clone(),
            Some(chdir) => base_dir.join(chdir),
            None => base_dir,
        }
    }

    fn query(&self, since: Option<&str>, fields: Vec<Value>) -> Value {
        let mut query = serde_json::Map::new();
        query.insert("fields".to_string(), Value::Array(fields));
        if let Some(since) = since {
            query.insert("since".to_string(), Value::String(since.to_string()));
        }
        if let Some(relative_root) = &self.relative_root_value {
            query.insert("relative_root".to_string(), relative_root.clone());
        }
        if let Some(expression) = &self.expression {
            query.insert("expression".to_string(), expression.clone());
        }
        Value::Object(query)
    }
}

fn parse_redirect(value: Option<&Value>, label: &str) -> Result<Option<Redirect>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let text = value.as_str().unwrap_or_default();
    let redirect = if let Some(path) = text.strip_prefix(">>") {
        Redirect {
            append: true,
            path: PathBuf::from(path),
        }
    } else if let Some(path) = text.strip_prefix('>') {
        Redirect {
            append: false,
            path: PathBuf::from(path),
        }
    } else {
        return Err(format!(
            "{label}: must be prefixed with either > or >>, got {text}"
        ));
    };
    Ok(Some(redirect))
}

/// How many files a trigger passes on stdin; `None` means all of them.
fn parse_max_files_stdin(value: Option<&Value>) -> Result<Option<usize>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let Some(max) = value.as_i64() else {
        return Err("max_files_stdin must be an integer".to_string());
    };
    if max < 0 {
        return Err("max_files_stdin must be >= 0".to_string());
    }
    Ok(usize::try_from(max).ok().filter(|&max| max > 0))
}

#[derive(Debug)]
struct TriggerEntry {
    definition: TriggerDefinition,
    since: Option<String>,
    running: Option<RunningTrigger>,
}

impl Drop for TriggerEntry {
    fn drop(&mut self) {
        if let Some(running) = self.running.take() {
            running.reap_in_background();
        }
    }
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

impl PendingTriggerWork {
    fn mark(&mut self, deferred_until_watcher_outcome: bool) {
        self.dirty = true;
        self.deferred_until_watcher_outcome = deferred_until_watcher_outcome;
    }
}

#[derive(Debug)]
struct RunningTrigger {
    child: Child,
    stdin_writer: Option<TriggerStdinWriter>,
    previous_since: Option<String>,
}

impl RunningTrigger {
    /// Waits for a trigger that was replaced or removed while running, so its
    /// exit status is collected instead of leaving a zombie process.
    fn reap_in_background(self) {
        let Self {
            mut child,
            stdin_writer,
            ..
        } = self;
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::spawn(move || {
            let _ = child.wait();
            if let Some(writer) = stdin_writer {
                let _ = writer.join();
            }
        });
    }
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
    ) -> Result<(String, TriggerDisposition), String> {
        let definition = TriggerDefinition::parse(trigger)?;
        let name = definition.name.clone();

        let triggers = self.roots.entry(root.to_path_buf()).or_default();
        let disposition = match triggers.get(&name) {
            Some(existing) if existing.definition.raw == definition.raw => {
                TriggerDisposition::AlreadyDefined
            }
            Some(_) => TriggerDisposition::Replaced,
            None => TriggerDisposition::Created,
        };
        if disposition != TriggerDisposition::AlreadyDefined {
            triggers.insert(
                name.clone(),
                TriggerEntry {
                    definition,
                    since: None,
                    running: None,
                },
            );
            self.mark_pending(root, false);
        }
        Ok((name, disposition))
    }

    fn mark_pending(&mut self, root: &Path, deferred_until_watcher_outcome: bool) {
        self.pending
            .entry(root.to_path_buf())
            .or_default()
            .mark(deferred_until_watcher_outcome);
    }

    /// Marks `root`'s triggers as having changes to run on.
    pub fn mark_dirty(&mut self, root: &Path) {
        self.mark_pending(root, false);
    }

    pub fn execute_pending(
        &mut self,
        root: &Path,
        socket: Option<&OsStr>,
        view: QueryTarget<'_>,
    ) -> Result<(), String> {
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
        let mut failures = Vec::new();
        for entry in triggers.values_mut() {
            match reap_finished_trigger(root, entry) {
                Ok(true) => {
                    keep_pending = true;
                    defer_pending = true;
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    failures.push(format!("trigger '{}': {error}", entry.definition.name));
                    continue;
                }
            }
            if entry.running.is_some() {
                keep_pending = true;
                continue;
            }
            match run_trigger(root, socket, view, entry) {
                Ok(TriggerRunOutcome::Deferred) => {
                    keep_pending = true;
                    defer_pending = true;
                }
                Ok(TriggerRunOutcome::Completed) => {}
                Err(error) => {
                    failures.push(format!("trigger '{}': {error}", entry.definition.name));
                }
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
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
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

    /// Drops the triggers and pending work of every root that is no longer
    /// watched, so a trigger never outlives its root.
    pub fn retain_roots(&mut self, roots: &RootRegistry) {
        let watched: BTreeSet<PathBuf> = roots.list_roots().into_iter().collect();
        self.roots.retain(|root, _| watched.contains(root));
        self.pending.retain(|root, _| watched.contains(root));
    }

    pub fn list(&self, root: &Path) -> Vec<Value> {
        self.roots.get(root).map_or_default(|triggers| {
            triggers
                .values()
                .map(|entry| entry.definition.raw.clone())
                .collect()
        })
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
            retry_pending |= reap_finished_trigger(root, entry)?;
        }
        if retry_pending {
            self.mark_pending(root, true);
        }
        Ok(())
    }
}

fn run_trigger(
    root: &Path,
    socket: Option<&OsStr>,
    view: QueryTarget<'_>,
    entry: &mut TriggerEntry,
) -> Result<TriggerRunOutcome, String> {
    let definition = &entry.definition;
    let previous_since = entry.since.clone();
    let name_query = definition.query(
        previous_since.as_deref(),
        vec![Value::String("name".to_string())],
    );
    let name_result = crate::query::execute_query(view, &name_query, None)
        .map_err(|err| format!("trigger query failed: {err}"))?;
    let current_clock = name_result.clock;
    let files = file_names(&name_result.files)?;
    if files.is_empty() {
        entry.since = Some(current_clock);
        return Ok(TriggerRunOutcome::Completed);
    }

    match spawn_trigger_command(
        root,
        socket,
        definition,
        previous_since.as_deref(),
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
            crate::logging::write_log(
                crate::logging::LogLevel::Err,
                &format!(
                    "trigger {}:{} failed: {err}",
                    root.display(),
                    definition.name
                ),
            );
            Ok(TriggerRunOutcome::Deferred)
        }
    }
}

fn reap_finished_trigger(root: &Path, entry: &mut TriggerEntry) -> Result<bool, String> {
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
                    crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        &format!("failed to write trigger stdin: {err}"),
                    );
                    true
                }
                Err(_) => {
                    crate::logging::write_log(
                        crate::logging::LogLevel::Err,
                        "trigger stdin writer panicked",
                    );
                    true
                }
            });
    if !status.success() {
        crate::logging::write_log(
            crate::logging::LogLevel::Err,
            &format!(
                "trigger {}:{} failed with status {status}",
                root.display(),
                entry.definition.name
            ),
        );
    }
    if stdin_delivery_failed {
        entry.since = running.previous_since.clone();
    }
    entry.running = None;
    Ok(stdin_delivery_failed)
}

fn file_names(files: &[Value]) -> Result<Vec<PathBuf>, String> {
    files
        .iter()
        .map(|file| {
            crate::wire_value::path_from_value(file)
                .ok_or_else(|| "trigger query returned a non-string file entry".to_string())
        })
        .collect()
}

fn spawn_trigger_command(
    root: &Path,
    socket: Option<&OsStr>,
    definition: &TriggerDefinition,
    since: Option<&str>,
    current_clock: &str,
    files: &[PathBuf],
    view: QueryTarget<'_>,
) -> Result<SpawnedTrigger, String> {
    let max_files_stdin = definition.max_files_stdin;
    let stdin_files = match max_files_stdin {
        Some(max) => &files[..files.len().min(max)],
        None => files,
    };

    let mut child = Command::new(&definition.program);
    child.args(&definition.args);
    if definition.append_files {
        child.args(files);
    }

    if let Some(socket) = socket {
        child.env("WATCHMAN_SOCK", socket);
    }
    child.env("WATCHMAN_ROOT", root);
    child.env("WATCHMAN_TRIGGER", &definition.name);
    child.env("WATCHMAN_CLOCK", current_clock);
    match max_files_stdin {
        Some(max) => child.env(
            "WATCHMAN_FILES_OVERFLOW",
            if files.len() > max { "true" } else { "false" },
        ),
        None => child.env_remove("WATCHMAN_FILES_OVERFLOW"),
    };
    if let Some(since) = since {
        child.env("WATCHMAN_SINCE", since);
    } else {
        child.env_remove("WATCHMAN_SINCE");
    }
    if definition.relative_root.is_some() {
        child.env("WATCHMAN_RELATIVE_ROOT", definition.base_dir(root));
    }
    child.current_dir(definition.working_dir(root));

    if let Some(stdout) = &definition.stdout {
        child.stdout(open_redirect(stdout, "stdout")?);
    }
    if let Some(stderr) = &definition.stderr {
        child.stderr(open_redirect(stderr, "stderr")?);
    }

    let Some(payload) = build_stdin_payload(definition, stdin_files, since, view)? else {
        child.stdin(Stdio::null());
        return child
            .spawn()
            .map(|child| (child, None))
            .map_err(|err| format!("failed to spawn trigger command: {err}"));
    };
    child.stdin(Stdio::piped());
    let mut child = child
        .spawn()
        .map_err(|err| format!("failed to spawn trigger command: {err}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "trigger stdin pipe was not created".to_string())?;
    let stdin_writer = match std::thread::Builder::new()
        .name("watchman-trigger-stdin".to_string())
        .spawn(move || stdin.write_all(&payload))
    {
        Ok(writer) => writer,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("failed to start trigger stdin writer: {err}"));
        }
    };
    Ok((child, Some(stdin_writer)))
}

fn build_stdin_payload(
    definition: &TriggerDefinition,
    files: &[PathBuf],
    since: Option<&str>,
    view: QueryTarget<'_>,
) -> Result<Option<Vec<u8>>, String> {
    match &definition.stdin {
        TriggerStdin::Null => Ok(None),
        TriggerStdin::NamePerLine => {
            let mut payload = Vec::new();
            for file in files {
                payload.extend_from_slice(&path_to_bytes(file));
                payload.push(b'\n');
            }
            Ok(Some(payload))
        }
        TriggerStdin::Fields(fields) => {
            render_structured_stdin(definition, fields, since, view).map(Some)
        }
    }
}

fn render_structured_stdin(
    definition: &TriggerDefinition,
    fields: &[Value],
    since: Option<&str>,
    view: QueryTarget<'_>,
) -> Result<Vec<u8>, String> {
    let query = definition.query(since, fields.to_vec());
    let result = crate::query::execute_query(view, &query, None)
        .map_err(|err| format!("trigger query failed: {err}"))?;
    let mut files = result.files;
    if let Some(max) = definition.max_files_stdin {
        files.truncate(max);
    }
    serde_json::to_vec(&files).map_err(|err| format!("failed to encode trigger stdin: {err}"))
}

fn open_redirect(redirect: &Redirect, label: &str) -> Result<Stdio, String> {
    let mut file = OpenOptions::new();
    file.create(true).write(true);
    if redirect.append {
        file.append(true);
    } else {
        file.truncate(true);
    }
    file.open(&redirect.path)
        .map(Stdio::from)
        .map_err(|err| format!("failed to open trigger {label} redirection: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn register_err(trigger: Value) -> String {
        TriggerRegistry::default()
            .register(Path::new("/root"), trigger)
            .unwrap_err()
    }

    #[test]
    fn registration_rejects_invalid_definitions_with_the_wire_messages() {
        let valid = json!({"name": "t", "command": ["true"]});
        let with = |key: &str, value: Value| {
            let mut trigger = valid.clone();
            trigger[key] = value;
            trigger
        };

        assert_eq!(
            register_err(json!({"command": ["true"]})),
            "invalid or missing name"
        );
        assert_eq!(
            register_err(with("command", json!([]))),
            "invalid command array"
        );
        assert_eq!(
            register_err(with("command", json!(["true", 1]))),
            "invalid command array"
        );
        assert_eq!(
            register_err(with("stdin", json!("bogus"))),
            "invalid stdin value bogus"
        );
        assert_eq!(
            register_err(with("stdin", json!(3))),
            "invalid value for stdin"
        );
        assert_eq!(
            register_err(with("stdout", json!("out.txt"))),
            "stdout: must be prefixed with either > or >>, got out.txt"
        );
        assert_eq!(
            register_err(with("max_files_stdin", json!(-1))),
            "max_files_stdin must be >= 0"
        );
    }

    #[test]
    fn registration_rejects_a_non_string_chdir_and_a_non_integer_max_files_stdin() {
        let valid = json!({"name": "t", "command": ["true"]});
        for (key, value) in [
            ("chdir", json!(7)),
            ("max_files_stdin", json!("2")),
            ("max_files_stdin", json!(1.5)),
        ] {
            let mut trigger = valid.clone();
            trigger[key] = value;
            assert!(
                TriggerRegistry::default()
                    .register(Path::new("/root"), trigger)
                    .is_err(),
                "{key} must be rejected at registration"
            );
        }
    }

    #[test]
    fn registering_the_same_definition_again_is_reported_and_the_list_keeps_the_original_json() {
        let mut registry = TriggerRegistry::default();
        let trigger = json!({"name": "t", "command": ["true"], "stdin": ["name"]});
        let root = Path::new("/root");

        assert_eq!(
            registry.register(root, trigger.clone()).unwrap().1,
            TriggerDisposition::Created
        );
        assert_eq!(
            registry.register(root, trigger.clone()).unwrap().1,
            TriggerDisposition::AlreadyDefined
        );
        assert_eq!(registry.list(root), vec![trigger]);
    }

    #[test]
    fn triggers_do_not_outlive_their_root() {
        let dir = test_support::tempdir();
        let mut roots = RootRegistry::default();
        let root = roots.watch_path(dir.path()).unwrap();
        let mut registry = TriggerRegistry::default();
        registry
            .register(
                root.canonical_path(),
                json!({"name": "t", "command": ["true"]}),
            )
            .unwrap();

        registry.retain_roots(&roots);
        assert_eq!(registry.list(root.canonical_path()).len(), 1);

        roots.remove(dir.path()).unwrap();
        registry.retain_roots(&roots);
        assert_eq!(registry.list(root.canonical_path()), Vec::<Value>::new());
        assert!(!registry.has_pending(root.canonical_path()));
    }
}

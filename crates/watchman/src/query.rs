/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;
use sha1::{Digest, Sha1};

use pcre2::bytes::RegexBuilder;

use crate::file_metadata::{PlatformFileTypeExt, PlatformMetadataExt};
use crate::state::{ParsedClock, parse_clock};
use crate::view::{ExpensiveFieldCacheKey, FileRecord, InMemoryView, QuerySnapshot};

#[derive(Clone, Debug)]
struct ParsedPath {
    path: PathBuf,
    depth: i64,
}

#[derive(Clone, Copy, Debug)]
struct GlobOptions {
    noescape: bool,
    include_dotfiles: bool,
    case_sensitive: bool,
}

#[derive(Clone, Debug)]
enum QuerySince {
    Clock(String),
    Timestamp(i64),
}

#[derive(Clone, Copy, Debug)]
enum SinceField {
    ObservedClock,
    CreatedClock,
    ModifiedTime,
    ChangedTime,
}

#[derive(Clone, Debug)]
enum QueryExpression {
    True,
    False,
    Exists,
    Name {
        paths: Vec<String>,
        wholename: bool,
        case_insensitive: bool,
    },
    Match {
        pattern: String,
        wholename: bool,
        options: GlobOptions,
    },
    Pcre {
        regex: PcreRegex,
        wholename: bool,
    },
    DirName {
        path: PathBuf,
        depth: RelOp,
        case_insensitive: bool,
    },
    Type(FileTypeTerm),
    Size(RelOp),
    Empty,
    Suffix(Vec<String>),
    Since {
        value: QuerySince,
        field: SinceField,
    },
    AllOf(Vec<QueryExpression>),
    AnyOf(Vec<QueryExpression>),
    Not(Box<QueryExpression>),
}

#[derive(Clone, Debug)]
struct PcreRegex {
    pattern: String,
    caseless: bool,
}

#[derive(Clone, Copy, Debug)]
enum FileTypeTerm {
    Block,
    Char,
    Directory,
    File,
    Symlink,
    Fifo,
    Socket,
    Door,
}

#[derive(Clone, Copy, Debug)]
enum RelOp {
    Eq(u64),
    Ne(u64),
    Gt(u64),
    Ge(u64),
    Lt(u64),
    Le(u64),
}

#[derive(Clone, Debug)]
struct ParsedQuery {
    fields: Vec<String>,
    since: Option<QuerySince>,
    relative_root: Option<PathBuf>,
    request_id: Option<String>,
    empty_on_fresh_instance: bool,
    dedup_results: bool,
    glob: Option<Vec<String>>,
    glob_options: GlobOptions,
    path: Option<Vec<ParsedPath>>,
    suffix: Option<Vec<String>>,
    expression: Option<QueryExpression>,
    lock_timeout: Option<u64>,
    always_include_directories: bool,
    omit_changed_files: bool,
}

const DEFAULT_QUERY_FIELDS: [&str; 5] = ["name", "exists", "new", "size", "mode"];
const DEFAULT_QUERY_LOCK_TIMEOUT_MS: u64 = 60_000;

pub fn execute_query(
    view: Arc<InMemoryView>,
    query: &serde_json::Value,
    saved_state_info: Option<Value>,
    cookie_files: &[PathBuf],
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
    scm_always_include_directories_supported: bool,
) -> serde_json::Value {
    let mut parsed = match parse_query(
        query,
        view.case_sensitive(),
        saved_state_info.is_some() || scm_changed_files.is_some(),
    ) {
        Ok(parsed) => parsed,
        Err(error) => return query_parse_error(&error),
    };
    if let Some(request_id) = parsed.request_id.as_deref() {
        let _ = crate::logging::write_log(
            crate::logging::LogLevel::Debug,
            &format!("request_id = {request_id}"),
        );
    }
    let lock_timeout = parsed.lock_timeout.unwrap_or(DEFAULT_QUERY_LOCK_TIMEOUT_MS);

    let mut snapshot = match view.query_snapshot_with_timeout(
        query_since_clock(&parsed.since),
        Duration::from_millis(lock_timeout),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => return query_exec_error(&error.to_string()),
    };
    if let Err(error) = resolve_relative_root(&snapshot, &mut parsed) {
        return query_exec_error(&error);
    }
    if matches!(parsed.since, Some(QuerySince::Timestamp(_))) {
        snapshot.is_fresh_instance = false;
        snapshot.since_tick = None;
    }
    let files = if parsed.omit_changed_files
        || (snapshot.is_fresh_instance && parsed.empty_on_fresh_instance)
    {
        vec![]
    } else {
        render_files(
            &snapshot,
            &parsed,
            scm_changed_files,
            scm_always_include_directories_supported,
        )
    };

    // Keep this diagnostic data in the query engine result; protocol handlers
    // remove it before returning compatibility responses.
    let cookie_files: Vec<Value> = cookie_files
        .iter()
        .map(|path| crate::protocol_value::path_value(path))
        .collect();
    json!({
        "version": crate::PROTOCOL_VERSION,
        "is_fresh_instance": snapshot.is_fresh_instance,
        "clock": snapshot.current_clock,
        "files": files,
        "debug": {
            "cookie_files": cookie_files,
        }
    })
}

pub fn parse_query_sync_timeout(query: &Value) -> Result<Option<u64>, String> {
    let query_obj = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;
    parse_nonnegative_integer(query_obj.get("sync_timeout"), "sync_timeout")
}

fn parse_query(
    query: &Value,
    default_case_sensitive: bool,
    allow_scm_since: bool,
) -> Result<ParsedQuery, String> {
    let query_obj = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;

    let fields = parse_fields(query_obj.get("fields"))?;
    let since = parse_since(query_obj.get("since"), allow_scm_since)?;
    let relative_root = parse_relative_root(query_obj.get("relative_root"))?;
    let request_id = parse_request_id(query_obj.get("request_id"))?;
    let empty_on_fresh_instance = parse_bool_param(
        query_obj.get("empty_on_fresh_instance"),
        "empty_on_fresh_instance",
    )?
    .unwrap_or(false);
    let case_sensitive = parse_bool_param(query_obj.get("case_sensitive"), "case_sensitive")?
        .unwrap_or(default_case_sensitive);
    let mut dedup_results =
        parse_bool_param(query_obj.get("dedup_results"), "dedup_results")?.unwrap_or(false);

    let glob = parse_glob(query_obj.get("glob"))?;
    let glob_options = GlobOptions {
        noescape: parse_bool_param(query_obj.get("glob_noescape"), "glob_noescape")?
            .unwrap_or(false),
        include_dotfiles: parse_bool_param(
            query_obj.get("glob_includedotfiles"),
            "glob_includedotfiles",
        )?
        .unwrap_or(false),
        case_sensitive,
    };

    let suffix = parse_suffix_generator(query_obj.get("suffix"), glob.as_ref())?;
    if glob.is_some() || suffix.is_some() {
        dedup_results = true;
    }
    let _ = parse_nonnegative_integer(query_obj.get("sync_timeout"), "sync_timeout")?;
    let lock_timeout = parse_nonnegative_integer(query_obj.get("lock_timeout"), "lock_timeout")?;
    let always_include_directories = parse_bool_param(
        query_obj.get("always_include_directories"),
        "always_include_directories",
    )?
    .unwrap_or(false);
    let omit_changed_files =
        parse_bool_param(query_obj.get("omit_changed_files"), "omit_changed_files")?
            .unwrap_or(false);

    Ok(ParsedQuery {
        fields,
        since,
        relative_root,
        request_id,
        empty_on_fresh_instance,
        dedup_results,
        glob,
        glob_options,
        path: parse_path_generator(query_obj.get("path"))?,
        suffix,
        expression: parse_expression(query_obj.get("expression"), case_sensitive)?,
        lock_timeout,
        always_include_directories,
        omit_changed_files,
    })
}

fn parse_fields(fields: Option<&Value>) -> Result<Vec<String>, String> {
    let mut parsed = Vec::new();
    let entries = match fields {
        Some(value) => value
            .as_array()
            .ok_or_else(|| "query fields must be an array".to_string())?,
        None => {
            parsed.extend(DEFAULT_QUERY_FIELDS.iter().map(|field| field.to_string()));
            return Ok(parsed);
        }
    };

    parsed.reserve(entries.len());
    for entry in entries {
        let field = entry
            .as_str()
            .ok_or_else(|| "field names must be strings".to_string())?;
        match field {
            "name" | "exists" | "new" | "size" | "mode" | "uid" | "gid" | "mtime" | "mtime_ms"
            | "mtime_us" | "mtime_ns" | "mtime_f" | "ctime" | "ctime_ms" | "ctime_us"
            | "ctime_ns" | "ctime_f" | "atime" | "atime_ms" | "atime_us" | "atime_ns"
            | "atime_f" | "ino" | "dev" | "nlink" | "type" | "cclock" | "oclock"
            | "symlink_target" | "content.sha1hex" => parsed.push(field.to_string()),
            _ => return Err(format!("unknown field name '{}'", field)),
        }
    }
    Ok(parsed)
}

fn parse_since(since: Option<&Value>, allow_scm_since: bool) -> Result<Option<QuerySince>, String> {
    match since {
        None => Ok(None),
        Some(Value::String(clock)) => Ok(Some(QuerySince::Clock(clock.to_string()))),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(QuerySince::Timestamp)
            .map(Some)
            .ok_or_else(|| "invalid value for 'since'".to_string()),
        Some(Value::Object(_)) if allow_scm_since => Ok(None),
        Some(_) => Err("invalid value for 'since'".to_string()),
    }
}

fn parse_relative_root(relative_root: Option<&Value>) -> Result<Option<PathBuf>, String> {
    let Some(relative_root) = relative_root else {
        return Ok(None);
    };
    if let Some(path) = relative_root.as_str() {
        return Ok(normalize_relative_root(path));
    }
    let Some(path) = crate::protocol_value::path_from_value(relative_root) else {
        return Err("'relative_root' must be a string".to_string());
    };
    Ok(normalize_relative_root_path(&path))
}

fn parse_request_id(request_id: Option<&Value>) -> Result<Option<String>, String> {
    match request_id {
        None => Ok(None),
        Some(Value::String(request_id)) => Ok(Some(request_id.clone())),
        Some(_) => Err("'request_id' must be a string".to_string()),
    }
}

fn normalize_relative_root(path: &str) -> Option<PathBuf> {
    normalize_relative_root_path(&PathBuf::from(path.replace('\\', "/")))
}

fn normalize_relative_root_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => {}
        }
    }

    if normalized.as_os_str().is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn parse_bool_param(value: Option<&Value>, name: &str) -> Result<Option<bool>, String> {
    match value {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(format!("{} must be a boolean", name)),
    }
}

fn parse_nonnegative_integer(value: Option<&Value>, name: &str) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };

    let Some(number) = value.as_i64() else {
        return Err(format!("{} must be an integer value >= 0", name));
    };
    if number < 0 {
        return Err(format!("{} must be an integer value >= 0", name));
    }
    Ok(Some(number as u64))
}

fn parse_glob(glob: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let Some(glob) = glob else {
        return Ok(None);
    };
    let entries = glob
        .as_array()
        .ok_or_else(|| "'glob' must be an array".to_string())?;
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let pattern = entry
            .as_str()
            .ok_or_else(|| "expected json string object for glob entry".to_string())?;
        if Path::new(pattern).is_absolute() || pattern.starts_with("//") {
            return Err(format!(
                "glob `{}` is an absolute path.  All globs must be relative paths!",
                pattern
            ));
        }
        parsed.push(pattern.to_string());
    }
    Ok(Some(parsed))
}

fn parse_path_generator(path: Option<&Value>) -> Result<Option<Vec<ParsedPath>>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    let entries = path
        .as_array()
        .ok_or_else(|| "'path' must be an array".to_string())?;

    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(path) = path_generator_value(entry) {
            parsed.push(ParsedPath { path, depth: -1 });
            continue;
        }

        let Some(entry_obj) = entry.as_object() else {
            return Err("expected object with 'path' and 'depth' properties".to_string());
        };
        let path = entry_obj
            .get("path")
            .and_then(path_generator_value)
            .ok_or_else(|| "expected object with 'path' and 'depth' properties".to_string())?;
        let depth = match entry_obj.get("depth") {
            None => -1,
            Some(Value::Number(number)) => number
                .as_i64()
                .ok_or_else(|| "path.depth must be an integer".to_string())?,
            Some(_) => return Err("path.depth must be an integer".to_string()),
        };
        parsed.push(ParsedPath { path, depth });
    }
    Ok(Some(parsed))
}

/// Parses a `path` generator entry, keeping the existing backslash
/// normalization for text while preserving tagged non-UTF-8 path bytes.
fn path_generator_value(value: &Value) -> Option<PathBuf> {
    if let Some(text) = value.as_str() {
        return Some(PathBuf::from(text.replace('\\', "/")));
    }
    crate::protocol_value::path_from_value(value)
}

fn parse_suffix_generator(
    suffix: Option<&Value>,
    glob: Option<&Vec<String>>,
) -> Result<Option<Vec<String>>, String> {
    let Some(suffix) = suffix else {
        return Ok(None);
    };
    if glob.is_some() {
        return Err("'suffix' cannot be used together with the 'glob' generator".to_string());
    }

    let suffix_values: Vec<&Value> = match suffix {
        Value::String(_) => vec![suffix],
        Value::Array(entries) => entries.iter().collect(),
        _ => {
            return Err("'suffix' must be a string or an array of strings".to_string());
        }
    };

    let mut parsed = Vec::with_capacity(suffix_values.len());
    for entry in suffix_values {
        parsed.push(
            entry
                .as_str()
                .ok_or_else(|| "'suffix' must be a string or an array of strings".to_string())?
                .to_ascii_lowercase(),
        );
    }
    Ok(Some(parsed))
}

fn parse_expression(
    expression: Option<&Value>,
    query_case_sensitive: bool,
) -> Result<Option<QueryExpression>, String> {
    let Some(expression) = expression else {
        return Ok(None);
    };
    Ok(Some(parse_expression_term(
        expression,
        query_case_sensitive,
    )?))
}

fn parse_expression_term(
    expression: &Value,
    query_case_sensitive: bool,
) -> Result<QueryExpression, String> {
    if let Some(term) = expression.as_str() {
        return match term {
            "true" => Ok(QueryExpression::True),
            "false" => Ok(QueryExpression::False),
            "exists" => Ok(QueryExpression::Exists),
            "empty" => Ok(QueryExpression::Empty),
            "type" => Err("\"type\" term requires a type string parameter".to_string()),
            "name" | "iname" | "match" | "imatch" | "pcre" | "ipcre" | "dirname" | "idirname"
            | "size" | "suffix" | "since" | "allof" | "anyof" | "not" => {
                let effective_term = if term == "name" && !query_case_sensitive {
                    "iname"
                } else {
                    term
                };
                Err(format!("Expected array for '{}' term", effective_term))
            }
            unknown => Err(format!("unknown expression term '{}'", unknown)),
        };
    }

    let terms = expression
        .as_array()
        .ok_or_else(|| "invalid expression".to_string())?;
    let operator = terms
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;

    match operator {
        "allof" => Ok(QueryExpression::AllOf(parse_expression_list(
            &terms[1..],
            query_case_sensitive,
        )?)),
        "anyof" => Ok(QueryExpression::AnyOf(parse_expression_list(
            &terms[1..],
            query_case_sensitive,
        )?)),
        "not" => Ok(QueryExpression::Not(Box::new(parse_expression_term(
            terms
                .get(1)
                .ok_or_else(|| "invalid expression".to_string())?,
            query_case_sensitive,
        )?))),
        "name" => parse_name_expression(terms, !query_case_sensitive),
        "iname" => parse_name_expression(terms, true),
        "match" => parse_match_expression(terms, !query_case_sensitive),
        "imatch" => parse_match_expression(terms, true),
        "pcre" => parse_pcre_expression(terms, !query_case_sensitive, "pcre"),
        "ipcre" => parse_pcre_expression(terms, true, "ipcre"),
        "dirname" => parse_dirname_expression(terms, !query_case_sensitive),
        "idirname" => parse_dirname_expression(terms, true),
        "type" => parse_type_expression(terms),
        "size" => parse_size_expression(terms),
        "suffix" => parse_suffix_expression(terms),
        "since" => parse_since_expression(terms),
        "empty" => Ok(QueryExpression::Empty),
        "exists" => Ok(QueryExpression::Exists),
        unknown => Err(format!("unknown expression term '{}'", unknown)),
    }
}

fn parse_expression_list(
    terms: &[Value],
    query_case_sensitive: bool,
) -> Result<Vec<QueryExpression>, String> {
    let mut parsed = Vec::with_capacity(terms.len());
    for term in terms {
        parsed.push(parse_expression_term(term, query_case_sensitive)?);
    }
    Ok(parsed)
}

fn parse_name_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let which = if case_insensitive { "iname" } else { "name" };
    if !(2..=3).contains(&terms.len()) {
        return Err(format!("Invalid number of arguments for '{}' term", which));
    }

    let names_value = terms
        .get(1)
        .ok_or_else(|| format!("Invalid number of arguments for '{}' term", which))?;
    let wholename = match terms.get(2) {
        None => false,
        Some(Value::String(scope)) if scope == "basename" => false,
        Some(Value::String(scope)) if scope == "wholename" => true,
        Some(Value::String(scope)) => {
            return Err(format!(
                "Invalid scope '{}' for {} expression",
                scope, which
            ));
        }
        Some(_) => {
            return Err(format!("Argument 3 to '{}' must be a string", which));
        }
    };
    let paths = if let Some(name) = names_value.as_str() {
        vec![normalize_name_pattern(name, case_insensitive)]
    } else {
        names_value
            .as_array()
            .ok_or_else(|| {
                format!(
                    "Argument 2 to '{}' must be either a string or an array of string",
                    which
                )
            })?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| {
                        format!(
                            "Argument 2 to '{}' must be either a string or an array of string",
                            which
                        )
                    })
                    .map(|name| normalize_name_pattern(name, case_insensitive))
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(QueryExpression::Name {
        paths,
        wholename,
        case_insensitive,
    })
}

fn parse_suffix_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let value = terms
        .get(1)
        .ok_or_else(|| "invalid expression".to_string())?;
    let suffixes = if let Some(suffix) = value.as_str() {
        vec![suffix.to_string()]
    } else {
        value
            .as_array()
            .ok_or_else(|| "invalid expression".to_string())?
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .ok_or_else(|| "invalid expression".to_string())
                    .map(str::to_string)
            })
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(QueryExpression::Suffix(suffixes))
}

fn parse_match_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let pattern = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;
    let scope = terms.get(2).and_then(Value::as_str).unwrap_or("basename");
    let wholename = match scope {
        "basename" => false,
        "wholename" => true,
        _ => return Err("invalid expression".to_string()),
    };
    let options = parse_match_options(terms.get(3), case_insensitive)?;
    if terms.len() > 4 {
        return Err("invalid expression".to_string());
    }
    Ok(QueryExpression::Match {
        pattern: pattern.to_string(),
        wholename,
        options,
    })
}

fn parse_match_options(
    options: Option<&Value>,
    case_insensitive: bool,
) -> Result<GlobOptions, String> {
    let Some(options) = options else {
        return Ok(GlobOptions {
            noescape: false,
            include_dotfiles: false,
            case_sensitive: !case_insensitive,
        });
    };
    let options = options
        .as_object()
        .ok_or_else(|| "invalid expression".to_string())?;
    Ok(GlobOptions {
        noescape: parse_bool_param(options.get("noescape"), "noescape")
            .map_err(|_| "invalid expression".to_string())?
            .unwrap_or(false),
        include_dotfiles: parse_bool_param(options.get("includedotfiles"), "includedotfiles")
            .map_err(|_| "invalid expression".to_string())?
            .unwrap_or(false),
        case_sensitive: !case_insensitive,
    })
}

fn parse_pcre_expression(
    terms: &[Value],
    caseless: bool,
    operator: &str,
) -> Result<QueryExpression, String> {
    let pattern = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;
    let scope = terms.get(2).and_then(Value::as_str).unwrap_or("basename");
    let wholename = match scope {
        "basename" => false,
        "wholename" => true,
        _ => return Err("invalid expression".to_string()),
    };

    let mut builder = RegexBuilder::new();
    builder.caseless(caseless);
    if let Err(err) = builder.build(pattern) {
        if let Some(offset) = err.offset() {
            return Err(format!(
                "invalid {operator}: code {} at offset {} in {}",
                err.code(),
                offset,
                pattern
            ));
        }
        return Err(format!("invalid {operator}: {err}"));
    }

    Ok(QueryExpression::Pcre {
        regex: PcreRegex {
            pattern: pattern.to_string(),
            caseless,
        },
        wholename,
    })
}

fn parse_dirname_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let path = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid expression".to_string())?;
    let depth = match terms.get(2) {
        None => RelOp::Ge(0),
        Some(value) => parse_dirname_depth(value)?,
    };
    Ok(QueryExpression::DirName {
        path: PathBuf::from(path),
        depth,
        case_insensitive,
    })
}

fn parse_dirname_depth(value: &Value) -> Result<RelOp, String> {
    let terms = value
        .as_array()
        .ok_or_else(|| "invalid expression".to_string())?;
    if terms.len() == 3 && terms[0].as_str() == Some("depth") {
        return parse_relop_terms(&terms[1], &terms[2]);
    }
    Err("invalid expression".to_string())
}

fn parse_type_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    if terms.len() < 2 {
        return Err("\"type\" term requires a type string parameter".to_string());
    }
    let term = terms
        .get(1)
        .ok_or_else(|| "\"type\" term requires a type string parameter".to_string())?;
    let term = term
        .as_str()
        .ok_or_else(|| "First parameter to \"type\" term must be a type string".to_string())?;
    let file_type = match term {
        "b" => FileTypeTerm::Block,
        "c" => FileTypeTerm::Char,
        "d" => FileTypeTerm::Directory,
        "f" => FileTypeTerm::File,
        "l" => FileTypeTerm::Symlink,
        "p" => FileTypeTerm::Fifo,
        "s" => FileTypeTerm::Socket,
        "D" => FileTypeTerm::Door,
        _ => return Err(format!("invalid type string '{}'", term)),
    };
    Ok(QueryExpression::Type(file_type))
}

fn parse_size_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let relop = terms
        .get(1)
        .zip(terms.get(2))
        .map(|(op, value)| parse_relop_terms(op, value))
        .transpose()?
        .ok_or_else(|| "invalid expression".to_string())?;
    Ok(QueryExpression::Size(relop))
}

fn parse_relop_terms(op: &Value, value: &Value) -> Result<RelOp, String> {
    let op = op
        .as_str()
        .ok_or_else(|| "invalid expression".to_string())?;
    let value = value
        .as_u64()
        .ok_or_else(|| "invalid expression".to_string())?;
    Ok(match op {
        "eq" => RelOp::Eq(value),
        "ne" => RelOp::Ne(value),
        "gt" => RelOp::Gt(value),
        "ge" => RelOp::Ge(value),
        "lt" => RelOp::Lt(value),
        "le" => RelOp::Le(value),
        _ => return Err("invalid expression".to_string()),
    })
}

fn parse_since_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let value = terms
        .get(1)
        .ok_or_else(|| "invalid expression".to_string())?;
    let value = if let Some(clock) = value.as_str() {
        if matches!(parse_clock(clock), Some(ParsedClock::NamedCursor(_))) {
            return Err("named cursors are not supported in since expressions".to_string());
        }
        QuerySince::Clock(clock.to_string())
    } else if let Some(timestamp) = value.as_i64() {
        QuerySince::Timestamp(timestamp)
    } else {
        return Err("invalid expression".to_string());
    };
    let field = match terms.get(2).and_then(Value::as_str) {
        None | Some("oclock") => SinceField::ObservedClock,
        Some("cclock") => SinceField::CreatedClock,
        Some("mtime") => SinceField::ModifiedTime,
        Some("ctime") => SinceField::ChangedTime,
        Some(_) => return Err("invalid expression".to_string()),
    };
    if matches!(field, SinceField::ModifiedTime | SinceField::ChangedTime)
        && !matches!(value, QuerySince::Timestamp(_))
    {
        let field_name = match field {
            SinceField::ModifiedTime => "mtime",
            SinceField::ChangedTime => "ctime",
            _ => unreachable!(),
        };
        return Err(format!(
            "field \"{}\" requires a timestamp value for comparison in \"since\" term",
            field_name
        ));
    }
    Ok(QueryExpression::Since { value, field })
}

fn render_files(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
    scm_always_include_directories_supported: bool,
) -> Vec<Value> {
    let relative_root = query.relative_root.as_deref();
    let mut runtime = QueryRuntime::new(snapshot);
    let mut rendered = Vec::new();
    let scm_changed_files = scm_changed_files.map(|paths| {
        effective_scm_changed_files(paths, query, scm_always_include_directories_supported)
    });
    let candidates = if scm_changed_files.is_some() {
        (0..snapshot.files.len()).collect()
    } else {
        candidate_indexes(snapshot, query, relative_root)
    };
    let mut rendered_scm_files = BTreeSet::new();

    for index in candidates {
        let file = &snapshot.files[index];
        if scm_changed_files.is_none() && snapshot.is_fresh_instance && !file.exists {
            continue;
        }
        let name = render_name_path(file, relative_root);
        if name.as_os_str().is_empty() {
            continue;
        }
        if !in_relative_root(file, relative_root)
            || !matches_expression(file, snapshot, query, relative_root, &mut runtime)
        {
            continue;
        }
        if let Some(scm_changed_files) = scm_changed_files.as_ref() {
            if !scm_changed_files.contains(&file.path) {
                continue;
            }
            rendered_scm_files.insert(file.path.clone());
        }
        rendered.push(render_file(
            file,
            &query.fields,
            relative_root,
            &snapshot.clock_prefix,
            query.since.as_ref(),
            snapshot,
            &mut runtime,
        ));
    }

    if let Some(scm_changed_files) = scm_changed_files.as_ref() {
        for path in scm_changed_files {
            if rendered_scm_files.contains(path) {
                continue;
            }
            let file = FileRecord {
                path: path.clone(),
                exists: false,
                created_tick: 0,
                observed_tick: snapshot
                    .current_clock
                    .rsplit(':')
                    .next()
                    .and_then(|tick| tick.parse().ok())
                    .unwrap_or(0),
                created_timestamp: 0,
                observed_timestamp: 0,
                metadata: None,
            };
            let name = render_name_path(&file, relative_root);
            if name.as_os_str().is_empty()
                || !in_relative_root(&file, relative_root)
                || !matches_expression(&file, snapshot, query, relative_root, &mut runtime)
            {
                continue;
            }
            rendered.push(render_file(
                &file,
                &query.fields,
                relative_root,
                &snapshot.clock_prefix,
                query.since.as_ref(),
                snapshot,
                &mut runtime,
            ));
        }
    }

    rendered
}

fn in_relative_root(file: &FileRecord, relative_root: Option<&Path>) -> bool {
    let Some(relative_root) = relative_root else {
        return true;
    };
    file.path.starts_with(relative_root)
}

fn candidate_indexes(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    relative_root: Option<&Path>,
) -> Vec<usize> {
    let mut generated = false;
    let mut candidates = Vec::new();

    if since_is_generator(snapshot, query.since.as_ref()) {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            if matches_since_boundary(file, snapshot, query.since.as_ref()) {
                candidates.push(index);
            }
        }
    }

    if let Some(paths) = query.path.as_ref() {
        generated = true;
        for path in paths {
            for (index, file) in snapshot.files.iter().enumerate() {
                let candidate_name = render_name_path(file, relative_root);
                if path_matches_for_generator(
                    snapshot.root_path.as_path(),
                    file,
                    &candidate_name,
                    path,
                ) {
                    candidates.push(index);
                }
            }
        }
    }

    if let Some(globs) = query.glob.as_ref() {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            let candidate_name = render_name_path(file, relative_root);
            if globs.iter().any(|glob| {
                glob_matches_with_options(glob, &candidate_name, query.glob_options, false)
            }) {
                candidates.push(index);
            }
        }
    }

    if let Some(suffixes) = query.suffix.as_ref() {
        generated = true;
        for (index, file) in snapshot.files.iter().enumerate() {
            let candidate_name = render_name_path(file, relative_root);
            if suffixes
                .iter()
                .any(|suffix| suffix_matches(&candidate_name, suffix))
            {
                candidates.push(index);
            }
        }
    }

    if !generated {
        return (0..snapshot.files.len()).collect();
    }

    if query.dedup_results {
        let mut dedup = HashSet::new();
        candidates
            .into_iter()
            .filter(|index| {
                let name = render_name_path(&snapshot.files[*index], relative_root);
                dedup.insert(name)
            })
            .collect()
    } else {
        candidates
    }
}

fn since_is_generator(snapshot: &QuerySnapshot, since: Option<&QuerySince>) -> bool {
    match since {
        Some(QuerySince::Timestamp(_)) => true,
        Some(QuerySince::Clock(_)) => !snapshot.is_fresh_instance,
        None => false,
    }
}

fn resolve_relative_root(snapshot: &QuerySnapshot, query: &mut ParsedQuery) -> Result<(), String> {
    let Some(relative_root) = query.relative_root.as_ref() else {
        return Ok(());
    };

    if query.glob.is_some() && !snapshot.root_path.join(relative_root).is_dir() {
        return Err(format!(
            "glob_generator could not resolve {}, check your relative_root parameter!",
            relative_root.display()
        ));
    }

    Ok(())
}

fn matches_since_boundary(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    since: Option<&QuerySince>,
) -> bool {
    let Some(since) = since else {
        return file.exists;
    };
    match since {
        QuerySince::Clock(_) => {
            if snapshot.is_fresh_instance {
                return file.exists;
            }
            let Some(tick) = snapshot.since_tick else {
                return file.exists;
            };
            file.observed_tick > tick
        }
        QuerySince::Timestamp(timestamp) => file.observed_timestamp >= *timestamp,
    }
}

fn path_matches_for_generator(
    root_path: &Path,
    file: &FileRecord,
    candidate: &Path,
    path: &ParsedPath,
) -> bool {
    if candidate == path.path {
        return file.exists
            && std::fs::symlink_metadata(root_path.join(&file.path))
                .map(|metadata| !metadata.file_type().is_dir())
                .unwrap_or(true);
    }
    path_matches(file, candidate, path)
}

fn matches_expression(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    relative_root: Option<&Path>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    let Some(expression) = query.expression.as_ref() else {
        return true;
    };
    evaluate_expression(expression, file, snapshot, relative_root, runtime)
}

fn evaluate_expression(
    expression: &QueryExpression,
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    relative_root: Option<&Path>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    match expression {
        QueryExpression::True => true,
        QueryExpression::False => false,
        QueryExpression::Exists => file.exists,
        QueryExpression::Name {
            paths,
            wholename,
            case_insensitive,
        } => {
            let candidate = if *wholename {
                render_name_path(file, relative_root)
            } else {
                file.path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| file.path.clone())
            };
            paths
                .iter()
                .any(|path| name_matches(&candidate, path, *case_insensitive))
        }
        QueryExpression::Match {
            pattern,
            wholename,
            options,
        } => {
            let candidate = if *wholename {
                render_name_path(file, relative_root)
            } else {
                file.path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| file.path.clone())
            };
            glob_matches_with_options(pattern, &candidate, *options, true)
        }
        QueryExpression::Pcre { regex, wholename } => {
            let candidate = if *wholename {
                render_name_path(file, relative_root)
            } else {
                file.path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| file.path.clone())
            };
            regex
                .is_match(path_bytes(&candidate).as_ref())
                .unwrap_or(false)
        }
        QueryExpression::DirName {
            path,
            depth,
            case_insensitive,
        } => match dirname_depth_for_candidate(
            render_name_path(file, relative_root),
            path,
            *case_insensitive,
        ) {
            Some(depth_value) => compare_relop(*depth, depth_value),
            None => false,
        },
        QueryExpression::Type(expected_type) => runtime
            .metadata_for(file)
            .is_some_and(|metadata| file_type_matches(metadata.file_type(), *expected_type)),
        QueryExpression::Size(relop) => runtime
            .metadata_for(file)
            .filter(|metadata| metadata.file_type().is_file())
            .map(|metadata| metadata.len())
            .is_some_and(|size| compare_relop(*relop, size)),
        QueryExpression::Empty => runtime.metadata_for(file).is_some_and(|metadata| {
            let file_type = metadata.file_type();
            if file_type.is_file() {
                metadata.len() == 0
            } else if file_type.is_dir() {
                std::fs::read_dir(snapshot.root_path.join(&file.path))
                    .ok()
                    .is_some_and(|mut entries| entries.next().is_none())
            } else {
                false
            }
        }),
        QueryExpression::Suffix(suffixes) => suffixes
            .iter()
            .any(|suffix| suffix_matches(&render_name_path(file, relative_root), suffix)),
        QueryExpression::Since { value, field } => match value {
            QuerySince::Clock(clock) => match parse_clock(clock) {
                Some(ParsedClock::Current { tick, .. })
                | Some(ParsedClock::Legacy { tick, .. }) => {
                    let file_tick = match field {
                        SinceField::ObservedClock => file.observed_tick,
                        SinceField::CreatedClock => file.created_tick,
                        SinceField::ModifiedTime | SinceField::ChangedTime => return false,
                    };
                    if snapshot.is_fresh_instance {
                        file.exists
                    } else {
                        file_tick > tick
                    }
                }
                Some(ParsedClock::NamedCursor(_)) | None => file.exists,
            },
            QuerySince::Timestamp(timestamp) => match field {
                SinceField::ObservedClock => file.exists && file.observed_timestamp >= *timestamp,
                SinceField::CreatedClock => file.exists && file.created_timestamp >= *timestamp,
                SinceField::ModifiedTime => runtime
                    .metadata_for(file)
                    .map(|metadata| metadata.mtime())
                    .is_some_and(|mtime| mtime >= *timestamp),
                SinceField::ChangedTime => runtime
                    .metadata_for(file)
                    .map(|metadata| metadata.ctime())
                    .is_some_and(|ctime| ctime >= *timestamp),
            },
        },
        QueryExpression::AllOf(terms) => terms
            .iter()
            .all(|term| evaluate_expression(term, file, snapshot, relative_root, runtime)),
        QueryExpression::AnyOf(terms) => terms
            .iter()
            .any(|term| evaluate_expression(term, file, snapshot, relative_root, runtime)),
        QueryExpression::Not(term) => {
            !evaluate_expression(term, file, snapshot, relative_root, runtime)
        }
    }
}

fn render_file(
    file: &FileRecord,
    requested_fields: &[String],
    relative_root: Option<&Path>,
    clock_prefix: &str,
    query_since: Option<&QuerySince>,
    snapshot: &QuerySnapshot,
    runtime: &mut QueryRuntime<'_>,
) -> Value {
    let name = render_name_path(file, relative_root);
    let single_field = requested_fields.len() == 1;

    for _ in 0..2 {
        let mut rendered = serde_json::Map::new();
        let mut single = None;
        let mut need_retry = false;
        for field in requested_fields {
            match render_field(
                file,
                field,
                &name,
                clock_prefix,
                query_since,
                snapshot,
                runtime,
            ) {
                // The pinned oracle returns a bare scalar when exactly one
                // field is selected, and an object otherwise.
                LazyField::Ready(value) => {
                    if single_field {
                        single = Some(value);
                    } else {
                        rendered.insert(field.clone(), value);
                    }
                }
                LazyField::NeedData => need_retry = true,
            }
        }

        if !need_retry {
            return single.unwrap_or(Value::Object(rendered));
        }

        runtime.load_pending_expensive_fields();
    }

    Value::Object(serde_json::Map::new())
}

fn render_field(
    file: &FileRecord,
    field: &str,
    name: &Path,
    clock_prefix: &str,
    query_since: Option<&QuerySince>,
    snapshot: &QuerySnapshot,
    runtime: &mut QueryRuntime<'_>,
) -> LazyField {
    match field {
        "name" => LazyField::Ready(crate::protocol_value::path_value(name)),
        "exists" => LazyField::Ready(json!(file.exists)),
        "new" => LazyField::Ready(json!(render_new_field(
            file,
            snapshot,
            query_since,
            runtime
        ))),
        "size" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.len())),
        ),
        "mode" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.mode())),
        ),
        "uid" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.uid())),
        ),
        "gid" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.gid())),
        ),
        "mtime" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.mtime())),
        ),
        "mtime_ms" => LazyField::Ready(render_time_scaled(runtime.metadata_for(file), "m", 1_000)),
        "mtime_us" => LazyField::Ready(render_time_scaled(
            runtime.metadata_for(file),
            "m",
            1_000_000,
        )),
        "mtime_ns" => LazyField::Ready(render_time_scaled(
            runtime.metadata_for(file),
            "m",
            1_000_000_000,
        )),
        "mtime_f" => LazyField::Ready(render_time_float(runtime.metadata_for(file), "m")),
        "ctime" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.ctime())),
        ),
        "ctime_ms" => LazyField::Ready(render_time_scaled(runtime.metadata_for(file), "c", 1_000)),
        "ctime_us" => LazyField::Ready(render_time_scaled(
            runtime.metadata_for(file),
            "c",
            1_000_000,
        )),
        "ctime_ns" => LazyField::Ready(render_time_scaled(
            runtime.metadata_for(file),
            "c",
            1_000_000_000,
        )),
        "ctime_f" => LazyField::Ready(render_time_float(runtime.metadata_for(file), "c")),
        "atime" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.atime())),
        ),
        "atime_ms" => LazyField::Ready(render_time_scaled(runtime.metadata_for(file), "a", 1_000)),
        "atime_us" => LazyField::Ready(render_time_scaled(
            runtime.metadata_for(file),
            "a",
            1_000_000,
        )),
        "atime_ns" => LazyField::Ready(render_time_scaled(
            runtime.metadata_for(file),
            "a",
            1_000_000_000,
        )),
        "atime_f" => LazyField::Ready(render_time_float(runtime.metadata_for(file), "a")),
        "ino" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.ino())),
        ),
        "dev" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.dev())),
        ),
        "nlink" => LazyField::Ready(
            runtime
                .metadata_for(file)
                .map_or(Value::Null, |metadata| json!(metadata.nlink())),
        ),
        "type" => LazyField::Ready(runtime.metadata_for(file).map_or(Value::Null, |metadata| {
            json!(render_file_type_field(metadata.file_type()))
        })),
        "cclock" => LazyField::Ready(json!(format!("{}:{}", clock_prefix, file.created_tick))),
        "oclock" => LazyField::Ready(json!(format!("{}:{}", clock_prefix, file.observed_tick))),
        "symlink_target" => runtime.symlink_target_for(file),
        "content.sha1hex" => runtime.sha1hex_for(file),
        // `parse_fields` rejects unsupported field names before rendering.
        _ => LazyField::Ready(Value::Null),
    }
}

fn render_name_path(file: &FileRecord, relative_root: Option<&Path>) -> PathBuf {
    if let Some(relative_root) = relative_root {
        file.path
            .strip_prefix(relative_root)
            .map(|path| path.to_path_buf())
            .unwrap_or_else(|_| file.path.clone())
    } else {
        file.path.clone()
    }
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;

    Cow::Borrowed(path.as_os_str().as_bytes())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    // Watchman's logical path namespace is '/'-delimited on every host; a
    // Windows PathBuf must not leak native '\' separators into patterns.
    Cow::Owned(path.to_string_lossy().replace('\\', "/").into_bytes())
}

fn path_matches(file: &FileRecord, candidate: &Path, path: &ParsedPath) -> bool {
    if candidate == path.path {
        return file.exists;
    }
    let Ok(suffix) = candidate.strip_prefix(&path.path) else {
        return false;
    };
    let depth = suffix.components().count();
    if path.depth < 0 {
        return true;
    }
    depth <= path.depth as usize
}

#[cfg(unix)]
fn suffix_matches(path: &Path, suffix: &str) -> bool {
    use std::os::unix::ffi::OsStrExt;

    path.extension()
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(suffix.as_bytes()))
}

#[cfg(not(unix))]
fn suffix_matches(path: &Path, suffix: &str) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(suffix))
}

fn normalize_name_pattern(value: &str, case_insensitive: bool) -> String {
    // Backslashes are path separators only on Windows; on Unix they are
    // ordinary filename bytes and must not be rewritten.
    #[cfg(windows)]
    let normalized = value.replace('\\', "/");
    #[cfg(not(windows))]
    let normalized = value.to_string();

    if case_insensitive {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

#[cfg(unix)]
fn name_matches(candidate: &Path, pattern: &str, case_insensitive: bool) -> bool {
    let candidate = path_bytes(candidate);
    if case_insensitive {
        candidate.eq_ignore_ascii_case(pattern.as_bytes())
    } else {
        candidate.as_ref() == pattern.as_bytes()
    }
}

#[cfg(not(unix))]
fn name_matches(candidate: &Path, pattern: &str, case_insensitive: bool) -> bool {
    normalize_name_pattern(&candidate.to_string_lossy(), case_insensitive) == pattern
}

fn glob_matches_with_options(
    pattern: &str,
    candidate: &Path,
    options: GlobOptions,
    collapse_repeated_slashes: bool,
) -> bool {
    let normalized_pattern: Cow<'_, [u8]> = if collapse_repeated_slashes {
        Cow::Owned(collapse_repeated_slashes_in_path(pattern.as_bytes()))
    } else {
        Cow::Borrowed(pattern.as_bytes())
    };
    let candidate_bytes = path_bytes(candidate);
    let normalized_candidate: Cow<'_, [u8]> = if collapse_repeated_slashes {
        Cow::Owned(collapse_repeated_slashes_in_path(&candidate_bytes))
    } else {
        candidate_bytes
    };
    if !options.include_dotfiles
        && candidate_has_hidden_component(&normalized_candidate)
        && !pattern_allows_hidden_component(&normalized_pattern)
    {
        return false;
    }

    let mut regex = String::from("^");
    let bytes = normalized_pattern.as_ref();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !options.noescape => {
                if i + 1 < bytes.len() {
                    push_regex_literal(&mut regex, bytes[i + 1] as char);
                    i += 2;
                } else {
                    push_regex_literal(&mut regex, '\\');
                    i += 1;
                }
            }
            b'*' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    if i + 2 < bytes.len() && bytes[i + 2] == b'/' {
                        regex.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        regex.push_str(".*");
                        i += 2;
                    }
                } else {
                    regex.push_str("[^/]*");
                    i += 1;
                }
            }
            b'?' => {
                regex.push_str("[^/]");
                i += 1;
            }
            byte => {
                push_regex_literal(&mut regex, byte as char);
                i += 1;
            }
        }
    }
    regex.push('$');

    let mut builder = RegexBuilder::new();
    builder.caseless(!options.case_sensitive);
    builder
        .build(&regex)
        .ok()
        .and_then(|compiled| compiled.is_match(normalized_candidate.as_ref()).ok())
        .unwrap_or(false)
}

fn candidate_has_hidden_component(candidate: &[u8]) -> bool {
    candidate
        .split(|byte| *byte == b'/')
        .any(|component| component.starts_with(b".") && component != b"." && component != b"..")
}

fn pattern_allows_hidden_component(pattern: &[u8]) -> bool {
    pattern
        .split(|byte| *byte == b'/')
        .any(|component| component.starts_with(b".") && component != b"." && component != b"..")
}

fn collapse_repeated_slashes_in_path(value: &[u8]) -> Vec<u8> {
    let mut normalized = Vec::with_capacity(value.len());
    let mut last_was_slash = false;
    for byte in value {
        if *byte == b'/' {
            if !last_was_slash {
                normalized.push(*byte);
            }
            last_was_slash = true;
        } else {
            normalized.push(*byte);
            last_was_slash = false;
        }
    }
    normalized
}

fn push_regex_literal(regex: &mut String, ch: char) {
    match ch {
        '.' | '*' | '?' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
            regex.push('\\');
            regex.push(ch);
        }
        _ => regex.push(ch),
    }
}

fn format_sha1hex_error(path: &Path, err: &std::io::Error) -> Value {
    let message = match err.kind() {
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => err.to_string(),
    };
    json!({"error": format!("w_stm_open {}: {}", path.display(), message)})
}

impl PcreRegex {
    fn is_match(&self, candidate: &[u8]) -> Result<bool, pcre2::Error> {
        let mut builder = RegexBuilder::new();
        builder.caseless(self.caseless);
        let regex = builder.build(&self.pattern)?;
        regex.is_match(candidate)
    }
}

fn compare_relop(relop: RelOp, value: u64) -> bool {
    match relop {
        RelOp::Eq(expected) => value == expected,
        RelOp::Ne(expected) => value != expected,
        RelOp::Gt(expected) => value > expected,
        RelOp::Ge(expected) => value >= expected,
        RelOp::Lt(expected) => value < expected,
        RelOp::Le(expected) => value <= expected,
    }
}

struct QueryRuntime<'a> {
    snapshot: &'a QuerySnapshot,
    metadata_cache: HashMap<PathBuf, Option<std::fs::Metadata>>,
    cache_key_cache: HashMap<PathBuf, Option<ExpensiveFieldCacheKey>>,
    resolved_symlink_target: HashMap<PathBuf, Value>,
    resolved_sha1hex: HashMap<PathBuf, Value>,
    pending_symlink: HashSet<PathBuf>,
    pending_sha1: HashSet<PathBuf>,
}

impl<'a> QueryRuntime<'a> {
    fn new(snapshot: &'a QuerySnapshot) -> Self {
        Self {
            snapshot,
            metadata_cache: HashMap::new(),
            cache_key_cache: HashMap::new(),
            resolved_symlink_target: HashMap::new(),
            resolved_sha1hex: HashMap::new(),
            pending_symlink: HashSet::new(),
            pending_sha1: HashSet::new(),
        }
    }

    fn metadata_for(&mut self, file: &FileRecord) -> Option<&std::fs::Metadata> {
        let key = file.path.clone();
        self.metadata_cache
            .entry(key)
            .or_insert_with(|| {
                if file.exists {
                    std::fs::symlink_metadata(self.snapshot.root_path.join(&file.path)).ok()
                } else {
                    file.metadata.clone()
                }
            })
            .as_ref()
    }

    fn symlink_target_for(&mut self, file: &FileRecord) -> LazyField {
        if !file.exists {
            return LazyField::Ready(Value::Null);
        }
        if let Some(value) = self.resolved_symlink_target.get(&file.path) {
            return LazyField::Ready(value.clone());
        }
        if let Some(key) = self.cache_key_for(file) {
            if let Some(value) = self
                .snapshot
                .expensive_field_caches
                .get_symlink_target(&key)
            {
                return LazyField::Ready(value);
            }
        } else {
            self.snapshot
                .expensive_field_caches
                .record_symlink_target_miss();
        }
        self.pending_symlink.insert(file.path.clone());
        LazyField::NeedData
    }

    fn sha1hex_for(&mut self, file: &FileRecord) -> LazyField {
        if !file.exists {
            return LazyField::Ready(Value::Null);
        }
        if let Some(value) = self.resolved_sha1hex.get(&file.path) {
            return LazyField::Ready(value.clone());
        }
        if let Some(key) = self.cache_key_for(file) {
            if let Some(value) = self.snapshot.expensive_field_caches.get_sha1hex(&key) {
                return LazyField::Ready(value);
            }
        } else {
            self.snapshot.expensive_field_caches.record_sha1hex_miss();
        }
        self.pending_sha1.insert(file.path.clone());
        LazyField::NeedData
    }

    fn cache_key_for(&mut self, file: &FileRecord) -> Option<ExpensiveFieldCacheKey> {
        if let Some(cached) = self.cache_key_cache.get(&file.path) {
            return cached.clone();
        }
        let key = self
            .metadata_for(file)
            .map(|metadata| ExpensiveFieldCacheKey::from_metadata(file.path.clone(), metadata));
        self.cache_key_cache.insert(file.path.clone(), key.clone());
        key
    }

    fn load_pending_expensive_fields(&mut self) {
        let pending_symlink: Vec<PathBuf> = self.pending_symlink.drain().collect();
        for path in pending_symlink {
            let full = self.snapshot.root_path.join(&path);
            let cache_key = std::fs::symlink_metadata(&full)
                .ok()
                .map(|metadata| ExpensiveFieldCacheKey::from_metadata(path.clone(), &metadata));
            let value = match std::fs::symlink_metadata(&full) {
                Ok(metadata) if metadata.file_type().is_symlink() => std::fs::read_link(&full)
                    .map_or(Value::Null, |target| {
                        crate::protocol_value::path_value(&target)
                    }),
                Ok(_) => Value::Null,
                Err(_) => Value::Null,
            };
            self.resolved_symlink_target
                .insert(path.clone(), value.clone());
            if let Some(cache_key) = cache_key {
                self.snapshot
                    .expensive_field_caches
                    .insert_symlink_target(cache_key, value);
            }
        }

        let pending_sha1: Vec<PathBuf> = self.pending_sha1.drain().collect();
        for path in pending_sha1 {
            let full = self.snapshot.root_path.join(&path);
            let cache_key = std::fs::symlink_metadata(&full)
                .ok()
                .map(|metadata| ExpensiveFieldCacheKey::from_metadata(path.clone(), &metadata));
            let value = match std::fs::symlink_metadata(&full) {
                Ok(metadata) if metadata.file_type().is_symlink() => Value::Null,
                Ok(_) => match std::fs::read(&full) {
                    Ok(contents) => {
                        let mut hasher = Sha1::new();
                        hasher.update(contents);
                        json!(
                            hasher
                                .finalize()
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        )
                    }
                    Err(err)
                        if err.kind() == std::io::ErrorKind::NotFound
                            || err.kind() == std::io::ErrorKind::IsADirectory =>
                    {
                        Value::Null
                    }
                    Err(err) => format_sha1hex_error(&full, &err),
                },
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        || err.kind() == std::io::ErrorKind::IsADirectory =>
                {
                    Value::Null
                }
                Err(err) => format_sha1hex_error(&full, &err),
            };
            self.resolved_sha1hex.insert(path.clone(), value.clone());
            if let Some(cache_key) = cache_key {
                self.snapshot
                    .expensive_field_caches
                    .insert_sha1hex(cache_key, value);
            }
        }
    }
}

enum LazyField {
    NeedData,
    Ready(Value),
}

fn render_new_field(
    file: &FileRecord,
    snapshot: &QuerySnapshot,
    since: Option<&QuerySince>,
    runtime: &mut QueryRuntime<'_>,
) -> bool {
    if snapshot.is_fresh_instance {
        return true;
    }
    match since {
        None => true,
        Some(QuerySince::Clock(_)) => snapshot
            .since_tick
            .is_none_or(|tick| file.created_tick > tick),
        Some(QuerySince::Timestamp(timestamp)) => runtime
            .metadata_for(file)
            .map(|metadata| *timestamp > metadata.ctime())
            .unwrap_or(false),
    }
}

fn query_since_clock(since: &Option<QuerySince>) -> Option<&str> {
    match since {
        Some(QuerySince::Clock(clock)) => Some(clock.as_str()),
        Some(QuerySince::Timestamp(_)) | None => None,
    }
}

fn effective_scm_changed_files(
    changed_files: &BTreeSet<PathBuf>,
    query: &ParsedQuery,
    always_include_directories_supported: bool,
) -> BTreeSet<PathBuf> {
    if !query.always_include_directories || !always_include_directories_supported {
        return changed_files.clone();
    }

    let mut expanded = changed_files.clone();
    for path in changed_files {
        for parent in path.ancestors().skip(1) {
            if parent.as_os_str().is_empty() {
                break;
            }
            expanded.insert(parent.to_path_buf());
        }
    }
    expanded
}

fn render_time_scaled(metadata: Option<&std::fs::Metadata>, kind: &str, scale: i64) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let (secs, nanos) = match kind {
        "m" => (metadata.mtime(), metadata.mtime_nsec()),
        "c" => (metadata.ctime(), metadata.ctime_nsec()),
        "a" => (metadata.atime(), metadata.atime_nsec()),
        _ => return Value::Null,
    };
    json!(secs.saturating_mul(scale) + nanos.saturating_mul(scale) / 1_000_000_000)
}

fn render_time_float(metadata: Option<&std::fs::Metadata>, kind: &str) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let (secs, nanos) = match kind {
        "m" => (metadata.mtime(), metadata.mtime_nsec()),
        "c" => (metadata.ctime(), metadata.ctime_nsec()),
        "a" => (metadata.atime(), metadata.atime_nsec()),
        _ => return Value::Null,
    };
    json!(secs as f64 + (nanos as f64 * 1e-9))
}

fn render_file_type_field(file_type: std::fs::FileType) -> &'static str {
    if file_type.is_file() {
        return "f";
    }
    if file_type.is_dir() {
        return "d";
    }
    if file_type.is_symlink() {
        return "l";
    }
    if file_type.is_block_device() {
        return "b";
    }
    if file_type.is_char_device() {
        return "c";
    }
    if file_type.is_fifo() {
        return "p";
    }
    if file_type.is_socket() {
        return "s";
    }
    "?"
}

fn dirname_depth_for_candidate(
    candidate: PathBuf,
    wanted: &Path,
    case_insensitive: bool,
) -> Option<u64> {
    let parent = candidate.parent()?;
    let candidate_parts: Vec<Vec<u8>> = parent.components().map(path_component_bytes).collect();
    let wanted_parts: Vec<Vec<u8>> = wanted.components().map(path_component_bytes).collect();
    if wanted_parts.len() > candidate_parts.len() {
        return None;
    }

    let starts_with = wanted_parts.iter().enumerate().all(|(index, wanted_part)| {
        let candidate_part = &candidate_parts[index];
        if case_insensitive {
            candidate_part.eq_ignore_ascii_case(wanted_part)
        } else {
            candidate_part == wanted_part
        }
    });
    if !starts_with {
        return None;
    }
    Some((candidate_parts.len() - wanted_parts.len()) as u64)
}

#[cfg(unix)]
fn path_component_bytes(component: std::path::Component<'_>) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;

    component.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_component_bytes(component: std::path::Component<'_>) -> Vec<u8> {
    component
        .as_os_str()
        .to_string_lossy()
        .into_owned()
        .into_bytes()
}

fn file_type_matches(file_type: std::fs::FileType, expected: FileTypeTerm) -> bool {
    match expected {
        FileTypeTerm::Directory => file_type.is_dir(),
        FileTypeTerm::File => file_type.is_file(),
        FileTypeTerm::Symlink => file_type.is_symlink(),
        FileTypeTerm::Block => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_block_device()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Char => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_char_device()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Fifo => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_fifo()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Socket => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                file_type.is_socket()
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
        FileTypeTerm::Door => false,
    }
}

fn query_parse_error(message: &str) -> Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": format!("watchman::QueryParseError: failed to parse query: {}", message),
    })
}

fn query_exec_error(message: &str) -> Value {
    json!({
        "version": crate::PROTOCOL_VERSION,
        "error": format!("watchman::QueryExecError: query failed: {}", message),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let unique = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("watchman-query-{label}-{nanos}-{unique}"));
        fs::create_dir_all(&path).expect("create temp root");
        path
    }

    fn sha1hex(contents: &str) -> String {
        let mut hasher = Sha1::new();
        hasher.update(contents.as_bytes());
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    }

    fn query_field_value(response: &Value, field: &str) -> Value {
        response["files"][0][field].clone()
    }

    #[test]
    fn execute_query_retains_cookie_debug_for_internal_consumers() {
        let root = temp_root("cookie-debug-internal");
        let view = Arc::new(InMemoryView::new_pending(root.clone(), "test", 1));
        view.reconcile_with_disk();
        let cookie = root.join(".watchman-cookie-test-1");

        let response = execute_query(
            view,
            &json!({"fields": ["name"]}),
            None,
            std::slice::from_ref(&cookie),
            None,
            false,
        );

        assert_eq!(
            response["debug"]["cookie_files"],
            json!([crate::protocol_value::path_value(&cookie)])
        );
    }

    #[test]
    fn content_sha1hex_cache_hits_and_invalidates_on_metadata_change() {
        let root = temp_root("content-sha1hex-cache");
        let file = root.join("sample.txt");
        fs::write(&file, "one").expect("write initial file");

        let view = Arc::new(InMemoryView::new_pending(root.clone(), "test", 1));
        view.reconcile_with_disk();

        let query = json!({"fields": ["name", "content.sha1hex"]});
        let first = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&first, "content.sha1hex"),
            json!("fe05bcdcdc4928012781a5f1a2a77cbb5398e106")
        );

        let caches = view.expensive_field_caches();
        assert_eq!(
            caches.sha1hex_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 0,
                misses: 1,
                evictions: 0,
            }
        );

        let second = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&second, "content.sha1hex"),
            json!(sha1hex("one"))
        );
        assert_eq!(
            caches.sha1hex_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 1,
                misses: 1,
                evictions: 0,
            }
        );

        std::thread::sleep(Duration::from_millis(5));
        fs::write(&file, "two").expect("rewrite file with new contents");
        view.reconcile_with_disk();

        let third = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&third, "content.sha1hex"),
            json!(sha1hex("two"))
        );

        let stats = caches.sha1hex_stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 2);
        assert!(stats.items >= 1);
    }

    #[test]
    fn content_sha1hex_cache_can_be_disabled_with_zero_items() {
        let root = temp_root("content-sha1hex-cache-disabled");
        let file = root.join("sample.txt");
        fs::write(&file, "one").expect("write initial file");

        let view = Arc::new(InMemoryView::new_pending_with_cache_limits(
            root.clone(),
            "test",
            1,
            0,
            0,
        ));
        view.reconcile_with_disk();

        let query = json!({"fields": ["name", "content.sha1hex"]});
        let first = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&first, "content.sha1hex"),
            json!(sha1hex("one"))
        );

        let second = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&second, "content.sha1hex"),
            json!(sha1hex("one"))
        );

        let stats = view.expensive_field_caches().sha1hex_stats();
        assert_eq!(stats.items, 0);
        assert_eq!(stats.max_items, 0);
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 2);
        assert_eq!(stats.evictions, 0);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_cache_hits_and_invalidates_on_metadata_change() {
        let root = temp_root("symlink-target-cache");
        let link = root.join("current");
        symlink("target-a", &link).expect("create initial symlink");

        let view = Arc::new(InMemoryView::new_pending(root.clone(), "test", 1));
        view.reconcile_with_disk();

        let query = json!({"fields": ["name", "symlink_target"]});
        let first = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&first, "symlink_target"),
            json!("target-a")
        );

        let caches = view.expensive_field_caches();
        assert_eq!(
            caches.symlink_target_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 0,
                misses: 1,
                evictions: 0,
            }
        );

        let second = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&second, "symlink_target"),
            json!("target-a")
        );
        assert_eq!(
            caches.symlink_target_stats(),
            crate::view::ExpensiveFieldCacheStats {
                items: 1,
                max_items: 256,
                hits: 1,
                misses: 1,
                evictions: 0,
            }
        );

        std::thread::sleep(Duration::from_millis(5));
        fs::remove_file(&link).expect("remove symlink before retargeting");
        symlink("target-b", &link).expect("retarget symlink");
        view.reconcile_with_disk();

        let third = execute_query(Arc::clone(&view), &query, None, &[], None, false);
        assert_eq!(
            query_field_value(&third, "symlink_target"),
            json!("target-b")
        );

        let stats = caches.symlink_target_stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 2);
        assert!(stats.items >= 1);
    }
}

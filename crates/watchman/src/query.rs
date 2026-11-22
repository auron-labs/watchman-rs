/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use serde_json::json;
use sha1::{Digest, Sha1};

use pcre2::bytes::{Regex, RegexBuilder};

use crate::file_metadata::{PlatformFileTypeExt, PlatformMetadataExt};
use crate::state::{ParsedClock, parse_clock};
use crate::view::{
    ExpensiveField, ExpensiveFieldCacheKey, FileRecord, InMemoryView, QuerySnapshot,
};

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

/// A glob translated to a PCRE2 regex once, when the query is parsed.
#[derive(Clone, Debug)]
struct GlobMatcher {
    regex: Regex,
    include_dotfiles: bool,
    pattern_has_hidden_component: bool,
    collapse_repeated_slashes: bool,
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
        matcher: GlobMatcher,
        wholename: bool,
    },
    Pcre {
        regex: Regex,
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
    glob: Option<Vec<GlobMatcher>>,
    path: Option<Vec<ParsedPath>>,
    suffix: Option<Vec<String>>,
    expression: Option<QueryExpression>,
    lock_timeout: Option<u64>,
    omit_changed_files: bool,
}

pub(crate) const DEFAULT_QUERY_FIELDS: [&str; 5] = ["name", "exists", "new", "size", "mode"];
const DEFAULT_QUERY_LOCK_TIMEOUT_MS: u64 = 60_000;

pub fn execute_query(
    view: &InMemoryView,
    query: &serde_json::Value,
    saved_state_info: Option<&Value>,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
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
        query_since_clock(parsed.since.as_ref()),
        Duration::from_millis(lock_timeout),
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => return query_exec_error(&error.clone()),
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
        render_files(&snapshot, &parsed, scm_changed_files)
    };

    json!({
        "version": crate::PROTOCOL_VERSION,
        "is_fresh_instance": snapshot.is_fresh_instance,
        "clock": snapshot.current_clock,
        "files": files,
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
    let glob = parse_glob(query_obj.get("glob"), glob_options)?;

    let suffix = parse_suffix_generator(query_obj.get("suffix"), glob.is_some())?;
    if glob.is_some() || suffix.is_some() {
        dedup_results = true;
    }
    let _ = parse_nonnegative_integer(query_obj.get("sync_timeout"), "sync_timeout")?;
    let lock_timeout = parse_nonnegative_integer(query_obj.get("lock_timeout"), "lock_timeout")?;
    // The flag has no effect on SCM queries, which never expand directories,
    // but a malformed value is still a query error.
    parse_bool_param(
        query_obj.get("always_include_directories"),
        "always_include_directories",
    )?;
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
        path: parse_path_generator(query_obj.get("path"))?,
        suffix,
        expression: parse_expression(query_obj.get("expression"), case_sensitive)?,
        lock_timeout,
        omit_changed_files,
    })
}

fn parse_fields(fields: Option<&Value>) -> Result<Vec<String>, String> {
    let mut parsed = Vec::new();
    let entries = if let Some(value) = fields {
        value
            .as_array()
            .ok_or_else(|| "query fields must be an array".to_string())?
    } else {
        parsed.extend(
            DEFAULT_QUERY_FIELDS
                .iter()
                .map(std::string::ToString::to_string),
        );
        return Ok(parsed);
    };

    parsed.reserve(entries.len());
    for entry in entries {
        let field = entry
            .as_str()
            .ok_or_else(|| "field names must be strings".to_string())?;
        match field {
            "name" | "exists" | "new" | "size" | "mode" | "uid" | "gid" | "ino" | "dev"
            | "nlink" | "type" | "cclock" | "oclock" | "symlink_target" | "content.sha1hex" => {}
            _ if parse_time_field(field).is_some() => {}
            _ => return Err(format!("unknown field name '{field}'")),
        }
        parsed.push(field.to_string());
    }
    Ok(parsed)
}

fn parse_since(since: Option<&Value>, allow_scm_since: bool) -> Result<Option<QuerySince>, String> {
    match since {
        None => Ok(None),
        Some(Value::String(clock)) => Ok(Some(QuerySince::Clock(clock.clone()))),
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

pub(crate) fn normalize_relative_root(path: &str) -> Option<PathBuf> {
    normalize_relative_root_path(&PathBuf::from(path.replace('\\', "/")))
}

fn normalize_relative_root_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {}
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
        Some(_) => Err(format!("{name} must be a boolean")),
    }
}

fn parse_nonnegative_integer(value: Option<&Value>, name: &str) -> Result<Option<u64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };

    match value.as_i64().map(u64::try_from) {
        Some(Ok(number)) => Ok(Some(number)),
        _ => Err(format!("{name} must be an integer value >= 0")),
    }
}

fn parse_glob(
    glob: Option<&Value>,
    options: GlobOptions,
) -> Result<Option<Vec<GlobMatcher>>, String> {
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
                "glob `{pattern}` is an absolute path.  All globs must be relative paths!"
            ));
        }
        parsed.push(GlobMatcher::new(pattern, options, false)?);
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
    has_glob: bool,
) -> Result<Option<Vec<String>>, String> {
    let Some(suffix) = suffix else {
        return Ok(None);
    };
    if has_glob {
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
                Err(format!("Expected array for '{effective_term}' term"))
            }
            unknown => Err(format!("unknown expression term '{unknown}'")),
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
        unknown => Err(format!("unknown expression term '{unknown}'")),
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
        return Err(format!("Invalid number of arguments for '{which}' term"));
    }

    let names_value = terms
        .get(1)
        .ok_or_else(|| format!("Invalid number of arguments for '{which}' term"))?;
    let wholename = match terms.get(2) {
        None => false,
        Some(Value::String(scope)) if scope == "basename" => false,
        Some(Value::String(scope)) if scope == "wholename" => true,
        Some(Value::String(scope)) => {
            return Err(format!("Invalid scope '{scope}' for {which} expression"));
        }
        Some(_) => {
            return Err(format!("Argument 3 to '{which}' must be a string"));
        }
    };
    let paths = if let Some(name) = names_value.as_str() {
        vec![normalize_name_pattern(name, case_insensitive)]
    } else {
        names_value
            .as_array()
            .ok_or_else(|| {
                format!("Argument 2 to '{which}' must be either a string or an array of string")
            })?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| {
                        format!(
                            "Argument 2 to '{which}' must be either a string or an array of string"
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
        matcher: GlobMatcher::new(pattern, options, true)?,
        wholename,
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

    let regex = RegexBuilder::new()
        .caseless(caseless)
        .build(pattern)
        .map_err(|err| match err.offset() {
            Some(offset) => format!(
                "invalid {operator}: code {} at offset {} in {}",
                err.code(),
                offset,
                pattern
            ),
            None => format!("invalid {operator}: {err}"),
        })?;

    Ok(QueryExpression::Pcre { regex, wholename })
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
        _ => return Err(format!("invalid type string '{term}'")),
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
            "field \"{field_name}\" requires a timestamp value for comparison in \"since\" term"
        ));
    }
    Ok(QueryExpression::Since { value, field })
}

fn render_files(
    snapshot: &QuerySnapshot,
    query: &ParsedQuery,
    scm_changed_files: Option<&BTreeSet<PathBuf>>,
) -> Vec<Value> {
    let relative_root = query.relative_root.as_deref();
    let mut runtime = QueryRuntime::new(snapshot);
    let mut rendered = Vec::new();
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
        if let Some(scm_changed_files) = scm_changed_files {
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

    if let Some(scm_changed_files) = scm_changed_files {
        let current_tick = snapshot
            .current_clock
            .rsplit(':')
            .next()
            .and_then(|tick| tick.parse().ok())
            .unwrap_or(0);
        for path in scm_changed_files {
            if rendered_scm_files.contains(path) {
                continue;
            }
            let mut file = FileRecord::first_seen(path.clone(), false, current_tick, 0);
            file.created_tick = 0;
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
            if globs.iter().any(|glob| glob.is_match(&candidate_name)) {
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
                .map_or(true, |metadata| !metadata.file_type().is_dir());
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
            let candidate = match_candidate(file, relative_root, *wholename);
            paths
                .iter()
                .any(|path| name_matches(&candidate, path, *case_insensitive))
        }
        QueryExpression::Match { matcher, wholename } => {
            matcher.is_match(&match_candidate(file, relative_root, *wholename))
        }
        QueryExpression::Pcre { regex, wholename } => regex
            .is_match(path_bytes(&match_candidate(file, relative_root, *wholename)).as_ref())
            .unwrap_or(false),
        QueryExpression::DirName {
            path,
            depth,
            case_insensitive,
        } => match dirname_depth_for_candidate(
            &render_name_path(file, relative_root),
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
            .map(std::fs::Metadata::len)
            .is_some_and(|size| compare_relop(*relop, size)),
        QueryExpression::Empty => runtime.metadata_for(file).is_some_and(|metadata| {
            let file_type = metadata.file_type();
            if file_type.is_file() {
                metadata.len() == 0
            } else if file_type.is_dir() {
                std::fs::read_dir(snapshot.root_path.join(&file.path))
                    .is_ok_and(|mut entries| entries.next().is_none())
            } else {
                false
            }
        }),
        QueryExpression::Suffix(suffixes) => suffixes
            .iter()
            .any(|suffix| suffix_matches(&render_name_path(file, relative_root), suffix)),
        QueryExpression::Since { value, field } => match value {
            QuerySince::Clock(clock) => match parse_clock(clock) {
                Some(ParsedClock::Current { tick, .. } | ParsedClock::Legacy { tick, .. }) => {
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
                    .map(PlatformMetadataExt::mtime)
                    .is_some_and(|mtime| mtime >= *timestamp),
                SinceField::ChangedTime => runtime
                    .metadata_for(file)
                    .map(PlatformMetadataExt::ctime)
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
    if let Some((kind, unit)) = parse_time_field(field) {
        return LazyField::Ready(render_time(runtime.metadata_for(file), kind, unit));
    }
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
        "symlink_target" => runtime.expensive_field_for(file, ExpensiveField::SymlinkTarget),
        "content.sha1hex" => runtime.expensive_field_for(file, ExpensiveField::Sha1Hex),
        // `parse_fields` rejects unsupported field names before rendering.
        _ => LazyField::Ready(Value::Null),
    }
}

/// The path a name, match or pcre term tests: the relative path for
/// `wholename`, otherwise just the final component.
fn match_candidate(file: &FileRecord, relative_root: Option<&Path>, wholename: bool) -> PathBuf {
    if wholename {
        return render_name_path(file, relative_root);
    }
    file.path
        .file_name()
        .map_or_else(|| file.path.clone(), PathBuf::from)
}

fn render_name_path(file: &FileRecord, relative_root: Option<&Path>) -> PathBuf {
    if let Some(relative_root) = relative_root {
        file.path
            .strip_prefix(relative_root)
            .map_or_else(|_| file.path.clone(), std::path::Path::to_path_buf)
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
    // A negative depth means unlimited.
    usize::try_from(path.depth).map_or(true, |max_depth| depth <= max_depth)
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

impl GlobMatcher {
    fn new(
        pattern: &str,
        options: GlobOptions,
        collapse_repeated_slashes: bool,
    ) -> Result<Self, String> {
        let pattern: Cow<'_, [u8]> = if collapse_repeated_slashes {
            Cow::Owned(collapse_repeated_slashes_in_path(pattern.as_bytes()))
        } else {
            Cow::Borrowed(pattern.as_bytes())
        };
        let regex = RegexBuilder::new()
            .caseless(!options.case_sensitive)
            .build(&glob_to_regex(&pattern, options.noescape))
            .map_err(|err| format!("invalid glob: {err}"))?;
        Ok(Self {
            regex,
            include_dotfiles: options.include_dotfiles,
            pattern_has_hidden_component: has_hidden_component(&pattern),
            collapse_repeated_slashes,
        })
    }

    fn is_match(&self, candidate: &Path) -> bool {
        let candidate = path_bytes(candidate);
        let candidate: Cow<'_, [u8]> = if self.collapse_repeated_slashes {
            Cow::Owned(collapse_repeated_slashes_in_path(&candidate))
        } else {
            candidate
        };
        if !self.include_dotfiles
            && !self.pattern_has_hidden_component
            && has_hidden_component(&candidate)
        {
            return false;
        }
        self.regex.is_match(&candidate).unwrap_or(false)
    }
}

/// Translates a watchman glob to an anchored PCRE2 pattern over path bytes.
fn glob_to_regex(pattern: &[u8], noescape: bool) -> String {
    let mut regex = String::from("^");
    let mut i = 0;
    while i < pattern.len() {
        match pattern[i] {
            b'\\' if !noescape => {
                if let Some(&escaped) = pattern.get(i + 1) {
                    push_regex_literal(&mut regex, escaped);
                    i += 2;
                } else {
                    push_regex_literal(&mut regex, b'\\');
                    i += 1;
                }
            }
            b'*' => {
                if pattern.get(i + 1) == Some(&b'*') {
                    if pattern.get(i + 2) == Some(&b'/') {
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
                push_regex_literal(&mut regex, byte);
                i += 1;
            }
        }
    }
    regex.push('$');
    regex
}

/// Whether any `/`-separated component is a dotfile name (not `.` or `..`).
fn has_hidden_component(path: &[u8]) -> bool {
    path.split(|byte| *byte == b'/')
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

/// Appends one literal path byte. The PCRE2 pattern is not UTF-aware, so a
/// non-ASCII byte has to be spelled `\xHH` to match that exact byte.
fn push_regex_literal(regex: &mut String, byte: u8) {
    if byte.is_ascii_punctuation() {
        regex.push('\\');
        regex.push(byte as char);
    } else if byte.is_ascii() {
        regex.push(byte as char);
    } else {
        let _ = write!(regex, "\\x{byte:02x}");
    }
}

/// An I/O failure computing `content.sha1hex`. A file that vanished, or a
/// directory, has no hash; anything else is reported in place of the value.
fn sha1hex_failure(path: &Path, err: &std::io::Error) -> Value {
    if matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::IsADirectory
    ) {
        return Value::Null;
    }
    let message = match err.kind() {
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => err.to_string(),
    };
    json!({"error": format!("w_stm_open {}: {}", path.display(), message)})
}

fn sha1hex_of_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(hasher.finalize().iter().fold(
                String::with_capacity(40),
                |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                },
            ));
        }
        hasher.update(&buffer[..read]);
    }
}

/// Computes an expensive field of the file at `path` from its lstat result.
fn read_expensive_field(
    field: ExpensiveField,
    path: &Path,
    metadata: &std::io::Result<std::fs::Metadata>,
) -> Value {
    match (field, metadata) {
        (ExpensiveField::SymlinkTarget, Ok(metadata)) if metadata.file_type().is_symlink() => {
            std::fs::read_link(path).map_or(Value::Null, |target| {
                crate::protocol_value::path_value(&target)
            })
        }
        (ExpensiveField::SymlinkTarget, _) => Value::Null,
        (ExpensiveField::Sha1Hex, Ok(metadata)) if metadata.file_type().is_symlink() => Value::Null,
        (ExpensiveField::Sha1Hex, Ok(_)) => {
            sha1hex_of_file(path).map_or_else(|err| sha1hex_failure(path, &err), |hex| json!(hex))
        }
        (ExpensiveField::Sha1Hex, Err(err)) => sha1hex_failure(path, err),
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

const EXPENSIVE_FIELDS: [ExpensiveField; 2] =
    [ExpensiveField::Sha1Hex, ExpensiveField::SymlinkTarget];

/// Per-query progress on one expensive field.
#[derive(Default)]
struct ExpensiveFieldProgress {
    resolved: HashMap<PathBuf, Value>,
    pending: HashSet<PathBuf>,
}

struct QueryRuntime<'a> {
    snapshot: &'a QuerySnapshot,
    metadata_cache: HashMap<PathBuf, Option<std::fs::Metadata>>,
    cache_key_cache: HashMap<PathBuf, Option<ExpensiveFieldCacheKey>>,
    sha1hex: ExpensiveFieldProgress,
    symlink_target: ExpensiveFieldProgress,
}

impl<'a> QueryRuntime<'a> {
    fn new(snapshot: &'a QuerySnapshot) -> Self {
        Self {
            snapshot,
            metadata_cache: HashMap::new(),
            cache_key_cache: HashMap::new(),
            sha1hex: ExpensiveFieldProgress::default(),
            symlink_target: ExpensiveFieldProgress::default(),
        }
    }

    fn progress(&mut self, field: ExpensiveField) -> &mut ExpensiveFieldProgress {
        match field {
            ExpensiveField::Sha1Hex => &mut self.sha1hex,
            ExpensiveField::SymlinkTarget => &mut self.symlink_target,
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

    /// The field's value when it is already known; otherwise queues the file
    /// for [`Self::load_pending_expensive_fields`].
    fn expensive_field_for(&mut self, file: &FileRecord, field: ExpensiveField) -> LazyField {
        if !file.exists {
            return LazyField::Ready(Value::Null);
        }
        if let Some(value) = self.progress(field).resolved.get(&file.path) {
            return LazyField::Ready(value.clone());
        }
        let snapshot = self.snapshot;
        let caches = &snapshot.expensive_field_caches;
        match self.cache_key_for(file) {
            Some(key) => {
                if let Some(value) = caches.get(field, &key) {
                    return LazyField::Ready(value);
                }
            }
            None => caches.record_miss(field),
        }
        self.progress(field).pending.insert(file.path.clone());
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
        for field in EXPENSIVE_FIELDS {
            let pending: Vec<PathBuf> = self.progress(field).pending.drain().collect();
            for path in pending {
                let full = self.snapshot.root_path.join(&path);
                let metadata = std::fs::symlink_metadata(&full);
                let cache_key = metadata
                    .as_ref()
                    .ok()
                    .map(|metadata| ExpensiveFieldCacheKey::from_metadata(path.clone(), metadata));
                let value = read_expensive_field(field, &full, &metadata);
                if let Some(cache_key) = cache_key {
                    self.snapshot
                        .expensive_field_caches
                        .insert(field, cache_key, value.clone());
                }
                self.progress(field).resolved.insert(path, value);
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
            .is_some_and(|metadata| *timestamp > metadata.ctime()),
    }
}

fn query_since_clock(since: Option<&QuerySince>) -> Option<&str> {
    match since {
        Some(QuerySince::Clock(clock)) => Some(clock.as_str()),
        Some(QuerySince::Timestamp(_)) | None => None,
    }
}

#[derive(Clone, Copy)]
enum TimeKind {
    Modified,
    Changed,
    Accessed,
}

#[derive(Clone, Copy)]
enum TimeUnit {
    Seconds,
    Scaled(i64),
    Float,
}

/// Splits a time field such as `mtime_ns` into its timestamp and unit.
fn parse_time_field(field: &str) -> Option<(TimeKind, TimeUnit)> {
    let (kind, unit) = [
        ("mtime", TimeKind::Modified),
        ("ctime", TimeKind::Changed),
        ("atime", TimeKind::Accessed),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| field.strip_prefix(prefix).map(|unit| (kind, unit)))?;
    let unit = match unit {
        "" => TimeUnit::Seconds,
        "_ms" => TimeUnit::Scaled(1_000),
        "_us" => TimeUnit::Scaled(1_000_000),
        "_ns" => TimeUnit::Scaled(1_000_000_000),
        "_f" => TimeUnit::Float,
        _ => return None,
    };
    Some((kind, unit))
}

fn render_time(metadata: Option<&std::fs::Metadata>, kind: TimeKind, unit: TimeUnit) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let (secs, nanos) = match kind {
        TimeKind::Modified => (metadata.mtime(), metadata.mtime_nsec()),
        TimeKind::Changed => (metadata.ctime(), metadata.ctime_nsec()),
        TimeKind::Accessed => (metadata.atime(), metadata.atime_nsec()),
    };
    match unit {
        TimeUnit::Seconds => json!(secs),
        TimeUnit::Scaled(scale) => {
            json!(secs.saturating_mul(scale) + nanos.saturating_mul(scale) / 1_000_000_000)
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "float timestamps are approximate by definition"
        )]
        TimeUnit::Float => json!(secs as f64 + (nanos as f64 * 1e-9)),
    }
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
    candidate: &Path,
    wanted: &Path,
    case_insensitive: bool,
) -> Option<u64> {
    let parent = candidate.parent()?;
    let component_bytes = |path: &Path| -> Vec<Vec<u8>> {
        path.components()
            .map(|component| path_bytes(Path::new(component.as_os_str())).into_owned())
            .collect()
    };
    let candidate_parts = component_bytes(parent);
    let wanted_parts = component_bytes(wanted);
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

fn file_type_matches(file_type: std::fs::FileType, expected: FileTypeTerm) -> bool {
    match expected {
        FileTypeTerm::Directory => file_type.is_dir(),
        FileTypeTerm::File => file_type.is_file(),
        FileTypeTerm::Symlink => file_type.is_symlink(),
        FileTypeTerm::Block => file_type.is_block_device(),
        FileTypeTerm::Char => file_type.is_char_device(),
        FileTypeTerm::Fifo => file_type.is_fifo(),
        FileTypeTerm::Socket => file_type.is_socket(),
        FileTypeTerm::Door => false,
    }
}

pub(crate) fn query_parse_error(message: &str) -> Value {
    crate::protocol::command_error(&format!(
        "watchman::QueryParseError: failed to parse query: {message}"
    ))
}

fn query_exec_error(message: &str) -> Value {
    crate::protocol::command_error(&format!(
        "watchman::QueryExecError: query failed: {message}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::sync::Arc;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use crate::view::ExpensiveFieldCacheStats;

    fn crawled_view(root: &Path) -> Arc<InMemoryView> {
        let view = Arc::new(InMemoryView::new_pending(root.to_path_buf(), "test", 1));
        view.reconcile_with_disk();
        view
    }

    fn field_value(view: &Arc<InMemoryView>, field: &str) -> Value {
        let response = execute_query(view, &json!({"fields": ["name", field]}), None, None);
        response["files"][0][field].clone()
    }

    /// Sorted names matched by a query that selects only `name`.
    fn matched_names(view: &Arc<InMemoryView>, mut query: Value) -> Vec<String> {
        query["fields"] = json!(["name"]);
        let response = execute_query(view, &query, None, None);
        let mut names: Vec<String> = response["files"]
            .as_array()
            .unwrap_or_else(|| panic!("query failed: {response}"))
            .iter()
            .map(|name| {
                name.as_str()
                    .expect("a lone field renders bare")
                    .to_string()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn time_fields_report_the_file_timestamps_in_each_unit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sample.txt");
        let file = fs::File::create(&path).unwrap();
        // Distinct, non-zero sub-second parts so a swapped unit or timestamp
        // changes the value.
        let epoch = std::time::SystemTime::UNIX_EPOCH;
        file.set_times(
            fs::FileTimes::new()
                .set_modified(epoch + Duration::new(1_700_000_000, 123_456_789))
                .set_accessed(epoch + Duration::new(1_600_000_000, 987_654_321)),
        )
        .unwrap();
        drop(file);
        let metadata = fs::symlink_metadata(&path).unwrap();
        let view = crawled_view(root.path());

        let timestamps = [
            ("mtime", metadata.mtime(), metadata.mtime_nsec()),
            ("ctime", metadata.ctime(), metadata.ctime_nsec()),
            ("atime", metadata.atime(), metadata.atime_nsec()),
        ];
        for (prefix, secs, nanos) in timestamps {
            let scaled = |per_second: i64| secs * per_second + nanos / (1_000_000_000 / per_second);
            assert_eq!(field_value(&view, prefix), json!(secs), "{prefix}");
            assert_eq!(
                field_value(&view, &format!("{prefix}_ms")),
                json!(scaled(1_000)),
                "{prefix}_ms"
            );
            assert_eq!(
                field_value(&view, &format!("{prefix}_us")),
                json!(scaled(1_000_000)),
                "{prefix}_us"
            );
            assert_eq!(
                field_value(&view, &format!("{prefix}_ns")),
                json!(scaled(1_000_000_000)),
                "{prefix}_ns"
            );
            let float = field_value(&view, &format!("{prefix}_f")).as_f64().unwrap();
            #[expect(clippy::cast_precision_loss, reason = "fixture values fit in f64")]
            let expected = secs as f64 + nanos as f64 / 1e9;
            assert!((float - expected).abs() < 1e-6, "{prefix}_f: {float}");
        }
        assert_eq!(field_value(&view, "mtime_ms"), json!(1_700_000_000_123_i64));
    }

    #[test]
    fn content_sha1hex_is_cached_until_the_file_changes() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("sample.txt");
        fs::write(&file, "one").unwrap();
        let view = crawled_view(root.path());
        let caches = view.expensive_field_caches();

        for _ in 0..2 {
            assert_eq!(
                field_value(&view, "content.sha1hex"),
                json!("fe05bcdcdc4928012781a5f1a2a77cbb5398e106")
            );
        }
        let stats = caches.sha1hex_stats();
        assert_eq!((stats.hits, stats.misses), (1, 1));

        // A different size changes the cache key without depending on
        // timestamp granularity.
        fs::write(&file, "three").unwrap();
        view.reconcile_with_disk();
        assert_eq!(
            field_value(&view, "content.sha1hex"),
            json!("b802f384302cb24fbab0a44997e820bf2e8507bb")
        );
        assert_eq!(caches.sha1hex_stats().misses, 2);
    }

    #[test]
    fn content_sha1hex_hashes_files_larger_than_one_read() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("big.bin"), vec![b'a'; 200_000]).unwrap();
        let view = crawled_view(root.path());

        assert_eq!(
            field_value(&view, "content.sha1hex"),
            json!("ec99adda39f462070e2c7ecbc8433e70dc9fb54c")
        );
    }

    #[test]
    fn content_sha1hex_is_not_cached_with_zero_capacity() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("sample.txt"), "one").unwrap();
        let view = Arc::new(InMemoryView::new_pending_with_cache_limits(
            root.path().to_path_buf(),
            "test",
            1,
            0,
            0,
        ));
        view.reconcile_with_disk();

        for _ in 0..2 {
            assert_eq!(
                field_value(&view, "content.sha1hex"),
                json!("fe05bcdcdc4928012781a5f1a2a77cbb5398e106")
            );
        }
        assert_eq!(
            view.expensive_field_caches().sha1hex_stats(),
            ExpensiveFieldCacheStats {
                items: 0,
                max_items: 0,
                hits: 0,
                misses: 2,
                evictions: 0,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_is_cached_until_the_link_changes() {
        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("current");
        symlink("target-a", &link).unwrap();
        let view = crawled_view(root.path());
        let caches = view.expensive_field_caches();

        for _ in 0..2 {
            assert_eq!(field_value(&view, "symlink_target"), json!("target-a"));
        }
        let stats = caches.symlink_target_stats();
        assert_eq!((stats.hits, stats.misses), (1, 1));

        // A longer target changes the symlink's size, hence its cache key.
        fs::remove_file(&link).unwrap();
        symlink("target-bb", &link).unwrap();
        view.reconcile_with_disk();
        assert_eq!(field_value(&view, "symlink_target"), json!("target-bb"));
        assert_eq!(caches.symlink_target_stats().misses, 2);
    }

    #[test]
    fn glob_matches_non_ascii_names() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("caf\u{e9}.txt"), "").unwrap();
        fs::write(root.path().join("cafe.txt"), "").unwrap();
        let view = crawled_view(root.path());

        assert_eq!(
            matched_names(&view, json!({"glob": ["caf\u{e9}.*"]})),
            ["caf\u{e9}.txt"]
        );
        assert_eq!(
            matched_names(
                &view,
                json!({"expression": ["match", "caf\u{e9}.txt", "wholename"]})
            ),
            ["caf\u{e9}.txt"]
        );
    }

    #[test]
    fn glob_star_stays_within_a_component_and_double_star_crosses_them() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("a/b")).unwrap();
        fs::write(root.path().join("top.rs"), "").unwrap();
        fs::write(root.path().join("a/mid.rs"), "").unwrap();
        fs::write(root.path().join("a/b/deep.rs"), "").unwrap();
        let view = crawled_view(root.path());
        let glob = |pattern: &str| matched_names(&view, json!({"glob": [pattern]}));

        assert_eq!(glob("*.rs"), ["top.rs"]);
        assert_eq!(glob("**/*.rs"), ["a/b/deep.rs", "a/mid.rs", "top.rs"]);
        assert_eq!(glob("a/*.rs"), ["a/mid.rs"]);
        assert_eq!(glob("a?mid.rs"), [] as [std::string::String; 0]);
    }

    #[test]
    fn glob_skips_dotfiles_unless_asked_or_named() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".hidden.rs"), "").unwrap();
        fs::write(root.path().join("shown.rs"), "").unwrap();
        let view = crawled_view(root.path());

        assert_eq!(
            matched_names(&view, json!({"glob": ["*.rs"]})),
            ["shown.rs"]
        );
        assert_eq!(
            matched_names(&view, json!({"glob": [".*.rs"]})),
            [".hidden.rs"]
        );
        assert_eq!(
            matched_names(
                &view,
                json!({"glob": ["*.rs"], "glob_includedotfiles": true})
            ),
            [".hidden.rs", "shown.rs"]
        );
    }

    #[test]
    fn glob_backslash_escapes_unless_noescape() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a*b"), "").unwrap();
        fs::write(root.path().join("axb"), "").unwrap();
        let view = crawled_view(root.path());

        assert_eq!(matched_names(&view, json!({"glob": ["a\\*b"]})), ["a*b"]);
        assert_eq!(
            matched_names(&view, json!({"glob": ["a*b"]})),
            ["a*b", "axb"]
        );
    }

    #[test]
    fn pcre_expression_reports_invalid_patterns_when_the_query_is_parsed() {
        let response = execute_query(
            &InMemoryView::new_pending("/nonexistent", "test", 1),
            &json!({"expression": ["pcre", "("]}),
            None,
            None,
        );

        assert!(
            response["error"]
                .as_str()
                .is_some_and(|error| error.contains("invalid pcre"))
        );
    }
}

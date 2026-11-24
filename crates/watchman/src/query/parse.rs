/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Reads a query object into a [`ParsedQuery`], rejecting malformed input
//! with the messages Watchman reports.

use std::path::{Path, PathBuf};

use pcre2::bytes::RegexBuilder;
use serde_json::Value;
use watchman_client::pdu::FileType;

use super::eval::{QueryExpression, RelOp, TimestampField};
use super::generate::ParsedPath;
use super::glob::{GlobMatcher, GlobOptions};
use super::render::{Field, parse_field};
use crate::root_relative::{normalize_relative_root, normalize_relative_root_path};
use crate::view::{ParsedClock, parse_clock};

#[derive(Clone, Debug)]
pub(super) enum QuerySince {
    Clock(String),
    Timestamp(i64),
}

#[derive(Clone, Debug)]
pub(super) struct QueryField {
    pub(super) name: String,
    pub(super) field: Field,
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedQuery {
    pub(super) fields: Vec<QueryField>,
    pub(super) since: Option<QuerySince>,
    pub(super) relative_root: Option<PathBuf>,
    pub(super) request_id: Option<String>,
    pub(super) empty_on_fresh_instance: bool,
    pub(super) dedup_results: bool,
    pub(super) glob: Option<Vec<GlobMatcher>>,
    pub(super) path: Option<Vec<ParsedPath>>,
    pub(super) suffix: Option<Vec<String>>,
    pub(super) expression: Option<QueryExpression>,
    pub(super) lock_timeout: Option<u64>,
    pub(super) omit_changed_files: bool,
    /// Milliseconds to wait for the watcher before running, when given.
    pub(crate) sync_timeout: Option<u64>,
}

pub(crate) const DEFAULT_QUERY_FIELDS: [&str; 5] = ["name", "exists", "new", "size", "mode"];

/// The `sync_timeout` a query waits for before running. Upstream validates it in
/// the shared query parser (query/parse.cpp:170-177), so `parse_query`
/// rejects a malformed value on every route; the `query` route reads it here.
pub fn parse_query_sync_timeout(query: &Value) -> Result<Option<u64>, String> {
    let query_obj = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;
    parse_nonnegative_integer(query_obj.get("sync_timeout"), "sync_timeout")
}

pub(super) fn parse_query(
    query: &Value,
    default_case_sensitive: bool,
) -> Result<ParsedQuery, String> {
    let query_obj = query
        .as_object()
        .ok_or_else(|| "query must be an object".to_string())?;

    let fields = parse_fields(query_obj.get("fields"))?;
    let since = parse_since(query_obj.get("since"))?;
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
    let sync_timeout = parse_query_sync_timeout(query)?;
    let lock_timeout = parse_nonnegative_integer(query_obj.get("lock_timeout"), "lock_timeout")?;
    // Accepted and checked like upstream's parser; nothing reads the flag.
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
        expression: query_obj
            .get("expression")
            .map(|expression| parse_expression_term(expression, case_sensitive))
            .transpose()?,
        lock_timeout,
        omit_changed_files,
        sync_timeout,
    })
}

fn parse_fields(fields: Option<&Value>) -> Result<Vec<QueryField>, String> {
    let Some(entries) = fields else {
        return Ok(DEFAULT_QUERY_FIELDS
            .iter()
            .filter_map(|name| {
                parse_field(name).map(|field| QueryField {
                    name: (*name).to_string(),
                    field,
                })
            })
            .collect());
    };
    entries
        .as_array()
        .ok_or_else(|| "query fields must be an array".to_string())?
        .iter()
        .map(|entry| {
            let name = entry
                .as_str()
                .ok_or_else(|| "field names must be strings".to_string())?;
            let field = parse_field(name).ok_or_else(|| format!("unknown field name '{name}'"))?;
            Ok(QueryField {
                name: name.to_string(),
                field,
            })
        })
        .collect()
}

fn parse_since(since: Option<&Value>) -> Result<Option<QuerySince>, String> {
    match since {
        None => Ok(None),
        Some(Value::String(clock)) => Ok(Some(QuerySince::Clock(clock.clone()))),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(QuerySince::Timestamp)
            .map(Some)
            .ok_or_else(|| "invalid value for 'since'".to_string()),
        Some(_) => Err("invalid value for 'since'".to_string()),
    }
}

pub(crate) fn parse_relative_root(
    relative_root: Option<&Value>,
) -> Result<Option<PathBuf>, String> {
    let Some(relative_root) = relative_root else {
        return Ok(None);
    };
    let normalized = if let Some(path) = relative_root.as_str() {
        normalize_relative_root(path)
    } else {
        let path = crate::wire_value::path_from_value(relative_root)
            .ok_or_else(|| "'relative_root' must be a string".to_string())?;
        normalize_relative_root_path(&path)
    };
    normalized.map_err(|_| "'relative_root' must not climb above the root".to_string())
}

fn parse_request_id(request_id: Option<&Value>) -> Result<Option<String>, String> {
    match request_id {
        None => Ok(None),
        Some(Value::String(request_id)) => Ok(Some(request_id.clone())),
        Some(_) => Err("'request_id' must be a string".to_string()),
    }
}

pub(crate) fn parse_bool_param(value: Option<&Value>, name: &str) -> Result<Option<bool>, String> {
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
        parsed.push(GlobMatcher::new(pattern, options));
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

/// A `path` generator entry; text may spell separators with `\`, tagged
/// non-UTF-8 path bytes are kept as given.
fn path_generator_value(value: &Value) -> Option<PathBuf> {
    if let Some(text) = value.as_str() {
        return Some(PathBuf::from(text.replace('\\', "/")));
    }
    crate::wire_value::path_from_value(value)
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
    parse_string_list(suffix, "'suffix' must be a string or an array of strings").map(Some)
}

fn parse_string_list(value: &Value, message: &str) -> Result<Vec<String>, String> {
    let entries = match value {
        Value::String(_) => std::slice::from_ref(value),
        Value::Array(entries) => entries.as_slice(),
        _ => return Err(message.to_string()),
    };
    entries
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| message.to_string())
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Term {
    True,
    False,
    Exists,
    Empty,
    Type,
    Name,
    IName,
    Match,
    IMatch,
    Pcre,
    IPcre,
    DirName,
    IDirName,
    Size,
    Suffix,
    Since,
    AllOf,
    AnyOf,
    Not,
}

/// Every expression term, by the name it has on the wire and in the
/// `term-*` capabilities.
const TERMS: [(&str, Term); 19] = [
    ("allof", Term::AllOf),
    ("anyof", Term::AnyOf),
    ("dirname", Term::DirName),
    ("empty", Term::Empty),
    ("exists", Term::Exists),
    ("false", Term::False),
    ("idirname", Term::IDirName),
    ("imatch", Term::IMatch),
    ("iname", Term::IName),
    ("ipcre", Term::IPcre),
    ("match", Term::Match),
    ("name", Term::Name),
    ("not", Term::Not),
    ("pcre", Term::Pcre),
    ("since", Term::Since),
    ("size", Term::Size),
    ("suffix", Term::Suffix),
    ("true", Term::True),
    ("type", Term::Type),
];

pub(crate) fn term_capabilities() -> impl Iterator<Item = String> {
    TERMS.iter().map(|(name, _)| format!("term-{name}"))
}

fn find_term(name: &str) -> Option<Term> {
    TERMS
        .iter()
        .find_map(|(term_name, term)| (*term_name == name).then_some(*term))
}

fn invalid_expression() -> String {
    "invalid expression".to_string()
}

fn parse_expression_term(
    expression: &Value,
    query_case_sensitive: bool,
) -> Result<QueryExpression, String> {
    if let Some(name) = expression.as_str() {
        let term = find_term(name).ok_or_else(|| format!("unknown expression term '{name}'"))?;
        return match term {
            Term::True => Ok(QueryExpression::True),
            Term::False => Ok(QueryExpression::False),
            Term::Exists => Ok(QueryExpression::Exists),
            Term::Empty => Ok(QueryExpression::Empty),
            Term::Type => Err("\"type\" term requires a type string parameter".to_string()),
            _ => {
                let effective_term = if name == "name" && !query_case_sensitive {
                    "iname"
                } else {
                    name
                };
                Err(format!("Expected array for '{effective_term}' term"))
            }
        };
    }

    let terms = expression.as_array().ok_or_else(invalid_expression)?;
    let operator = terms
        .first()
        .and_then(Value::as_str)
        .ok_or_else(invalid_expression)?;
    let term =
        find_term(operator).ok_or_else(|| format!("unknown expression term '{operator}'"))?;

    match term {
        Term::AllOf => Ok(QueryExpression::AllOf(parse_expression_list(
            &terms[1..],
            query_case_sensitive,
        )?)),
        Term::AnyOf => Ok(QueryExpression::AnyOf(parse_expression_list(
            &terms[1..],
            query_case_sensitive,
        )?)),
        Term::Not => Ok(QueryExpression::Not(Box::new(parse_expression_term(
            terms.get(1).ok_or_else(invalid_expression)?,
            query_case_sensitive,
        )?))),
        Term::Name => parse_name_expression(terms, !query_case_sensitive),
        Term::IName => parse_name_expression(terms, true),
        Term::Match => parse_match_expression(terms, !query_case_sensitive),
        Term::IMatch => parse_match_expression(terms, true),
        Term::Pcre => parse_pcre_expression(terms, !query_case_sensitive, "pcre"),
        Term::IPcre => parse_pcre_expression(terms, true, "ipcre"),
        Term::DirName => parse_dirname_expression(terms, !query_case_sensitive),
        Term::IDirName => parse_dirname_expression(terms, true),
        Term::Type => parse_type_expression(terms),
        Term::Size => parse_size_expression(terms),
        Term::Suffix => parse_suffix_expression(terms),
        Term::Since => parse_since_expression(terms),
        Term::Empty => Ok(QueryExpression::Empty),
        Term::Exists => Ok(QueryExpression::Exists),
        Term::True => Ok(QueryExpression::True),
        Term::False => Ok(QueryExpression::False),
    }
}

fn parse_expression_list(
    terms: &[Value],
    query_case_sensitive: bool,
) -> Result<Vec<QueryExpression>, String> {
    terms
        .iter()
        .map(|term| parse_expression_term(term, query_case_sensitive))
        .collect()
}

fn parse_name_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let which = if case_insensitive { "iname" } else { "name" };
    if !(2..=3).contains(&terms.len()) {
        return Err(format!("Invalid number of arguments for '{which}' term"));
    }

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
    let names_message =
        format!("Argument 2 to '{which}' must be either a string or an array of string");
    let paths = parse_string_list(&terms[1], &names_message)?
        .iter()
        .map(|name| normalize_name_pattern(name))
        .collect();
    Ok(QueryExpression::Name {
        paths,
        wholename,
        case_insensitive,
    })
}

/// Backslashes separate components only on Windows; on Unix they are
/// ordinary filename bytes.
fn normalize_name_pattern(value: &str) -> String {
    if cfg!(windows) {
        value.replace('\\', "/")
    } else {
        value.to_string()
    }
}

fn parse_suffix_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let value = terms.get(1).ok_or_else(invalid_expression)?;
    Ok(QueryExpression::Suffix(parse_string_list(
        value,
        "invalid expression",
    )?))
}

fn parse_scope(terms: &[Value]) -> Result<bool, String> {
    match terms.get(2).and_then(Value::as_str).unwrap_or("basename") {
        "basename" => Ok(false),
        "wholename" => Ok(true),
        _ => Err(invalid_expression()),
    }
}

fn parse_match_expression(
    terms: &[Value],
    case_insensitive: bool,
) -> Result<QueryExpression, String> {
    let pattern = terms
        .get(1)
        .and_then(Value::as_str)
        .ok_or_else(invalid_expression)?;
    let wholename = parse_scope(terms)?;
    let options = parse_match_options(terms.get(3), case_insensitive)?;
    if terms.len() > 4 {
        return Err(invalid_expression());
    }
    Ok(QueryExpression::Match {
        matcher: GlobMatcher::new(pattern, options),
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
    let options = options.as_object().ok_or_else(invalid_expression)?;
    let flag = |name: &str| {
        parse_bool_param(options.get(name), name)
            .map(|value| value.unwrap_or(false))
            .map_err(|_| invalid_expression())
    };
    Ok(GlobOptions {
        noescape: flag("noescape")?,
        include_dotfiles: flag("includedotfiles")?,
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
        .ok_or_else(invalid_expression)?;
    let wholename = parse_scope(terms)?;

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
        .ok_or_else(invalid_expression)?;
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
    let terms = value.as_array().ok_or_else(invalid_expression)?;
    if terms.len() == 3 && terms[0].as_str() == Some("depth") {
        return parse_relop_terms(&terms[1], &terms[2]);
    }
    Err(invalid_expression())
}

fn parse_type_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let term = terms
        .get(1)
        .ok_or_else(|| "\"type\" term requires a type string parameter".to_string())?;
    let term = term
        .as_str()
        .ok_or_else(|| "First parameter to \"type\" term must be a type string".to_string())?;
    // `?` is how a type that matches no letter is reported; it cannot be asked for.
    FileType::try_from(term.to_string())
        .ok()
        .filter(|file_type| *file_type != FileType::Unknown)
        .map(QueryExpression::Type)
        .ok_or_else(|| format!("invalid type string '{term}'"))
}

fn parse_size_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let (op, value) = terms
        .get(1)
        .zip(terms.get(2))
        .ok_or_else(invalid_expression)?;
    Ok(QueryExpression::Size(parse_relop_terms(op, value)?))
}

fn parse_relop_terms(op: &Value, value: &Value) -> Result<RelOp, String> {
    let op = op.as_str().ok_or_else(invalid_expression)?;
    let value = value.as_u64().ok_or_else(invalid_expression)?;
    Ok(match op {
        "eq" => RelOp::Eq(value),
        "ne" => RelOp::Ne(value),
        "gt" => RelOp::Gt(value),
        "ge" => RelOp::Ge(value),
        "lt" => RelOp::Lt(value),
        "le" => RelOp::Le(value),
        _ => return Err(invalid_expression()),
    })
}

fn parse_since_expression(terms: &[Value]) -> Result<QueryExpression, String> {
    let value = terms.get(1).ok_or_else(invalid_expression)?;
    let field = terms.get(2).and_then(Value::as_str);

    if let Some(clock) = value.as_str() {
        let parsed = parse_clock(clock);
        if matches!(parsed, Some(ParsedClock::NamedCursor(_))) {
            return Err("named cursors are not supported in since expressions".to_string());
        }
        let created = match field {
            None | Some("oclock") => false,
            Some("cclock") => true,
            Some(field @ ("mtime" | "ctime")) => {
                return Err(format!(
                    "field \"{field}\" requires a timestamp value for comparison in \"since\" term"
                ));
            }
            Some(_) => return Err(invalid_expression()),
        };
        return Ok(QueryExpression::SinceClock {
            tick: parsed.and_then(|parsed| parsed.tick()),
            created,
        });
    }

    let timestamp = value.as_i64().ok_or_else(invalid_expression)?;
    let field = match field {
        None | Some("oclock") => TimestampField::Observed,
        Some("cclock") => TimestampField::Created,
        Some("mtime") => TimestampField::Modified,
        Some("ctime") => TimestampField::Changed,
        Some(_) => return Err(invalid_expression()),
    };
    Ok(QueryExpression::SinceTimestamp { timestamp, field })
}

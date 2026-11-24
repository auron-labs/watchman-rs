/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Working with the watchman expression term syntax

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Serialize;
use serde::Serializer;
use serde_bser::value::Value;

use crate::pdu::{ClockSpec, FileType};

/// An expression term used to filter candidate files from query results.
#[derive(Debug, Clone)]
pub enum Expr {
    /// Always evaluates to true
    True,

    /// Always evaluates to false
    False,

    /// Inverts the match state of the child term
    Not(Box<Expr>),

    /// Evaluates to true IFF all child terms evaluate true
    All(Vec<Expr>),

    /// Evaluates to true if any child terms evaluate true
    Any(Vec<Expr>),

    /// Match on the parent directory structure
    /// <https://facebook.github.io/watchman/docs/expr/dirname.html>
    DirName(DirNameTerm),

    /// Case-insensitive match on the parent directory structure.
    /// <https://facebook.github.io/watchman/docs/expr/dirname.html>
    IDirName(DirNameTerm),

    /// Evaluates as true if the file exists, has size 0 and is a regular
    /// file or directory.
    /// <https://facebook.github.io/watchman/docs/expr/empty.html>
    Empty,

    /// Evaluates as true if the file exists; this is useful for filtering
    /// out notifications for files that have been deleted.
    /// Note that this term doesn't add value for `path` and `glob` generators
    /// which implicitly add this constraint.
    /// <https://facebook.github.io/watchman/docs/expr/exists.html>
    Exists,

    /// Performs a glob-style match against the file name
    /// <https://facebook.github.io/watchman/docs/expr/match.html>
    Match(MatchTerm),

    /// Performs a case-insensitive glob-style match against the file name.
    /// <https://facebook.github.io/watchman/docs/expr/match.html>
    IMatch(MatchTerm),

    /// Performs an exact match against the file name.
    /// <https://facebook.github.io/watchman/docs/expr/name.html>
    Name(NameTerm),

    /// Performs a case-insensitive exact match against the file name.
    /// <https://facebook.github.io/watchman/docs/expr/name.html>
    IName(NameTerm),

    /// Use PCRE to match the filename.
    /// Note that this is an optional server feature and using this term
    /// on a server that doesn't support this feature will generate an
    /// error in response to the query.
    /// <https://facebook.github.io/watchman/docs/expr/pcre.html>
    Pcre(PcreTerm),

    /// Use case-insensitive PCRE to match the filename.
    /// Note that this is an optional server feature and using this term
    /// on a server that doesn't support this feature will generate an
    /// error in response to the query.
    /// <https://facebook.github.io/watchman/docs/expr/pcre.html>
    IPcre(PcreTerm),

    /// Evaluates as true if the specified time property of the file is
    /// greater than the since value.
    /// <https://facebook.github.io/watchman/docs/expr/since.html>
    Since(SinceTerm),

    /// Evaluate as true if the size of a file matches the specified constraint.
    /// Files that do not presently exist will evaluate as false.
    /// <https://facebook.github.io/watchman/docs/expr/size.html>
    Size(RelOp),

    /// Evaluate as true if the filename suffix (also known as extension)
    /// matches the provided set of suffixes.
    /// Suffix matches are always case insensitive.
    /// `php` matches `foo.php` and `foo.PHP` but not `foophp`.
    /// <https://facebook.github.io/watchman/docs/expr/suffix.html>
    Suffix(Vec<PathBuf>),

    /// Evaluate as true if the file type exactly matches the specified type.
    FileType(FileType),
}

/// Fails when a path or size has no wire representation: a Windows path that
/// is not valid UTF-8, or a size above `i64::MAX`.
impl TryFrom<Expr> for Value {
    type Error = &'static str;

    fn try_from(expr: Expr) -> Result<Self, Self::Error> {
        Ok(match expr {
            Expr::True => "true".into(),
            Expr::False => "false".into(),
            Expr::Empty => "empty".into(),
            Expr::Exists => "exists".into(),
            Expr::Not(expr) => term("not", [(*expr).try_into()?]),
            Expr::All(exprs) => term("allof", children(exprs)?),
            Expr::Any(exprs) => term("anyof", children(exprs)?),
            Expr::DirName(dir) => dirname("dirname", dir)?,
            Expr::IDirName(dir) => dirname("idirname", dir)?,
            Expr::Match(glob) => glob_match("match", glob),
            Expr::IMatch(glob) => glob_match("imatch", glob),
            Expr::Name(name) => named("name", name)?,
            Expr::IName(name) => named("iname", name)?,
            Expr::Pcre(pcre) => regex("pcre", pcre),
            Expr::IPcre(pcre) => regex("ipcre", pcre),
            Expr::Since(since) => match since {
                SinceTerm::ObservedClock(c) => term("since", [c.into(), "oclock".into()]),
                SinceTerm::CreatedClock(c) => term("since", [c.into(), "cclock".into()]),
                SinceTerm::MTime(t) => term("since", [t.into(), "mtime".into()]),
                SinceTerm::CTime(t) => term("since", [t.into(), "ctime".into()]),
            },
            Expr::Size(op) => op.into_term("size")?,
            Expr::Suffix(paths) => term("suffix", [path_array(paths)?]),
            Expr::FileType(file_type) => term("type", [file_type.to_string().into()]),
        })
    }
}

impl Serialize for Expr {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Value::try_from(self.clone())
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

fn term(name: &str, args: impl IntoIterator<Item = Value>) -> Value {
    let mut term = vec![name.into()];
    term.extend(args);
    term.into()
}

fn children(exprs: Vec<Expr>) -> Result<Vec<Value>, &'static str> {
    exprs.into_iter().map(Value::try_from).collect()
}

fn path_array(paths: Vec<PathBuf>) -> Result<Value, &'static str> {
    Ok(paths
        .into_iter()
        .map(Value::try_from)
        .collect::<Result<Vec<_>, _>>()?
        .into())
}

fn name_scope(wholename: bool) -> Value {
    if wholename { "wholename" } else { "basename" }.into()
}

fn dirname(op: &str, dir: DirNameTerm) -> Result<Value, &'static str> {
    let mut args = vec![Value::try_from(dir.path)?];
    if let Some(depth) = dir.depth {
        args.push(depth.into_term("depth")?);
    }
    Ok(term(op, args))
}

fn glob_match(op: &str, glob: MatchTerm) -> Value {
    let flags = HashMap::from([
        ("includedotfiles".to_string(), glob.include_dot_files.into()),
        ("noescape".to_string(), glob.no_escape.into()),
    ]);
    term(
        op,
        [
            glob.glob.into(),
            name_scope(glob.wholename),
            Value::Object(flags),
        ],
    )
}

fn named(op: &str, name: NameTerm) -> Result<Value, &'static str> {
    Ok(term(
        op,
        [path_array(name.paths)?, name_scope(name.wholename)],
    ))
}

fn regex(op: &str, pcre: PcreTerm) -> Value {
    term(op, [pcre.pattern.into(), name_scope(pcre.wholename)])
}

/// Performs an exact match against the file name.
/// <https://facebook.github.io/watchman/docs/expr/name.html>
#[derive(Clone, Debug)]
pub struct NameTerm {
    pub paths: Vec<PathBuf>,
    /// By default, the name is evaluated against the basename portion
    /// of the filename.  Set wholename=true to have it match against
    /// the path relative to the root of the project.
    pub wholename: bool,
}

/// Match on the parent directory structure
/// <https://facebook.github.io/watchman/docs/expr/dirname.html>
#[derive(Clone, Debug)]
pub struct DirNameTerm {
    /// The path to a directory
    pub path: PathBuf,
    /// Specifies the matching depth.  A file has depth == 0
    /// if it is contained directory within `path`, depth == 1 if
    /// it is in a direct child directory of `path`, depth == 2 if
    /// in a grand-child directory and so on.
    /// If None, the default is considered to GreaterOrEqual depth 0.
    pub depth: Option<RelOp>,
}

/// Use PCRE to match the filename.
/// Note that this is an optional server feature and using this term
/// on a server that doesn't support this feature will generate an
/// error in response to the query.
/// <https://facebook.github.io/watchman/docs/expr/pcre.html>
#[derive(Clone, Debug, Default)]
pub struct PcreTerm {
    /// The perl compatible regular expression
    pub pattern: String,

    /// By default, the name is evaluated against the basename portion
    /// of the filename.  Set wholename=true to have it match against
    /// the path relative to the root of the project.
    pub wholename: bool,
}

/// Encodes the match expression term
/// <https://facebook.github.io/watchman/docs/expr/match.html>
#[derive(Clone, Debug, Default)]
pub struct MatchTerm {
    /// The glob expression to evaluate
    pub glob: String,
    /// By default, the glob is evaluated against the basename portion
    /// of the filename.  Set wholename=true to have it match against
    /// the path relative to the root of the project.
    pub wholename: bool,
    /// By default, paths whose names start with a `.` are not matched.
    /// Set include_dot_files=true to include them
    pub include_dot_files: bool,
    /// By default, backslashes in the pattern escape the next character.
    /// To have `\` treated literally, set no_escape=true.
    pub no_escape: bool,
}

/// Specifies a relational comparison with an integer value
#[derive(Clone, Debug)]
pub enum RelOp {
    Equal(usize),
    NotEqual(usize),
    Greater(usize),
    GreaterOrEqual(usize),
    Less(usize),
    LessOrEqual(usize),
}

impl RelOp {
    fn into_term(self, field: &str) -> Result<Value, &'static str> {
        let (op, value) = match self {
            Self::Equal(value) => ("eq", value),
            Self::NotEqual(value) => ("ne", value),
            Self::Greater(value) => ("gt", value),
            Self::GreaterOrEqual(value) => ("ge", value),
            Self::Less(value) => ("lt", value),
            Self::LessOrEqual(value) => ("le", value),
        };
        Ok(term(field, [op.into(), value.try_into()?]))
    }
}

/// Evaluates as true if the specified time property of the file is greater
/// than the since value.
/// <https://facebook.github.io/watchman/docs/expr/since.html>
#[derive(Clone, Debug)]
pub enum SinceTerm {
    /// Yield true if the file was observed to be modified more recently than
    /// the specified clockspec
    ObservedClock(ClockSpec),

    /// Yield true if the file changed from !exists -> exists more recently
    /// than the specified clockspec
    CreatedClock(ClockSpec),

    /// Yield true if the mtime stat field is >= the provided timestamp.
    /// Note that this is >= because it has 1-second granularity.
    MTime(i64),

    /// Yield true if the ctime stat field is >= the provided timestamp.
    /// Note that this is >= because it has 1-second granularity.
    CTime(i64),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn val(expr: Expr) -> Value {
        expr.try_into().expect("expression converts")
    }

    fn path(name: &str) -> Value {
        Value::ByteString(name.into())
    }

    fn array<const N: usize>(items: [Value; N]) -> Value {
        Value::Array(items.into())
    }

    fn glob_flags(include_dot_files: bool, no_escape: bool) -> Value {
        Value::Object(HashMap::from([
            (
                "includedotfiles".to_string(),
                Value::Bool(include_dot_files),
            ),
            ("noescape".to_string(), Value::Bool(no_escape)),
        ]))
    }

    #[test]
    fn constants_and_combinators() {
        assert_eq!(val(Expr::True), "true".into());
        assert_eq!(val(Expr::False), "false".into());
        assert_eq!(val(Expr::Empty), "empty".into());
        assert_eq!(val(Expr::Exists), "exists".into());
        assert_eq!(
            val(Expr::Not(Box::new(Expr::False))),
            array(["not".into(), "false".into()])
        );
        assert_eq!(
            val(Expr::All(vec![Expr::True, Expr::False])),
            array(["allof".into(), "true".into(), "false".into()])
        );
        assert_eq!(
            val(Expr::Any(vec![Expr::True, Expr::False])),
            array(["anyof".into(), "true".into(), "false".into()])
        );
    }

    #[test]
    fn dirname_terms() {
        for (expr, op) in [
            (Expr::DirName as fn(DirNameTerm) -> Expr, "dirname"),
            (Expr::IDirName, "idirname"),
        ] {
            assert_eq!(
                val(expr(DirNameTerm {
                    path: "foo".into(),
                    depth: None,
                })),
                array([op.into(), path("foo")])
            );
            assert_eq!(
                val(expr(DirNameTerm {
                    path: "foo".into(),
                    depth: Some(RelOp::GreaterOrEqual(1)),
                })),
                array([
                    op.into(),
                    path("foo"),
                    array(["depth".into(), "ge".into(), 1.into()])
                ])
            );
        }
    }

    #[test]
    fn match_terms() {
        for (expr, op) in [
            (Expr::Match as fn(MatchTerm) -> Expr, "match"),
            (Expr::IMatch, "imatch"),
        ] {
            assert_eq!(
                val(expr(MatchTerm {
                    glob: "*.txt".into(),
                    ..Default::default()
                })),
                array([
                    op.into(),
                    "*.txt".into(),
                    "basename".into(),
                    glob_flags(false, false)
                ])
            );
            assert_eq!(
                val(expr(MatchTerm {
                    glob: "*.txt".into(),
                    wholename: true,
                    include_dot_files: true,
                    no_escape: true,
                })),
                array([
                    op.into(),
                    "*.txt".into(),
                    "wholename".into(),
                    glob_flags(true, true)
                ])
            );
        }
    }

    #[test]
    fn name_and_pcre_terms() {
        for (expr, op) in [
            (Expr::Name as fn(NameTerm) -> Expr, "name"),
            (Expr::IName, "iname"),
        ] {
            for (wholename, scope) in [(true, "wholename"), (false, "basename")] {
                assert_eq!(
                    val(expr(NameTerm {
                        paths: vec!["foo".into()],
                        wholename,
                    })),
                    array([op.into(), array([path("foo")]), scope.into()])
                );
            }
        }

        for (expr, op) in [
            (Expr::Pcre as fn(PcreTerm) -> Expr, "pcre"),
            (Expr::IPcre, "ipcre"),
        ] {
            for (wholename, scope) in [(true, "wholename"), (false, "basename")] {
                assert_eq!(
                    val(expr(PcreTerm {
                        pattern: "foo$".into(),
                        wholename,
                    })),
                    array([op.into(), "foo$".into(), scope.into()])
                );
            }
        }
    }

    #[test]
    fn suffix_type_and_since_terms() {
        assert_eq!(
            val(Expr::Suffix(vec!["php".into(), "js".into()])),
            array(["suffix".into(), array([path("php"), path("js")])])
        );
        assert_eq!(
            val(Expr::FileType(FileType::Regular)),
            array(["type".into(), "f".into()])
        );
        assert_eq!(
            val(Expr::Since(SinceTerm::ObservedClock(ClockSpec::null()))),
            array(["since".into(), "c:0:0".into(), "oclock".into()])
        );
        assert_eq!(
            val(Expr::Since(SinceTerm::CreatedClock(ClockSpec::null()))),
            array(["since".into(), "c:0:0".into(), "cclock".into()])
        );
        // The daemon rejects a string value for the mtime/ctime fields.
        assert_eq!(
            val(Expr::Since(SinceTerm::MTime(1_700_000_000))),
            array(["since".into(), 1_700_000_000.into(), "mtime".into()])
        );
        assert_eq!(
            val(Expr::Since(SinceTerm::CTime(1_700_000_000))),
            array(["since".into(), 1_700_000_000.into(), "ctime".into()])
        );
    }

    #[test]
    fn size_terms_use_watchman_operator_names() {
        for (op, name) in [
            (RelOp::Equal(7), "eq"),
            (RelOp::NotEqual(7), "ne"),
            (RelOp::Greater(7), "gt"),
            (RelOp::GreaterOrEqual(7), "ge"),
            (RelOp::Less(7), "lt"),
            (RelOp::LessOrEqual(7), "le"),
        ] {
            assert_eq!(
                val(Expr::Size(op)),
                array(["size".into(), name.into(), 7.into()])
            );
        }
    }

    #[test]
    fn size_beyond_i64_fails_to_serialize_instead_of_panicking() {
        let expr = Expr::Size(RelOp::Greater(usize::MAX));
        assert!(Value::try_from(expr.clone()).is_err());
        assert!(serde_bser::serialize(Vec::new(), &expr).is_err());
    }

    #[test]
    fn serializes_nested_expression_as_bser() {
        let expr = Expr::All(vec![
            Expr::Not(Box::new(Expr::Empty)),
            Expr::Suffix(vec!["rs".into()]),
        ]);
        let encoded = serde_bser::serialize(Vec::new(), &expr).expect("serialize");
        let decoded: Value = serde_bser::from_slice(&encoded).expect("decode");
        assert_eq!(
            decoded,
            array([
                "allof".into(),
                array(["not".into(), "empty".into()]),
                array(["suffix".into(), array([path("rs")])]),
            ])
        );
    }
}

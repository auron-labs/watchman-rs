/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Watchman's glob matching.
//!
//! `dowild` below is a port of `watchman/thirdparty/wildmatch/wildmatch.c`
//! (facebook/watchman at 765774121b), including its `WM_PERIOD` handling,
//! which lives inside `dowild`'s control flow and is not fnmatch's rule. The
//! `**`-as-whole-component rule and the abort codes that stop exponential
//! backtracking are part of that file's behaviour, so a different wildmatch
//! cannot stand in for it.
//!
//! [`GlobMatcher::matches_generated`] follows the glob generator
//! (`globGeneratorTree` / `globGeneratorDoublestar` in `InMemoryView.cpp`) and
//! [`GlobMatcher::matches_term`] the `match`/`imatch` term (`query/match.cpp`).

use std::path::Path;

use crate::wire_value::path_to_bytes;

const WM_CASEFOLD: u8 = 1;
const WM_PATHNAME: u8 = 2;
const WM_PERIOD: u8 = 4;
const WM_NOESCAPE: u8 = 8;

const WM_ABORT_MALFORMED: i8 = 2;
const WM_NOMATCH: i8 = 1;
const WM_MATCH: i8 = 0;
const WM_ABORT_ALL: i8 = -1;
const WM_ABORT_TO_STARSTAR: i8 = -2;

/// The byte at `index`, or the NUL terminator the C original relies on.
fn at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

fn is_glob_special(byte: u8) -> bool {
    matches!(byte, b'*' | b'?' | b'[' | b'\\')
}

fn contains_from(text: &[u8], start: usize, needle: &[u8]) -> bool {
    text.get(start..)
        .is_some_and(|rest| rest.windows(needle.len()).any(|window| window == needle))
}

fn is_posix_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t'..=b'\r')
}

/// Whether `byte` is in the POSIX class `name`; `None` for an unknown class.
fn in_posix_class(name: &[u8], byte: u8, casefold: bool) -> Option<bool> {
    Some(match name {
        b"alnum" => byte.is_ascii_alphanumeric(),
        b"alpha" => byte.is_ascii_alphabetic(),
        b"blank" => matches!(byte, b' ' | b'\t'),
        b"cntrl" => byte.is_ascii_control(),
        b"digit" => byte.is_ascii_digit(),
        b"graph" => byte.is_ascii_graphic(),
        b"lower" => byte.is_ascii_lowercase(),
        b"print" => byte.is_ascii_graphic() || byte == b' ',
        b"punct" => byte.is_ascii_punctuation(),
        b"space" => is_posix_space(byte),
        b"upper" => byte.is_ascii_uppercase() || (casefold && byte.is_ascii_lowercase()),
        b"xdigit" => byte.is_ascii_hexdigit(),
        _ => return None,
    })
}

/// Matches `pat[p..]` against `text[t..]`; returns a `WM_*` code.
fn dowild(pat: &[u8], mut p: usize, text: &[u8], mut t: usize, flags: u8) -> i8 {
    let start = p;
    let casefold = flags & WM_CASEFOLD != 0;
    let pathname = flags & WM_PATHNAME != 0;
    let period = flags & WM_PERIOD != 0;
    let mut pattern_needs_leading_period = period && at(text, t) == b'.';

    while at(pat, p) != 0 {
        let mut p_ch = at(pat, p);
        let mut t_ch = at(text, t);
        if t_ch == 0 && p_ch != b'*' {
            return WM_ABORT_ALL;
        }
        if casefold {
            t_ch = t_ch.to_ascii_lowercase();
            p_ch = p_ch.to_ascii_lowercase();
        }
        match p_ch {
            b'?' => {
                if pathname && t_ch == b'/' {
                    return WM_NOMATCH;
                }
            }
            b'*' => {
                p += 1;
                let match_slash;
                if at(pat, p) == b'*' {
                    let before_stars = p.checked_sub(2).filter(|index| *index >= start);
                    p += 1;
                    while at(pat, p) == b'*' {
                        p += 1;
                    }
                    if !pathname {
                        match_slash = true;
                    } else if before_stars.is_none_or(|index| at(pat, index) == b'/')
                        && (at(pat, p) == 0
                            || at(pat, p) == b'/'
                            || (at(pat, p) == b'\\' && at(pat, p + 1) == b'/'))
                    {
                        // `**/` may match no directory at all, so that
                        // `foo/**/bar` matches `foo/bar`.
                        if at(pat, p) == b'/' && dowild(pat, p + 1, text, t, flags) == WM_MATCH {
                            return WM_MATCH;
                        }
                        match_slash = true;
                    } else {
                        return WM_ABORT_MALFORMED;
                    }
                } else {
                    match_slash = !pathname;
                }
                if at(pat, p) == 0 {
                    if pattern_needs_leading_period {
                        return WM_NOMATCH;
                    }
                    if !match_slash {
                        if text.get(t..).is_some_and(|rest| rest.contains(&b'/')) {
                            return WM_NOMATCH;
                        }
                        if period && contains_from(text, t, b"/.") {
                            return WM_NOMATCH;
                        }
                    }
                    return WM_MATCH;
                }
                if !match_slash && at(pat, p) == b'/' {
                    // One `*` followed by a slash matches the next directory;
                    // the loop's increment consumes the slash.
                    let Some(offset) = text
                        .get(t..)
                        .and_then(|r| r.iter().position(|b| *b == b'/'))
                    else {
                        return WM_NOMATCH;
                    };
                    t += offset;
                } else {
                    // Try the rest of the pattern at each text position.
                    loop {
                        if t_ch == 0 {
                            break;
                        }
                        // An asterisk followed by a literal can skip straight
                        // to the next occurrence of that literal; without
                        // `match_slash` it cannot look past a slash.
                        if !is_glob_special(at(pat, p)) {
                            let mut literal = at(pat, p);
                            if casefold {
                                literal = literal.to_ascii_lowercase();
                            }
                            loop {
                                t_ch = at(text, t);
                                if t_ch == 0 || !(match_slash || t_ch != b'/') {
                                    break;
                                }
                                if casefold {
                                    t_ch = t_ch.to_ascii_lowercase();
                                }
                                if t_ch == literal {
                                    break;
                                }
                                t += 1;
                            }
                            if t_ch != literal {
                                return WM_NOMATCH;
                            }
                        }
                        if pattern_needs_leading_period {
                            return WM_NOMATCH;
                        }
                        let matched = dowild(pat, p, text, t, flags);
                        if matched != WM_NOMATCH {
                            if !match_slash || matched != WM_ABORT_TO_STARSTAR {
                                return matched;
                            }
                        } else if !match_slash && t_ch == b'/' {
                            return WM_ABORT_TO_STARSTAR;
                        } else if period
                            && pathname
                            && t_ch == b'/'
                            && at(text, t + 1) == b'.'
                            && at(pat, p + 1) != b'.'
                        {
                            return WM_NOMATCH;
                        }
                        t += 1;
                        t_ch = at(text, t);
                    }
                    return WM_ABORT_ALL;
                }
            }
            b'[' => {
                let (next_p, ok) = match bracket(pat, p, t_ch, flags) {
                    Ok(result) => result,
                    Err(code) => return code,
                };
                p = next_p;
                if !ok || (pathname && t_ch == b'/') {
                    return WM_NOMATCH;
                }
                if pathname
                    && t_ch == b'/'
                    && period
                    && at(text, t + 1) == b'.'
                    && at(pat, p + 1) != b'.'
                {
                    return WM_NOMATCH;
                }
            }
            _ => {
                if p_ch == b'\\' && flags & WM_NOESCAPE == 0 {
                    p += 1;
                    p_ch = at(pat, p);
                }
                if p_ch == b'/' {
                    while at(pat, p + 1) == b'/' {
                        p += 1;
                    }
                }
                if t_ch != p_ch {
                    return WM_NOMATCH;
                }
                if period
                    && pathname
                    && t_ch == b'/'
                    && at(text, t + 1) == b'.'
                    && at(pat, p + 1) != b'.'
                {
                    return WM_NOMATCH;
                }
                pattern_needs_leading_period = false;
            }
        }
        t += 1;
        p += 1;
    }
    if at(text, t) == 0 {
        WM_MATCH
    } else {
        WM_NOMATCH
    }
}

/// Matches the bracket expression starting at `pat[p]` (the `[`) against
/// `t_ch`. Returns the index of the closing `]` and whether `t_ch` is
/// accepted, or the abort code for a malformed expression.
fn bracket(pat: &[u8], mut p: usize, t_ch: u8, flags: u8) -> Result<(usize, bool), i8> {
    let casefold = flags & WM_CASEFOLD != 0;
    p += 1;
    let mut p_ch = at(pat, p);
    if p_ch == b'^' {
        p_ch = b'!';
    }
    let negated = p_ch == b'!';
    if negated {
        p += 1;
        p_ch = at(pat, p);
    }
    let mut prev_ch = 0;
    let mut matched = false;
    loop {
        if p_ch == 0 {
            return Err(WM_ABORT_ALL);
        }
        if p_ch == b'\\' {
            p += 1;
            p_ch = at(pat, p);
            if p_ch == 0 {
                return Err(WM_ABORT_ALL);
            }
            matched |= t_ch == p_ch;
        } else if p_ch == b'-' && prev_ch != 0 && at(pat, p + 1) != 0 && at(pat, p + 1) != b']' {
            p += 1;
            p_ch = at(pat, p);
            if p_ch == b'\\' {
                p += 1;
                p_ch = at(pat, p);
                if p_ch == 0 {
                    return Err(WM_ABORT_ALL);
                }
            }
            if t_ch <= p_ch && t_ch >= prev_ch {
                matched = true;
            } else if casefold && t_ch.is_ascii_lowercase() {
                let upper = t_ch.to_ascii_uppercase();
                matched |= upper <= p_ch && upper >= prev_ch;
            }
            p_ch = 0;
        } else if p_ch == b'[' && at(pat, p + 1) == b':' {
            p += 2;
            let class_start = p;
            loop {
                p_ch = at(pat, p);
                if p_ch == 0 || p_ch == b']' {
                    break;
                }
                p += 1;
            }
            if p_ch == 0 {
                return Err(WM_ABORT_ALL);
            }
            if p == class_start || at(pat, p - 1) != b':' {
                // No closing `:]`, so this `[` is an ordinary member.
                p = class_start - 2;
                p_ch = b'[';
                matched |= t_ch == p_ch;
            } else {
                let name = &pat[class_start..p - 1];
                matched |= in_posix_class(name, t_ch, casefold).ok_or(WM_ABORT_ALL)?;
                p_ch = 0;
            }
        } else {
            matched |= t_ch == p_ch;
        }
        prev_ch = p_ch;
        p += 1;
        p_ch = at(pat, p);
        if p_ch == b']' {
            break;
        }
    }
    Ok((p, matched != negated))
}

/// The flags upstream derives from `glob_noescape` / `glob_includedotfiles`
/// (or the `match` term's `noescape` / `includedotfiles` options) and the
/// query's case sensitivity.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GlobOptions {
    pub(crate) noescape: bool,
    pub(crate) include_dotfiles: bool,
    pub(crate) case_sensitive: bool,
}

impl GlobOptions {
    fn flags(self) -> u8 {
        let mut flags = 0;
        if !self.include_dotfiles {
            flags |= WM_PERIOD;
        }
        if self.noescape {
            flags |= WM_NOESCAPE;
        }
        if !self.case_sensitive {
            flags |= WM_CASEFOLD;
        }
        flags
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GlobMatcher {
    pattern: Vec<u8>,
    flags: u8,
}

impl GlobMatcher {
    pub(crate) fn new(pattern: &str, options: GlobOptions) -> Self {
        Self {
            pattern: pattern.as_bytes().to_vec(),
            flags: options.flags(),
        }
    }

    /// Whether the glob generator selects the file at `relative` (a path
    /// below the generator's directory).
    ///
    /// The pattern is split at `/`. Each ordinary component is matched, without
    /// `WM_PATHNAME`, against one path component (the last one against the
    /// file name, the rest against directory names). A component that starts
    /// with `**` takes the rest of the pattern, which is matched with
    /// `WM_PATHNAME` against the rest of the path.
    pub(super) fn matches_generated(&self, relative: &Path) -> bool {
        let path = path_to_bytes(relative);
        if path.is_empty() {
            return false;
        }
        let mut pattern = self.pattern.as_slice();
        let mut path = &*path;
        while !pattern.is_empty() {
            let component_len = pattern
                .iter()
                .position(|byte| *byte == b'/')
                .unwrap_or(pattern.len());
            if pattern.starts_with(b"**") {
                return wildmatch(pattern, path, self.flags | WM_PATHNAME) == WM_MATCH;
            }
            let component = &pattern[..component_len];
            let is_leaf = component_len == pattern.len();
            let path_len = path.iter().position(|byte| *byte == b'/');
            if is_leaf != path_len.is_none()
                || wildmatch(
                    component,
                    &path[..path_len.unwrap_or(path.len())],
                    self.flags,
                ) != WM_MATCH
            {
                return false;
            }
            let Some(path_len) = path_len else {
                return true;
            };
            pattern = &pattern[(component_len + 1).min(pattern.len())..];
            path = &path[path_len + 1..];
        }
        false
    }

    /// Whether the `match` / `imatch` term accepts `candidate`: the base name
    /// without `WM_PATHNAME`, or the whole relative name with it.
    pub(crate) fn matches_term(&self, candidate: &Path, wholename: bool) -> bool {
        let flags = if wholename {
            self.flags | WM_PATHNAME
        } else {
            self.flags
        };
        wildmatch(&self.pattern, &path_to_bytes(candidate), flags) == WM_MATCH
    }
}

fn wildmatch(pattern: &[u8], text: &[u8], flags: u8) -> i8 {
    dowild(pattern, 0, text, 0, flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: GlobOptions = GlobOptions {
        noescape: false,
        include_dotfiles: false,
        case_sensitive: true,
    };
    const ANY: u8 = 0;

    fn wm(pattern: &str, text: &str, flags: u8) -> bool {
        wildmatch(pattern.as_bytes(), text.as_bytes(), flags) == WM_MATCH
    }

    fn generated_with(options: GlobOptions, pattern: &str, path: &str) -> bool {
        GlobMatcher::new(pattern, options).matches_generated(Path::new(path))
    }

    fn generated(pattern: &str, path: &str) -> bool {
        generated_with(DEFAULT, pattern, path)
    }

    fn term(pattern: &str, path: &str, wholename: bool) -> bool {
        GlobMatcher::new(pattern, DEFAULT).matches_term(Path::new(path), wholename)
    }

    /// Vectors from git's t3070-wildmatch, run without and with `WM_PATHNAME`.
    #[test]
    fn git_t3070_vectors() {
        // (text, pattern, without WM_PATHNAME, with WM_PATHNAME)
        for (text, pattern, plain, pathname) in [
            ("foo", "foo", true, true),
            ("foo", "bar", false, false),
            ("", "", true, true),
            ("foo", "???", true, true),
            ("foo", "??", false, false),
            ("foo", "*", true, true),
            ("foo", "f*", true, true),
            ("foo", "*f", false, false),
            ("foo", "*foo*", true, true),
            ("foobar", "*ob*a*r*", true, true),
            ("aaaaaaabababab", "*ab", true, true),
            ("foo*", "foo\\*", true, true),
            ("foobar", "foo\\*bar", false, false),
            ("f\\oo", "f\\\\oo", true, true),
            ("ball", "*[al]?", true, true),
            ("ten", "[ten]", false, false),
            ("ten", "**[!te]", true, false),
            ("ten", "**[!ten]", false, false),
            ("ten", "t[a-g]n", true, true),
            ("ten", "t[!a-g]n", false, false),
            ("ton", "t[!a-g]n", true, true),
            ("ton", "t[^a-g]n", true, true),
            ("a]b", "a[]]b", true, true),
            ("a-b", "a[]-]b", true, true),
            ("a]b", "a[]-]b", true, true),
            ("aab", "a[]-]b", false, false),
            ("aab", "a[]a-]b", true, true),
            ("]", "]", true, true),
            ("foo/baz/bar", "foo*bar", true, false),
            ("foo/baz/bar", "foo**bar", true, false),
            ("foo/bar", "foo?bar", true, false),
            ("foo/bar", "foo[/]bar", true, false),
            ("foo/bar", "foo[^a-z]bar", true, false),
            ("foo/bar", "foo/bar", true, true),
            ("foo/bar", "foo/*", true, true),
            ("foo/bba/arr", "foo/*", true, false),
            ("foo/bba/arr", "foo/**", true, true),
            ("foo/bba/arr", "foo*", true, false),
            ("foo/bba/arr", "foo**", true, false),
            ("foo/bba/arr", "foo/*arr", true, false),
            ("foo/bba/arr", "foo/**arr", true, false),
            ("foo/bba/arr", "foo/*z", false, false),
            ("foo/baz/bar", "foo/**/bar", true, true),
            ("foo/b/a/z/bar", "foo/**/bar", true, true),
            ("foo/bar", "foo/**/bar", false, true),
            ("foo/bar", "foo/**/**/bar", false, true),
            ("foo/b/a/z/bar", "foo/**/**/bar", true, true),
            ("foo/bar", "foo?bar", true, false),
            ("-", "[[-]", true, true),
            ("-", "[,-.]", true, true),
            ("a1B", "[[:alpha:]][[:digit:]][[:upper:]]", true, true),
            ("a", "[[:digit:][:upper:][:space:]]", false, false),
            ("A", "[[:digit:][:upper:][:space:]]", true, true),
            ("1", "[[:digit:][:upper:][:space:]]", true, true),
            ("a b", "a[[:space:]]b", true, true),
            ("]", "[[:digit:]-z]", false, false),
            ("-", "[[:digit:]-z]", true, true),
            ("a", "[[:foo:]]", false, false),
        ] {
            assert_eq!(wm(pattern, text, ANY), plain, "{pattern:?} vs {text:?}");
            assert_eq!(
                wm(pattern, text, WM_PATHNAME),
                pathname,
                "{pattern:?} vs {text:?} (WM_PATHNAME)"
            );
        }
    }

    #[test]
    fn double_star_is_a_whole_component_under_pathname_only() {
        assert!(!wm("x/a**b", "x/ab", WM_PATHNAME));
        assert!(!wm("foo**bar", "foobazbar", WM_PATHNAME));
        assert!(wm("x/a**b", "x/ab", ANY));
        assert!(wm("a**b", "a/x/b", ANY));
    }

    #[test]
    fn case_folding_lowers_text_and_unescaped_pattern_bytes_only() {
        assert!(wm("READ*.MD", "readme.md", WM_CASEFOLD));
        assert!(!wm("READ*.MD", "readme.md", ANY));
        assert!(wm("[a-c]x", "Bx", WM_CASEFOLD));
        assert!(wm("[[:upper:]]", "a", WM_CASEFOLD));
        // Bracket literals and escaped bytes keep their case, as upstream.
        assert!(!wm("[A]x", "ax", WM_CASEFOLD));
        assert!(!wm("\\Ax", "ax", WM_CASEFOLD));
        assert!(!wm("\u{c9}", "\u{e9}", WM_CASEFOLD));
    }

    #[test]
    fn noescape_reads_a_backslash_outside_brackets_literally() {
        assert!(wm("a\\*b", "a*b", ANY));
        assert!(!wm("a\\*b", "axb", ANY));
        assert!(wm("a\\*b", "a\\xb", WM_NOESCAPE));
        assert!(!wm("a\\*b", "a*b", WM_NOESCAPE));
        // Brackets still treat a backslash as an escape.
        assert!(wm("[\\]]", "]", WM_NOESCAPE));
    }

    #[test]
    fn a_period_is_only_checked_where_the_pattern_reaches_a_star() {
        // (pattern, text, matches with WM_PERIOD)
        for (pattern, text, expected) in [
            ("*", ".hidden", false),
            (".*", ".hidden", true),
            ("\\.h*", ".hidden", true),
            ("?hidden", ".hidden", true),
            ("[.]hidden", ".hidden", true),
            ("[!a]x", ".x", true),
            ("??", ".x", true),
            ("?a*", ".ab", true),
            ("?*", ".ab", false),
            ("*", "a.b", true),
        ] {
            assert_eq!(
                wm(pattern, text, WM_PERIOD),
                expected,
                "{pattern:?} vs {text:?}"
            );
        }
    }

    #[test]
    fn a_period_after_a_slash_needs_a_literal_period_under_pathname() {
        let flags = WM_PERIOD | WM_PATHNAME;
        for (pattern, text, expected) in [
            ("a/?x", "a/.x", false),
            ("a/*", "a/.x", false),
            ("a/.x", "a/.x", true),
            ("a/\\.h*", "a/.hidden", false),
            // The `*/` shortcut consumes the slash without either check.
            ("*/.x", ".config/.x", true),
            ("*/x", ".config/x", true),
            ("*/*", "a/.x", true),
            ("*", ".gitignore", false),
            ("**", "a/.gitignore", true),
            ("**", ".gitignore", false),
            ("src/**", "src/pkg/.eslintrc", true),
            ("src/**", "src/.eslintrc", false),
            (
                "**/.eslintrc.js",
                "packages/x/.storybook/.eslintrc.js",
                true,
            ),
            ("**/.eslintrc.js", ".storybook/.eslintrc.js", false),
            ("a/**/.x", "a/c/.b/.x", true),
        ] {
            assert_eq!(
                wm(pattern, text, flags),
                expected,
                "{pattern:?} vs {text:?}"
            );
        }
    }

    #[test]
    fn failing_matches_with_many_stars_are_cut_short_by_the_abort_codes() {
        let started = std::time::Instant::now();
        assert!(!wm(&("*a".repeat(30) + "b"), &"a".repeat(60), ANY));
        assert!(!wm(&("*a".repeat(30) + "b"), &"a".repeat(60), WM_PATHNAME));
        let nested = vec!["a".repeat(20); 6].join("/");
        assert!(!wm(
            &("**/".to_owned() + &"*a".repeat(9) + "b"),
            &nested,
            WM_PATHNAME
        ));
        let lib = format!("src/{}", vec!["lib"; 30].join("/"));
        assert!(!wm("src/**/lib/**/zz", &lib, WM_PATHNAME));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn generator_matches_ordinary_components_one_at_a_time() {
        assert!(generated("*.rs", "top.rs"));
        assert!(!generated("*.rs", "a/top.rs"));
        assert!(generated("a/*.rs", "a/mid.rs"));
        assert!(!generated("a/*.rs", "a/b/deep.rs"));
        assert!(!generated("a", "a/b"));
        assert!(!generated("a/", "a/b"));
        assert!(!generated("a/b", "a"));
        // `\/` does not hide a slash from the pattern split.
        assert!(!generated("a\\/b", "a/b"));
        // Brackets never match a slash.
        assert!(!generated("[a/]x", "ax/"));
    }

    #[test]
    fn generator_hands_a_double_star_component_the_rest_of_the_pattern() {
        assert!(generated("**/*.rs", "top.rs"));
        assert!(generated("**/*.rs", "a/b/deep.rs"));
        assert!(generated("src/**", "src/a/b"));
        assert!(!generated("src/**", "src"));
        assert!(generated("a/**/b", "a/b"));
        assert!(generated("***/x", "x"));
        assert!(generated("***/x", "a/b/x"));
        // The rest of the pattern is matched under WM_PATHNAME, so `**` that
        // is not a whole component is malformed.
        assert!(!generated("**.c", "x.c"));
        assert!(!generated("**foo/x", "foo/x"));
    }

    #[test]
    fn generator_dotfile_rule_follows_the_period_handling_of_each_matching_mode() {
        assert!(!generated("*", ".hidden"));
        assert!(generated("?hidden", ".hidden"));
        assert!(generated("[.]hidden", ".hidden"));
        assert!(!generated(".config/*", ".config/.local"));
        assert!(generated(".config/*", ".config/shared"));
        assert!(!generated("*/.x", ".config/.x"));
        assert!(generated(".config/.x", ".config/.x"));
        assert!(generated("src/**", "src/pkg/.eslintrc"));
        assert!(generated(
            "**/.eslintrc.js",
            "packages/x/.storybook/.eslintrc.js"
        ));
        assert!(!generated("**/config", ".git/config"));

        let include = GlobOptions {
            include_dotfiles: true,
            ..DEFAULT
        };
        assert!(generated_with(include, "*", ".hidden"));
        assert!(generated_with(include, "**/config", "a/.git/config"));
    }

    #[test]
    fn generator_options_map_to_wildmatch_flags() {
        let insensitive = GlobOptions {
            case_sensitive: false,
            ..DEFAULT
        };
        assert!(generated_with(insensitive, "Src/*.RS", "src/main.rs"));
        assert!(generated_with(insensitive, "**/*.RS", "a/main.rs"));
        assert!(!generated("Src/*.RS", "src/main.rs"));

        // On Windows the backslash in the path is a separator.
        #[cfg(unix)]
        {
            let noescape = GlobOptions {
                noescape: true,
                ..DEFAULT
            };
            assert!(generated_with(noescape, "a\\b", "a\\b"));
            assert!(!generated("a\\b", "a\\b"));
        }
    }

    #[test]
    fn match_term_uses_pathname_only_for_the_whole_name() {
        assert!(term("*.c", "x.c", false));
        // Without WM_PATHNAME `**` is `*`, so the slash must still match.
        assert!(!term("**/*.c", "x.c", false));
        assert!(term("**/*.c", "x.c", true));
        assert!(term("a*c", "a/b/c", false));
        assert!(!term("a*c", "a/b/c", true));
        assert!(term("a/**/c", "a/b/c", true));
        assert!(term("a//b", "a/b", true));
        assert!(!term("a/b", "a//b", true));
        // The `*/` shortcut and the `\.` form behave as in upstream.
        assert!(term("*/.x", ".config/.x", true));
        assert!(!term("a/\\.h*", "a/.hidden", true));
        assert!(!term("x/a**b", "x/ab", true));
    }

    #[cfg(unix)]
    #[test]
    fn paths_are_matched_as_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let name = Path::new(OsStr::from_bytes(b"caf\xe9.txt"));
        assert!(GlobMatcher::new("caf?.txt", DEFAULT).matches_generated(name));
        assert!(!GlobMatcher::new("cafe*", DEFAULT).matches_generated(name));
    }
}

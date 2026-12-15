//! Python behaviour that other programs or the owner's data depend on: the text `json.dumps` writes, Python's number
//! and value formatting, timestamps, `string.Template`, `shlex`, `fnmatch`, `Path.resolve(strict=False)`, Python's
//! whitespace and line breaks, the `urllib.parse` functions in use, `shutil.which`, `getpass.getuser` and
//! `tempfile.mkstemp`/`mkdtemp`. Each function says which Python call it stands for; the tests hold values taken from
//! CPython 3.12.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local, NaiveDateTime, Utc};
use serde_json::Value;

/// The process environment, or a test's, as code that reads it takes it.
pub(crate) type Env = BTreeMap<String, String>;

pub(crate) fn process_env() -> Env {
    std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .collect()
}

// ---------------------------------------------------------------------------------------------------------------
// Time

/// `datetime.isoformat(timespec="seconds")` of a UTC time: `2026-12-11T10:00:00+00:00`, every `*_at` value.
pub(crate) fn iso_utc(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

pub(crate) fn now_iso() -> String {
    iso_utc(Utc::now())
}

/// `strftime("%Y-%m-%dT%H:%M:%SZ")`, the form of `issues.since:*`.
pub(crate) fn iso_z(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// `str(time.time_ns())`, the form of `active:*`.
pub(crate) fn time_ns() -> String {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    since.as_nanos().to_string()
}

/// `date.today().isoformat()`, in local time.
pub(crate) fn today_local() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

/// `datetime.fromisoformat` for the one form the desk writes and reads back (`+00:00`).
pub(crate) fn parse_iso(text: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S+00:00")
        .ok()
        .map(|naive| naive.and_utc())
}

// ---------------------------------------------------------------------------------------------------------------
// Numbers and values

/// `repr(float)`: the shortest digits that read back as the same float, in fixed notation from 1e-4 up to 1e16 and
/// with an exponent outside it.
pub(crate) fn py_float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let (negative, digits, exp) = shortest_digits(x);
    let sign = if negative { "-" } else { "" };
    if !(-4..16).contains(&exp) {
        let mantissa = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        return format!("{sign}{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    let decpt = exp + 1;
    let body = if decpt <= 0 {
        format!("0.{}{}", "0".repeat((-decpt) as usize), digits)
    } else if decpt as usize >= digits.len() {
        format!("{}{}.0", digits, "0".repeat(decpt as usize - digits.len()))
    } else {
        format!("{}.{}", &digits[..decpt as usize], &digits[decpt as usize..])
    };
    format!("{sign}{body}")
}

/// Sign, significant digits and decimal exponent of the shortest representation (`d.ddd × 10^exp`).
fn shortest_digits(x: f64) -> (bool, String, i32) {
    split_exp(&format!("{:e}", x))
}

fn split_exp(text: &str) -> (bool, String, i32) {
    let (mantissa, exp) = text.split_once('e').expect("exponent form");
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    (negative, digits, exp.parse().expect("exponent"))
}

/// `round(x)`: halves go to the even neighbour.
pub(crate) fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

/// `round(x, n)` for `n >= 0`: the float nearest to `x` correctly rounded to `n` decimals.
pub(crate) fn py_round_ndigits(x: f64, n: usize) -> f64 {
    py_fixed(x, n).parse().expect("a formatted float reads back")
}

/// `f"{x:.{n}f}"`.
pub(crate) fn py_fixed(x: f64, n: usize) -> String {
    format!("{:.*}", n, x)
}

/// `f"{x:g}"`: six significant digits, trailing zeros and point removed, an exponent below 1e-4 or from 1e6.
pub(crate) fn py_format_g(x: f64) -> String {
    if x == 0.0 {
        return if x.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    if !x.is_finite() {
        return py_float_repr(x);
    }
    let (negative, digits, exp) = split_exp(&format!("{:.5e}", x));
    let sign = if negative { "-" } else { "" };
    if (-4..6).contains(&exp) {
        let fixed = format!("{:.*}", (5 - exp) as usize, x.abs());
        let trimmed = if fixed.contains('.') {
            fixed.trim_end_matches('0').trim_end_matches('.')
        } else {
            &fixed
        };
        return format!("{sign}{trimmed}");
    }
    let digits = digits.trim_end_matches('0');
    let mantissa = if digits.len() > 1 {
        format!("{}.{}", &digits[..1], &digits[1..])
    } else {
        digits.to_string()
    };
    format!("{sign}{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
}

fn number_repr(n: &serde_json::Number) -> String {
    match n.as_f64() {
        Some(f) if !(n.is_i64() || n.is_u64()) => py_float_repr(f),
        _ => n.to_string(),
    }
}

/// `repr()` of a JSON value as Python holds it: `None`, `True`, `False`, numbers, quoted strings, lists, dicts.
pub(crate) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => number_repr(n),
        Value::String(s) => py_repr_str(s),
        Value::Array(items) => format!("[{}]", items.iter().map(py_repr).collect::<Vec<_>>().join(", ")),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Python's truth value of a JSON value: `None`, `False`, zero and empty strings, lists and dicts are false.
pub(crate) fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// `type(value).__name__` of a JSON value as Python holds it.
pub(crate) fn py_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

/// `str()` of a JSON value: a string is itself, anything else its `repr`.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// `repr(str)`: single quotes unless the text has a single quote and no double quote.
pub(crate) fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if !is_printable(c) => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `str.isprintable()` for one character: false for control characters, separators other than the space, format
/// characters, private use and the noncharacters. Unassigned code points need Python's Unicode tables and are
/// treated as printable: a known limit, for characters no configuration value or message is expected to hold.
fn is_printable(c: char) -> bool {
    let code = c as u32;
    !matches!(code,
        0x00..=0x1f | 0x7f..=0xa0 | 0xad
        | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x1680 | 0x180e
        | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x2064 | 0x2066..=0x206f | 0x3000
        | 0xd800..=0xf8ff | 0xfdd0..=0xfdef | 0xfeff | 0xfff9..=0xfffb | 0xfffe | 0xffff
        | 0x110bd | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0001 | 0xe0020..=0xe007f
        | 0xf0000..=0x10ffff)
}

// ---------------------------------------------------------------------------------------------------------------
// JSON text

/// `json.dumps(value, indent=indent, ensure_ascii=ensure_ascii, sort_keys=sort_keys)` with the default separators:
/// `", "` between items without an indent and `","` with one, `": "` after keys.
pub(crate) fn py_dumps(value: &Value, indent: Option<usize>, ensure_ascii: bool, sort_keys: bool) -> String {
    let mut out = String::new();
    dump_into(&mut out, value, indent, ensure_ascii, sort_keys, 0);
    out
}

fn dump_into(out: &mut String, value: &Value, indent: Option<usize>, ascii: bool, sort: bool, level: usize) {
    let newline = |out: &mut String, level: usize| {
        if let Some(width) = indent {
            out.push('\n');
            out.push_str(&" ".repeat(width * level));
        }
    };
    let item_sep = if indent.is_some() { "," } else { ", " };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match n.as_f64() {
            Some(f) if !(n.is_i64() || n.is_u64()) && f.is_nan() => out.push_str("NaN"),
            Some(f) if !(n.is_i64() || n.is_u64()) && f.is_infinite() => {
                out.push_str(if f > 0.0 { "Infinity" } else { "-Infinity" })
            }
            _ => out.push_str(&number_repr(n)),
        },
        Value::String(s) => dump_str(out, s, ascii),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                newline(out, level + 1);
                dump_into(out, item, indent, ascii, sort, level + 1);
            }
            newline(out, level);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            if sort {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            out.push('{');
            for (i, (key, item)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(item_sep);
                }
                newline(out, level + 1);
                dump_str(out, key, ascii);
                out.push_str(": ");
                dump_into(out, item, indent, ascii, sort, level + 1);
            }
            newline(out, level);
            out.push('}');
        }
    }
}

/// `json.loads(text)` for JSON the Python build wrote, or that Claude Code (Node) writes. Both write a string cut in
/// the middle of a surrogate pair with a lone surrogate escape (`"\ud83d"`), which Python reads and a Rust string
/// cannot hold: each one becomes U+FFFD, which `py_dumps` writes back as `\ufffd`, text Python reads too. Any other
/// error is serde_json's, at the same place in the text: the replacement has the escape's length.
pub(crate) fn py_loads(text: &str) -> serde_json::Result<Value> {
    serde_json::from_str(text).or_else(|e| match lone_surrogates_replaced(text) {
        Some(replaced) => serde_json::from_str(&replaced).map_err(|_| e),
        None => Err(e),
    })
}

/// The text with each `\uXXXX` escape of a surrogate that is not half of a pair written `\ufffd`; None when it has
/// none. A backslash only appears in valid JSON inside a string, so escapes are found without tracking strings.
fn lone_surrogates_replaced(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let unit = |at: usize| {
        let escape = bytes.get(at..at + 6)?;
        let hex = std::str::from_utf8(&escape[2..]).ok()?;
        (escape.starts_with(b"\\u") && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| u16::from_str_radix(hex, 16).ok())
            .flatten()
    };
    let (mut out, mut copied, mut at) = (String::new(), 0, 0);
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        match unit(at) {
            Some(0xD800..=0xDBFF) if matches!(unit(at + 6), Some(0xDC00..=0xDFFF)) => at += 12,
            Some(0xD800..=0xDFFF) => {
                out.push_str(&text[copied..at]);
                out.push_str("\\ufffd");
                at += 6;
                copied = at;
            }
            // `\\`, `\"` and the others: the escaped character is never the start of another escape.
            _ => at += 2,
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(out)
}

fn dump_str(out: &mut String, s: &str, ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ascii && !(' '..='~').contains(&c) => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---------------------------------------------------------------------------------------------------------------
// string.Template

#[derive(Debug, PartialEq)]
pub(crate) enum TemplateError {
    /// A placeholder with no value: Python's `KeyError`, whose text is the quoted name.
    Missing(String),
    /// A `$` that starts no placeholder: Python's `ValueError`.
    Invalid { line: usize, col: usize },
}

impl std::fmt::Display for TemplateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TemplateError::Missing(name) => write!(f, "{}", py_repr_str(name)),
            TemplateError::Invalid { line, col } => {
                write!(f, "Invalid placeholder in string: line {line}, col {col}")
            }
        }
    }
}

fn template_name(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    if bytes.first().is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_') {
        bytes
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count()
    } else {
        0
    }
}

/// `string.Template(text).substitute(values)`: `$$`, `$name` and `${name}`, names of ASCII letters, digits and `_`.
pub(crate) fn template_substitute(text: &str, value: impl Fn(&str) -> Option<String>) -> Result<String, TemplateError> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let consumed;
        if after.starts_with('$') {
            out.push('$');
            consumed = 1;
        } else if template_name(after) > 0 {
            let len = template_name(after);
            let name = &after[..len];
            out.push_str(&value(name).ok_or_else(|| TemplateError::Missing(name.to_string()))?);
            consumed = len;
        } else if let Some(braced) = after.strip_prefix('{')
            && template_name(braced) > 0
            && braced[template_name(braced)..].starts_with('}')
        {
            let len = template_name(braced);
            let name = &braced[..len];
            out.push_str(&value(name).ok_or_else(|| TemplateError::Missing(name.to_string()))?);
            consumed = len + 2;
        } else {
            // Python reports the position just after the `$`.
            let upto = &text[..text.len() - after.len()];
            let lines = py_splitlines(upto, true);
            let chars = upto.chars().count();
            let (line, col) = match lines.split_last() {
                None => (1, 1),
                Some((_, before)) => (
                    lines.len(),
                    chars - before.iter().map(|l| l.chars().count()).sum::<usize>(),
                ),
            };
            return Err(TemplateError::Invalid { line, col });
        }
        rest = &after[consumed..];
    }
    out.push_str(rest);
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------
// shlex

/// `shlex.split(text)` in POSIX mode, without comments. Every failure (an open quote, a final backslash) is one
/// error, since the one caller treats them alike.
pub(crate) fn shlex_split(text: &str) -> Result<Vec<String>, ()> {
    let mut tokens = Vec::new();
    let mut token = String::new();
    let mut in_token = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                if in_token {
                    tokens.push(std::mem::take(&mut token));
                    in_token = false;
                }
            }
            '\\' => {
                token.push(chars.next().ok_or(())?);
                in_token = true;
            }
            '\'' => {
                in_token = true;
                loop {
                    match chars.next().ok_or(())? {
                        '\'' => break,
                        other => token.push(other),
                    }
                }
            }
            '"' => {
                in_token = true;
                loop {
                    match chars.next().ok_or(())? {
                        '"' => break,
                        '\\' => match chars.next().ok_or(())? {
                            escaped @ ('"' | '\\') => token.push(escaped),
                            other => {
                                token.push('\\');
                                token.push(other);
                            }
                        },
                        other => token.push(other),
                    }
                }
            }
            other => {
                token.push(other);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(token);
    }
    Ok(tokens)
}

/// `shlex.quote(text)`.
pub(crate) fn shlex_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".into();
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if text.chars().all(safe) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

// ---------------------------------------------------------------------------------------------------------------
// fnmatch

/// `fnmatch.translate(pattern)` (CPython 3.12), written for the `regex` crate: the same `(?s:...)` form, with `[`
/// escaped inside sets, where the crate would read a nested class.
fn fnmatch_translate(pattern: &str) -> String {
    let pat: Vec<char> = pattern.chars().collect();
    let n = pat.len();
    let mut res = String::new();
    let mut i = 0;
    let mut last_star = false;
    while i < n {
        let c = pat[i];
        i += 1;
        if c == '*' {
            if !last_star {
                res.push_str(".*");
            }
            last_star = true;
            continue;
        }
        last_star = false;
        if c == '?' {
            res.push('.');
        } else if c == '[' {
            let mut j = i;
            if j < n && pat[j] == '!' {
                j += 1;
            }
            if j < n && pat[j] == ']' {
                j += 1;
            }
            while j < n && pat[j] != ']' {
                j += 1;
            }
            if j >= n {
                res.push_str("\\[");
                continue;
            }
            let raw: String = pat[i..j].iter().collect();
            let mut stuff = if !raw.contains('-') {
                raw.replace('\\', "\\\\")
            } else {
                let mut chunks: Vec<String> = Vec::new();
                let mut start = i;
                let mut k = if pat[i] == '!' { i + 2 } else { i + 1 };
                while let Some(found) = (k..j).find(|&x| pat[x] == '-') {
                    chunks.push(pat[start..found].iter().collect());
                    start = found + 1;
                    k = found + 3;
                }
                let chunk: String = pat[start..j].iter().collect();
                if !chunk.is_empty() {
                    chunks.push(chunk);
                } else if let Some(last) = chunks.last_mut() {
                    last.push('-');
                }
                // Remove empty ranges: invalid in a regex.
                let mut k = chunks.len().saturating_sub(1);
                while k > 0 {
                    let prev_last = chunks[k - 1].chars().last();
                    let next_first = chunks[k].chars().next();
                    if let (Some(a), Some(b)) = (prev_last, next_first)
                        && a > b
                    {
                        let mut merged: String =
                            chunks[k - 1].chars().take(chunks[k - 1].chars().count() - 1).collect();
                        merged.extend(chunks[k].chars().skip(1));
                        chunks[k - 1] = merged;
                        chunks.remove(k);
                    }
                    k -= 1;
                }
                chunks
                    .iter()
                    .map(|s| s.replace('\\', "\\\\").replace('-', "\\-"))
                    .collect::<Vec<_>>()
                    .join("-")
            };
            i = j + 1;
            if stuff.is_empty() {
                res.push_str("(?!)");
            } else if stuff == "!" {
                res.push('.');
            } else {
                if let Some(rest) = stuff.strip_prefix('!') {
                    stuff = format!("^{rest}");
                } else if stuff.starts_with('^') || stuff.starts_with('[') {
                    stuff = format!("\\{stuff}");
                }
                // Python escapes `&`, `~` and `|`; the `regex` crate also needs `[` escaped.
                let mut set = String::new();
                let mut escaped = false;
                for ch in stuff.chars() {
                    if !escaped && matches!(ch, '&' | '~' | '|' | '[') {
                        set.push('\\');
                    }
                    escaped = !escaped && ch == '\\';
                    set.push(ch);
                }
                res.push('[');
                res.push_str(&set);
                res.push(']');
            }
        } else {
            res.push_str(&regex::escape(&c.to_string()));
        }
    }
    format!("(?s:{res})\\z")
}

/// `fnmatch.fnmatchcase(name, pattern)`.
pub(crate) fn fnmatchcase(name: &str, pattern: &str) -> bool {
    regex::Regex::new(&format!("^{}", fnmatch_translate(pattern))).is_ok_and(|re| re.is_match(name))
}

// ---------------------------------------------------------------------------------------------------------------
// Text

/// `str.isspace()` for one character: Rust's whitespace plus the four separators `\x1c`-`\x1f`.
pub(crate) fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// `str.strip()`.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

/// `str.split()`.
pub(crate) fn py_split(text: &str) -> Vec<&str> {
    text.split(is_py_space).filter(|part| !part.is_empty()).collect()
}

fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// `str.splitlines(keepends)`: `\r\n` is one break.
pub(crate) fn py_splitlines(text: &str, keepends: bool) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut iter = text.char_indices().peekable();
    while let Some((at, c)) = iter.next() {
        if !is_line_break(c) {
            continue;
        }
        let mut end = at + c.len_utf8();
        if c == '\r'
            && let Some(&(_, '\n')) = iter.peek()
        {
            iter.next();
            end += 1;
        }
        lines.push(&text[start..if keepends { end } else { at }]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Python's universal newlines on reading: `\r\n` and a lone `\r` become `\n`.
pub(crate) fn py_newlines(text: String) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    }
}

/// The entries `folder.rglob("*")` lists: everything below the folder, hidden names too, without following links to
/// folders; a folder that cannot be listed is skipped. In no set order: callers sort, or do not depend on it.
pub(crate) fn rglob(folder: &Path) -> Vec<PathBuf> {
    fn below(folder: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(folder) else { return };
        for entry in entries.flatten() {
            found.push(entry.path());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                below(&entry.path(), found);
            }
        }
    }
    let mut found = Vec::new();
    below(folder, &mut found);
    found
}

/// `path.read_text()`: UTF-8, with universal newlines; bytes that are not UTF-8 are an error.
pub(crate) fn read_text(path: &Path) -> io::Result<String> {
    fs::read_to_string(path).map(py_newlines)
}

/// `path.read_text(errors="replace")`: as `read_text`, with U+FFFD for bytes that are not UTF-8.
pub(crate) fn read_text_replace(path: &Path) -> io::Result<String> {
    fs::read(path).map(|bytes| py_newlines(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The lines of a file as Python reads them in text mode with `errors="replace"`: a line ends at `\n`, `\r\n` or a
/// lone `\r`, and bytes that are not UTF-8 become U+FFFD. Each line comes without its end.
pub(crate) struct TextLines {
    reader: io::BufReader<File>,
    pending: std::collections::VecDeque<String>,
}

pub(crate) fn text_lines(path: &Path) -> io::Result<TextLines> {
    Ok(TextLines {
        reader: io::BufReader::new(File::open(path)?),
        pending: Default::default(),
    })
}

impl Iterator for TextLines {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<io::Result<String>> {
        use std::io::BufRead;
        loop {
            if let Some(line) = self.pending.pop_front() {
                return Some(Ok(line));
            }
            let mut chunk = Vec::new();
            match self.reader.read_until(b'\n', &mut chunk) {
                Ok(0) => return None,
                Ok(_) => {}
                Err(e) => return Some(Err(e)),
            }
            // `read_until` keeps a `\r\n` in one chunk; a lone `\r` inside it ends a line of its own.
            let ended = chunk.last() == Some(&b'\n');
            if ended {
                chunk.pop();
                if chunk.last() == Some(&b'\r') {
                    chunk.pop();
                }
            }
            let mut pieces: Vec<&[u8]> = chunk.split(|&b| b == b'\r').collect();
            if !ended && pieces.len() > 1 && pieces.last().is_some_and(|p| p.is_empty()) {
                pieces.pop(); // a final lone `\r` ends the last line, and starts none
            }
            self.pending
                .extend(pieces.into_iter().map(|p| String::from_utf8_lossy(p).into_owned()));
        }
    }
}

/// `re.sub(r"\s+", " ", text).strip()[:limit].strip()`: how skills, memory notes and artifacts keep text on one
/// line.
pub(crate) fn one_line(text: &str, limit: usize) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let mut in_space = false;
    for c in text.chars() {
        if is_py_space(c) {
            if !in_space {
                collapsed.push(' ');
            }
            in_space = true;
        } else {
            collapsed.push(c);
            in_space = false;
        }
    }
    py_strip(cut(py_strip(&collapsed), limit)).to_string()
}

/// `text[:n]`: the first `n` characters.
pub(crate) fn cut(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// `text[-n:]`: the last `n` characters, and the whole text for `text[-0:]`.
pub(crate) fn last_chars(text: &str, n: usize) -> &str {
    let count = text.chars().count();
    if n == 0 || count <= n {
        return text;
    }
    let (at, _) = text.char_indices().nth(count - n).expect("within the text");
    &text[at..]
}

// ---------------------------------------------------------------------------------------------------------------
// Paths

/// Whether `text` uses Windows path semantics (`C:\...`, `\\?\...`, UNC `\\...`, or running on Windows).
fn is_windows_path_text(text: &str) -> bool {
    cfg!(windows)
        || crate::platform::is_windows_drive_path(text)
        || text.starts_with(r"\\?\")
        || text.starts_with(r"\\")
}

/// Split a path root and its remaining slash-normalized parts.
fn split_pure_root(text: &str) -> (String, String) {
    let clean = crate::platform::strip_verbatim_str(text);
    let win = is_windows_path_text(&clean);
    let norm = if win { clean.replace('\\', "/") } else { clean };
    if crate::platform::is_windows_drive_path(&norm) {
        let drive = &norm[..2];
        return (format!("{drive}/"), norm[3..].to_string());
    }
    if let Some(rest) = norm.strip_prefix("//").filter(|r| !r.starts_with('/')) {
        return ("//".into(), rest.to_string());
    }
    if let Some(rest) = norm.strip_prefix('/') {
        return ("/".into(), rest.to_string());
    }
    (String::new(), norm)
}

/// `PurePosixPath(text).parts`: the root (`/` or `//`, or `C:/` for Windows drive paths) first when there is one, then
/// each name.
pub(crate) fn py_path_parts(text: &str) -> Vec<String> {
    let (root, rest) = split_pure_root(text);
    let root = (!root.is_empty()).then_some(root);
    root.into_iter()
        .chain(rest.split('/').filter(|p| !p.is_empty() && *p != ".").map(String::from))
        .collect()
}

/// `str(PurePosixPath(text))`: repeated slashes, `.` parts and a trailing slash dropped, a leading `//` or Windows
/// drive root kept, `.` for nothing.
pub(crate) fn py_pure_path(text: &str) -> String {
    let (root, rest) = split_pure_root(text);
    let parts: Vec<&str> = rest
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if root.is_empty() && parts.is_empty() {
        ".".into()
    } else {
        format!("{root}{}", parts.join("/"))
    }
}

/// `str(PurePosixPath(base) / name)` for a plain name.
pub(crate) fn py_path_join(base: &str, name: &str) -> String {
    match py_pure_path(base) {
        base if base == "." => name.to_string(),
        base if base.ends_with('/') => format!("{base}{name}"),
        base => format!("{base}/{name}"),
    }
}

/// `PurePosixPath(text).name`: the last part, `..` included; empty for `/` and `.`.
pub(crate) fn py_path_name(text: &str) -> &str {
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    if is_windows_path_text(text) {
        let rest = if crate::platform::is_windows_drive_path(text) {
            &text[3..]
        } else {
            text
        };
        rest.split(['/', '\\'])
            .rfind(|part| !part.is_empty() && *part != ".")
            .unwrap_or("")
    } else {
        text.split('/')
            .rfind(|part| !part.is_empty() && *part != ".")
            .unwrap_or("")
    }
}

/// `PurePosixPath(text).suffix`: from the name's last `.`, unless it starts or ends the name.
pub(crate) fn py_path_suffix(text: &str) -> &str {
    let name = py_path_name(text);
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => &name[i..],
        _ => "",
    }
}

/// `int(text)` in base 10: surrounding whitespace, a sign, and single underscores between digits. ASCII digits only,
/// where Python also takes other scripts' digits, and only what fits in 64 bits.
pub(crate) fn py_int(text: &str) -> Option<i64> {
    let text = py_strip(text);
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let well_formed = !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c.is_ascii_digit() || c == '_');
    if !well_formed {
        return None;
    }
    // With its sign, so that the most negative number fits as Python reads it.
    let sign = if negative { "-" } else { "" };
    format!("{sign}{}", digits.replace('_', "")).parse().ok()
}

/// `Path(path).resolve(strict=False)` (CPython 3.12's `os.path.realpath`): made absolute against `cwd`, then walked
/// one part at a time, symlinks resolved while the parts exist and `..` applied to the path built so far.
pub(crate) fn resolve_lenient(path: &Path, cwd: &Path) -> PathBuf {
    let raw = crate::platform::strip_verbatim_str(&path.to_string_lossy());
    let base_raw = crate::platform::strip_verbatim_str(&cwd.to_string_lossy());
    let win = is_windows_path_text(&raw) || is_windows_path_text(&base_raw);
    let text = if win { raw.replace('\\', "/") } else { raw };
    let base = if win { base_raw.replace('\\', "/") } else { base_raw };
    let is_abs = text.starts_with('/') || crate::platform::is_windows_drive_path(&text);
    let (resolved, _) = if is_abs {
        join_real("", &text, &mut HashMap::new())
    } else {
        join_real("", &format!("{base}/{text}"), &mut HashMap::new())
    };
    let resolved = if resolved.is_empty() {
        ".".to_string()
    } else if cfg!(windows) && crate::platform::is_windows_drive_path(&resolved) {
        resolved.replace('/', "\\")
    } else {
        resolved
    };
    let out = PathBuf::from(resolved);
    #[cfg(windows)]
    {
        // Match Python's Path.resolve(strict=False) on Windows: expand 8.3 short names (e.g. RUNNER~1) and casing
        // for the deepest existing prefix while preserving non-existent trailing parts.
        let mut existing = out.as_path();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        while !existing.exists() {
            let Some(name) = existing.file_name() else {
                return out;
            };
            let Some(parent) = existing.parent() else {
                return out;
            };
            tail.push(name.to_os_string());
            existing = parent;
        }
        if let Ok(mut real) = crate::platform::canonicalize_clean(existing) {
            for part in tail.into_iter().rev() {
                real.push(part);
            }
            return real;
        }
    }
    out
}

fn join_path(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn split_path(path: &str) -> (String, String) {
    if crate::platform::is_windows_drive_root(path) {
        return (path.to_string(), String::new());
    }
    let cut = path.rfind('/').map(|i| i + 1).unwrap_or(0);
    let (head, tail) = path.split_at(cut);
    if crate::platform::is_windows_drive_root(head) {
        return (head[..3].to_string(), tail.to_string());
    }
    let trimmed = head.trim_end_matches('/');
    let head = if trimmed.is_empty() {
        head.to_string()
    } else {
        trimmed.to_string()
    };
    (head, tail.to_string())
}

fn join_real(start: &str, rest: &str, seen: &mut HashMap<String, Option<String>>) -> (String, bool) {
    let mut path = start.to_string();
    let mut rest = rest.to_string();
    if crate::platform::is_windows_drive_path(&rest) {
        path = format!("{}/", &rest[..2]);
        rest = rest[3..].to_string();
    } else if let Some(stripped) = rest.strip_prefix('/') {
        rest = stripped.to_string();
        path = "/".into();
    }
    while !rest.is_empty() {
        let (name, remaining) = match rest.split_once('/') {
            Some((n, r)) => (n.to_string(), r.to_string()),
            None => (rest.clone(), String::new()),
        };
        rest = remaining;
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            if path.is_empty() {
                path = "..".into();
            } else {
                let (head, tail) = split_path(&path);
                path = head;
                if tail == ".." {
                    path = join_path(&join_path(&path, ".."), "..");
                }
            }
            continue;
        }
        let newpath = join_path(&path, &name);
        let is_link = fs::symlink_metadata(&newpath)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !is_link {
            path = newpath;
            continue;
        }
        if let Some(known) = seen.get(&newpath) {
            match known {
                Some(target) => {
                    path = target.clone();
                    continue;
                }
                None => return (join_path(&newpath, &rest), false),
            }
        }
        seen.insert(newpath.clone(), None);
        let target = fs::read_link(&newpath)
            .map(|t| {
                let s = crate::platform::strip_verbatim_str(&t.to_string_lossy());
                if is_windows_path_text(&s) {
                    s.replace('\\', "/")
                } else {
                    s
                }
            })
            .unwrap_or_default();
        let (resolved, ok) = join_real(&path, &target, seen);
        if !ok {
            return (join_path(&resolved, &rest), false);
        }
        path = resolved;
        seen.insert(newpath, Some(path.clone()));
    }
    (path, true)
}

// ---------------------------------------------------------------------------------------------------------------
// URLs

/// `urllib.parse.quote(text, safe)`: UTF-8, then every byte outside letters, digits, `_.-~` and `safe` as `%XX`.
pub(crate) fn url_quote(text: &str, safe: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let c = byte as char;
        if byte.is_ascii_alphanumeric() || "_.-~".contains(c) || (byte.is_ascii() && safe.contains(c)) {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `urllib.parse.unquote(text)`: `%XX` decoded inside runs of ASCII, each run read as UTF-8 with bad bytes replaced.
pub(crate) fn url_unquote(text: &str) -> String {
    let mut out = String::new();
    let mut run: Vec<u8> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !b.is_ascii() {
            out.push_str(&String::from_utf8_lossy(&run));
            run.clear();
            let c = text[i..].chars().next().expect("a character");
            out.push(c);
            i += c.len_utf8();
            continue;
        }
        if b == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            run.push(h * 16 + l);
            i += 3;
            continue;
        }
        run.push(b);
        i += 1;
    }
    out.push_str(&String::from_utf8_lossy(&run));
    out
}

fn hex_value(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

/// `urllib.parse.parse_qs(query)`: `&`-separated, `+` read as a space, percent-decoded, fields without `=` or with a
/// blank value dropped, a list of values per name.
pub(crate) fn parse_qs(query: &str) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for field in query.split('&') {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let name = url_unquote(&name.replace('+', " "));
        let value = url_unquote(&value.replace('+', " "));
        out.entry(name).or_default().push(value);
    }
    out
}

/// The first value of `name` in a query string, as `parse_qs(query).get(name, [None])[0]`.
pub(crate) fn query_value(query: &str, name: &str) -> Option<String> {
    parse_qs(query)
        .remove(name)
        .and_then(|values| values.into_iter().next())
}

/// `urllib.parse.urlsplit(url)` (CPython 3.12): an error where it raises `ValueError` (unbalanced or invalid
/// brackets, a netloc that NFKC turns into a delimiter). IPv6 literals are checked with Rust's parser.
#[derive(Debug, PartialEq)]
pub(crate) struct UrlParts {
    pub scheme: String,
    pub netloc: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

pub(crate) fn url_split(url: &str) -> Result<UrlParts, String> {
    let url: String = url
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(i) = rest.find(':')
        && i > 0
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest[..i]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        scheme = rest[..i].to_ascii_lowercase();
        rest = &rest[i + 1..];
    }
    let mut netloc = String::new();
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = after[..end].to_string();
        rest = &after[end..];
        if netloc.contains('[') != netloc.contains(']') {
            return Err("Invalid IPv6 URL".into());
        }
        if netloc.contains('[') {
            check_bracketed_netloc(&netloc)?;
        }
    }
    let (rest, fragment) = rest.split_once('#').map_or((rest, ""), |(a, b)| (a, b));
    let (path, query) = rest.split_once('?').map_or((rest, ""), |(a, b)| (a, b));
    check_netloc(&netloc)?;
    Ok(UrlParts {
        scheme,
        netloc,
        path: path.into(),
        query: query.into(),
        fragment: fragment.into(),
    })
}

/// `_check_bracketed_netloc`, for a netloc with brackets anywhere: its host is an IPv6 or IPvFuture address, in
/// brackets with nothing before them and only a port after them, or (brackets in the user part) without brackets.
fn check_bracketed_netloc(netloc: &str) -> Result<(), String> {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, host)| host);
    let host = match host_and_port.split_once('[') {
        Some((before, bracketed)) => {
            let (host, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !before.is_empty() || (!port.is_empty() && !port.starts_with(':')) {
                return Err("Invalid IPv6 URL".into());
            }
            host
        }
        None => host_and_port.split_once(':').map_or(host_and_port, |(host, _)| host),
    };
    let valid = if let Some(future) = host.strip_prefix('v') {
        // `\Av[a-fA-F0-9]+\..+\Z`
        future.split_once('.').is_some_and(|(hex, tail)| {
            !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()) && !tail.is_empty()
        })
    } else {
        // `ipaddress.ip_address`, IPv6 only: an IPv4 address cannot be in brackets. A zone is anything after `%`.
        let (address, zone) = host.split_once('%').map_or((host, None), |(a, z)| (a, Some(z)));
        zone.is_none_or(|z| !z.is_empty() && !z.contains('%')) && address.parse::<std::net::Ipv6Addr>().is_ok()
    };
    if valid {
        Ok(())
    } else {
        Err(format!("Invalid IPv6 URL: {host}"))
    }
}

/// `_checknetloc`: a netloc whose NFKC form has a delimiter its own text did not.
fn check_netloc(netloc: &str) -> Result<(), String> {
    use unicode_normalization::UnicodeNormalization;
    if netloc.is_ascii() {
        return Ok(());
    }
    let n: String = netloc.chars().filter(|c| !"@:#?".contains(*c)).collect();
    let normalized: String = n.nfkc().collect();
    if n != normalized && normalized.contains(['/', '?', '#', '@', ':']) {
        return Err(format!(
            "netloc '{netloc}' contains invalid characters under NFKC normalization"
        ));
    }
    Ok(())
}

impl UrlParts {
    fn host_info(&self) -> (String, Option<String>) {
        let info = self.netloc.rsplit_once('@').map_or(self.netloc.as_str(), |(_, h)| h);
        let (host, port) = match info.split_once('[') {
            Some((_, bracketed)) => {
                let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
                (host, after.split_once(':').map_or("", |(_, p)| p))
            }
            None => info.split_once(':').unwrap_or((info, "")),
        };
        (
            host.to_string(),
            if port.is_empty() { None } else { Some(port.to_string()) },
        )
    }

    /// `.hostname`: lower-cased, without user info, port or brackets; `None` when empty.
    pub fn hostname(&self) -> Option<String> {
        let (host, _) = self.host_info();
        if host.is_empty() {
            return None;
        }
        let (name, zone) = host
            .split_once('%')
            .map_or((host.as_str(), None), |(a, b)| (a, Some(b)));
        Some(match zone {
            Some(zone) => format!("{}%{zone}", name.to_lowercase()),
            None => name.to_lowercase(),
        })
    }

    /// `.port`: `Err` where Python raises `ValueError`.
    pub fn port(&self) -> Result<Option<u16>, String> {
        let (_, port) = self.host_info();
        let Some(port) = port else { return Ok(None) };
        if !port.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!(
                "Port could not be cast to integer value as {}",
                py_repr_str(&port)
            ));
        }
        port.parse::<u32>()
            .ok()
            .filter(|p| *p <= 65535)
            .map(|p| Some(p as u16))
            .ok_or_else(|| "Port out of range 0-65535".into())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// System helpers

fn which_for(name: &str, env: &Env, windows: bool, executable: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    if windows {
        let pathext_raw = crate::platform::env_get_ci(env, "PATHEXT")
            .map(String::as_str)
            .unwrap_or(".COM;.EXE;.BAT;.CMD");
        let exts: Vec<&str> = pathext_raw
            .split(';')
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .collect();
        let has_known_ext = exts
            .iter()
            .any(|ext| name.len() >= ext.len() && name[name.len() - ext.len()..].eq_ignore_ascii_case(ext));
        let probe = |base: &Path| -> Option<PathBuf> {
            if has_known_ext && executable(base) {
                return Some(base.to_path_buf());
            }
            for ext in &exts {
                let mut os = base.as_os_str().to_os_string();
                os.push(ext);
                let candidate = PathBuf::from(os);
                if executable(&candidate) {
                    return Some(candidate);
                }
            }
            if !has_known_ext && executable(base) {
                return Some(base.to_path_buf());
            }
            None
        };
        if name.contains('/') || name.contains('\\') {
            return probe(Path::new(name));
        }
        let path = crate::platform::env_get_ci(env, "PATH").cloned().unwrap_or_default();
        if path.is_empty() {
            return None;
        }
        let mut seen: Vec<String> = Vec::new();
        for raw_dir in path.split(';') {
            let dir = raw_dir.trim_matches('"');
            let key = dir.to_ascii_lowercase();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let base = if dir.is_empty() {
                PathBuf::from(name)
            } else {
                Path::new(dir).join(name)
            };
            if let Some(found) = probe(&base) {
                return Some(found);
            }
        }
        return None;
    }
    if name.contains('/') {
        let p = PathBuf::from(name);
        return executable(&p).then_some(p);
    }
    // Without PATH, Python asks for the system's default (`os.confstr("CS_PATH")`); an empty PATH finds nothing.
    let default = if cfg!(target_os = "macos") {
        "/usr/bin:/bin:/usr/sbin:/sbin"
    } else {
        "/bin:/usr/bin"
    };
    let path = env.get("PATH").cloned().unwrap_or_else(|| default.into());
    if path.is_empty() {
        return None;
    }
    let mut seen = Vec::new();
    for dir in path.split(':') {
        if seen.contains(&dir) {
            continue;
        }
        seen.push(dir);
        let candidate = if dir.is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(dir).join(name)
        };
        if executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// `shutil.which(name)`: a name with a path separator is checked as given; otherwise the first executable file of that
/// name in a folder of `PATH` (resolving `PATHEXT` on Windows).
pub(crate) fn which(name: &str, env: &Env) -> Option<PathBuf> {
    let executable = |p: &Path| {
        #[cfg(unix)]
        {
            fs::metadata(p).is_ok_and(|m| !m.is_dir()) && {
                let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).ok();
                c.is_some_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
            }
        }
        #[cfg(not(unix))]
        {
            fs::metadata(p).is_ok_and(|m| m.is_file())
        }
    };
    which_for(name, env, cfg!(windows), &executable)
}

/// `getpass.getuser()`: `LOGNAME`, `USER`, `LNAME`, `USERNAME`, then the password entry of the user id on Unix.
pub(crate) fn getuser(env: &Env) -> Option<String> {
    for name in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Some(user) = crate::platform::env_get(env, name).filter(|u| !u.is_empty()) {
            return Some(user.clone());
        }
    }
    #[cfg(unix)]
    {
        password_field(|entry| entry.pw_name)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// A text field of the user id's password entry (`pwd.getpwuid(os.getuid())`), None without an entry or a value.
/// Read with `getpwuid_r` into a buffer of its own: `getpwuid`'s static storage is shared with every other thread.
#[cfg(unix)]
pub(crate) fn password_field(field: fn(&libc::passwd) -> *mut libc::c_char) -> Option<String> {
    // SAFETY: sysconf only reads a limit.
    let mut size = match unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) } {
        n if n > 0 => n as usize,
        _ => 1024,
    };
    loop {
        let mut buffer = vec![0 as libc::c_char; size];
        // SAFETY: a passwd is plain data, all zeros a valid value.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is to memory owned here; the entry's strings point into `buffer`, read below while
        // it lives.
        let code = unsafe { libc::getpwuid_r(libc::getuid(), &mut entry, buffer.as_mut_ptr(), size, &mut found) };
        if code == libc::ERANGE && size < 1 << 20 {
            size *= 2;
            continue;
        }
        let text = field(&entry);
        if code != 0 || found.is_null() || text.is_null() {
            return None;
        }
        // SAFETY: getpwuid_r succeeded, so the field is a NUL-terminated string in `buffer`.
        return Some(unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy().into_owned());
    }
}

const NAME_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789_";

fn random_name(prefix: &str, suffix: &str) -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the system's random source");
    let middle: String = bytes
        .iter()
        .map(|b| NAME_CHARS[*b as usize % NAME_CHARS.len()] as char)
        .collect();
    format!("{prefix}{middle}{suffix}")
}

/// `tempfile.mkstemp(dir=dir, prefix=prefix, suffix=suffix)`: a new file, mode 0600, never an existing one.
pub(crate) fn mkstemp(dir: &Path, prefix: &str, suffix: &str) -> io::Result<(File, PathBuf)> {
    for _ in 0..10_000 {
        let path = dir.join(random_name(prefix, suffix));
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create_new(true);
        match crate::platform::open_mkstemp_options(&mut opts).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No usable temporary file name found",
    ))
}

/// A folder from `mkdtemp`, removed with its contents when dropped.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// `tempfile.mkdtemp(prefix=prefix)` in the system's temporary folder: a new folder, mode 0700.
pub(crate) fn mkdtemp(prefix: &str) -> io::Result<TempDir> {
    let base = std::env::temp_dir();
    for _ in 0..10_000 {
        let path = base.join(random_name(prefix, ""));
        // Private from the start, as Python's `os.mkdir(path, 0o700)`: never readable by others, even for a moment.
        match crate::platform::create_private_dir(&path) {
            Ok(()) => return Ok(TempDir { path }),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No usable temporary directory name found",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    // Values taken from CPython 3.12.

    fn sample() -> Value {
        serde_json::from_str(
            r#"{"b": [1, 2.5, null, true, false, "x"], "a": {"ñ": "é\u2028\"\\\n\t\u0001\u007f😀", "e": [], "f": {}},
                "n": 0.1, "m": 1e-05, "l": 1e16, "i": -3}"#,
        )
        .unwrap()
    }

    #[test]
    fn dumps_matches_python_for_each_option() {
        let v = sample();
        assert_eq!(
            py_dumps(&v, None, true, false),
            r#"{"b": [1, 2.5, null, true, false, "x"], "a": {"\u00f1": "\u00e9\u2028\"\\\n\t\u0001\u007f\ud83d\ude00", "e": [], "f": {}}, "n": 0.1, "m": 1e-05, "l": 1e+16, "i": -3}"#
        );
        assert_eq!(
            py_dumps(&v, Some(2), true, false),
            "{\n  \"b\": [\n    1,\n    2.5,\n    null,\n    true,\n    false,\n    \"x\"\n  ],\n  \"a\": {\n    \"\\u00f1\": \"\\u00e9\\u2028\\\"\\\\\\n\\t\\u0001\\u007f\\ud83d\\ude00\",\n    \"e\": [],\n    \"f\": {}\n  },\n  \"n\": 0.1,\n  \"m\": 1e-05,\n  \"l\": 1e+16,\n  \"i\": -3\n}"
        );
        assert_eq!(
            py_dumps(&v, Some(1), true, false),
            "{\n \"b\": [\n  1,\n  2.5,\n  null,\n  true,\n  false,\n  \"x\"\n ],\n \"a\": {\n  \"\\u00f1\": \"\\u00e9\\u2028\\\"\\\\\\n\\t\\u0001\\u007f\\ud83d\\ude00\",\n  \"e\": [],\n  \"f\": {}\n },\n \"n\": 0.1,\n \"m\": 1e-05,\n \"l\": 1e+16,\n \"i\": -3\n}"
        );
        assert_eq!(
            py_dumps(&v, None, false, false),
            "{\"b\": [1, 2.5, null, true, false, \"x\"], \"a\": {\"\u{f1}\": \"\u{e9}\u{2028}\\\"\\\\\\n\\t\\u0001\u{7f}😀\", \"e\": [], \"f\": {}}, \"n\": 0.1, \"m\": 1e-05, \"l\": 1e+16, \"i\": -3}"
        );
        assert_eq!(
            py_dumps(&v, None, true, true),
            r#"{"a": {"e": [], "f": {}, "\u00f1": "\u00e9\u2028\"\\\n\t\u0001\u007f\ud83d\ude00"}, "b": [1, 2.5, null, true, false, "x"], "i": -3, "l": 1e+16, "m": 1e-05, "n": 0.1}"#
        );
        assert_eq!(
            py_dumps(&v, Some(2), false, true),
            "{\n  \"a\": {\n    \"e\": [],\n    \"f\": {},\n    \"\u{f1}\": \"\u{e9}\u{2028}\\\"\\\\\\n\\t\\u0001\u{7f}😀\"\n  },\n  \"b\": [\n    1,\n    2.5,\n    null,\n    true,\n    false,\n    \"x\"\n  ],\n  \"i\": -3,\n  \"l\": 1e+16,\n  \"m\": 1e-05,\n  \"n\": 0.1\n}"
        );
    }

    #[test]
    fn loads_reads_a_lone_surrogate_escape_as_the_replacement_character() {
        // What Python's json.dumps (ensure_ascii) writes for text cut in the middle of an emoji.
        let v =
            py_loads(r#"{"waiting_for": "Claude needs your permission \ud83d", "low": "\udc00x", "a": ["\uDBFF"]}"#)
                .unwrap();
        assert_eq!(
            v,
            json!({"waiting_for": "Claude needs your permission \u{fffd}", "low": "\u{fffd}x", "a": ["\u{fffd}"]})
        );
        // Written back, it is text python-final's json.loads reads.
        assert_eq!(
            py_dumps(&v, None, true, false),
            r#"{"waiting_for": "Claude needs your permission \ufffd", "low": "\ufffdx", "a": ["\ufffd"]}"#
        );
    }

    #[test]
    fn loads_keeps_pairs_and_escaped_backslashes() {
        assert_eq!(py_loads(r#""\ud83d\ude00""#).unwrap(), json!("😀"));
        // A lone one before a pair, and a pair after a lone low one.
        assert_eq!(
            py_loads(r#""\ud83d\ud83d\ude00\ude00""#).unwrap(),
            json!("\u{fffd}😀\u{fffd}")
        );
        // `\\ud83d` is a backslash and the letters, not an escape.
        assert_eq!(py_loads(r#""\\ud83d""#).unwrap(), json!("\\ud83d"));
        assert_eq!(py_loads(r#""\\\ud83d""#).unwrap(), json!("\\\u{fffd}"));
    }

    #[test]
    fn loads_reports_other_errors_as_serde_json_does() {
        for text in [r#"{"a": "\ud83d""#, r#"{"a": 1,}"#, r#""\u12""#, "", r#""\ud83d\u12""#] {
            let ours = py_loads(text).unwrap_err().to_string();
            let theirs = serde_json::from_str::<Value>(text).unwrap_err().to_string();
            if text.contains("\\ud83d") {
                // The surrogate is read; the error is the next one, at the same place in the text.
                assert!(!ours.contains("surrogate"), "{text}: {ours}");
            } else {
                assert_eq!(ours, theirs, "{text}");
            }
        }
    }

    #[test]
    fn dumps_keeps_a_parsed_float_a_float() {
        let v: Value = serde_json::from_str(r#"{"a": 1.0, "b": 1e5, "c": 7}"#).unwrap();
        assert_eq!(py_dumps(&v, None, true, false), r#"{"a": 1.0, "b": 100000.0, "c": 7}"#);
    }

    #[test]
    fn float_repr_matches_python() {
        let cases = [
            (0.1, "0.1"),
            (1e-05, "1e-05"),
            (1e16, "1e+16"),
            (2.5, "2.5"),
            (0.0001, "0.0001"),
            (1e15, "1000000000000000.0"),
            (1.5e16, "1.5e+16"),
            (123456789.123, "123456789.123"),
            (-0.0, "-0.0"),
            (0.0, "0.0"),
            (5e-324, "5e-324"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (100.0, "100.0"),
            (1e22, "1e+22"),
            (0.30000000000000004, "0.30000000000000004"),
        ];
        for (x, want) in cases {
            assert_eq!(py_float_repr(x), want, "{x}");
        }
    }

    #[test]
    fn repr_matches_python() {
        let v = json!(["it's", "say \"hi\"", "both ' and \"", "tab\tnl\n\\", "\u{0}\u{7f}\u{85}\u{a0}é",
                       {"k": 1, "z": [null, true, 2.0]}]);
        assert_eq!(
            py_repr(&v),
            r#"["it's", 'say "hi"', 'both \' and "', 'tab\tnl\n\\', '\x00\x7f\x85\xa0é', {'k': 1, 'z': [None, True, 2.0]}]"#
        );
        assert_eq!(py_str(&json!("plain")), "plain");
        for (value, truth) in [
            (json!(null), false),
            (json!(0), false),
            (json!(0.0), false),
            (json!(""), false),
            (json!([]), false),
            (json!({}), false),
            (json!(false), false),
            (json!(2), true),
            (json!("x"), true),
            (json!([0]), true),
            (json!({"a": null}), true),
            (json!(true), true),
        ] {
            assert_eq!(py_truthy(&value), truth, "{value}");
        }
        assert_eq!(py_str(&json!(3)), "3");
    }

    #[test]
    fn round_matches_python() {
        for (x, want) in [(62.5, 62), (0.5, 0), (1.5, 2), (2.5, 2), (-0.5, 0), (-1.5, -2)] {
            assert_eq!(py_round(x), want, "{x}");
        }
        for (x, n, want) in [
            (0.125, 2, 0.12),
            (0.375, 2, 0.38),
            (2.675, 2, 2.67),
            (1.0049, 3, 1.005),
            (12.3456, 1, 12.3),
            (0.5, 0, 0.0),
        ] {
            assert_eq!(py_round_ndigits(x, n), want, "{x} {n}");
        }
        for (x, want) in [
            (0.125, "0.12"),
            (0.375, "0.38"),
            (2.675, "2.67"),
            (1.005, "1.00"),
            (0.0, "0.00"),
            (1234.5, "1234.50"),
        ] {
            assert_eq!(py_fixed(x, 2), want, "{x}");
        }
    }

    #[test]
    fn format_g_matches_python() {
        let cases = [
            (3.0, "3"),
            (2.5, "2.5"),
            (100.0, "100"),
            (1.23456789, "1.23457"),
            (0.00005, "5e-05"),
            (1e6, "1e+06"),
            (123456.5, "123456"),
            (1234567.0, "1.23457e+06"),
            (0.0001, "0.0001"),
            (1e-5, "1e-05"),
            (999999.5, "1e+06"),
            (0.0, "0"),
        ];
        for (x, want) in cases {
            assert_eq!(py_format_g(x), want, "{x}");
        }
    }

    #[test]
    fn template_matches_python() {
        let values = |name: &str| (name == "x").then(|| "X".to_string());
        assert_eq!(template_substitute("a $x b", values).unwrap(), "a X b");
        assert_eq!(template_substitute("${x}y", values).unwrap(), "Xy");
        assert_eq!(template_substitute("$$", values).unwrap(), "$");
        assert_eq!(
            template_substitute("$y", values),
            Err(TemplateError::Missing("y".into()))
        );
        assert_eq!(TemplateError::Missing("y".into()).to_string(), "'y'");
        let invalid = [
            ("a\n$", 2, 1),
            ("a\n\n$ b", 3, 1),
            ("$1", 1, 1),
            ("line\n x $", 2, 4),
            ("$", 1, 1),
            ("x\r\ny $", 2, 3),
            ("${x", 1, 1),
        ];
        for (text, line, col) in invalid {
            assert_eq!(
                template_substitute(text, values),
                Err(TemplateError::Invalid { line, col }),
                "{text:?}"
            );
        }
        assert_eq!(
            TemplateError::Invalid { line: 2, col: 4 }.to_string(),
            "Invalid placeholder in string: line 2, col 4"
        );
    }

    #[test]
    fn shlex_matches_python() {
        assert_eq!(
            shlex_split("git commit -m 'a b'").unwrap(),
            ["git", "commit", "-m", "a b"]
        );
        assert_eq!(
            shlex_split(r#"echo "a \"b\"" c\ d"#).unwrap(),
            ["echo", "a \"b\"", "c d"]
        );
        assert!(shlex_split("a'b").is_err());
        assert!(shlex_split("unterminated \"x").is_err());
        assert!(shlex_split("trailing\\").is_err());
        assert_eq!(shlex_split("x #y").unwrap(), ["x", "#y"]);
        assert!(shlex_split("").unwrap().is_empty());
        assert_eq!(shlex_split("  a  b  ").unwrap(), ["a", "b"]);
        assert_eq!(shlex_split("a ''").unwrap(), ["a", ""]);
        assert_eq!(shlex_split(r#""a\nb""#).unwrap(), ["a\\nb"]);
        let quotes = [
            ("", "''"),
            ("abc", "abc"),
            ("a b", "'a b'"),
            ("it's", r#"'it'"'"'s'"#),
            ("/usr/bin/python3", "/usr/bin/python3"),
            ("x@y%z+=:,./-_", "x@y%z+=:,./-_"),
            ("ñ", "'ñ'"),
        ];
        for (text, want) in quotes {
            assert_eq!(shlex_quote(text), want);
        }
    }

    #[test]
    fn fnmatch_matches_python() {
        let cases = [
            ("src/a.py", "*.py", true),
            ("a/b/c.tf", "*.tf", true),
            ("infra/x", "infra/*", true),
            ("a.PY", "*.py", false),
            ("x1", "x[0-9]", true),
            ("x!", "x[!a-z]", true),
            ("[", "[", true),
            ("a]", "a]", true),
            ("ab", "a?", true),
            ("a\nb", "a*", true),
            ("b", "[z-a]", false),
            ("[", "[[]", true),
            ("a", "[a[]", true),
            ("x.py.bak", "*.py", false),
        ];
        for (name, pattern, want) in cases {
            assert_eq!(fnmatchcase(name, pattern), want, "{name:?} {pattern:?}");
        }
        assert_eq!(fnmatch_translate("*.py"), "(?s:.*\\.py)\\z");
        assert_eq!(fnmatch_translate("x[!a-z]"), "(?s:x[^a-z])\\z");
    }

    #[test]
    fn text_helpers_match_python() {
        let text = "a\rb\nc\r\nd\u{1c}e\u{85}f\u{2028}g\u{b}h\u{c}i\u{1d}j\u{1e}k\u{1f}l";
        assert_eq!(
            py_splitlines(text, false),
            ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k\u{1f}l"]
        );
        assert_eq!(
            py_split(text),
            ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"]
        );
        assert_eq!(py_splitlines("x\n", false), ["x"]);
        assert!(py_splitlines("", false).is_empty());
        assert_eq!(py_splitlines("\n\n", false), ["", ""]);
        assert_eq!(py_splitlines("a\r\nb", true), ["a\r\n", "b"]);
        assert_eq!(py_strip("  \u{1c}\u{1f} x \t\u{b}\n"), "x");
        assert_eq!(cut("héllo", 2), "hé");
        assert_eq!(cut("hé", 5), "hé");
        assert_eq!(last_chars("héllo", 3), "llo");
        assert_eq!(last_chars("hé", 5), "hé");
        // `text[-0:]` is the whole text.
        assert_eq!(last_chars("hé", 0), "hé");
    }

    #[test]
    fn url_functions_match_python() {
        assert_eq!(url_quote("café menu.md", "/"), "caf%C3%A9%20menu.md");
        assert_eq!(url_quote("a/b c", ""), "a%2Fb%20c");
        assert_eq!(url_quote("~_.-", "/"), "~_.-");
        assert_eq!(url_quote("x+y&z", "/"), "x%2By%26z");
        for (text, want) in [
            ("a%20b", "a b"),
            ("%E2%82%AC", "€"),
            ("%ff", "\u{fffd}"),
            ("a+b", "a+b"),
            ("%zz", "%zz"),
            ("%4", "%4"),
            ("é%C3%A9", "éé"),
        ] {
            assert_eq!(url_unquote(text), want, "{text}");
        }
        let qs = parse_qs("a=1&a=2&b=");
        assert_eq!(qs.len(), 1);
        assert_eq!(qs["a"], ["1", "2"]);
        let qs = parse_qs("x=a+b&y=%2B");
        assert_eq!((qs["x"][0].as_str(), qs["y"][0].as_str()), ("a b", "+"));
        assert_eq!(parse_qs("&&c=3;d=4")["c"], ["3;d=4"]);
        assert_eq!(query_value("token=abc%3D", "token").as_deref(), Some("abc="));
        assert!(parse_qs("k").is_empty());
        assert_eq!(parse_qs("=v")[""], ["v"]);
        let hosts = [
            (
                "https://User@API.Bitbucket.org:443/x",
                Some("api.bitbucket.org"),
                Some(443),
            ),
            ("http://[::1]:8080/", Some("::1"), Some(8080)),
            ("https://example.com", Some("example.com"), None),
            ("nohost", None, None),
            ("https://a.b/c?d#e", Some("a.b"), None),
        ];
        for (url, host, port) in hosts {
            let parts = url_split(url).unwrap();
            assert_eq!(parts.hostname().as_deref(), host, "{url}");
            assert_eq!(parts.port().unwrap(), port, "{url}");
        }
        let parts = url_split("/api/items?token=x#top").unwrap();
        assert_eq!(
            (parts.path.as_str(), parts.query.as_str(), parts.fragment.as_str()),
            ("/api/items", "token=x", "top")
        );
        assert!(url_split("http://[::1/").is_err());
        assert!(url_split("http://h:x/").unwrap().port().is_err());
    }

    #[test]
    fn time_forms_match_python() {
        let t = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 5).unwrap();
        assert_eq!(iso_utc(t), "2026-12-11T10:00:05+00:00");
        assert_eq!(iso_z(t), "2026-12-11T10:00:05Z");
        assert_eq!(parse_iso("2026-12-11T10:00:05+00:00"), Some(t));
        assert_eq!(parse_iso("2026-12-11"), None);
        assert!(time_ns().parse::<u128>().is_ok());
        assert!(parse_iso(&now_iso()).is_some());
        assert_eq!(today_local().len(), 10);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_lenient_walks_missing_parts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir(root.join("work")).unwrap();
        std::os::unix::fs::symlink(root.join("work"), root.join("link")).unwrap();
        assert_eq!(
            resolve_lenient(&root.join("link/missing/x"), &root),
            root.join("work/missing/x")
        );
        assert_eq!(
            resolve_lenient(&root.join("work/missing/../../x"), &root),
            root.join("x")
        );
        assert_eq!(resolve_lenient(Path::new("link/a"), &root), root.join("work/a"));
        assert_eq!(resolve_lenient(Path::new("/"), &root), PathBuf::from("/"));
    }

    #[cfg(unix)]
    #[test]
    fn which_and_getuser_read_the_given_environment() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("tool");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(tmp.path().join("plain"), "").unwrap();
        let env: Env = [("PATH".to_string(), format!("/nonexistent:{}", tmp.path().display()))].into();
        assert_eq!(which("tool", &env), Some(tool.clone()));
        assert_eq!(which("plain", &env), None);
        assert_eq!(which(tool.to_str().unwrap(), &Env::new()), Some(tool));
        let env: Env = [
            ("USER".to_string(), "dev-a".to_string()),
            ("LOGNAME".to_string(), String::new()),
        ]
        .into();
        assert_eq!(getuser(&env).as_deref(), Some("dev-a"));
        // Without them, the name of the user's password entry.
        let id = std::process::Command::new("id").arg("-un").output().unwrap();
        let expected = String::from_utf8(id.stdout).unwrap();
        assert_eq!(getuser(&Env::new()).as_deref(), Some(expected.trim_end()));
        assert_eq!(process_env().get("PATH"), std::env::var("PATH").ok().as_ref());
    }

    #[test]
    fn mkstemp_and_mkdtemp_make_private_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let (_file, path) = mkstemp(tmp.path(), ".index-", "").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with(".index-") && name.len() == ".index-".len() + 8);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let dir = mkdtemp("bahia-icon-").unwrap();
        let kept = dir.path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o700);
        }
        drop(dir);
        assert!(!kept.exists());
    }

    #[test]
    fn pure_paths_match_python() {
        // (text, str(PurePosixPath(text)), .name, .suffix, str(PurePosixPath(text) / ".bahia-artifacts")), from
        // CPython 3.12.
        let cases = [
            ("a/b", "a/b", "b", "", "a/b/.bahia-artifacts"),
            ("a/b/", "a/b", "b", "", "a/b/.bahia-artifacts"),
            ("/", "/", "", "", "/.bahia-artifacts"),
            ("", ".", "", "", ".bahia-artifacts"),
            (".", ".", "", "", ".bahia-artifacts"),
            ("..", "..", "..", "", "../.bahia-artifacts"),
            ("a/..", "a/..", "..", "", "a/../.bahia-artifacts"),
            ("foo/.", "foo", "foo", "", "foo/.bahia-artifacts"),
            ("a//b", "a/b", "b", "", "a/b/.bahia-artifacts"),
            ("//x/y", "//x/y", "y", "", "//x/y/.bahia-artifacts"),
            ("///x", "/x", "x", "", "/x/.bahia-artifacts"),
            ("./w", "w", "w", "", "w/.bahia-artifacts"),
            ("w/./x/", "w/x", "x", "", "w/x/.bahia-artifacts"),
            (".md", ".md", ".md", "", ".md/.bahia-artifacts"),
            ("a.md.", "a.md.", "a.md.", "", "a.md./.bahia-artifacts"),
            ("x.HTML", "x.HTML", "x.HTML", ".HTML", "x.HTML/.bahia-artifacts"),
            (
                "a/b.tar.gz",
                "a/b.tar.gz",
                "b.tar.gz",
                ".gz",
                "a/b.tar.gz/.bahia-artifacts",
            ),
            ("..md", "..md", "..md", ".md", "..md/.bahia-artifacts"),
            (
                "a/.hidden.md",
                "a/.hidden.md",
                ".hidden.md",
                ".md",
                "a/.hidden.md/.bahia-artifacts",
            ),
        ];
        for (text, pure, name, suffix, joined) in cases {
            assert_eq!(
                (py_pure_path(text).as_str(), py_path_name(text), py_path_suffix(text)),
                (pure, name, suffix),
                "{text:?}"
            );
            assert_eq!(py_path_join(text, ".bahia-artifacts"), joined, "{text:?}");
        }
    }

    #[test]
    fn int_matches_python() {
        let cases = [
            (" 12 ", Some(12)),
            ("+5", Some(5)),
            ("1_000", Some(1000)),
            ("-3", Some(-3)),
            ("1__0", None),
            ("_1", None),
            ("1_", None),
            ("", None),
            (" ", None),
            ("0x10", None),
            ("007", Some(7)),
            ("\t-0\n", Some(0)),
            ("1e3", None),
            ("-+5", None),
            // The ends of 64 bits, the one limit Rust adds.
            ("-9223372036854775808", Some(i64::MIN)),
            ("9223372036854775807", Some(i64::MAX)),
            ("9223372036854775808", None),
        ];
        for (text, n) in cases {
            assert_eq!(py_int(text), n, "{text:?}");
        }
    }

    #[test]
    fn urlsplit_matches_python() {
        // [url, [scheme, netloc, path, query, fragment, hostname] or null where it raises], from CPython 3.12.
        type Parts = (String, String, String, String, String, Option<String>);
        let golden: Vec<(String, Option<Parts>)> =
            serde_json::from_str(include_str!("testdata/urlsplit_golden.json")).unwrap();
        for (url, expected) in golden {
            let got = url_split(&url).ok().map(|p| {
                let host = p.hostname();
                (p.scheme, p.netloc, p.path, p.query, p.fragment, host)
            });
            assert_eq!(got, expected, "{url:?}");
        }
    }

    #[test]
    fn text_lines_end_where_python_ends_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.txt");
        // (bytes, lines), from CPython 3.12's `open(path, errors="replace")`.
        let cases: [(&[u8], &[&str]); 7] = [
            (b"a\nb\n", &["a", "b"]),
            (b"a\r\nb", &["a", "b"]),
            (b"a\rb\n", &["a", "b"]),
            (b"a\r\r\n", &["a", ""]),
            (b"a\r", &["a"]),
            (b"\r", &[""]),
            (b"x\xffy\n\xe2\x80\n", &["x\u{fffd}y", "\u{fffd}"]),
        ];
        for (bytes, lines) in cases {
            fs::write(&path, bytes).unwrap();
            let got: Vec<String> = text_lines(&path).unwrap().map(Result::unwrap).collect();
            assert_eq!(got, lines, "{bytes:?}");
        }
    }

    #[test]
    fn read_text_and_path_parts_match_python() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.md");
        fs::write(&path, b"a\r\nb\rc\n\xff").unwrap();
        assert_eq!(read_text_replace(&path).unwrap(), "a\nb\nc\n\u{fffd}");
        assert_eq!(read_text(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        fs::write(&path, b"a\r\nb\r").unwrap();
        assert_eq!(read_text(&path).unwrap(), "a\nb\n");
        // (text, PurePosixPath(text).parts) from CPython 3.12.
        let cases: [(&str, &[&str]); 8] = [
            ("", &[]),
            (".", &[]),
            ("a//b/./c/", &["a", "b", "c"]),
            ("/x/y", &["/", "x", "y"]),
            ("//x", &["//", "x"]),
            ("///x", &["/", "x"]),
            ("./.claude/skills/a/SKILL.md", &[".claude", "skills", "a", "SKILL.md"]),
            ("a/../b", &["a", "..", "b"]),
        ];
        for (text, parts) in cases {
            assert_eq!(py_path_parts(text), parts, "{text:?}");
        }
    }

    /// What CPython 3.12's `rglob("*")` lists for this tree: hidden names, and a link to a folder without what is in it.
    #[cfg(unix)]
    #[test]
    fn rglob_lists_what_python_lists() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/.hidden")).unwrap();
        fs::write(root.join("a/.hidden/x.md"), "x").unwrap();
        fs::write(root.join("top.md"), "t").unwrap();
        fs::create_dir_all(root.join("elsewhere/deep")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("a/link")).unwrap();
        let mut found: Vec<String> = rglob(&root.join("a"))
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().display().to_string())
            .collect();
        found.sort();
        assert_eq!(found, ["a/.hidden", "a/.hidden/x.md", "a/link"]);
        assert!(rglob(&root.join("no-such")).is_empty());
        assert!(rglob(&root.join("top.md")).is_empty());
    }

    #[test]
    fn windows_paths_and_which_support_drive_letters_and_pathext() {
        assert_eq!(py_pure_path(r"C:\Users\dev\.\code\"), "C:/Users/dev/code");
        assert_eq!(py_pure_path(r"\\?\C:\Users\dev\repo"), "C:/Users/dev/repo");
        assert_eq!(py_path_parts(r"C:\Users\dev\repo"), vec!["C:/", "Users", "dev", "repo"]);
        assert_eq!(py_path_name(r"C:\Users\dev\plan.md"), "plan.md");
        assert_eq!(py_path_suffix(r"C:\Users\dev\.bahia"), "");
        assert_eq!(py_path_suffix(r"C:\Users\dev\plan.md"), ".md");
        let want_docs = if cfg!(windows) {
            PathBuf::from(r"C:\Users\dev\docs\plan.md")
        } else {
            PathBuf::from("C:/Users/dev/docs/plan.md")
        };
        assert_eq!(
            resolve_lenient(Path::new(r"C:\Users\dev\work\..\docs\plan.md"), Path::new(r"C:\Other")),
            want_docs
        );
        let want_root = if cfg!(windows) {
            PathBuf::from(r"C:\")
        } else {
            PathBuf::from("C:/")
        };
        assert_eq!(
            resolve_lenient(Path::new(r"..\..\.."), Path::new(r"C:\Users")),
            want_root
        );

        let win_env: Env = [
            ("Path".into(), r"C:\Tools;C:\Users\dev\AppData\Roaming\npm".into()),
            ("PATHEXT".into(), ".EXE;.CMD;.BAT".into()),
        ]
        .into();
        let found = which_for("claude", &win_env, true, &|p| {
            p == Path::new(r"C:\Users\dev\AppData\Roaming\npm").join("claude.CMD")
        });
        assert_eq!(
            found,
            Some(Path::new(r"C:\Users\dev\AppData\Roaming\npm").join("claude.CMD"))
        );
        let direct = which_for("git.exe", &win_env, true, &|p| {
            p == Path::new(r"C:\Tools").join("git.exe")
        });
        assert_eq!(direct, Some(Path::new(r"C:\Tools").join("git.exe")));
    }
}

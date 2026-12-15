//! TOML subset parser (std only) → [`Json`] tree, plus `${VAR}` expansion.
//!
//! Supported TOML: comments, `[table]` and `[[array.of.tables]]` headers,
//! dotted keys, bare and quoted keys, basic/literal and multiline strings,
//! integers (with `_`, `0x`/`0o`/`0b`), floats, booleans, arrays (including
//! multi-line and trailing commas), inline tables.  Dates/times are not
//! supported and produce a clear error.
//!
//! Strings of the exact form `"${VAR}"` are expanded by [`expand_env`]:
//! when `VAR` is set the string is replaced by its value (typed strings
//! stay strings; `"${PORT}"` stays a string even if `PORT` is numeric);
//! when unset the expansion policy decides (error by default, empty-string
//! in lenient mode).  `${VAR}` appearing inside a larger string is also
//! substituted (`"https://${HOST}/v1"`).  `${VAR:-default}` supplies a
//! default value.

use crate::error::{HarnessError, Result};
use crate::json::Json;

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Seg {
    Key(String),
    Idx(usize),
}

struct P<'a> {
    src: &'a str,
    b: &'a [u8],
    pos: usize,
}

pub fn parse_toml(input: &str) -> Result<Json> {
    let mut p = P {
        src: input,
        b: input.as_bytes(),
        pos: 0,
    };
    let mut root = Json::Obj(Vec::new());
    let mut cur: Vec<Seg> = Vec::new();

    loop {
        p.skip_ws_comments_nl();
        match p.peek() {
            None => break,
            Some(b'[') => {
                let header_line = p.line();
                let is_array = p.b.get(p.pos + 1) == Some(&b'[');
                p.pos += if is_array { 2 } else { 1 };
                p.skip_inline_ws();
                let path = p.parse_key_path()?;
                p.skip_inline_ws();
                if is_array {
                    p.expect_byte(b']')?;
                    p.expect_byte(b']')?;
                } else {
                    p.expect_byte(b']')?;
                }
                p.expect_line_end()?;
                if is_array {
                    cur = enter_array_table(&mut root, &path, header_line)?;
                } else {
                    cur = enter_table(&mut root, &path, header_line)?;
                }
            }
            Some(_) => {
                let key_line = p.line();
                let path = p.parse_key_path()?;
                p.skip_inline_ws();
                p.expect_byte(b'=')?;
                p.skip_inline_ws();
                let value = p.parse_value()?;
                p.expect_line_end()?;
                assign(&mut root, &cur, &path, value, key_line)?;
            }
        }
    }
    Ok(root)
}

impl<'a> P<'a> {
    fn line(&self) -> usize {
        1 + self.b[..self.pos.min(self.b.len())]
            .iter()
            .filter(|&&c| c == b'\n')
            .count()
    }

    fn err(&self, msg: impl Into<String>) -> HarnessError {
        HarnessError::config(format!("toml line {}: {}", self.line(), msg.into()))
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn expect_byte(&mut self, want: u8) -> Result<()> {
        if self.peek() == Some(want) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.err(format!(
                "expected '{}', found {}",
                want as char,
                self.describe_here()
            )))
        }
    }

    fn describe_here(&self) -> String {
        match self.src[self.pos..].chars().next() {
            Some(c) => format!("'{c}'"),
            None => "end of file".into(),
        }
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(b' ') | Some(b'\t')) {
            self.pos += 1;
        }
    }

    /// Skip spaces/tabs, comments, and newlines.
    fn skip_ws_comments_nl(&mut self) {
        loop {
            match self.peek() {
                Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') => self.pos += 1,
                Some(b'#') => {
                    while let Some(c) = self.peek() {
                        if c == b'\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    /// After a value/header: only spaces, an optional comment, then newline/EOF.
    fn expect_line_end(&mut self) -> Result<()> {
        self.skip_inline_ws();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.pos += 1;
                Ok(())
            }
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(b'#') => {
                while let Some(c) = self.peek() {
                    if c == b'\n' {
                        break;
                    }
                    self.pos += 1;
                }
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
                Ok(())
            }
            Some(_) => Err(self.err(format!(
                "expected end of line, found {}",
                self.describe_here()
            ))),
        }
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>> {
        let mut parts = Vec::new();
        loop {
            self.skip_inline_ws();
            let part = match self.peek() {
                Some(b'"') => self.parse_basic_string()?,
                Some(b'\'') => self.parse_literal_string()?,
                Some(_) => {
                    let start = self.pos;
                    while let Some(c) = self.peek() {
                        if c.is_ascii_alphanumeric() || c == b'_' || c == b'-' {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if start == self.pos {
                        return Err(self.err(format!(
                            "expected key, found {}",
                            self.describe_here()
                        )));
                    }
                    self.src[start..self.pos].to_string()
                }
                None => return Err(self.err("unexpected end of file in key")),
            };
            parts.push(part);
            self.skip_inline_ws();
            if self.peek() == Some(b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(parts)
    }

    fn parse_value(&mut self) -> Result<Json> {
        self.skip_inline_ws();
        match self.peek() {
            None => Err(self.err("unexpected end of file in value")),
            Some(b'"') => {
                if self.b[self.pos..].starts_with(b"\"\"\"") {
                    Ok(Json::Str(self.parse_multiline_basic_string()?))
                } else {
                    Ok(Json::Str(self.parse_basic_string()?))
                }
            }
            Some(b'\'') => {
                if self.b[self.pos..].starts_with(b"'''") {
                    Ok(Json::Str(self.parse_multiline_literal_string()?))
                } else {
                    Ok(Json::Str(self.parse_literal_string()?))
                }
            }
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_inline_table(),
            Some(b't') | Some(b'f') => {
                let start = self.pos;
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphabetic() {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                match &self.src[start..self.pos] {
                    "true" => Ok(Json::Bool(true)),
                    "false" => Ok(Json::Bool(false)),
                    other => Err(self.err(format!("invalid value '{other}'"))),
                }
            }
            Some(c) if c == b'+' || c == b'-' || c.is_ascii_digit() => self.parse_number(),
            Some(_) => Err(self.err(format!(
                "unexpected character {} in value",
                self.describe_here()
            ))),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        loop {
            let c = self
                .bump()
                .ok_or_else(|| self.err("unterminated string"))?;
            match c {
                b'"' => return Ok(out),
                b'\n' => return Err(self.err("newline in single-line string")),
                b'\\' => {
                    let esc = self.bump().ok_or_else(|| self.err("unterminated escape"))?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            out.push(char::from_u32(cp).ok_or_else(|| self.err("bad \\u"))?);
                        }
                        b'U' => {
                            let start = self.pos;
                            if start + 8 > self.b.len() {
                                return Err(self.err("truncated \\U escape"));
                            }
                            let hex = &self.src[start..start + 8];
                            let cp = u32::from_str_radix(hex, 16)
                                .map_err(|_| self.err("bad \\U escape"))?;
                            self.pos += 8;
                            out.push(char::from_u32(cp).ok_or_else(|| self.err("bad \\U"))?);
                        }
                        other => {
                            return Err(self.err(format!(
                                "unsupported escape '\\{}'",
                                other as char
                            )))
                        }
                    }
                }
                _ => {
                    // Decode UTF-8 scalar from the source slice.
                    self.pos -= 1;
                    let ch = self.src[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| self.err("invalid utf-8"))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_literal_string(&mut self) -> Result<String> {
        self.expect_byte(b'\'')?;
        let start = self.pos;
        loop {
            match self.bump() {
                None => return Err(self.err("unterminated literal string")),
                Some(b'\n') => return Err(self.err("newline in literal string")),
                Some(b'\'') => return Ok(self.src[start..self.pos - 1].to_string()),
                Some(_) => {}
            }
        }
    }

    fn parse_multiline_basic_string(&mut self) -> Result<String> {
        self.pos += 3; // """
        // A newline immediately after the opening delimiter is trimmed.
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let mut out = String::new();
        loop {
            if self.b[self.pos..].starts_with(b"\"\"\"") {
                self.pos += 3;
                // Up to two extra quotes may directly precede the delimiter (TOML 1.0).
                while self.peek() == Some(b'"') {
                    // replace the escaped closing quote
                    out.push('"');
                    self.pos += 1;
                }
                return Ok(out);
            }
            let c = self
                .bump()
                .ok_or_else(|| self.err("unterminated multiline string"))?;
            match c {
                b'\\' => {
                    // Line-ending backslash: trim whitespace + newlines.
                    let save = self.pos;
                    let mut j = self.pos;
                    while j < self.b.len() && matches!(self.b[j], b' ' | b'\t' | b'\r') {
                        j += 1;
                    }
                    if j < self.b.len() && self.b[j] == b'\n' {
                        self.pos = j + 1;
                        while matches!(self.peek(), Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n')) {
                            self.pos += 1;
                        }
                        continue;
                    }
                    self.pos = save;
                    let esc = self.bump().ok_or_else(|| self.err("unterminated escape"))?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'u' => {
                            let cp = self.hex4()?;
                            out.push(char::from_u32(cp).ok_or_else(|| self.err("bad \\u"))?);
                        }
                        other => {
                            return Err(self.err(format!(
                                "unsupported escape '\\{}'",
                                other as char
                            )))
                        }
                    }
                }
                _ => {
                    self.pos -= 1;
                    let ch = self.src[self.pos..]
                        .chars()
                        .next()
                        .ok_or_else(|| self.err("invalid utf-8"))?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
    }

    fn parse_multiline_literal_string(&mut self) -> Result<String> {
        self.pos += 3; // '''
        if self.peek() == Some(b'\r') {
            self.pos += 1;
        }
        if self.peek() == Some(b'\n') {
            self.pos += 1;
        }
        let start = self.pos;
        match self.src[self.pos..].find("'''") {
            Some(i) => {
                let end = self.pos + i;
                let s = self.src[start..end].to_string();
                self.pos = end + 3;
                Ok(s)
            }
            None => Err(self.err("unterminated multiline literal string")),
        }
    }

    fn hex4(&mut self) -> Result<u32> {
        if self.pos + 4 > self.b.len() {
            return Err(self.err("truncated \\u escape"));
        }
        let hex = &self.src[self.pos..self.pos + 4];
        let v = u32::from_str_radix(hex, 16).map_err(|_| self.err("bad \\u escape"))?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<Json> {
        let start = self.pos;
        // Scan the whole token: digits, letters (0x/exponent/inf/nan), sign,
        // dot, colon (time) — then classify.
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'+' | b'-' | b':') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = &self.src[start..self.pos];
        // Date/time detection: `:` inside, or a `-` after the first character
        // that is not an exponent sign.
        let bytes = raw.as_bytes();
        let has_colon = bytes.contains(&b':');
        let has_inner_dash = bytes
            .iter()
            .enumerate()
            .any(|(i, &c)| c == b'-' && i > 0 && !matches!(bytes[i - 1], b'e' | b'E'));
        if has_colon || has_inner_dash {
            return Err(self.err(format!(
                "dates/times are not supported: '{raw}'"
            )));
        }
        let text = raw.replace('_', "");
        let lower = text.to_ascii_lowercase();
        if let Some(hex) = lower.strip_prefix("0x") {
            return i64::from_str_radix(hex, 16)
                .map(|n| Json::Num(n as f64))
                .map_err(|_| self.err(format!("invalid hex number '{raw}'")));
        }
        if let Some(oct) = lower.strip_prefix("0o") {
            return i64::from_str_radix(oct, 8)
                .map(|n| Json::Num(n as f64))
                .map_err(|_| self.err(format!("invalid octal number '{raw}'")));
        }
        if let Some(bin) = lower.strip_prefix("0b") {
            return i64::from_str_radix(bin, 2)
                .map(|n| Json::Num(n as f64))
                .map_err(|_| self.err(format!("invalid binary number '{raw}'")));
        }
        if text.contains('.') || lower.contains('e') {
            return text
                .parse::<f64>()
                .map(Json::Num)
                .map_err(|_| self.err(format!("invalid float '{raw}'")));
        }
        text.parse::<i64>()
            .map(|n| Json::Num(n as f64))
            .map_err(|_| self.err(format!("invalid integer '{raw}'")))
    }

    fn parse_array(&mut self) -> Result<Json> {
        self.expect_byte(b'[')?;
        let mut items = Vec::new();
        loop {
            self.skip_ws_comments_nl();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(Json::Arr(items));
            }
            let v = self.parse_value()?;
            items.push(v);
            self.skip_ws_comments_nl();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Json::Arr(items));
                }
                _ => {
                    return Err(self.err(format!(
                        "expected ',' or ']' in array, found {}",
                        self.describe_here()
                    )))
                }
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<Json> {
        self.expect_byte(b'{')?;
        let mut pairs: Vec<(String, Json)> = Vec::new();
        loop {
            self.skip_ws_comments_nl();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Json::Obj(pairs));
            }
            let key_path = self.parse_key_path()?;
            self.skip_inline_ws();
            self.expect_byte(b'=')?;
            self.skip_inline_ws();
            let value = self.parse_value()?;
            // Dotted keys inside an inline table.
            if key_path.len() > 1 {
                let mut sub = Json::Obj(Vec::new());
                let mut inner = &mut sub;
                for part in &key_path[1..key_path.len() - 1] {
                    inner.set(part, Json::Obj(Vec::new()));
                    inner = inner.get_mut(part).unwrap();
                }
                inner.set(
                    key_path.last().unwrap(),
                    value,
                );
                insert_pair(&mut pairs, &key_path[0], sub)?;
            } else {
                insert_pair(&mut pairs, &key_path[0], value)?;
            }
            self.skip_ws_comments_nl();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Json::Obj(pairs));
                }
                _ => {
                    return Err(self.err(format!(
                        "expected ',' or '}}' in inline table, found {}",
                        self.describe_here()
                    )))
                }
            }
        }
    }
}

fn insert_pair(pairs: &mut Vec<(String, Json)>, key: &str, value: Json) -> Result<()> {
    if let Some((_, existing)) = pairs.iter_mut().find(|(k, _)| k == key) {
        // Duplicate key inside an inline table: merge if both objects, else error.
        match (existing, value) {
            (Json::Obj(old), Json::Obj(new)) => {
                for (k, v) in new {
                    insert_pair(old, &k, v)?;
                }
                Ok(())
            }
            _ => Err(HarnessError::config(format!("duplicate key '{key}'"))),
        }
    } else {
        pairs.push((key.to_string(), value));
        Ok(())
    }
}

fn lookup_mut<'a>(mut node: &'a mut Json, path: &[Seg], line: usize) -> Result<&'a mut Json> {
    for seg in path {
        match seg {
            Seg::Key(k) => {
                if !matches!(node, Json::Obj(_)) {
                    return Err(HarnessError::config(format!(
                        "toml line {line}: cannot descend into non-table at '{k}'"
                    )));
                }
                let has = matches!(node.get(k), Some(_));
                if !has {
                    node.set(k, Json::Obj(Vec::new()));
                }
                node = node.get_mut(k).unwrap();
            }
            Seg::Idx(i) => match node {
                Json::Arr(items) => {
                    node = items
                        .get_mut(*i)
                        .ok_or_else(|| HarnessError::config(format!("toml: bad array index")))?;
                }
                _ => {
                    return Err(HarnessError::config(format!(
                        "toml line {line}: expected array"
                    )))
                }
            },
        }
    }
    Ok(node)
}

fn enter_table(root: &mut Json, path: &[String], line: usize) -> Result<Vec<Seg>> {
    let segs: Vec<Seg> = path.iter().cloned().map(Seg::Key).collect();
    let node = lookup_mut(root, &segs, line)?;
    if !matches!(node, Json::Obj(_)) {
        return Err(HarnessError::config(format!(
            "toml line {line}: table '{}' conflicts with a non-table value",
            path.join(".")
        )));
    }
    Ok(segs)
}

fn enter_array_table(root: &mut Json, path: &[String], line: usize) -> Result<Vec<Seg>> {
    if path.is_empty() {
        return Err(HarnessError::config(format!(
            "toml line {line}: empty array-of-tables name"
        )));
    }
    let parent_segs: Vec<Seg> = path[..path.len() - 1]
        .iter()
        .cloned()
        .map(Seg::Key)
        .collect();
    let parent = lookup_mut(root, &parent_segs, line)?;
    if !matches!(parent, Json::Obj(_)) {
        return Err(HarnessError::config(format!(
            "toml line {line}: cannot define array of tables under a non-table"
        )));
    }
    let last = path.last().unwrap();
    let is_array = matches!(parent.get(last), Some(Json::Arr(_)));
    let exists_other = matches!(parent.get(last), Some(v) if !matches!(v, Json::Arr(_)));
    if exists_other {
        return Err(HarnessError::config(format!(
            "toml line {line}: '{}' already defined as a non-array value",
            path.join(".")
        )));
    }
    if !is_array {
        parent.set(last, Json::Arr(Vec::new()));
    }
    let mut segs = parent_segs;
    segs.push(Seg::Key(last.clone()));
    let arr = lookup_mut(root, &segs, line)?;
    let len = match arr {
        Json::Arr(items) => {
            items.push(Json::Obj(Vec::new()));
            items.len() - 1
        }
        _ => unreachable!(),
    };
    segs.push(Seg::Idx(len));
    Ok(segs)
}

fn assign(
    root: &mut Json,
    cur: &[Seg],
    key_path: &[String],
    value: Json,
    line: usize,
) -> Result<()> {
    let mut segs: Vec<Seg> = cur.to_vec();
    segs.extend(key_path.iter().cloned().map(Seg::Key));
    if segs.is_empty() {
        return Err(HarnessError::config(format!("toml line {line}: empty key")));
    }
    let (last_key, parents) = segs.split_last().unwrap();
    let last_name = match last_key {
        Seg::Key(k) => k.clone(),
        Seg::Idx(_) => unreachable!(),
    };
    let parent = lookup_mut(root, parents, line)?;
    if !matches!(parent, Json::Obj(_)) {
        return Err(HarnessError::config(format!(
            "toml line {line}: cannot assign key '{}' on a non-table",
            last_name
        )));
    }
    if parent.get(&last_name).is_some() {
        return Err(HarnessError::config(format!(
            "toml line {line}: duplicate key '{}'",
            last_name
        )));
    }
    parent.set(&last_name, value);
    Ok(())
}

// ---------------------------------------------------------------------------
// ${VAR} expansion
// ---------------------------------------------------------------------------

/// Where variables come from during expansion: process env, overridden by `.env`.
#[derive(Debug, Clone, Default)]
pub struct EnvLookup {
    vars: Vec<(String, String)>,
}

impl EnvLookup {
    /// Build from the process environment.
    pub fn from_process() -> Self {
        EnvLookup {
            vars: std::env::vars().collect(),
        }
    }

    /// Build from explicit pairs (first value wins for duplicates).
    pub fn from_pairs(pairs: &[(String, String)]) -> Self {
        let mut vars: Vec<(String, String)> = Vec::new();
        for (k, v) in pairs {
            if !vars.iter().any(|(ek, _)| ek == k) {
                vars.push((k.clone(), v.clone()));
            }
        }
        EnvLookup { vars }
    }

    /// Overlay extra pairs (e.g. from `.env`), overriding existing values.
    pub fn with_overrides(mut self, pairs: &[(String, String)]) -> Self {
        for (k, v) in pairs {
            match self.vars.iter_mut().find(|(ek, _)| ek == k) {
                Some((_, ev)) => *ev = v.clone(),
                None => self.vars.push((k.clone(), v.clone())),
            }
        }
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Expand `${VAR}` / `${VAR:-default}` references in every string of `value`.
///
/// `lenient = false` (config files): an unset variable without a default is
/// an error.  `lenient = true`: it expands to the empty string.
pub fn expand_env(value: &Json, env: &EnvLookup, lenient: bool) -> Result<Json> {
    match value {
        Json::Str(s) => expand_string(s, env, lenient).map(Json::Str),
        Json::Arr(items) => {
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(expand_env(it, env, lenient)?);
            }
            Ok(Json::Arr(out))
        }
        Json::Obj(pairs) => {
            let mut out = Vec::with_capacity(pairs.len());
            for (k, v) in pairs {
                out.push((k.clone(), expand_env(v, env, lenient)?));
            }
            Ok(Json::Obj(out))
        }
        other => Ok(other.clone()),
    }
}

fn expand_string(s: &str, env: &EnvLookup, lenient: bool) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            // find closing '}'
            let rest = &s[i + 2..];
            let close = rest
                .find('}')
                .ok_or_else(|| HarnessError::config(format!("unterminated '${{' in '{s}'")))?;
            let body = &rest[..close];
            let (name, default) = match body.find(":-") {
                Some(j) => (&body[..j], Some(&body[j + 2..])),
                None => (body, None),
            };
            let name = name.trim();
            if name.is_empty() {
                return Err(HarnessError::config(format!("empty variable name in '{s}'")));
            }
            match env.get(name) {
                Some(v) => out.push_str(v),
                None => match default {
                    Some(d) => out.push_str(d),
                    None if lenient => { /* empty */ }
                    None => {
                        return Err(HarnessError::config(format!(
                            "environment variable '{name}' is not set (referenced as '${{{name}}}'); \
                             set it in the environment or ~/.harness/.env, or use '${{{name}:-default}}'"
                        )))
                    }
                },
            }
            i += 2 + close + 1;
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

/// Convenience: look up a dotted path (`"agents.coder.model"`) as a string.
pub fn lookup_str<'a>(root: &'a Json, path: &str) -> Option<&'a str> {
    let mut cur = root;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    cur.as_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_ok(s: &str) -> Json {
        match parse_toml(s) {
            Ok(v) => v,
            Err(e) => panic!("parse failed: {e}\n---\n{s}"),
        }
    }

    #[test]
    fn basic_tables_and_values() {
        let v = parse_ok(
            r#"
# global config
title = "harness"

[agents.coder]
model = "qwen3-coder:30b"
temperature = 0.2
context_limit = 32768
enabled = true
tags = ["a", "b"]

[[checks]]
name = "build"
command = ["cargo", "build"]
timeout_seconds = 600
"#,
        );
        assert_eq!(v.get("title").unwrap().as_str(), Some("harness"));
        let coder = v.get("agents").unwrap().get("coder").unwrap();
        assert_eq!(coder.get("model").unwrap().as_str(), Some("qwen3-coder:30b"));
        assert_eq!(coder.get("temperature").unwrap().as_f64(), Some(0.2));
        assert_eq!(coder.get("context_limit").unwrap().as_i64(), Some(32768));
        assert_eq!(coder.get("enabled").unwrap().as_bool(), Some(true));
        assert_eq!(coder.get("tags").unwrap().as_arr().unwrap().len(), 2);
        let checks = v.get("checks").unwrap().as_arr().unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].get("name").unwrap().as_str(), Some("build"));
        assert_eq!(
            checks[0].get("command").unwrap().as_arr().unwrap()[0].as_str(),
            Some("cargo")
        );
    }

    #[test]
    fn dotted_keys_and_inline_tables() {
        let v = parse_ok(
            r#"
a.b.c = 1
inline = { x = 1, y = "two" }
arr = [
  { name = "n1" },  # comment inside array
  { name = "n2" },
]
"#,
        );
        assert_eq!(
            v.get("a").unwrap().get("b").unwrap().get("c").unwrap().as_i64(),
            Some(1)
        );
        assert_eq!(v.get("inline").unwrap().get("y").unwrap().as_str(), Some("two"));
        assert_eq!(v.get("arr").unwrap().as_arr().unwrap().len(), 2);
    }

    #[test]
    fn multiple_array_tables() {
        let v = parse_ok(
            r#"
[[checks]]
name = "one"
[[checks]]
name = "two"
[other]
k = 1
[[checks]]
name = "three"
"#,
        );
        let checks = v.get("checks").unwrap().as_arr().unwrap();
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[2].get("name").unwrap().as_str(), Some("three"));
        assert_eq!(v.get("other").unwrap().get("k").unwrap().as_i64(), Some(1));
    }

    #[test]
    fn strings_and_escapes() {
        let v = parse_ok(
            "basic = \"a\\nb\\t\\\"q\\\"\"\nliteral = 'c:\\path\\x'\nml = \"\"\"\nline1\nline2\"\"\"\nmlit = '''\nraw\\n'''\n",
        );
        assert_eq!(v.get("basic").unwrap().as_str(), Some("a\nb\t\"q\""));
        assert_eq!(v.get("literal").unwrap().as_str(), Some("c:\\path\\x"));
        assert_eq!(v.get("ml").unwrap().as_str(), Some("line1\nline2"));
        assert_eq!(v.get("mlit").unwrap().as_str(), Some("raw\\n"));
    }

    #[test]
    fn numbers_forms() {
        let v = parse_ok("a = 1_000\nb = -5\nc = 0xff\nd = 0o10\ne = 0b101\nf = 1.5e3\ng = 2.0\n");
        assert_eq!(v.get("a").unwrap().as_i64(), Some(1000));
        assert_eq!(v.get("b").unwrap().as_i64(), Some(-5));
        assert_eq!(v.get("c").unwrap().as_i64(), Some(255));
        assert_eq!(v.get("d").unwrap().as_i64(), Some(8));
        assert_eq!(v.get("e").unwrap().as_i64(), Some(5));
        assert_eq!(v.get("f").unwrap().as_f64(), Some(1500.0));
        assert_eq!(v.get("g").unwrap().as_f64(), Some(2.0));
    }

    #[test]
    fn errors_carry_line_numbers() {
        let e = parse_toml("a = 1\nb = \n").unwrap_err().to_string();
        assert!(e.contains("line 2"), "{e}");
        let e = parse_toml("a = 1\na = 2\n").unwrap_err().to_string();
        assert!(e.contains("line 2") && e.contains("duplicate"), "{e}");
        let e = parse_toml("[t]\nx = 1\nx = 2\n").unwrap_err().to_string();
        assert!(e.contains("line 3"), "{e}");
        let e = parse_toml("d = 2026-12-15\n").unwrap_err().to_string();
        assert!(e.contains("not supported"), "{e}");
    }

    #[test]
    fn quoted_keys() {
        let v = parse_ok("\"my key\" = 1\n'other.key' = 2\n");
        assert_eq!(v.get("my key").unwrap().as_i64(), Some(1));
        assert_eq!(v.get("other.key").unwrap().as_i64(), Some(2));
    }

    #[test]
    fn env_expansion_basic() {
        let env = EnvLookup::from_pairs(&[
            ("HOST".into(), "https://x.ts.net".into()),
            ("KEY".into(), "secret".into()),
        ]);
        let v = parse_ok(
            "url = \"${HOST}/v1\"\nkey = \"${KEY}\"\nport = \"${PORT:-8080}\"\nplain = 5\n",
        );
        let e = expand_env(&v, &env, false).unwrap();
        assert_eq!(e.get("url").unwrap().as_str(), Some("https://x.ts.net/v1"));
        assert_eq!(e.get("key").unwrap().as_str(), Some("secret"));
        assert_eq!(e.get("port").unwrap().as_str(), Some("8080"));
        assert_eq!(e.get("plain").unwrap().as_i64(), Some(5));
    }

    #[test]
    fn env_expansion_unset() {
        let env = EnvLookup::from_pairs(&[]);
        let v = parse_ok("key = \"${MISSING_VAR}\"\n");
        let e = expand_env(&v, &env, false).unwrap_err().to_string();
        assert!(e.contains("MISSING_VAR"), "{e}");
        let v2 = expand_env(&v, &env, true).unwrap();
        assert_eq!(v2.get("key").unwrap().as_str(), Some(""));
    }

    #[test]
    fn env_expansion_nested() {
        let env = EnvLookup::from_pairs(&[("TOKEN".into(), "abcd12345".into())]);
        let v = parse_ok("[[checks]]\ncommand = [\"sh\", \"-c\", \"echo ${TOKEN}\"]\n");
        let e = expand_env(&v, &env, false).unwrap();
        assert_eq!(
            e.get("checks").unwrap().as_arr().unwrap()[0]
                .get("command")
                .unwrap()
                .as_arr()
                .unwrap()[2]
                .as_str(),
            Some("echo abcd12345")
        );
    }

    #[test]
    fn env_lookup_process_override() {
        let env = EnvLookup::from_pairs(&[("A".into(), "1".into())])
            .with_overrides(&[("A".into(), "2".into()), ("B".into(), "3".into())]);
        assert_eq!(env.get("A"), Some("2"));
        assert_eq!(env.get("B"), Some("3"));
    }

    #[test]
    fn lookup_str_helper() {
        let v = parse_ok("[agents.coder]\nmodel = \"m\"\n");
        assert_eq!(lookup_str(&v, "agents.coder.model"), Some("m"));
        assert_eq!(lookup_str(&v, "agents.manager.model"), None);
    }
}

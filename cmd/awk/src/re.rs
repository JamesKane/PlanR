//! Regular expression preprocessing and caching for `awk`, ported from
//! 9front's `/sys/src/cmd/awk/re.c` over `lib/regexp`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use regexp::{Reprog, Resub, regcomp, regexec};

/// Preprocesses an `awk` regular expression into `lib/regexp` syntax, as
/// 9front's `re.c:compre` does:
/// - `()` -> `[]*`
/// - `[-` -> `[\-`, `[^-` -> `[^\-`, `-]` -> `\-]`
/// - `[[`, `[^[` skip second `[`
/// - `[]` -> `[]*`
/// - `\t`, `\n`, `\f`, `\r`, `\b`, `\xHHHH` (up to 4 hex), `\ddd` (1-3 octal),
///   and other `\c` escapes.
pub fn preprocess(pat: &str) -> Result<String, String> {
    let bytes = pat.as_bytes();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    let mut inclass = false;
    while i < bytes.len() {
        let c = bytes[i];
        i += 1;
        if c == b'\\' {
            quoted(bytes, &mut i, &mut out);
            continue;
        }
        if !inclass && c == b'(' && bytes.get(i) == Some(&b')') {
            out.push_str("[]*");
            i += 1;
            continue;
        }
        if c == b'[' {
            inclass = true;
            if bytes.get(i) == Some(&b'-') {
                out.push_str("[\\-");
                i += 1;
                continue;
            }
            if bytes.get(i) == Some(&b'^') && bytes.get(i + 1) == Some(&b'-') {
                out.push_str("[^\\-");
                i += 2;
                continue;
            }
            if bytes.get(i) == Some(&b'[') {
                out.push_str("[[");
                i += 1;
                continue;
            }
            if bytes.get(i) == Some(&b'^') && bytes.get(i + 1) == Some(&b'[') {
                out.push_str("[^[");
                i += 2;
                continue;
            }
            if bytes.get(i) == Some(&b']') {
                out.push_str("[]*");
                i += 1;
                inclass = false;
                continue;
            }
            out.push('[');
            continue;
        }
        if c == b'-' && bytes.get(i) == Some(&b']') {
            out.push_str("\\-");
            continue;
        }
        if c == b']' {
            inclass = false;
            out.push(']');
            continue;
        }
        // Preserve full UTF-8 rune.
        let (r, w) = r::utf::decode(&bytes[i - 1..]);
        out.push(r);
        i += w.saturating_sub(1);
    }
    Ok(out)
}

fn quoted(bytes: &[u8], i: &mut usize, out: &mut String) {
    let Some(&c) = bytes.get(*i) else {
        out.push('\\');
        return;
    };
    *i += 1;
    match c {
        b't' => out.push('\t'),
        b'n' => out.push('\n'),
        b'f' => out.push('\x0c'),
        b'r' => out.push('\r'),
        b'b' => out.push('\x08'),
        b'x' => {
            out.push('\\');
            let mut val = 0u32;
            let mut count = 0;
            while count < 4 {
                let Some(&d) = bytes.get(*i) else { break };
                let digit = match d {
                    b'0'..=b'9' => u32::from(d - b'0'),
                    b'a'..=b'f' => u32::from(d - b'a') + 10,
                    b'A'..=b'F' => u32::from(d - b'A') + 10,
                    _ => break,
                };
                val = val * 16 + digit;
                *i += 1;
                count += 1;
            }
            out.push(char::from_u32(val).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
        b'0'..=b'7' => {
            out.push('\\');
            let mut val = u32::from(c - b'0');
            for _ in 0..2 {
                if let Some(&d @ b'0'..=b'7') = bytes.get(*i) {
                    val = val * 8 + u32::from(d - b'0');
                    *i += 1;
                } else {
                    break;
                }
            }
            out.push(char::from_u32(val).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
        _ => {
            out.push('\\');
            let (r, w) = r::utf::decode(&bytes[*i - 1..]);
            out.push(r);
            *i += w.saturating_sub(1);
        }
    }
}

/// Cache of compiled regular expressions (9front `re.c`).
#[derive(Debug, Default)]
pub struct ReCache {
    map: BTreeMap<String, Reprog>,
}

impl ReCache {
    pub fn compile(&mut self, pat: &str) -> Result<Reprog, String> {
        if let Some(p) = self.map.get(pat) {
            return Ok(p.clone());
        }
        let pre = preprocess(pat)?;
        let prog = regcomp(pre.as_bytes())?;
        if self.map.len() < 64 {
            self.map.insert(String::from(pat), prog.clone());
        }
        Ok(prog)
    }
}

/// Returns whether `prog` matches anywhere in `text`.
#[must_use]
pub fn is_match(prog: &Reprog, text: &str) -> bool {
    regexec(prog, text.as_bytes(), &mut []) != 0
}

/// Matches `prog` in `text` starting at byte offset `start`, returning
/// `(match_start, match_end)` byte offsets in `text` (9front `pmatch`).
#[must_use]
pub fn pmatch(prog: &Reprog, text: &str, start: usize) -> Option<(usize, usize)> {
    let mut m = [Resub {
        sp: Some(start),
        ep: None,
    }];
    if regexec(prog, text.as_bytes(), &mut m) != 0
        && let (Some(sp), Some(ep)) = (m[0].sp, m[0].ep)
    {
        return Some((sp, ep));
    }
    None
}

/// Non-empty match of `prog` in `text` starting at byte offset `start`
/// (9front `nematch`).
#[must_use]
pub fn nematch(prog: &Reprog, text: &str, start: usize) -> Option<(usize, usize)> {
    let (sp, ep) = pmatch(prog, text, start)?;
    if ep > sp { Some((sp, ep)) } else { None }
}

/// Helper to compile a single pattern without a cache.
pub fn compile_once(pat: &str) -> Result<Reprog, String> {
    let pre = preprocess(pat)?;
    regcomp(pre.as_bytes())
}

/// Splits `s` using compiled regex `prog` (matching 9front `refldbld` / `split`).
#[must_use]
pub fn split_regex(prog: &Reprog, s: &str) -> Vec<String> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut pos = 0;
    while let Some((sp, ep)) = nematch(prog, s, pos) {
        parts.push(String::from(&s[pos..sp]));
        pos = ep;
        if pos >= s.len() {
            parts.push(String::new());
            return parts;
        }
    }
    parts.push(String::from(&s[pos..]));
    parts
}

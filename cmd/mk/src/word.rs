//! Word splitting, `rc` quoting, variable expansion (`$var`, `${var}`,
//! `${var:a%b=c%d}`), and `shprint` for `mk`, ported from 9front's
//! `word.c`, `varsub.c`, `rc.c`, and `shprint.c`.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Variable lookup callback for [`stow`].
pub type VarLookup<'a> = &'a dyn Fn(&str) -> Option<Vec<String>>;

/// Whether `ch` is a valid mk/rc identifier rune (`WORDCHR` in `mk.h:148`).
#[must_use]
pub fn is_word_char(ch: char) -> bool {
    ch > ' ' && !"!\"#$%&'()*+,-./:;<=>?@[\\]^`{|}~".contains(ch)
}

/// Returns the prefix of `s` that is a valid shell/mk variable name (`shname`).
#[must_use]
pub fn shname(s: &str) -> &str {
    let end = s
        .char_indices()
        .find(|&(_, ch)| !is_word_char(ch))
        .map_or(s.len(), |(i, _)| i);
    &s[..end]
}

/// Whether `s` requires single-quoting for `rc` (9front `rc.c:needquotes`).
#[must_use]
pub fn need_rc_quote(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    s.chars().any(|c| {
        c <= ' '
            || matches!(
                c,
                '\'' | '#' | ';' | '&' | '|' | '^' | '$' | '=' | '`' | '{' | '}' | '(' | ')' | '<' | '>'
            )
    })
}

/// Appends `s` with `rc` single-quoting when needed (`rc.c:bufcpyq`).
pub fn push_rc_quoted(out: &mut String, s: &str) {
    if !need_rc_quote(s) {
        out.push_str(s);
        return;
    }
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
}

/// Joins words with spaces, rc-quoting each as needed (`word.c:wtos`).
#[must_use]
pub fn words_to_string(words: &[String]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        push_rc_quoted(&mut out, w);
    }
    out
}

/// Finds the first unquoted byte offset in `s` whose char is in `pat`,
/// skipping `'...'` single-quoted spans and `${...}` variable generators
/// (9front `rc.c:charin`).
pub fn charin(s: &str, pat: &str) -> Result<Option<usize>, String> {
    let bytes = s.as_bytes();
    let mut idx = 0;
    let mut vargen = false;
    while idx < bytes.len() {
        let (ch, width) = r::utf::decode(&bytes[idx..]);
        match ch {
            '\'' => {
                idx += width;
                let mut closed = false;
                while idx < bytes.len() {
                    let (qch, qwidth) = r::utf::decode(&bytes[idx..]);
                    idx += qwidth;
                    if qch == '\'' {
                        if bytes.get(idx) == Some(&b'\'') {
                            idx += 1;
                        } else {
                            closed = true;
                            break;
                        }
                    }
                }
                if !closed {
                    return Err(String::from("missing closing '"));
                }
                continue;
            }
            '$' => {
                if bytes.get(idx + 1) == Some(&b'{') {
                    vargen = true;
                }
            }
            '}' => {
                if vargen {
                    vargen = false;
                } else if pat.contains('}') {
                    return Ok(Some(idx));
                }
            }
            _ => {
                if !vargen && pat.contains(ch) {
                    return Ok(Some(idx));
                }
            }
        }
        idx += width.max(1);
    }
    if vargen {
        return Err(String::from("missing closing } in pattern generator"));
    }
    Ok(None)
}

/// Splits `s` into words, expanding `'...'` quotes and `$var` / `${var}` /
/// `${var:a%b=c%d}` substitutions (9front `word.c:stow`).
pub fn stow(s: &str, lookup: VarLookup<'_>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let words = next_word(&mut rest, lookup)?;
        out.extend(words);
    }
    Ok(out)
}

fn next_word(s: &mut &str, lookup: VarLookup<'_>) -> Result<Vec<String>, String> {
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut empty = true;

    loop {
        *s = s.trim_start_matches([' ', '\t']);
        if s.is_empty() {
            break;
        }
        let mut restart = false;
        while !s.is_empty() {
            let ch = s.chars().next().expect("non-empty");
            let clen = ch.len_utf8();
            match ch {
                ' ' | '\t' | '\n' => {
                    *s = &s[clen..];
                    break;
                }
                '\'' => {
                    *s = &s[clen..];
                    let mut closed = false;
                    while !s.is_empty() {
                        let q = s.chars().next().expect("non-empty");
                        *s = &s[q.len_utf8()..];
                        if q == '\'' {
                            if s.starts_with('\'') {
                                *s = &s[1..];
                                cur.push('\'');
                            } else {
                                closed = true;
                                break;
                            }
                        } else {
                            cur.push(q);
                        }
                    }
                    if !closed {
                        return Err(format!("missing closing quote: {s}"));
                    }
                    empty = false;
                }
                '$' => {
                    *s = &s[clen..];
                    let expanded = varsub(s, lookup)?;
                    let Some(mut vals) = expanded else {
                        if empty && cur.is_empty() && words.is_empty() {
                            restart = true;
                            break;
                        }
                        continue;
                    };
                    if vals.is_empty() {
                        if empty && cur.is_empty() && words.is_empty() {
                            restart = true;
                            break;
                        }
                        continue;
                    }
                    empty = false;
                    if !cur.is_empty() {
                        vals[0] = format!("{cur}{}", vals[0]);
                        cur.clear();
                    }
                    if let Some(last) = words.last_mut() {
                        last.push_str(&vals[0]);
                        words.extend(vals.into_iter().skip(1));
                    } else {
                        words = vals;
                    }
                }
                _ => {
                    *s = &s[clen..];
                    cur.push(ch);
                }
            }
        }
        if !restart {
            break;
        }
    }

    if !cur.is_empty() || !empty {
        if let Some(last) = words.last_mut() {
            last.push_str(&cur);
        } else {
            words.push(cur);
        }
    }
    Ok(words)
}

fn varsub(s: &mut &str, lookup: VarLookup<'_>) -> Result<Option<Vec<String>>, String> {
    if s.starts_with('{') {
        *s = &s[1..];
        let name = shname(s);
        if name.is_empty() {
            return Err(format!("missing variable name <{s}>"));
        }
        *s = &s[name.len()..];
        if s.starts_with('}') {
            *s = &s[1..];
            return Ok(lookup(name));
        }
        if !s.starts_with(':') {
            return Err(format!("bad variable name <{name}>"));
        }
        *s = &s[1..];
        let Some(end) = charin(s, "}")? else {
            return Err(format!("missing '}}': {{{name}:..."));
        };
        let spec = &s[..end];
        *s = &s[end + 1..];
        let Some(vals) = lookup(name) else {
            return Ok(None);
        };
        return Ok(Some(subsub(&vals, spec, lookup)?));
    }
    let name = shname(s);
    if name.is_empty() {
        return Err(format!("missing variable name <{s}>"));
    }
    *s = &s[name.len()..];
    Ok(lookup(name))
}

/// `${var:A%B=C%D}` pattern substitution (9front `varsub.c:subsub`).
fn subsub(vals: &[String], spec: &str, lookup: VarLookup<'_>) -> Result<Vec<String>, String> {
    let mut rest = spec;
    let a = extract_pat(&mut rest, "=%&", lookup)?;
    let mut b = Vec::new();
    let mut has_b = false;
    if rest.starts_with(['%', '&']) {
        rest = &rest[1..];
        b = extract_pat(&mut rest, "=", lookup)?;
        has_b = true;
    }
    let mut c = Vec::new();
    if rest.starts_with('=') {
        rest = &rest[1..];
        c = extract_pat(&mut rest, "%&", lookup)?;
    }
    let has_rhs_pct = rest.starts_with(['%', '&']);
    let d = if has_rhs_pct {
        stow(&rest[1..], lookup)?
    } else if !rest.is_empty() {
        stow(rest, lookup)?
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    for v in vals {
        let mut matched_words: Vec<String> = Vec::new();
        if let Some((mid_start, mid_len)) = submatch(v, &a, has_b.then_some(&b)) {
            if !c.is_empty() {
                matched_words.extend(c.iter().cloned());
            }
            if has_rhs_pct && mid_len > 0 {
                let mid = &v[mid_start..mid_start + mid_len];
                if let Some(last) = matched_words.last_mut() {
                    last.push_str(mid);
                } else {
                    matched_words.push(String::from(mid));
                }
            }
            if !d.is_empty() {
                if let Some(last) = matched_words.last_mut() {
                    last.push_str(&d[0]);
                    matched_words.extend(d.iter().skip(1).cloned());
                } else {
                    matched_words.extend(d.iter().cloned());
                }
            }
        }
        if matched_words.is_empty() {
            out.push(v.clone());
        } else {
            out.extend(matched_words);
        }
    }
    Ok(out)
}

fn extract_pat(rest: &mut &str, term: &str, lookup: VarLookup<'_>) -> Result<Vec<String>, String> {
    if let Some(pos) = charin(rest, term)? {
        let part = &rest[..pos];
        *rest = &rest[pos..];
        if part.is_empty() {
            Ok(Vec::new())
        } else {
            stow(part, lookup)
        }
    } else {
        let part = *rest;
        *rest = "";
        if part.is_empty() {
            Ok(Vec::new())
        } else {
            stow(part, lookup)
        }
    }
}

fn submatch(s: &str, a: &[String], b: Option<&Vec<String>>) -> Option<(usize, usize)> {
    let start = if a.is_empty() {
        0
    } else {
        a.iter().find_map(|p| s.starts_with(p.as_str()).then_some(p.len()))?
    };
    let rem = &s[start..];
    let mid_len = match b {
        None => rem.len(),
        Some(bs) if bs.is_empty() => rem.len(),
        Some(bs) => bs
            .iter()
            .find_map(|p| rem.ends_with(p.as_str()).then_some(rem.len() - p.len()))?,
    };
    Some((start, mid_len))
}

/// Expands internal and mkfile-defined `$var` / `${var}` references inside a
/// recipe for display (`shprint.c:shprint`), skipping single-quoted and
/// backquoted spans.
#[must_use]
pub fn shprint(
    recipe: &str,
    internal: &BTreeMap<String, Vec<String>>,
    weset: &BTreeMap<String, Vec<String>>,
) -> String {
    let mut out = String::with_capacity(recipe.len());
    let b = recipe.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let (ch, w) = r::utf::decode(&b[i..]);
        if ch == '$' {
            let start = i;
            i += 1;
            let (name, end) = if b.get(i) == Some(&b'{') {
                let nstart = i + 1;
                if let Some(rel) = recipe[nstart..].find('}') {
                    (&recipe[nstart..nstart + rel], nstart + rel + 1)
                } else {
                    (&recipe[nstart..], b.len())
                }
            } else {
                let name = shname(&recipe[i..]);
                (name, i + name.len())
            };
            if let Some(vals) = internal.get(name).or_else(|| weset.get(name)) {
                out.push_str(&words_to_string(vals));
            } else {
                out.push_str(&recipe[start..end]);
            }
            i = end;
            continue;
        }
        out.push(ch);
        i += w.max(1);
        if ch == '\'' {
            while i < b.len() {
                let (q, qw) = r::utf::decode(&b[i..]);
                out.push(q);
                i += qw.max(1);
                if q == '\'' {
                    break;
                }
            }
        } else if ch == '`' {
            while i < b.len() {
                let (q, qw) = r::utf::decode(&b[i..]);
                out.push(q);
                i += qw.max(1);
                if q == '}' {
                    break;
                }
                if q == '\'' {
                    while i < b.len() {
                        let (sq, sqw) = r::utf::decode(&b[i..]);
                        out.push(sq);
                        i += sqw.max(1);
                        if sq == '\'' {
                            break;
                        }
                    }
                }
            }
        }
    }
    out
}

/// Abbreviates a recipe string to at most 5 whitespace-separated fields with
/// `...` for error messages (9front `shprint.c:front`).
#[must_use]
pub fn front(s: &str) -> String {
    let fields: Vec<&str> = s.split([' ', '\t', '\n']).filter(|f| !f.is_empty()).collect();
    let chosen: Vec<&str> = if fields.len() > 5 {
        vec![fields[0], fields[1], fields[2], "...", fields[fields.len() - 1]]
    } else {
        fields
    };
    let mut out = String::new();
    for f in chosen {
        out.push_str(f);
        out.push(' ');
    }
    out
}

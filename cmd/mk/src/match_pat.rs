//! Pattern matching (`%`, `&`, and `:R:` regexes) for `mk`, ported from
//! 9front's `/sys/src/cmd/mk/match.c` and `graph.c`.

use alloc::string::String;

use regexp::{Reprog, Resub, regexec, regsub};

/// Matches `name` against a `%` or `&` metarule `template`.
/// `&` matches only stems containing neither `.` nor `/`.
#[must_use]
pub fn match_stem(name: &str, template: &str) -> Option<String> {
    let idx = template.find(['%', '&'])?;
    let meta = template.as_bytes()[idx];
    let prefix = &template[..idx];
    let suffix = &template[idx + 1..];
    if name.len() < prefix.len() + suffix.len() {
        return None;
    }
    if !name.starts_with(prefix) || !name.ends_with(suffix) {
        return None;
    }
    let stem = &name[prefix.len()..name.len() - suffix.len()];
    if meta == b'&' && stem.contains(['.', '/']) {
        return None;
    }
    Some(String::from(stem))
}

/// Replaces `%` and `&` in `template` with `stem` (9front `match.c:subst`).
#[must_use]
pub fn subst_stem(stem: &str, template: &str) -> String {
    let mut out = String::with_capacity(template.len() + stem.len());
    for ch in template.chars() {
        if ch == '%' || ch == '&' {
            out.push_str(stem);
        } else {
            out.push(ch);
        }
    }
    out
}

/// Number of captured regex subexpressions (`stem0..stem9`).
pub const NREGEXP: usize = 10;

/// Matches `name` against compiled regex `prog`, returning up to 10 captures.
#[must_use]
pub fn match_regex(name: &str, prog: &Reprog) -> Option<[Option<String>; NREGEXP]> {
    let mut subs = [Resub::default(); NREGEXP];
    if regexec(prog, name.as_bytes(), &mut subs) == 0 {
        return None;
    }
    let mut out: [Option<String>; NREGEXP] = Default::default();
    for (slot, sub) in out.iter_mut().zip(&subs) {
        if let (Some(sp), Some(ep)) = (sub.sp, sub.ep) {
            *slot = Some(String::from(&name[sp..ep]));
        }
    }
    Some(out)
}

/// Substitutes regex captures into `template` (`\0..\9` and `&`), matching
/// 9front `graph.c:regsub`.
#[must_use]
pub fn subst_regex(name: &str, template: &str, prog: &Reprog) -> String {
    let mut subs = [Resub::default(); NREGEXP];
    if regexec(prog, name.as_bytes(), &mut subs) == 0 {
        return String::from(template);
    }
    let buf = regsub(
        template.as_bytes(),
        name.as_bytes(),
        template.len() + name.len() * 4 + 64,
        &subs,
    );
    String::from_utf8_lossy(&buf).into_owned()
}

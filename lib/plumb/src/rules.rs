//! Plan 9 `plumb(6)` rules parser and evaluator powered by `lib/regexp`.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use regexp::{NSUBEXP, Resub, regcomp, regexec};

use crate::msg::{PlumbMsg, parse_attrs};

/// One parsed pattern or rewrite rule inside a [`RuleSet`].
#[derive(Debug, Clone)]
pub struct Pattern {
    pub obj: String,
    pub verb: String,
    pub arg: String,
}

/// One parsed `plumb <verb> <arg>` action inside a [`RuleSet`].
#[derive(Debug, Clone)]
pub struct Action {
    pub verb: String,
    pub arg: String,
}

/// A blank-line-separated group of patterns and actions.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    pub patterns: Vec<Pattern>,
    pub actions: Vec<Action>,
}

/// Compiled plumbing ruleset table plus declared port names.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub vars: BTreeMap<String, String>,
    pub sets: Vec<RuleSet>,
    pub ports: Vec<String>,
}

/// Outcome of evaluating [`Rules::evaluate`] against a [`PlumbMsg`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Deliver `msg` to destination port `port`.
    Port { port: String, msg: PlumbMsg },
    /// Launch external command `cmd` (from `plumb start ...`).
    Start { cmd: String, wdir: String },
}

/// Host/guest filesystem probe callback for `isfile` / `isdir` verbs.
pub trait FsProbe {
    fn is_file(&self, path: &str) -> bool;
    fn is_dir(&self, path: &str) -> bool;
}

impl Rules {
    /// Parses a `plumb(6)` rules file, resolving `include <file>` via `loader`.
    pub fn parse<F>(text: &str, mut loader: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut rules = Self::default();
        parse_into(text, &mut rules, &mut loader, 0);
        // Ensure standard default ports exist if none declared.
        if !rules.ports.iter().any(|p| p == "edit") {
            rules.ports.push(String::from("edit"));
        }
        rules
    }

    /// Evaluates `msg` against all rulesets in order.
    #[must_use]
    pub fn evaluate(&self, orig: &PlumbMsg, probe: &dyn FsProbe) -> Option<Route> {
        for set in &self.sets {
            if set.patterns.is_empty() {
                continue;
            }
            if let Some(route) = eval_set(set, &self.vars, orig, probe) {
                return Some(route);
            }
        }
        // Fallback: if msg.dst names an existing port, deliver unchanged.
        if !orig.dst.is_empty() && self.ports.iter().any(|p| p == &orig.dst) {
            return Some(Route::Port {
                port: orig.dst.clone(),
                msg: orig.clone(),
            });
        }
        None
    }
}

fn parse_into<F>(text: &str, out: &mut Rules, loader: &mut F, depth: usize)
where
    F: FnMut(&str) -> Option<String>,
{
    if depth > 8 {
        return;
    }
    let mut cur = RuleSet::default();
    let flush_set = |cur: &mut RuleSet, out: &mut Rules| {
        if !cur.patterns.is_empty() || !cur.actions.is_empty() {
            for act in &cur.actions {
                if act.verb == "to" && !act.arg.is_empty() && !out.ports.iter().any(|p| p == &act.arg) {
                    out.ports.push(act.arg.clone());
                }
            }
            out.sets.push(core::mem::take(cur));
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            flush_set(&mut cur, out);
            continue;
        }
        if let Some(inc) = line.strip_prefix("include ") {
            let inc_name = inc.trim();
            if let Some(included) = loader(inc_name) {
                parse_into(&included, out, loader, depth + 1);
            }
            continue;
        }
        // Variable definition `name=value` (only when outside a pattern/action with no leading space before `=`).
        if let Some((k, v)) = parse_var_def(line) {
            let expanded = expand_vars(v, &out.vars, &[]);
            out.vars.insert(String::from(k), expanded);
            continue;
        }
        let Some((obj, verb, arg)) = split_rule_line(line) else {
            continue;
        };
        if obj == "plumb" {
            cur.actions.push(Action {
                verb: String::from(verb),
                arg: String::from(arg),
            });
        } else {
            cur.patterns.push(Pattern {
                obj: String::from(obj),
                verb: String::from(verb),
                arg: String::from(arg),
            });
        }
    }
    flush_set(&mut cur, out);
}

fn parse_var_def(line: &str) -> Option<(&str, &str)> {
    let eq = line.find('=')?;
    let key = &line[..eq];
    if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Some((key, &line[eq + 1..]))
    } else {
        None
    }
}

fn split_rule_line(line: &str) -> Option<(&str, &str, &str)> {
    let mut it = line.split_ascii_whitespace();
    let obj = it.next()?;
    let verb = it.next()?;
    let after_obj = line.strip_prefix(obj)?.trim_start();
    let arg = after_obj.strip_prefix(verb)?.trim_start();
    Some((obj, verb, arg))
}

#[allow(clippy::too_many_lines)]
fn eval_set(
    set: &RuleSet,
    global_vars: &BTreeMap<String, String>,
    orig: &PlumbMsg,
    probe: &dyn FsProbe,
) -> Option<Route> {
    let mut msg = orig.clone();
    let mut locals = global_vars.clone();
    locals.insert(String::from("src"), msg.src.clone());
    locals.insert(String::from("dst"), msg.dst.clone());
    locals.insert(String::from("wdir"), msg.wdir.clone());
    locals.insert(String::from("type"), msg.kind.clone());
    locals.insert(String::from("data"), String::from(msg.data_str()));
    let mut subs: Vec<String> = Vec::new();

    for pat in &set.patterns {
        let arg = expand_vars(&pat.arg, &locals, &subs);
        let target_val = match pat.obj.as_str() {
            "src" => msg.src.clone(),
            "dst" => msg.dst.clone(),
            "wdir" => msg.wdir.clone(),
            "type" => msg.kind.clone(),
            "data" => String::from(msg.data_str()),
            "arg" => arg.clone(),
            _ => String::new(),
        };

        match pat.verb.as_str() {
            "is" => {
                if target_val != arg {
                    return None;
                }
            }
            "matches" => {
                // Anchor full-string match per plumb(6).
                let anchored = format!("^({arg})$");
                let prog = regcomp(anchored.as_bytes()).ok()?;
                let mut m = [Resub::default(); NSUBEXP];
                if regexec(&prog, target_val.as_bytes(), &mut m) <= 0 {
                    return None;
                }
                subs.clear();
                // m[0] is whole match, m[1] is our wrapping outer group, m[2..] are user groups $1..
                if let (Some(s), Some(e)) = (m[0].sp, m[0].ep) {
                    subs.push(String::from(&target_val[s..e]));
                } else {
                    subs.push(String::new());
                }
                for slot in &m[2..] {
                    if let (Some(s), Some(e)) = (slot.sp, slot.ep) {
                        subs.push(String::from(&target_val[s..e]));
                    } else {
                        subs.push(String::new());
                    }
                }
            }
            "isfile" => {
                let candidate = resolve_path(&msg.wdir, &arg);
                if !probe.is_file(&candidate) {
                    return None;
                }
                locals.insert(String::from("file"), candidate);
            }
            "isdir" => {
                let candidate = resolve_path(&msg.wdir, &arg);
                if !probe.is_dir(&candidate) {
                    return None;
                }
                locals.insert(String::from("dir"), candidate);
            }
            "set" => match pat.obj.as_str() {
                "src" => {
                    msg.src.clone_from(&arg);
                    locals.insert(String::from("src"), arg);
                }
                "dst" => {
                    msg.dst.clone_from(&arg);
                    locals.insert(String::from("dst"), arg);
                }
                "wdir" => {
                    msg.wdir.clone_from(&arg);
                    locals.insert(String::from("wdir"), arg);
                }
                "type" => {
                    msg.kind.clone_from(&arg);
                    locals.insert(String::from("type"), arg);
                }
                "data" => {
                    msg.data = arg.as_bytes().to_vec();
                    locals.insert(String::from("data"), arg);
                }
                _ => {}
            },
            "add" if pat.obj == "attr" => {
                for (k, v) in parse_attrs(&arg) {
                    msg.set_attr(&k, &v);
                }
            }
            "delete" if pat.obj == "attr" => {
                msg.delete_attr(&arg);
            }
            _ => return None,
        }
    }

    for act in &set.actions {
        let arg = expand_vars(&act.arg, &locals, &subs);
        match act.verb.as_str() {
            "to" => {
                msg.dst.clone_from(&arg);
                return Some(Route::Port { port: arg, msg });
            }
            "start" => {
                return Some(Route::Start {
                    cmd: arg,
                    wdir: msg.wdir.clone(),
                });
            }
            _ => {}
        }
    }
    None
}

fn resolve_path(wdir: &str, p: &str) -> String {
    let raw = if p.starts_with('/') || wdir.is_empty() {
        r::cleanname(p.as_bytes())
    } else {
        r::cleanname(format!("{wdir}/{p}").as_bytes())
    };
    String::from_utf8_lossy(&raw).into_owned()
}

fn expand_vars(input: &str, vars: &BTreeMap<String, String>, subs: &[String]) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'$' {
                out.push('$');
                i += 2;
                continue;
            }
            if bytes[i + 1].is_ascii_digit() {
                let idx = usize::from(bytes[i + 1] - b'0');
                if let Some(s) = subs.get(idx) {
                    out.push_str(s);
                }
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                let name = &input[start..end];
                if let Some(val) = vars.get(name) {
                    out.push_str(val);
                }
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("valid utf8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

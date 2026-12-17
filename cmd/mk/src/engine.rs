//! `mk` parser, dependency graph builder, and parallel job executor,
//! ported from 9front's `/sys/src/cmd/mk` (`parse.c`, `lex.c`, `rule.c`,
//! `graph.c`, `mk.c`, `recipe.c`, `run.c`, `env.c`, `file.c`).

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use regexp::{Reprog, regcomp};

use crate::match_pat::{NREGEXP, match_regex, match_stem, subst_regex, subst_stem};
use crate::word::{charin, front, push_rc_quoted, shname, shprint, stow, words_to_string};

/// OS/host abstraction for [`Mk`].
pub trait Sys {
    fn read_file(&mut self, path: &str) -> Result<String, String>;
    /// Returns file mtime (`>= 1`) if it exists, or `None` if it does not.
    fn mtime(&mut self, path: &str) -> Option<i64>;
    fn exists(&mut self, path: &str) -> bool {
        self.mtime(path).is_some()
    }
    fn touch(&mut self, path: &str) -> Result<(), String>;
    fn remove(&mut self, path: &str) -> Result<(), String>;
    fn cwd(&mut self) -> Option<String>;
    fn now(&mut self) -> i64;
    fn pid(&mut self) -> u64;
    fn read_env(&mut self) -> Vec<(String, Vec<String>)>;
    fn spawn_sh(&mut self, recipe: &str, stop_on_err: bool, env: &[(String, Vec<String>)]) -> Result<u64, String>;
    fn wait_any(&mut self) -> Option<(u64, String)>;
    fn run_capture(&mut self, cmd: &str, env: &[(String, Vec<String>)]) -> Result<(String, bool), String>;
    fn write_out(&mut self, data: &[u8]);
    fn write_err(&mut self, data: &[u8]);
}

/// CLI options for a `mk` invocation.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Options {
    pub aflag: bool,
    pub iflag: bool,
    pub kflag: bool,
    pub nflag: bool,
    pub sflag: bool,
    pub tflag: bool,
    pub uflag: bool,
    pub explain: bool,
    pub files: Vec<String>,
    pub whatif: Vec<String>,
    pub overrides: Vec<String>,
    pub targets: Vec<String>,
    pub mkflags: Vec<String>,
    pub mkargs: Vec<String>,
}

// Rule attribute bitflags (matching 9front `mk.h`).
const ATTR_META: u16 = 0x0001;
const ATTR_UPD: u16 = 0x0004;
const ATTR_QUIET: u16 = 0x0008;
const ATTR_VIR: u16 = 0x0010;
const ATTR_REGEXP: u16 = 0x0020;
const ATTR_NOREC: u16 = 0x0040;
const ATTR_DEL: u16 = 0x0080;
const ATTR_NOVIRT: u16 = 0x0100;
const ATTR_NOMINUSE: u16 = 0x1000;

// Node state flags (matching 9front `mk.h`).
const NODE_VIRTUAL: u16 = 0x0001;
const NODE_CYCLE: u16 = 0x0002;
const NODE_READY: u16 = 0x0004;
const NODE_CANPRETEND: u16 = 0x0008;
const NODE_PRETENDING: u16 = 0x0010;
const NODE_NOTMADE: u16 = 0x0020;
const NODE_BEINGMADE: u16 = 0x0040;
const NODE_MADE: u16 = 0x0080;
const NODE_PROBABLE: u16 = 0x0100;
const NODE_VACUOUS: u16 = 0x0200;
const NODE_NORECIPE: u16 = 0x0400;
const NODE_DELETE: u16 = 0x0800;

const INTERNAL_VARS: &[&str] = &[
    "target",
    "stem",
    "prereq",
    "pid",
    "nproc",
    "newprereq",
    "alltarget",
    "newmember",
    "stem0",
    "stem1",
    "stem2",
    "stem3",
    "stem4",
    "stem5",
    "stem6",
    "stem7",
    "stem8",
    "stem9",
];

#[derive(Debug, Clone)]
struct Rule {
    target: String,
    tail: Vec<String>,
    recipe: String,
    attr: u16,
    line: usize,
    file: String,
    alltargets: Vec<String>,
    pat: Option<Reprog>,
    prog: Option<String>,
}

#[derive(Debug, Clone)]
struct Arc {
    node: Option<usize>,
    rule: usize,
    stem: String,
    prog: Option<String>,
    captures: [Option<String>; NREGEXP],
    togo: bool,
}

#[derive(Debug, Clone)]
struct Node {
    name: String,
    time: i64,
    flags: u16,
    prereqs: Vec<Arc>,
}

#[derive(Debug, Clone)]
struct Job {
    rule: usize,
    nodes: Vec<usize>,
    stem: String,
    captures: [Option<String>; NREGEXP],
    prereq: Vec<String>,
    newprereq: Vec<String>,
    target: Vec<String>,
    alltarget: Vec<String>,
}

struct RunningJob {
    pid: u64,
    slot: usize,
    job: Job,
}

/// Runs `mk` with `opts` over `sys`. Returns `true` on success or `false`
/// after printing diagnostics to `sys.write_err`.
pub fn run(opts: Options, sys: &mut dyn Sys) -> bool {
    let mut mk = Mk::new(opts, sys);
    mk.execute().is_ok()
}

struct Mk<'a> {
    opts: Options,
    sys: &'a mut dyn Sys,
    vars: BTreeMap<String, Vec<String>>,
    noexport: BTreeSet<String>,
    overridden: BTreeSet<String>,
    weset: BTreeSet<String>,
    time_cache: BTreeMap<String, i64>,
    ood_cache: BTreeMap<String, bool>,
    rules: Vec<Rule>,
    target_rules: BTreeMap<String, Vec<usize>>,
    metarules: Vec<usize>,
    default_targets: Vec<String>,
    nodes: Vec<Node>,
    node_by_name: BTreeMap<String, usize>,
    pending: VecDeque<Job>,
    running: Vec<RunningJob>,
    nproclimit: usize,
    nreps: usize,
    runerrs: usize,
    cur_file: String,
    cur_line: usize,
}

impl<'a> Mk<'a> {
    fn new(mut opts: Options, sys: &'a mut dyn Sys) -> Self {
        if opts.aflag {
            opts.iflag = true;
        }
        Self {
            opts,
            sys,
            vars: BTreeMap::new(),
            noexport: BTreeSet::new(),
            overridden: BTreeSet::new(),
            weset: BTreeSet::new(),
            time_cache: BTreeMap::new(),
            ood_cache: BTreeMap::new(),
            rules: Vec::new(),
            target_rules: BTreeMap::new(),
            metarules: Vec::new(),
            default_targets: Vec::new(),
            nodes: Vec::new(),
            node_by_name: BTreeMap::new(),
            pending: VecDeque::new(),
            running: Vec::new(),
            nproclimit: 1,
            nreps: 1,
            runerrs: 0,
            cur_file: String::from("command line args"),
            cur_line: 1,
        }
    }

    fn out(&mut self, s: &str) {
        self.sys.write_out(s.as_bytes());
    }

    fn err(&mut self, s: &str) {
        self.sys.write_err(s.as_bytes());
    }

    fn synerr(&mut self, line: usize, msg: &str) {
        let s = format!("mk: {}:{line}: syntax error; {msg}\n", self.cur_file);
        self.err(&s);
    }

    fn execute(&mut self) -> Result<(), ()> {
        // 1. Import initial environment (skipping internal mk vars and bad names).
        let env = self.sys.read_env();
        for (k, v) in env {
            if !v.is_empty() && shname(&k) == k && !INTERNAL_VARS.contains(&k.as_str()) {
                self.vars.insert(k, v);
            }
        }

        // 2. Command-line `var=val` overrides, `MKFLAGS`, `MKARGS`.
        let overrides = self.opts.overrides.clone();
        for ov in &overrides {
            self.var_override(ov)?;
        }
        let mkflags = self.opts.mkflags.clone();
        let mkargs = self.opts.mkargs.clone();
        self.vars.insert(String::from("MKFLAGS"), mkflags);
        self.vars.insert(String::from("MKARGS"), mkargs);

        // 3. Parse mkfile(s).
        let files = self.opts.files.clone();
        if files.is_empty() {
            if self.sys.exists("mkfile") {
                let text = match self.sys.read_file("mkfile") {
                    Ok(t) => t,
                    Err(e) => {
                        self.err(&format!("mkfile: {e}\n"));
                        return Err(());
                    }
                };
                self.parse_text("mkfile", &text)?;
            }
        } else {
            for f in &files {
                let text = match self.sys.read_file(f) {
                    Ok(t) => t,
                    Err(e) => {
                        self.err(&format!("{f}: {e}\n"));
                        return Err(());
                    }
                };
                self.parse_text(f, &text)?;
            }
        }

        // 4. `-w` what-if timestamps.
        if !self.opts.whatif.is_empty() {
            let t = self.sys.now().max(1);
            let whatifs = self.opts.whatif.clone();
            for item in &whatifs {
                for name in item.split([' ', ',', '\n']).filter(|s| !s.is_empty()) {
                    self.time_cache.insert(String::from(name), t);
                }
            }
        }

        // 5. Run requested or default targets.
        let targets = self.opts.targets.clone();
        if targets.is_empty() {
            if self.default_targets.is_empty() {
                self.err("mk: nothing to mk\n");
                return Err(());
            }
            let defs = self.default_targets.clone();
            for t in &defs {
                self.mk_target(t)?;
            }
        } else if self.opts.sflag || targets.len() == 1 {
            for t in &targets {
                self.mk_target(t)?;
            }
        } else {
            let synth = String::from("command line args");
            self.add_rules(core::slice::from_ref(&synth), &targets, "", ATTR_VIR, 0, None)?;
            self.mk_target(&synth)?;
        }

        if self.runerrs > 0 { Err(()) } else { Ok(()) }
    }

    fn export_env_list(&self, internal: Option<&BTreeMap<String, Vec<String>>>) -> Vec<(String, Vec<String>)> {
        let mut out = Vec::new();
        for (k, v) in &self.vars {
            if self.noexport.contains(k) || INTERNAL_VARS.contains(&k.as_str()) {
                continue;
            }
            out.push((k.clone(), v.clone()));
        }
        if let Some(int_map) = internal {
            for &name in INTERNAL_VARS {
                let vals = int_map.get(name).cloned().unwrap_or_default();
                out.push((String::from(name), vals));
            }
        }
        out
    }

    fn lookup_var(&self, name: &str) -> Option<Vec<String>> {
        self.vars.get(name).cloned()
    }

    fn stow_line(&mut self, s: &str) -> Result<Vec<String>, ()> {
        let lookup = |name: &str| self.vars.get(name).cloned();
        stow(s, &lookup).map_err(|e| {
            self.synerr(self.cur_line, &e);
        })
    }

    fn var_override(&mut self, line: &str) -> Result<(), ()> {
        let prev_file = core::mem::replace(&mut self.cur_file, String::from("command line args"));
        let res = match self.parse_head(line)? {
            Head::Assign { head, tail, noexport } => self.do_assign(head, tail, noexport, true),
            _ => Ok(()),
        };
        self.cur_file = prev_file;
        res
    }

    fn do_assign(&mut self, head: Vec<String>, tail: Vec<String>, noexport: bool, is_override: bool) -> Result<(), ()> {
        if head.len() != 1 {
            self.synerr(self.cur_line, "multiple vars on left side of assignment");
            return Err(());
        }
        let name = head.into_iter().next().expect("1 var");
        let should_set = if self.overridden.contains(&name) {
            is_override
        } else {
            if is_override {
                self.overridden.insert(name.clone());
            }
            true
        };
        if should_set {
            self.vars.insert(name.clone(), tail);
            self.weset.insert(name.clone());
        }
        if noexport {
            self.noexport.insert(name);
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn parse_text(&mut self, file: &str, text: &str) -> Result<(), ()> {
        let prev_file = core::mem::replace(&mut self.cur_file, String::from(file));
        let prev_line = core::mem::replace(&mut self.cur_line, 1);

        let chars: Vec<char> = text.chars().collect();
        let mut pos = 0usize;
        let res = (|| -> Result<(), ()> {
            while let Some((line, hline)) = self.assline(&chars, &mut pos)? {
                match self.parse_head(&line)? {
                    Head::IncludeFile(tail) => {
                        let p = words_to_string(&tail);
                        if p.is_empty() {
                            self.synerr(hline, "missing include file name");
                            return Err(());
                        }
                        match self.sys.read_file(&p) {
                            Ok(sub) => self.parse_text(&p, &sub)?,
                            Err(e) => {
                                self.err(&format!("warning: skipping missing include file: {p}: {e}\n"));
                            }
                        }
                    }
                    Head::IncludePipe(tail) => {
                        let cmd = words_to_string(&tail);
                        if cmd.is_empty() {
                            self.synerr(hline, "missing include program name");
                            return Err(());
                        }
                        let env = self.export_env_list(None);
                        match self.sys.run_capture(&cmd, &env) {
                            Ok((sub, ok)) => {
                                self.parse_text(&cmd, &sub)?;
                                if !ok {
                                    self.err("bad include program status\n");
                                    return Err(());
                                }
                            }
                            Err(e) => {
                                self.err(&format!("warning: skipping missing program file: {cmd}: {e}\n"));
                            }
                        }
                    }
                    Head::Rule { head, tail, attr, prog } => {
                        let body = self.read_body(&chars, &mut pos);
                        self.add_rules(&head, &tail, &body, attr, hline, prog.as_deref())?;
                    }
                    Head::Assign { head, tail, noexport } => {
                        self.do_assign(head, tail, noexport, false)?;
                    }
                    Head::Unknown => {
                        self.synerr(hline, "expected one of :<=");
                        return Err(());
                    }
                }
            }
            Ok(())
        })();

        self.cur_file = prev_file;
        self.cur_line = prev_line;
        res
    }

    /// Reads next logical header line (`lex.c:assline`), skipping blank lines
    /// and comments, eliding `\`-newlines, and executing backquote commands.
    fn assline(&mut self, chars: &[char], pos: &mut usize) -> Result<Option<(String, usize)>, ()> {
        let mut buf = String::new();
        let mut start_line = self.cur_line;
        while let Some(c) = self.next_char(chars, pos, true) {
            if buf.is_empty() {
                start_line = self.cur_line;
            }
            match c {
                '\r' => {}
                '\n' => {
                    if !buf.is_empty() {
                        return Ok(Some((buf, start_line)));
                    }
                }
                '\'' => {
                    buf.push('\'');
                    self.read_squote(chars, pos, &mut buf)?;
                }
                '`' => {
                    self.read_bquote(chars, pos, &mut buf)?;
                }
                '#' => {
                    let mut lastc = '#';
                    while *pos < chars.len() {
                        let ch = chars[*pos];
                        *pos += 1;
                        if ch == '\n' {
                            self.cur_line += 1;
                            break;
                        }
                        if ch != '\r' {
                            lastc = ch;
                        }
                    }
                    if lastc != '\\' && !buf.is_empty() {
                        return Ok(Some((buf, start_line)));
                    }
                }
                _ => buf.push(c),
            }
        }
        if buf.is_empty() {
            Ok(None)
        } else {
            Ok(Some((buf, start_line)))
        }
    }

    fn next_char(&mut self, chars: &[char], pos: &mut usize, elide: bool) -> Option<char> {
        loop {
            let c = *chars.get(*pos)?;
            *pos += 1;
            if c == '\\' && chars.get(*pos) == Some(&'\n') {
                *pos += 1;
                self.cur_line += 1;
                if elide {
                    continue;
                }
                return Some(' ');
            }
            if c == '\n' {
                self.cur_line += 1;
            }
            return Some(c);
        }
    }

    fn read_squote(&mut self, chars: &[char], pos: &mut usize, out: &mut String) -> Result<(), ()> {
        let line = self.cur_line;
        while let Some(c) = self.next_char(chars, pos, false) {
            if c == '\'' {
                out.push('\'');
                if chars.get(*pos) == Some(&'\'') {
                    *pos += 1;
                    out.push('\'');
                    continue;
                }
                return Ok(());
            }
            out.push(c);
        }
        self.synerr(line, "missing closing '");
        Err(())
    }

    fn read_bquote(&mut self, chars: &[char], pos: &mut usize, out: &mut String) -> Result<(), ()> {
        let line = self.cur_line;
        while matches!(chars.get(*pos), Some(' ' | '\t')) {
            *pos += 1;
        }
        let term = if chars.get(*pos) == Some(&'{') {
            *pos += 1;
            while matches!(chars.get(*pos), Some(' ' | '\t')) {
                *pos += 1;
            }
            '}'
        } else {
            '`'
        };
        let mut depth = 1usize;
        let mut cmd = String::new();
        while let Some(c) = self.next_char(chars, pos, false) {
            if c == '{' && term == '}' {
                depth += 1;
            }
            if c == term {
                depth -= 1;
                if depth == 0 {
                    cmd.push('\n');
                    let env = self.export_env_list(None);
                    if let Ok((captured, _)) = self.sys.run_capture(&cmd, &env) {
                        let trimmed = captured.strip_suffix('\n').unwrap_or(&captured);
                        out.push_str(trimmed);
                    }
                    return Ok(());
                }
            }
            if c == '\n' {
                break;
            }
            if c == '\'' {
                cmd.push('\'');
                self.read_squote(chars, pos, &mut cmd)?;
                continue;
            }
            cmd.push(c);
        }
        self.synerr(line, &format!("missing closing {term} after `"));
        Err(())
    }

    fn read_body(&mut self, chars: &[char], pos: &mut usize) -> String {
        let mut body = String::new();
        let mut at_bol = true;
        while *pos < chars.len() {
            let c = chars[*pos];
            if at_bol {
                if c == '#' {
                    *pos += 1;
                    body.push('#');
                    at_bol = false;
                    continue;
                }
                if c == ' ' || c == '\t' {
                    *pos += 1;
                    at_bol = false;
                    continue;
                }
                break;
            }
            *pos += 1;
            body.push(c);
            if c == '\n' {
                self.cur_line += 1;
                at_bol = true;
            }
        }
        body
    }

    fn parse_head(&mut self, line: &str) -> Result<Head, ()> {
        let sep_idx = match charin(line, ":=<") {
            Ok(Some(idx)) => idx,
            Ok(None) => return Ok(Head::Unknown),
            Err(e) => {
                self.synerr(self.cur_line, &e);
                return Err(());
            }
        };
        let sep_ch = line.as_bytes()[sep_idx];
        let lhs = &line[..sep_idx];
        let mut rhs = &line[sep_idx + 1..];

        if sep_ch == b'<' {
            if let Some(rest) = rhs.strip_prefix('|') {
                let tail = self.stow_line(rest)?;
                return Ok(Head::IncludePipe(tail));
            }
            let tail = self.stow_line(rhs)?;
            return Ok(Head::IncludeFile(tail));
        }

        if sep_ch == b'=' {
            let mut noexport = false;
            if let Ok(Some(end)) = charin(rhs, "'= \t")
                && rhs.as_bytes()[end] == b'='
            {
                let attrs = &rhs[..end];
                for ch in attrs.chars() {
                    if ch == 'U' {
                        noexport = true;
                    } else {
                        self.synerr(self.cur_line, &format!("unknown attribute '{ch}'"));
                        return Err(());
                    }
                }
                rhs = &rhs[end + 1..];
            }
            let head = self.stow_line(lhs)?;
            if head.is_empty() {
                self.synerr(
                    self.cur_line.saturating_sub(1),
                    "no var on left side of assignment/rule",
                );
                return Err(());
            }
            let tail = self.stow_line(rhs)?;
            return Ok(Head::Assign { head, tail, noexport });
        }

        // Rule `head :[attrs]: tail`
        let mut attr = 0u16;
        let mut prog: Option<String> = None;
        if !rhs.is_empty() && !rhs.starts_with([' ', '\t']) {
            let mut bytes_idx = 0usize;
            let mut closed = false;
            while bytes_idx < rhs.len() {
                let ch = rhs[bytes_idx..].chars().next().expect("non-empty");
                bytes_idx += ch.len_utf8();
                if ch == ':' {
                    closed = true;
                    break;
                }
                match ch {
                    'D' => attr |= ATTR_DEL,
                    'E' => attr |= ATTR_NOMINUSE,
                    'n' => attr |= ATTR_NOVIRT,
                    'N' => attr |= ATTR_NOREC,
                    'Q' => attr |= ATTR_QUIET,
                    'R' => attr |= ATTR_REGEXP,
                    'U' => attr |= ATTR_UPD,
                    'V' => attr |= ATTR_VIR,
                    'P' => {
                        let rest = &rhs[bytes_idx..];
                        let Some(colon) = rest.find(':') else {
                            self.synerr(self.cur_line, "missing trailing :");
                            return Err(());
                        };
                        prog = Some(String::from(&rest[..colon]));
                        bytes_idx += colon + 1;
                        closed = true;
                        break;
                    }
                    _ => {
                        self.synerr(self.cur_line, &format!("unknown attribute '{ch}'"));
                        return Err(());
                    }
                }
            }
            if !closed {
                self.synerr(self.cur_line, "missing trailing :");
                return Err(());
            }
            rhs = &rhs[bytes_idx..];
        }

        let head = self.stow_line(lhs)?;
        if head.is_empty() {
            self.synerr(
                self.cur_line.saturating_sub(1),
                "no var on left side of assignment/rule",
            );
            return Err(());
        }
        let tail = self.stow_line(rhs)?;
        Ok(Head::Rule { head, tail, attr, prog })
    }

    fn add_rules(
        &mut self,
        head: &[String],
        tail: &[String],
        body: &str,
        attr: u16,
        line: usize,
        prog: Option<&str>,
    ) -> Result<(), ()> {
        if self.default_targets.is_empty() && attr & ATTR_REGEXP == 0 && !head.iter().any(|w| w.contains(['%', '&'])) {
            self.default_targets = head.to_vec();
        }
        for target in head {
            self.add_rule(target, tail, body, head, attr, line, prog.map(String::from))?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn add_rule(
        &mut self,
        target: &str,
        tail: &[String],
        body: &str,
        alltargets: &[String],
        mut attr: u16,
        line: usize,
        prog: Option<String>,
    ) -> Result<(), ()> {
        let is_meta = (attr & ATTR_REGEXP != 0) || target.contains(['%', '&']);
        if is_meta {
            attr |= ATTR_META;
        }
        let pat = if attr & ATTR_REGEXP != 0 {
            match regcomp(target.as_bytes()) {
                Ok(p) => Some(p),
                Err(e) => {
                    self.err(&format!(
                        "mk: {}:{line}: regular expression error; {e}\n",
                        self.cur_file
                    ));
                    return Err(());
                }
            }
        } else {
            None
        };

        // Reuse existing rule with identical target and prerequisites (9front `rule.c:17-22`).
        if let Some(existing_ids) = self.target_rules.get(target) {
            for &rid in existing_ids {
                if self.rules[rid].tail == tail {
                    let r = &mut self.rules[rid];
                    r.recipe = String::from(body);
                    r.line = line;
                    r.file.clone_from(&self.cur_file);
                    r.attr = attr;
                    r.alltargets = alltargets.to_vec();
                    r.prog = prog;
                    r.pat = pat;
                    return Ok(());
                }
            }
        }

        let id = self.rules.len();
        self.rules.push(Rule {
            target: String::from(target),
            tail: tail.to_vec(),
            recipe: String::from(body),
            attr,
            line,
            file: self.cur_file.clone(),
            alltargets: alltargets.to_vec(),
            pat,
            prog,
        });
        self.target_rules.entry(String::from(target)).or_default().push(id);
        if is_meta {
            self.metarules.push(id);
        }
        Ok(())
    }

    fn time_of(&mut self, name: &str, force: bool) -> i64 {
        if !force && let Some(&t) = self.time_cache.get(name) {
            return t;
        }
        let t = self.sys.mtime(name).unwrap_or(0);
        if t > 0 {
            self.time_cache.insert(String::from(name), t);
        }
        t
    }

    fn new_node(&mut self, name: &str) -> usize {
        if let Some(&id) = self.node_by_name.get(name) {
            return id;
        }
        let time = self.time_of(name, false);
        let id = self.nodes.len();
        self.nodes.push(Node {
            name: String::from(name),
            time,
            flags: if time > 0 { NODE_PROBABLE } else { 0 },
            prereqs: Vec::new(),
        });
        self.node_by_name.insert(String::from(name), id);
        id
    }

    fn build_graph(&mut self, target: &str) -> Result<usize, ()> {
        let mut cnt = vec![0usize; self.rules.len()];
        let root = self.apply_rules(target, &mut cnt);
        self.cycle_check(root)?;
        self.nodes[root].flags |= NODE_PROBABLE;
        self.prune_vacuous(root);
        self.check_ambiguous(root)?;
        self.propagate_attrs(root);
        Ok(root)
    }

    #[allow(clippy::too_many_lines)]
    fn apply_rules(&mut self, target: &str, cnt: &mut [usize]) -> usize {
        if let Some(&id) = self.node_by_name.get(target) {
            return id;
        }
        let nid = self.new_node(target);
        let mut arcs = Vec::new();
        let mut has_vir_direct = false;

        // Direct (non-meta) rules.
        let direct_ids = self.target_rules.get(target).cloned().unwrap_or_default();
        for rid in direct_ids {
            let (attr, tail, has_recipe, prog) = {
                let r = &self.rules[rid];
                (r.attr, r.tail.clone(), !r.recipe.is_empty(), r.prog.clone())
            };
            if attr & ATTR_META != 0 {
                continue;
            }
            if !has_recipe && tail.is_empty() {
                continue;
            }
            if cnt[rid] >= self.nreps {
                continue;
            }
            cnt[rid] += 1;
            self.nodes[nid].flags |= NODE_PROBABLE;
            if attr & ATTR_VIR != 0 {
                has_vir_direct = true;
            }
            if tail.is_empty() {
                arcs.push(Arc {
                    node: None,
                    rule: rid,
                    stem: String::new(),
                    prog,
                    captures: Default::default(),
                    togo: false,
                });
            } else {
                for dep in &tail {
                    let dep_id = self.apply_rules(dep, cnt);
                    arcs.push(Arc {
                        node: Some(dep_id),
                        rule: rid,
                        stem: String::new(),
                        prog: prog.clone(),
                        captures: Default::default(),
                        togo: false,
                    });
                }
            }
            cnt[rid] -= 1;
        }

        // Metarules.
        let meta_ids = self.metarules.clone();
        for rid in meta_ids {
            let (attr, r_target, tail, has_recipe, prog, pat) = {
                let r = &self.rules[rid];
                (
                    r.attr,
                    r.target.clone(),
                    r.tail.clone(),
                    !r.recipe.is_empty(),
                    r.prog.clone(),
                    r.pat.clone(),
                )
            };
            if !has_recipe && tail.is_empty() {
                continue;
            }
            if attr & ATTR_NOVIRT != 0 && has_vir_direct {
                continue;
            }
            let (stem, captures) = if attr & ATTR_REGEXP != 0 {
                let Some(ref re) = pat else { continue };
                let Some(caps) = match_regex(target, re) else {
                    continue;
                };
                (String::new(), caps)
            } else {
                let Some(st) = match_stem(target, &r_target) else {
                    continue;
                };
                (st, Default::default())
            };
            if cnt[rid] >= self.nreps {
                continue;
            }
            cnt[rid] += 1;
            if tail.is_empty() {
                arcs.push(Arc {
                    node: None,
                    rule: rid,
                    stem,
                    prog,
                    captures,
                    togo: false,
                });
            } else {
                for dep in &tail {
                    let dep_name = if let Some(ref re) = pat {
                        subst_regex(target, dep, re)
                    } else {
                        subst_stem(&stem, dep)
                    };
                    let dep_id = self.apply_rules(&dep_name, cnt);
                    arcs.push(Arc {
                        node: Some(dep_id),
                        rule: rid,
                        stem: stem.clone(),
                        prog: prog.clone(),
                        captures: captures.clone(),
                        togo: false,
                    });
                }
            }
            cnt[rid] -= 1;
        }

        self.nodes[nid].prereqs.extend(arcs);
        nid
    }

    fn cycle_check(&mut self, nid: usize) -> Result<(), ()> {
        if self.nodes[nid].flags & NODE_CYCLE != 0 && !self.nodes[nid].prereqs.is_empty() {
            let name = self.nodes[nid].name.clone();
            self.err(&format!("mk: cycle in graph detected at target {name}\n"));
            return Err(());
        }
        self.nodes[nid].flags |= NODE_CYCLE;
        let deps: Vec<usize> = self.nodes[nid].prereqs.iter().filter_map(|a| a.node).collect();
        for d in deps {
            self.cycle_check(d)?;
        }
        self.nodes[nid].flags &= !NODE_CYCLE;
        Ok(())
    }

    fn prune_vacuous(&mut self, nid: usize) -> bool {
        if self.nodes[nid].flags & NODE_READY != 0 {
            return self.nodes[nid].flags & NODE_VACUOUS != 0;
        }
        self.nodes[nid].flags |= NODE_READY;
        let mut vac = self.nodes[nid].flags & NODE_PROBABLE == 0;
        let n_arcs = self.nodes[nid].prereqs.len();
        for idx in 0..n_arcs {
            let dep = self.nodes[nid].prereqs[idx].node;
            let is_meta = self.rules[self.nodes[nid].prereqs[idx].rule].attr & ATTR_META != 0;
            if let Some(d) = dep
                && self.prune_vacuous(d)
                && is_meta
            {
                self.nodes[nid].prereqs[idx].togo = true;
            } else {
                vac = false;
            }
        }
        // Keep all arcs of any rule that has at least one non-vacuous arc.
        let kept_rules: BTreeSet<usize> = self.nodes[nid]
            .prereqs
            .iter()
            .filter(|a| !a.togo)
            .map(|a| a.rule)
            .collect();
        self.nodes[nid]
            .prereqs
            .retain(|a| !a.togo || kept_rules.contains(&a.rule));
        if vac {
            self.nodes[nid].flags |= NODE_VACUOUS;
        }
        vac
    }

    fn check_ambiguous(&mut self, nid: usize) -> Result<(), ()> {
        let deps: Vec<usize> = self.nodes[nid].prereqs.iter().filter_map(|a| a.node).collect();
        for d in deps {
            self.check_ambiguous(d)?;
        }
        let mut chosen: Option<(usize, usize)> = None; // (arc_idx, rule_id)
        let mut bad = false;
        let n_arcs = self.nodes[nid].prereqs.len();
        for i in 0..n_arcs {
            let rid = self.nodes[nid].prereqs[i].rule;
            if self.rules[rid].recipe.is_empty() {
                continue;
            }
            if let Some((prev_idx, prev_rid)) = chosen {
                if prev_rid != rid {
                    let prev_meta = self.rules[prev_rid].attr & ATTR_META != 0;
                    let cur_meta = self.rules[rid].attr & ATTR_META != 0;
                    if prev_meta && !cur_meta {
                        self.nodes[nid].prereqs[prev_idx].togo = true;
                        chosen = Some((i, rid));
                    } else if !prev_meta && cur_meta {
                        self.nodes[nid].prereqs[i].togo = true;
                    } else {
                        if !bad {
                            let name = self.nodes[nid].name.clone();
                            self.err(&format!("mk: ambiguous recipes for {name}:\n"));
                            bad = true;
                            self.trace_arc(nid, prev_idx);
                        }
                        self.trace_arc(nid, i);
                    }
                }
            } else {
                chosen = Some((i, rid));
            }
        }
        if bad {
            return Err(());
        }
        self.nodes[nid].prereqs.retain(|a| !a.togo);
        Ok(())
    }

    fn trace_arc(&mut self, nid: usize, arc_idx: usize) {
        let name = self.nodes[nid].name.clone();
        let mut line = format!("\t{name}");
        let mut cur = Some((nid, arc_idx));
        while let Some((n, ai)) = cur {
            let arc = &self.nodes[n].prereqs[ai];
            let r = &self.rules[arc.rule];
            let dep_name = arc.node.map_or("", |d| self.nodes[d].name.as_str());
            let _ = write!(line, " <-({}:{})- {dep_name}", r.file, r.line);
            cur = arc.node.and_then(|d| {
                self.nodes[d]
                    .prereqs
                    .iter()
                    .position(|a| !self.rules[a.rule].recipe.is_empty())
                    .map(|idx| (d, idx))
            });
        }
        line.push('\n');
        self.err(&line);
    }

    fn propagate_attrs(&mut self, nid: usize) {
        let arcs: Vec<(u16, Option<usize>)> = self.nodes[nid]
            .prereqs
            .iter()
            .map(|a| (self.rules[a.rule].attr, a.node))
            .collect();
        for (attr, dep) in arcs {
            if attr & ATTR_VIR != 0 {
                self.nodes[nid].flags |= NODE_VIRTUAL;
            }
            if attr & ATTR_NOREC != 0 {
                self.nodes[nid].flags |= NODE_NORECIPE;
            }
            if attr & ATTR_DEL != 0 {
                self.nodes[nid].flags |= NODE_DELETE;
            }
            if let Some(d) = dep {
                self.propagate_attrs(d);
            }
        }
        if self.nodes[nid].flags & NODE_VIRTUAL != 0 {
            self.nodes[nid].time = 0;
        }
    }

    fn clear_made(&mut self, nid: usize) {
        self.nodes[nid].flags &= !(NODE_CANPRETEND | NODE_PRETENDING | NODE_NOTMADE | NODE_BEINGMADE | NODE_MADE);
        self.nodes[nid].flags |= NODE_CANPRETEND | NODE_NOTMADE;
        let deps: Vec<usize> = self.nodes[nid].prereqs.iter().filter_map(|a| a.node).collect();
        for d in deps {
            self.clear_made(d);
        }
    }

    fn set_made(&mut self, nid: usize, state: u16) {
        self.nodes[nid].flags = (self.nodes[nid].flags & !(NODE_NOTMADE | NODE_BEINGMADE | NODE_MADE)) | state;
    }

    fn refresh_limits(&mut self) {
        self.nproclimit = self
            .lookup_var("NPROC")
            .and_then(|w| w.first().and_then(|s| s.parse::<usize>().ok()))
            .filter(|&n| n >= 1)
            .unwrap_or(1);
        self.nreps = self
            .lookup_var("NREP")
            .and_then(|w| w.first().and_then(|s| s.parse::<usize>().ok()))
            .filter(|&n| n >= 1)
            .unwrap_or(1);
    }

    fn mk_target(&mut self, target: &str) -> Result<(), ()> {
        self.refresh_limits();
        self.runerrs = 0;
        let root = self.build_graph(target)?;
        self.clear_made(root);

        let mut did = false;
        while self.nodes[root].flags & NODE_NOTMADE != 0 {
            if self.work(root, None, None)? {
                did = true;
            } else if !self.wait_one()? && self.nodes[root].flags & (NODE_NOTMADE | NODE_BEINGMADE) != 0 {
                break;
            }
        }
        while !self.running.is_empty() || !self.pending.is_empty() {
            if self.running.is_empty() {
                self.schedule()?;
            } else {
                let _ = self.wait_one()?;
            }
        }
        if !did && self.runerrs == 0 {
            let name = self.nodes[root].name.clone();
            self.out(&format!("mk: '{name}' is up to date\n"));
        }
        if self.runerrs > 0 { Err(()) } else { Ok(()) }
    }

    fn out_of_date(&mut self, nid: usize, arc: &Arc, eval: bool) -> bool {
        let Some(dep_id) = arc.node else {
            return self.nodes[nid].time == 0;
        };
        if let Some(ref prog) = arc.prog {
            let mut cmd = String::from(prog.as_str());
            cmd.push(' ');
            push_rc_quoted(&mut cmd, &self.nodes[nid].name);
            cmd.push(' ');
            push_rc_quoted(&mut cmd, &self.nodes[dep_id].name);
            cmd.push('\n');
            if !eval && let Some(&cached) = self.ood_cache.get(&cmd) {
                return cached;
            }
            let env = self.export_env_list(None);
            let ood = match self.sys.run_capture(&cmd, &env) {
                Ok((_, ok)) => !ok,
                Err(_) => true,
            };
            self.ood_cache.insert(cmd, ood);
            return ood;
        }
        self.nodes[nid].time <= self.nodes[dep_id].time
    }

    fn unpretend(&mut self, nid: usize) {
        self.set_made(nid, NODE_NOTMADE);
        self.nodes[nid].flags &= !(NODE_CANPRETEND | NODE_PRETENDING);
        self.nodes[nid].time = 0;
    }

    #[allow(clippy::too_many_lines)]
    fn work(&mut self, nid: usize, parent: Option<usize>, parc: Option<&Arc>) -> Result<bool, ()> {
        let mut did = false;
        if self.nodes[nid].flags & NODE_BEINGMADE != 0 {
            return Ok(false);
        }
        if (self.nodes[nid].flags & NODE_MADE != 0)
            && (self.nodes[nid].flags & NODE_PRETENDING != 0)
            && let (Some(p), Some(pa)) = (parent, parc)
            && self.out_of_date(p, pa, false)
        {
            if self.opts.explain {
                let msg = format!(
                    "unpretending {}({}) because {} is out of date({})\n",
                    self.nodes[nid].name, self.nodes[nid].time, self.nodes[p].name, self.nodes[p].time
                );
                self.out(&msg);
            }
            self.unpretend(nid);
        }
        if self.nodes[nid].flags & NODE_MADE != 0 {
            if self.nodes[nid].flags & NODE_PRETENDING != 0 {
                self.nodes[nid].time = 0;
            } else {
                return Ok(false);
            }
        }

        if self.nodes[nid].prereqs.is_empty() {
            if self.nodes[nid].time == 0 {
                let name = self.nodes[nid].name.clone();
                if let Some(cwd) = self.sys.cwd() {
                    self.err(&format!("mk: don't know how to make '{name}' in directory {cwd}\n"));
                } else {
                    self.err(&format!("mk: don't know how to make '{name}'\n"));
                }
                if self.opts.kflag {
                    self.nodes[nid].flags |= NODE_BEINGMADE;
                    self.runerrs += 1;
                    return Ok(false);
                }
                return Err(());
            }
            self.set_made(nid, NODE_MADE);
            return Ok(false);
        }

        let mut ready = true;
        let mut we_ood = self.opts.aflag;
        let mut ra: Option<Arc> = None;
        let arcs = self.nodes[nid].prereqs.clone();
        for a in &arcs {
            if let Some(dep_id) = a.node {
                if self.work(dep_id, Some(nid), Some(a))? {
                    did = true;
                }
                if self.nodes[dep_id].flags & (NODE_NOTMADE | NODE_BEINGMADE) != 0 {
                    ready = false;
                }
                if self.out_of_date(nid, a, false) {
                    we_ood = true;
                    let replace = match &ra {
                        None => true,
                        Some(old) => old
                            .node
                            .is_none_or(|old_id| self.nodes[old_id].time < self.nodes[dep_id].time),
                    };
                    if replace {
                        ra = Some(a.clone());
                    }
                }
            } else if self.nodes[nid].time == 0 {
                if ra.is_none() {
                    ra = Some(a.clone());
                }
                we_ood = true;
            }
        }

        if !ready {
            return Ok(did);
        }
        if !we_ood {
            self.set_made(nid, NODE_MADE);
            return Ok(did);
        }

        // Check if we can pretend to be made.
        if !self.opts.iflag
            && self.nodes[nid].time == 0
            && (self.nodes[nid].flags & (NODE_PRETENDING | NODE_CANPRETEND) != 0)
            && let (Some(p), Some(ref ra_arc)) = (parent, ra)
            && ra_arc.node.is_some()
            && !self.out_of_date(p, ra_arc, false)
        {
            self.nodes[nid].flags &= !NODE_CANPRETEND;
            self.set_made(nid, NODE_MADE);
            if self.opts.explain && self.nodes[nid].flags & NODE_PRETENDING == 0 {
                let msg = format!(
                    "pretending {} has time {}\n",
                    self.nodes[nid].name, self.nodes[nid].time
                );
                self.out(&msg);
            }
            self.nodes[nid].flags |= NODE_PRETENDING;
            return Ok(did);
        }

        // Unpretend any pretending prerequisites.
        let mut need_rework = false;
        for a in &arcs {
            if let Some(dep_id) = a.node
                && self.nodes[dep_id].flags & NODE_PRETENDING != 0
            {
                self.unpretend(dep_id);
                need_rework = true;
            }
        }
        if need_rework {
            let more = self.work(nid, parent, parc)?;
            return Ok(did || more);
        }

        let ran = self.do_recipe(nid)?;
        Ok(did || ran)
    }

    #[allow(clippy::too_many_lines)]
    fn do_recipe(&mut self, nid: usize) -> Result<bool, ()> {
        let mut chosen: Option<Arc> = None;
        for a in &self.nodes[nid].prereqs {
            if !self.rules[a.rule].recipe.is_empty() {
                chosen = Some(a.clone());
            }
        }
        let Some(aa) = chosen else {
            if self.nodes[nid].flags & (NODE_VIRTUAL | NODE_NORECIPE) == 0 {
                let name = self.nodes[nid].name.clone();
                if let Some(cwd) = self.sys.cwd() {
                    self.err(&format!("mk: no recipe to make '{name}' in directory {cwd}\n"));
                } else {
                    self.err(&format!("mk: no recipe to make '{name}'\n"));
                }
                return Err(());
            }
            self.update_node(false, nid);
            if self.opts.tflag && self.nodes[nid].flags & NODE_VIRTUAL == 0 {
                let name = self.nodes[nid].name.clone();
                self.do_touch(&name)?;
            }
            return Ok(false);
        };

        let rid = aa.rule;
        let (attr, alltargets) = {
            let r = &self.rules[rid];
            (r.attr, r.alltargets.clone())
        };

        let mut target_words = Vec::new();
        let mut alltarget_words = Vec::new();
        let mut job_nodes = vec![nid];

        if attr & ATTR_REGEXP != 0 {
            let name = self.nodes[nid].name.clone();
            target_words.push(name.clone());
            alltarget_words.push(name);
        } else {
            for w in &alltargets {
                let expanded = if attr & ATTR_META != 0 {
                    subst_stem(&aa.stem, w)
                } else {
                    w.clone()
                };
                alltarget_words.push(expanded.clone());
                let Some(&other_id) = self.node_by_name.get(&expanded) else {
                    continue;
                };
                if !self.opts.aflag && self.nodes[other_id].time > 0 {
                    let arcs = self.nodes[other_id].prereqs.clone();
                    let any_ood = arcs
                        .iter()
                        .any(|a| a.node.is_some() && self.out_of_date(other_id, a, false));
                    if !any_ood {
                        continue;
                    }
                }
                target_words.push(expanded);
                if other_id != nid {
                    job_nodes.push(other_id);
                }
            }
        }

        if job_nodes.iter().any(|&n| self.nodes[n].flags & NODE_READY == 0) {
            return Ok(false);
        }

        let mut prereq = Vec::new();
        let mut newprereq = Vec::new();
        for &n in &job_nodes {
            let arcs = self.nodes[n].prereqs.clone();
            for a in &arcs {
                if let Some(dep_id) = a.node {
                    let dep_name = self.nodes[dep_id].name.clone();
                    if !prereq.contains(&dep_name) {
                        prereq.push(dep_name.clone());
                    }
                    if self.out_of_date(n, a, false) {
                        if !newprereq.contains(&dep_name) {
                            newprereq.push(dep_name.clone());
                        }
                        if self.opts.explain {
                            let msg = format!(
                                "{}({}) < {}({})\n",
                                self.nodes[n].name, self.nodes[n].time, dep_name, self.nodes[dep_id].time
                            );
                            self.out(&msg);
                        }
                    }
                } else if self.opts.explain {
                    let msg = format!("{} has no prerequisites\n", self.nodes[n].name);
                    self.out(&msg);
                }
            }
            self.set_made(n, NODE_BEINGMADE);
        }

        self.pending.push_back(Job {
            rule: rid,
            nodes: job_nodes,
            stem: aa.stem,
            captures: aa.captures,
            prereq,
            newprereq,
            target: target_words,
            alltarget: alltarget_words,
        });
        if self.running.len() < self.nproclimit {
            self.schedule()?;
        }
        Ok(true)
    }

    fn build_internal_env(&mut self, job: &Job, slot: usize) -> BTreeMap<String, Vec<String>> {
        let mut map = BTreeMap::new();
        let is_re = self.rules[job.rule].attr & ATTR_REGEXP != 0;
        map.insert(String::from("target"), job.target.clone());
        map.insert(
            String::from("stem"),
            vec![if is_re { String::new() } else { job.stem.clone() }],
        );
        map.insert(String::from("prereq"), job.prereq.clone());
        map.insert(String::from("pid"), vec![format!("{}", self.sys.pid())]);
        map.insert(String::from("nproc"), vec![format!("{slot}")]);
        map.insert(String::from("newprereq"), job.newprereq.clone());
        map.insert(String::from("alltarget"), job.alltarget.clone());
        map.insert(String::from("newmember"), Vec::new());
        for i in 0..NREGEXP {
            let val = if is_re {
                job.captures[i].clone().unwrap_or_default()
            } else {
                String::new()
            };
            map.insert(format!("stem{i}"), vec![val]);
        }
        map
    }

    fn weset_map(&self) -> BTreeMap<String, Vec<String>> {
        let mut m = BTreeMap::new();
        for k in &self.weset {
            if let Some(v) = self.vars.get(k) {
                m.insert(k.clone(), v.clone());
            }
        }
        m
    }

    fn next_slot(&self) -> usize {
        for slot in 0..self.nproclimit {
            if !self.running.iter().any(|r| r.slot == slot) {
                return slot;
            }
        }
        self.running.len()
    }

    fn schedule(&mut self) -> Result<(), ()> {
        let Some(job) = self.pending.pop_front() else {
            return Ok(());
        };
        let slot = self.next_slot();
        let internal = self.build_internal_env(&job, slot);
        let weset = self.weset_map();
        let recipe = self.rules[job.rule].recipe.clone();
        let attr = self.rules[job.rule].attr;
        let printed = shprint(&recipe, &internal, &weset);

        if !self.opts.tflag && (self.opts.nflag || attr & ATTR_QUIET == 0) {
            self.out(&printed);
        }

        if self.opts.nflag || self.opts.tflag {
            let now = self.sys.now().max(1);
            for &nid in &job.nodes {
                if self.opts.tflag && self.nodes[nid].flags & NODE_VIRTUAL == 0 {
                    let name = self.nodes[nid].name.clone();
                    self.do_touch(&name)?;
                }
                self.nodes[nid].time = now;
                self.set_made(nid, NODE_MADE);
            }
            return Ok(());
        }

        let env = self.export_env_list(Some(&internal));
        let stop_on_err = attr & ATTR_NOMINUSE == 0;
        let pid = match self.sys.spawn_sh(&recipe, stop_on_err, &env) {
            Ok(p) => p,
            Err(e) => {
                self.err(&format!("mk: fork/exec failed: {e}\n"));
                return Err(());
            }
        };
        self.running.push(RunningJob { pid, slot, job });
        Ok(())
    }

    fn wait_one(&mut self) -> Result<bool, ()> {
        if self.running.is_empty() {
            return Ok(false);
        }
        loop {
            let Some((pid, status)) = self.sys.wait_any() else {
                return Ok(false);
            };
            let Some(pos) = self.running.iter().position(|r| r.pid == pid) else {
                continue;
            };
            let rj = self.running.remove(pos);
            let mut failed = false;
            if !status.is_empty() {
                let internal = self.build_internal_env(&rj.job, rj.slot);
                let weset = self.weset_map();
                let recipe = self.rules[rj.job.rule].recipe.clone();
                let printed = shprint(&recipe, &internal, &weset);
                let abbrev = front(&printed);
                let mut msg = format!("mk: {abbrev}: exit status={status}");
                let mut deleted_any = false;
                for &nid in &rj.job.nodes {
                    if self.nodes[nid].flags & NODE_DELETE != 0 {
                        let name = self.nodes[nid].name.clone();
                        if !deleted_any {
                            msg.push_str(", deleting");
                            deleted_any = true;
                        }
                        let _ = write!(msg, " '{name}'");
                        let _ = self.sys.remove(&name);
                    }
                }
                msg.push('\n');
                self.err(&msg);
                if self.opts.kflag {
                    self.runerrs += 1;
                    failed = true;
                } else {
                    self.pending.clear();
                    // Reap any remaining in-flight children.
                    while !self.running.is_empty() {
                        if let Some((p, _)) = self.sys.wait_any() {
                            self.running.retain(|x| x.pid != p);
                        } else {
                            break;
                        }
                    }
                    return Err(());
                }
            }
            for t in &rj.job.target {
                if let Some(&nid) = self.node_by_name.get(t) {
                    self.update_node(failed, nid);
                }
            }
            if self.running.len() < self.nproclimit {
                self.schedule()?;
            }
            return Ok(true);
        }
    }

    fn update_node(&mut self, fake: bool, nid: usize) {
        self.set_made(nid, if fake { NODE_BEINGMADE } else { NODE_MADE });
        let name = self.nodes[nid].name.clone();
        if self.nodes[nid].flags & NODE_VIRTUAL == 0 && self.sys.exists(&name) {
            self.nodes[nid].time = self.time_of(&name, true);
            self.nodes[nid].flags &= !(NODE_CANPRETEND | NODE_PRETENDING);
            let arcs = self.nodes[nid].prereqs.clone();
            for a in &arcs {
                if a.prog.is_some() {
                    let _ = self.out_of_date(nid, a, true);
                }
            }
        } else {
            self.nodes[nid].time = 1;
            let arcs = self.nodes[nid].prereqs.clone();
            for a in &arcs {
                if let Some(dep_id) = a.node
                    && self.out_of_date(nid, a, true)
                {
                    self.nodes[nid].time = self.nodes[dep_id].time;
                }
            }
        }
    }

    fn do_touch(&mut self, name: &str) -> Result<(), ()> {
        self.out(&format!("touch({name})\n"));
        if self.opts.nflag {
            return Ok(());
        }
        if let Err(e) = self.sys.touch(name) {
            self.err(&format!("{name}: {e}\n"));
            return Err(());
        }
        Ok(())
    }
}

enum Head {
    IncludeFile(Vec<String>),
    IncludePipe(Vec<String>),
    Rule {
        head: Vec<String>,
        tail: Vec<String>,
        attr: u16,
        prog: Option<String>,
    },
    Assign {
        head: Vec<String>,
        tail: Vec<String>,
        noexport: bool,
    },
    Unknown,
}

#[cfg(test)]
mod tests {
    use super::*;

    type EnvList = Vec<(String, Vec<String>)>;

    struct MockSys {
        files: BTreeMap<String, (String, i64)>,
        out: Vec<u8>,
        err: Vec<u8>,
        clock: i64,
        next_pid: u64,
        ran: Vec<(String, EnvList)>,
        completed: VecDeque<(u64, String)>,
    }

    impl MockSys {
        fn new() -> Self {
            Self {
                files: BTreeMap::new(),
                out: Vec::new(),
                err: Vec::new(),
                clock: 100,
                next_pid: 10,
                ran: Vec::new(),
                completed: VecDeque::new(),
            }
        }

        fn add_file(&mut self, name: &str, content: &str, mtime: i64) {
            self.files.insert(String::from(name), (String::from(content), mtime));
        }
    }

    impl Sys for MockSys {
        fn read_file(&mut self, path: &str) -> Result<String, String> {
            self.files
                .get(path)
                .map(|(c, _)| c.clone())
                .ok_or_else(|| String::from("file does not exist"))
        }
        fn mtime(&mut self, path: &str) -> Option<i64> {
            self.files.get(path).map(|(_, t)| *t)
        }
        fn touch(&mut self, path: &str) -> Result<(), String> {
            self.clock += 1;
            let t = self.clock;
            self.files
                .entry(String::from(path))
                .and_modify(|(_, mt)| *mt = t)
                .or_insert_with(|| (String::new(), t));
            Ok(())
        }
        fn remove(&mut self, path: &str) -> Result<(), String> {
            self.files.remove(path);
            Ok(())
        }
        fn cwd(&mut self) -> Option<String> {
            Some(String::from("/work"))
        }
        fn now(&mut self) -> i64 {
            self.clock
        }
        fn pid(&mut self) -> u64 {
            42
        }
        fn read_env(&mut self) -> Vec<(String, Vec<String>)> {
            Vec::new()
        }
        fn spawn_sh(&mut self, recipe: &str, _stop_on_err: bool, env: &[(String, Vec<String>)]) -> Result<u64, String> {
            let pid = self.next_pid;
            self.next_pid += 1;
            self.clock += 1;
            // Simulate creating target files named in `$target`.
            if let Some((_, targets)) = env.iter().find(|(k, _)| k == "target") {
                for t in targets {
                    if !recipe.contains("VIRTUAL_SKIP") {
                        self.files.insert(t.clone(), (String::from("built"), self.clock));
                    }
                }
            }
            self.ran.push((String::from(recipe), env.to_vec()));
            let status = if recipe.contains("FAIL") {
                String::from("rc 10: fail")
            } else {
                String::new()
            };
            self.completed.push_back((pid, status));
            Ok(pid)
        }
        fn wait_any(&mut self) -> Option<(u64, String)> {
            self.completed.pop_front()
        }
        fn run_capture(&mut self, cmd: &str, _env: &[(String, Vec<String>)]) -> Result<(String, bool), String> {
            if cmd.trim() == "echo inc" {
                Ok((String::from("FROM_PIPE=yes\n"), true))
            } else {
                Ok((String::from("val\n"), true))
            }
        }
        fn write_out(&mut self, data: &[u8]) {
            self.out.extend_from_slice(data);
        }
        fn write_err(&mut self, data: &[u8]) {
            self.err.extend_from_slice(data);
        }
    }

    #[test]
    fn metarule_varsub_and_uptodate() {
        let mut sys = MockSys::new();
        sys.add_file("a.c", "int a;", 50);
        sys.add_file("b.c", "int b;", 50);
        sys.add_file(
            "mkfile",
            "SRC=a.c b.c\nOBJ=${SRC:%.c=%.o}\nall:V: $OBJ\n\techo built $prereq\n%.o: %.c\n\tcc $stem.c -o $target\n",
            10,
        );
        assert!(run(Options::default(), &mut sys));
        let out = String::from_utf8(sys.out.clone()).unwrap();
        assert!(out.contains("cc a.c -o a.o\n"), "out={out}");
        assert!(out.contains("cc b.c -o b.o\n"), "out={out}");
        assert!(out.contains("echo built a.o b.o\n"), "out={out}");

        // Second run on `a.o`: already up to date.
        sys.out.clear();
        let opts = Options {
            targets: vec![String::from("a.o")],
            ..Options::default()
        };
        assert!(run(opts, &mut sys));
        assert_eq!(String::from_utf8(sys.out).unwrap(), "mk: 'a.o' is up to date\n");
    }

    #[test]
    fn cycle_detection_and_delete_on_error() {
        let mut sys = MockSys::new();
        sys.add_file("mkfile", "a: b\n\techo a\nb: a\n\techo b\n", 10);
        assert!(!run(Options::default(), &mut sys));
        let err = String::from_utf8(sys.err).unwrap();
        assert!(err.contains("cycle in graph detected"), "err={err}");

        let mut sys2 = MockSys::new();
        sys2.add_file("mkfile", "bad:D:\n\tFAIL\n", 10);
        assert!(!run(Options::default(), &mut sys2));
        assert!(!sys2.exists("bad"));
        let err2 = String::from_utf8(sys2.err).unwrap();
        assert!(err2.contains("deleting 'bad'"), "err2={err2}");
    }

    #[test]
    fn regex_rule_and_include_pipe() {
        let mut sys = MockSys::new();
        sys.add_file("foo.in", "hi", 50);
        sys.add_file(
            "mkfile",
            "<| echo inc\n(.*)\\.out:R: \\1.in\n\tgen $FROM_PIPE $stem1\n",
            10,
        );
        let opts = Options {
            targets: vec![String::from("foo.out")],
            ..Options::default()
        };
        assert!(run(opts, &mut sys));
        let out = String::from_utf8(sys.out).unwrap();
        assert_eq!(out, "gen yes foo\n");
    }
}

//! Interpreter for `awk`, ported from 9front's `/sys/src/cmd/awk`
//! (`run.c`, `tran.c`, `lib.c`).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::ast::{
    AssignOp, BinOp, Builtin, Expr, GetlineSource, LValue, PatternArg, Program, Redir, RedirKind, RulePat, Stmt,
    UnaryOp,
};
use crate::math::{self, Rng};
use crate::printf::format_printf;
use crate::re::{ReCache, is_match, pmatch, split_regex};
use crate::value::{Value, is_clvar, unescape_cl};

/// Standard I/O handle IDs reserved by [`Io`].
pub const HANDLE_STDIN: usize = 0;
pub const HANDLE_STDOUT: usize = 1;
pub const HANDLE_STDERR: usize = 2;

/// Host/OS I/O abstraction for the `awk` interpreter.
pub trait Io {
    fn open_read(&mut self, path: &str) -> Result<usize, String>;
    fn open_write(&mut self, path: &str, append: bool) -> Result<usize, String>;
    fn open_pipe_read(&mut self, cmd: &str) -> Result<usize, String>;
    fn open_pipe_write(&mut self, cmd: &str) -> Result<usize, String>;
    fn read_byte(&mut self, handle: usize) -> Option<u8>;
    fn write_all(&mut self, handle: usize, data: &[u8]) -> Result<(), String>;
    fn flush(&mut self, handle: usize) -> Result<(), String>;
    fn close(&mut self, handle: usize) -> Result<i32, String>;
    fn system(&mut self, cmd: &str) -> i32;
    fn environ(&mut self) -> Vec<(String, String)>;
    fn random_seed(&mut self) -> u64;
    fn warn(&mut self, msg: &str) {
        let _ = self.write_all(HANDLE_STDERR, b"awk: ");
        let _ = self.write_all(HANDLE_STDERR, msg.as_bytes());
        let _ = self.write_all(HANDLE_STDERR, b"\n");
    }
}

/// Configuration for an `awk` run.
#[derive(Debug, Clone, Default)]
pub struct RunConfig {
    /// Initial `-F` field separator (already unescaped).
    pub fs: Option<String>,
    /// `-v var=val` assignments applied before `BEGIN`.
    pub vars: Vec<(String, String)>,
    /// `ARGV` elements (`ARGV[0]` is program name, `ARGV[1..]` are files/assignments).
    pub argv: Vec<String>,
    /// `-safe` mode.
    pub safe: bool,
}

/// Result of running an `awk` program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// Normal exit (empty status) or explicit `exit` with status string.
    Exit(Option<String>),
    /// Fatal runtime error (`exits("FATAL")`).
    Fatal(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArrayId(usize);

#[derive(Debug, Clone)]
enum Slot {
    Uninit,
    Scalar(Value),
    Array(ArrayId),
}

#[derive(Debug, Clone)]
enum TargetRef {
    Global(String),
    Frame(usize, String),
}

#[derive(Debug, Clone)]
struct Frame {
    vars: BTreeMap<String, Slot>,
    out_refs: Vec<(String, TargetRef)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    ReadFile,
    WriteFile,
    ReadPipe,
    WritePipe,
}

#[derive(Debug, Clone)]
struct OpenEntry {
    name: String,
    kind: OpenKind,
    handle: usize,
}

enum Flow {
    Normal,
    Break,
    Continue,
    Next,
    NextFile,
    Return(Value),
    Exit,
}

type EvalRes<T> = Result<T, String>;

/// Runs a parsed [`Program`] with `cfg` over `io`.
pub fn run(prog: &Program, cfg: &RunConfig, io: &mut dyn Io) -> RunOutcome {
    let mut vm = Vm::new(prog, cfg, io);
    match vm.execute_program() {
        Ok(()) => {
            vm.close_all();
            RunOutcome::Exit(vm.exit_status)
        }
        Err(msg) => {
            let _ = vm.io.flush(HANDLE_STDOUT);
            RunOutcome::Fatal(msg)
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
struct Vm<'a> {
    prog: &'a Program,
    io: &'a mut dyn Io,
    safe: bool,
    globals: BTreeMap<String, Slot>,
    arrays: Vec<BTreeMap<String, Value>>,
    frames: Vec<Frame>,
    argv_id: ArrayId,
    environ_loaded: bool,
    re_cache: ReCache,
    rng: Rng,

    // Record and field state (9front `lib.c`).
    record: Value,
    fields: Vec<Value>,
    done_fld: bool,
    done_rec: bool,
    input_fs: String,

    // Input file traversal state.
    inited_input: bool,
    argno: usize,
    cur_in: Option<usize>,
    cur_in_is_stdin: bool,

    // Active `pat1, pat2` range flags.
    range_active: Vec<bool>,

    // Open redirection/getline streams.
    open_files: Vec<OpenEntry>,

    // Exit state.
    exiting: bool,
    exit_status: Option<String>,
}

impl<'a> Vm<'a> {
    fn new(prog: &'a Program, cfg: &RunConfig, io: &'a mut dyn Io) -> Self {
        let mut arrays = Vec::new();
        let argv_id = ArrayId(0);
        let mut argv_map = BTreeMap::new();
        for (i, arg) in cfg.argv.iter().enumerate() {
            argv_map.insert(format!("{i}"), Value::from_input(arg.clone()));
        }
        arrays.push(argv_map);

        let mut globals = BTreeMap::new();
        let fs_val = cfg.fs.clone().unwrap_or_else(|| String::from(" "));
        globals.insert(String::from("FS"), Slot::Scalar(Value::string(fs_val.clone())));
        globals.insert(String::from("RS"), Slot::Scalar(Value::string(String::from("\n"))));
        globals.insert(String::from("OFS"), Slot::Scalar(Value::string(String::from(" "))));
        globals.insert(String::from("ORS"), Slot::Scalar(Value::string(String::from("\n"))));
        globals.insert(String::from("OFMT"), Slot::Scalar(Value::string(String::from("%.6g"))));
        globals.insert(
            String::from("CONVFMT"),
            Slot::Scalar(Value::string(String::from("%.6g"))),
        );
        globals.insert(String::from("FILENAME"), Slot::Scalar(Value::string(String::new())));
        globals.insert(
            String::from("SUBSEP"),
            Slot::Scalar(Value::string(String::from("\x1c"))),
        );
        globals.insert(String::from("NF"), Slot::Scalar(Value::number(0.0)));
        globals.insert(String::from("NR"), Slot::Scalar(Value::number(0.0)));
        globals.insert(String::from("FNR"), Slot::Scalar(Value::number(0.0)));
        globals.insert(String::from("RSTART"), Slot::Scalar(Value::number(0.0)));
        globals.insert(String::from("RLENGTH"), Slot::Scalar(Value::number(0.0)));
        #[allow(clippy::cast_precision_loss)]
        globals.insert(String::from("ARGC"), Slot::Scalar(Value::number(cfg.argv.len() as f64)));
        globals.insert(String::from("ARGV"), Slot::Array(argv_id));

        for (k, v) in &cfg.vars {
            let unesc = unescape_cl(v);
            globals.insert(k.clone(), Slot::Scalar(Value::from_input(unesc)));
        }

        let open_files = vec![
            OpenEntry {
                name: String::from("/dev/stdin"),
                kind: OpenKind::ReadFile,
                handle: HANDLE_STDIN,
            },
            OpenEntry {
                name: String::from("/dev/stdout"),
                kind: OpenKind::WriteFile,
                handle: HANDLE_STDOUT,
            },
            OpenEntry {
                name: String::from("/dev/stderr"),
                kind: OpenKind::WriteFile,
                handle: HANDLE_STDERR,
            },
        ];

        Self {
            prog,
            io,
            safe: cfg.safe,
            globals,
            arrays,
            frames: Vec::new(),
            argv_id,
            environ_loaded: false,
            re_cache: ReCache::default(),
            rng: Rng::new(),
            record: Value::string(String::new()),
            fields: Vec::new(),
            done_fld: true,
            done_rec: true,
            input_fs: fs_val,
            inited_input: false,
            argno: 1,
            cur_in: None,
            cur_in_is_stdin: false,
            range_active: vec![false; prog.range_slots],
            open_files,
            exiting: false,
            exit_status: None,
        }
    }

    fn execute_program(&mut self) -> EvalRes<()> {
        if !self.prog.begin.is_empty() {
            match self.exec_stmts(&self.prog.begin)? {
                Flow::Break | Flow::Continue | Flow::Next | Flow::NextFile => {
                    return Err(String::from("illegal break, continue, next or nextfile from BEGIN"));
                }
                Flow::Normal | Flow::Exit | Flow::Return(_) => {}
            }
        }

        if !self.exiting && (!self.prog.rules.is_empty() || !self.prog.end.is_empty()) {
            while self.get_record(true)?.is_some() {
                for rule in &self.prog.rules {
                    let matched = match &rule.pat {
                        RulePat::Always => true,
                        RulePat::Expr(e) => self.eval_expr(e)?.is_truthy(),
                        RulePat::Range { start, end, slot } => {
                            if !self.range_active[*slot] && self.eval_expr(start)?.is_truthy() {
                                self.range_active[*slot] = true;
                            }
                            if self.range_active[*slot] {
                                if self.eval_expr(end)?.is_truthy() {
                                    self.range_active[*slot] = false;
                                }
                                true
                            } else {
                                false
                            }
                        }
                    };
                    if !matched {
                        continue;
                    }
                    match self.exec_stmts(&rule.body)? {
                        Flow::Next | Flow::NextFile | Flow::Exit => break,
                        Flow::Normal | Flow::Break | Flow::Continue | Flow::Return(_) => {}
                    }
                }
                if self.exiting {
                    break;
                }
            }
        }

        if !self.prog.end.is_empty() {
            self.exiting = false;
            match self.exec_stmts(&self.prog.end)? {
                Flow::Break | Flow::Continue | Flow::Next | Flow::NextFile => {
                    return Err(String::from("illegal break, continue, next or nextfile from END"));
                }
                Flow::Normal | Flow::Exit | Flow::Return(_) => {}
            }
        }
        Ok(())
    }

    fn convfmt(&self) -> String {
        self.get_global_str("CONVFMT")
    }

    fn get_global_str(&self, name: &str) -> String {
        match self.globals.get(name) {
            Some(Slot::Scalar(v)) => {
                if v.has_str {
                    v.str_val.clone()
                } else {
                    crate::value::format_number(v.num, "%.6g")
                }
            }
            _ => String::new(),
        }
    }

    fn get_global_num(&self, name: &str) -> f64 {
        match self.globals.get(name) {
            Some(Slot::Scalar(v)) => v.as_num(),
            _ => 0.0,
        }
    }

    fn set_global_num(&mut self, name: &str, val: f64) {
        self.globals
            .insert(String::from(name), Slot::Scalar(Value::number(val)));
    }

    fn set_global_str(&mut self, name: &str, val: String) {
        self.globals
            .insert(String::from(name), Slot::Scalar(Value::string(val)));
    }

    fn ensure_environ(&mut self) {
        if self.environ_loaded || self.safe {
            return;
        }
        self.environ_loaded = true;
        let id = ArrayId(self.arrays.len());
        let mut map = BTreeMap::new();
        for (k, v) in self.io.environ() {
            map.insert(k, Value::from_input(v));
        }
        self.arrays.push(map);
        self.globals.insert(String::from("ENVIRON"), Slot::Array(id));
    }

    fn lookup_var(&mut self, name: &str) -> EvalRes<Value> {
        if name == "NF" && !self.done_fld {
            self.build_fields()?;
        }
        if name == "ENVIRON" {
            self.ensure_environ();
        }
        if let Some(frame) = self.frames.last()
            && let Some(slot) = frame.vars.get(name)
        {
            return match slot {
                Slot::Uninit => Ok(Value::empty()),
                Slot::Scalar(v) => Ok(v.clone()),
                Slot::Array(_) => Err(format!("can't read value of {name}; it's an array name.")),
            };
        }
        match self.globals.get(name) {
            None | Some(Slot::Uninit) => Ok(Value::empty()),
            Some(Slot::Scalar(v)) => Ok(v.clone()),
            Some(Slot::Array(_)) => Err(format!("can't read value of {name}; it's an array name.")),
        }
    }

    fn set_var(&mut self, name: &str, val: Value) -> EvalRes<()> {
        if let Some(frame) = self.frames.last_mut()
            && let Some(slot) = frame.vars.get_mut(name)
        {
            if matches!(slot, Slot::Array(_)) {
                return Err(format!("can't assign to {name}; it's an array name."));
            }
            *slot = Slot::Scalar(val);
            return Ok(());
        }
        if let Some(Slot::Array(_)) = self.globals.get(name) {
            return Err(format!("can't assign to {name}; it's an array name."));
        }
        if name == "NF" {
            if !self.done_fld {
                self.build_fields()?;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let nf = val.as_num().max(0.0) as usize;
            self.fields.resize_with(nf, || Value::string(String::new()));
            self.done_rec = false;
        }
        self.globals.insert(String::from(name), Slot::Scalar(val));
        Ok(())
    }

    fn ensure_array(&mut self, name: &str) -> EvalRes<ArrayId> {
        if name == "ENVIRON" {
            self.ensure_environ();
        }
        if let Some(frame) = self.frames.last_mut()
            && let Some(slot) = frame.vars.get_mut(name)
        {
            return match slot {
                Slot::Array(id) => Ok(*id),
                Slot::Uninit => {
                    let id = ArrayId(self.arrays.len());
                    self.arrays.push(BTreeMap::new());
                    *slot = Slot::Array(id);
                    Ok(id)
                }
                Slot::Scalar(_) => Err(format!("can't use scalar {name} as an array")),
            };
        }
        match self.globals.get(name) {
            Some(Slot::Array(id)) => Ok(*id),
            None | Some(Slot::Uninit | Slot::Scalar(_)) => {
                let id = ArrayId(self.arrays.len());
                self.arrays.push(BTreeMap::new());
                self.globals.insert(String::from(name), Slot::Array(id));
                Ok(id)
            }
        }
    }

    fn get_array_id(&mut self, name: &str) -> Option<ArrayId> {
        if name == "ENVIRON" {
            self.ensure_environ();
        }
        if let Some(frame) = self.frames.last()
            && let Some(slot) = frame.vars.get(name)
        {
            return match slot {
                Slot::Array(id) => Some(*id),
                _ => None,
            };
        }
        match self.globals.get(name) {
            Some(Slot::Array(id)) => Some(*id),
            _ => None,
        }
    }

    fn make_key(&mut self, indices: &[Expr]) -> EvalRes<String> {
        let subsep = self.get_global_str("SUBSEP");
        let conv = self.convfmt();
        let mut key = String::new();
        for (i, expr) in indices.iter().enumerate() {
            if i > 0 {
                key.push_str(&subsep);
            }
            let v = self.eval_expr(expr)?;
            key.push_str(&v.as_str(&conv));
        }
        Ok(key)
    }

    fn get_field(&mut self, idx: isize) -> EvalRes<Value> {
        if idx < 0 {
            return Err(format!("trying to access field {idx}"));
        }
        if idx == 0 {
            if !self.done_rec {
                self.build_record();
            }
            return Ok(self.record.clone());
        }
        if !self.done_fld {
            self.build_fields()?;
        }
        #[allow(clippy::cast_sign_loss)]
        let i = (idx - 1) as usize;
        Ok(self.fields.get(i).cloned().unwrap_or_else(Value::empty))
    }

    fn set_field(&mut self, idx: isize, val: Value) -> EvalRes<()> {
        if idx < 0 {
            return Err(format!("trying to access field {idx}"));
        }
        if idx == 0 {
            self.record = val;
            self.done_rec = true;
            self.done_fld = false;
            self.input_fs = self.get_global_str("FS");
            return Ok(());
        }
        if !self.done_fld {
            self.build_fields()?;
        }
        #[allow(clippy::cast_sign_loss)]
        let i = (idx - 1) as usize;
        if i >= self.fields.len() {
            self.fields.resize_with(i + 1, || Value::string(String::new()));
            #[allow(clippy::cast_precision_loss)]
            self.set_global_num("NF", self.fields.len() as f64);
        }
        self.fields[i] = val;
        self.done_rec = false;
        Ok(())
    }

    fn build_record(&mut self) {
        let ofs = self.get_global_str("OFS");
        let conv = self.convfmt();
        let mut s = String::new();
        for (i, f) in self.fields.iter().enumerate() {
            if i > 0 {
                s.push_str(&ofs);
            }
            s.push_str(&f.as_str(&conv));
        }
        self.record = Value::string(s);
        self.done_rec = true;
    }

    fn build_fields(&mut self) -> EvalRes<()> {
        if self.done_fld {
            return Ok(());
        }
        let conv = self.convfmt();
        let rec = self.record.as_str(&conv);
        let fs = self.input_fs.clone();
        let parts = self.split_by_sep(&rec, &fs, false)?;
        self.fields = parts.into_iter().map(Value::from_input).collect();
        self.done_fld = true;
        #[allow(clippy::cast_precision_loss)]
        self.set_global_num("NF", self.fields.len() as f64);
        Ok(())
    }

    fn split_by_sep(&mut self, text: &str, sep: &str, force_regex: bool) -> EvalRes<Vec<String>> {
        if text.is_empty() {
            return Ok(Vec::new());
        }
        if force_regex || sep.len() > 1 {
            let prog = self.re_cache.compile(sep)?;
            return Ok(split_regex(&prog, text));
        }
        if sep.is_empty() {
            return Ok(text.chars().map(|c| format!("{c}")).collect());
        }
        let b = sep.as_bytes()[0];
        if b == b' ' {
            let mut out = Vec::new();
            let bytes = text.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n') {
                    i += 1;
                }
                if i >= bytes.len() {
                    break;
                }
                let start = i;
                while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\n') {
                    i += 1;
                }
                out.push(String::from(&text[start..i]));
            }
            return Ok(out);
        }
        // Single non-space character: `\n` also splits (9front `lib.c:318` and `run.c:1360`).
        let mut out = Vec::new();
        let bytes = text.as_bytes();
        let mut start = 0;
        for (i, &c) in bytes.iter().enumerate() {
            if c == b || c == b'\n' {
                out.push(String::from(&text[start..i]));
                start = i + 1;
            }
        }
        out.push(String::from(&text[start..]));
        Ok(out)
    }

    fn init_input(&mut self) {
        if self.inited_input {
            return;
        }
        self.inited_input = true;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let argc = self.get_global_num("ARGC").max(0.0) as usize;
        for i in 1..argc {
            let arg = self.get_argv(i);
            if !is_clvar(&arg) {
                self.set_global_str("FILENAME", arg);
                return;
            }
            self.apply_clvar(&arg);
            self.argno += 1;
        }
        self.cur_in = Some(HANDLE_STDIN);
        self.cur_in_is_stdin = true;
    }

    fn get_argv(&self, n: usize) -> String {
        let conv = self.convfmt();
        self.arrays[self.argv_id.0]
            .get(&format!("{n}"))
            .map(|v| v.as_str(&conv))
            .unwrap_or_default()
    }

    fn apply_clvar(&mut self, s: &str) {
        if let Some((k, v)) = s.split_once('=') {
            let unesc = unescape_cl(v);
            let _ = self.set_var(k, Value::from_input(unesc));
        }
    }

    fn advance_file(&mut self) {
        if let Some(h) = self.cur_in.take()
            && !self.cur_in_is_stdin
        {
            let _ = self.io.close(h);
        }
        self.cur_in_is_stdin = false;
        self.argno += 1;
    }

    fn get_record(&mut self, is_record: bool) -> EvalRes<Option<String>> {
        self.init_input();
        if is_record {
            self.done_fld = false;
            self.done_rec = true;
        }
        loop {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let argc = self.get_global_num("ARGC").max(0.0) as usize;
            if self.argno >= argc && !self.cur_in_is_stdin {
                return Ok(None);
            }
            if self.cur_in.is_none() {
                let file = self.get_argv(self.argno);
                if file.is_empty() {
                    self.argno += 1;
                    continue;
                }
                if is_clvar(&file) {
                    self.apply_clvar(&file);
                    self.argno += 1;
                    continue;
                }
                self.set_global_str("FILENAME", file.clone());
                if file == "-" {
                    self.cur_in = Some(HANDLE_STDIN);
                    self.cur_in_is_stdin = true;
                } else {
                    let h = self
                        .io
                        .open_read(&file)
                        .map_err(|_| format!("can't open file {file}"))?;
                    self.cur_in = Some(h);
                    self.cur_in_is_stdin = false;
                }
                self.set_global_num("FNR", 0.0);
            }
            let handle = self.cur_in.expect("cur_in opened");
            if let Some(rec) = self.read_rec_from(handle) {
                if is_record {
                    self.record = Value::from_input(rec.clone());
                    self.done_rec = true;
                    self.done_fld = false;
                }
                let nr = self.get_global_num("NR") + 1.0;
                let fnr = self.get_global_num("FNR") + 1.0;
                self.set_global_num("NR", nr);
                self.set_global_num("FNR", fnr);
                return Ok(Some(rec));
            }
            self.advance_file();
        }
    }

    fn read_rec_from(&mut self, handle: usize) -> Option<String> {
        self.input_fs = self.get_global_str("FS");
        let rs = self.get_global_str("RS");
        let mut buf = Vec::new();
        if rs.is_empty() {
            // Paragraph mode (9front `lib.c:182-204`).
            let mut c = loop {
                match self.io.read_byte(handle) {
                    Some(b'\n') => {}
                    other => break other,
                }
            };
            c?;
            loop {
                match c {
                    None => break,
                    Some(b'\n') => match self.io.read_byte(handle) {
                        None | Some(b'\n') => break,
                        Some(next) => {
                            buf.push(b'\n');
                            buf.push(next);
                        }
                    },
                    Some(ch) => buf.push(ch),
                }
                c = self.io.read_byte(handle);
            }
            return Some(String::from_utf8_lossy(&buf).into_owned());
        }
        let sep = rs.as_bytes()[0];
        let mut saw_any = false;
        while let Some(c) = self.io.read_byte(handle) {
            saw_any = true;
            if c == sep {
                return Some(String::from_utf8_lossy(&buf).into_owned());
            }
            buf.push(c);
        }
        if saw_any {
            Some(String::from_utf8_lossy(&buf).into_owned())
        } else {
            None
        }
    }

    fn exec_stmts(&mut self, stmts: &[Stmt]) -> EvalRes<Flow> {
        for stmt in stmts {
            let flow = self.exec_stmt(stmt)?;
            if !matches!(flow, Flow::Normal) {
                return Ok(flow);
            }
        }
        Ok(Flow::Normal)
    }

    #[allow(clippy::too_many_lines)]
    fn exec_stmt(&mut self, stmt: &Stmt) -> EvalRes<Flow> {
        match stmt {
            Stmt::Empty => Ok(Flow::Normal),
            Stmt::Block(stmts) => self.exec_stmts(stmts),
            Stmt::Expr(e) => {
                let _ = self.eval_expr(e)?;
                Ok(if self.exiting { Flow::Exit } else { Flow::Normal })
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                if self.eval_expr(cond)?.is_truthy() {
                    self.exec_stmt(then_branch)
                } else if let Some(el) = else_branch {
                    self.exec_stmt(el)
                } else {
                    Ok(Flow::Normal)
                }
            }
            Stmt::While { cond, body } => {
                while self.eval_expr(cond)?.is_truthy() {
                    match self.exec_stmt(body)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        other => return Ok(other),
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::DoWhile { body, cond } => {
                loop {
                    match self.exec_stmt(body)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        other => return Ok(other),
                    }
                    if !self.eval_expr(cond)?.is_truthy() {
                        break;
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::For { init, cond, step, body } => {
                if let Some(init_stmt) = init {
                    let flow = self.exec_stmt(init_stmt)?;
                    if !matches!(flow, Flow::Normal) {
                        return Ok(flow);
                    }
                }
                loop {
                    if let Some(c) = cond
                        && !self.eval_expr(c)?.is_truthy()
                    {
                        break;
                    }
                    match self.exec_stmt(body)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        other => return Ok(other),
                    }
                    if let Some(step_stmt) = step {
                        let flow = self.exec_stmt(step_stmt)?;
                        if !matches!(flow, Flow::Normal) {
                            return Ok(flow);
                        }
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::ForIn { var, array, body } => {
                let Some(id) = self.get_array_id(array) else {
                    return Ok(Flow::Normal);
                };
                let keys: Vec<String> = self.arrays[id.0].keys().cloned().collect();
                for k in keys {
                    self.set_var(var, Value::string(k))?;
                    match self.exec_stmt(body)? {
                        Flow::Normal | Flow::Continue => {}
                        Flow::Break => break,
                        other => return Ok(other),
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::Print { args, redir } => {
                let handle = self.resolve_redir(redir.as_ref())?;
                let conv = self.convfmt();
                let ofs = self.get_global_str("OFS");
                let ors = self.get_global_str("ORS");
                let mut out = String::new();
                if args.is_empty() {
                    let v = self.get_field(0)?;
                    out.push_str(&v.as_str(&conv));
                } else {
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            out.push_str(&ofs);
                        }
                        let v = self.eval_expr(arg)?;
                        out.push_str(&v.as_str(&conv));
                    }
                }
                out.push_str(&ors);
                self.io.write_all(handle, out.as_bytes())?;
                if handle != HANDLE_STDOUT {
                    self.io.flush(handle)?;
                }
                Ok(Flow::Normal)
            }
            Stmt::Printf { args, redir } => {
                let handle = self.resolve_redir(redir.as_ref())?;
                let conv = self.convfmt();
                let mut vals = Vec::with_capacity(args.len());
                for arg in args {
                    vals.push(self.eval_expr(arg)?);
                }
                let fmt = vals[0].as_str(&conv);
                let out = format_printf(&fmt, &vals[1..], &conv)?;
                self.io.write_all(handle, out.as_bytes())?;
                if handle != HANDLE_STDOUT {
                    self.io.flush(handle)?;
                }
                Ok(Flow::Normal)
            }
            Stmt::Delete { array, indices } => {
                if let Some(id) = self.get_array_id(array) {
                    if let Some(idx_exprs) = indices {
                        let key = self.make_key(idx_exprs)?;
                        self.arrays[id.0].remove(&key);
                    } else {
                        self.arrays[id.0].clear();
                    }
                }
                Ok(Flow::Normal)
            }
            Stmt::Close(e) => {
                let conv = self.convfmt();
                let name = self.eval_expr(e)?.as_str(&conv);
                let _ = self.close_named(&name);
                Ok(Flow::Normal)
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Next => Ok(Flow::Next),
            Stmt::NextFile => {
                self.advance_file();
                Ok(Flow::NextFile)
            }
            Stmt::Exit(val) => {
                if let Some(expr) = val {
                    let v = self.eval_expr(expr)?;
                    if v.has_str && !v.has_num {
                        self.exit_status = if v.str_val.is_empty() { None } else { Some(v.str_val) };
                    } else {
                        #[allow(clippy::cast_possible_truncation)]
                        let code = v.as_num() as i32;
                        if code != 0 {
                            self.exit_status = Some(String::from("error"));
                        }
                    }
                }
                self.exiting = true;
                Ok(Flow::Exit)
            }
            Stmt::Return(val) => {
                let v = match val {
                    Some(e) => self.eval_expr(e)?,
                    None => Value::empty(),
                };
                Ok(Flow::Return(v))
            }
        }
    }

    fn resolve_redir(&mut self, redir: Option<&Redir>) -> EvalRes<usize> {
        let Some(r) = redir else {
            return Ok(HANDLE_STDOUT);
        };
        let conv = self.convfmt();
        let name = self.eval_expr(&r.target)?.as_str(&conv);
        let kind = match r.kind {
            RedirKind::Trunc | RedirKind::Append => OpenKind::WriteFile,
            RedirKind::Pipe => OpenKind::WritePipe,
        };
        self.open_stream(&name, kind, r.kind == RedirKind::Append)
    }

    fn open_stream(&mut self, name: &str, kind: OpenKind, append: bool) -> EvalRes<usize> {
        if name.is_empty() {
            return Err(String::from("null file name in print or getline"));
        }
        for e in &self.open_files {
            if e.name == name && e.kind == kind {
                return Ok(e.handle);
            }
        }
        let _ = self.io.flush(HANDLE_STDOUT);
        let handle = match kind {
            OpenKind::ReadFile => {
                if name == "-" {
                    HANDLE_STDIN
                } else {
                    self.io.open_read(name).map_err(|_| format!("can't open file {name}"))?
                }
            }
            OpenKind::WriteFile => self
                .io
                .open_write(name, append)
                .map_err(|_| format!("can't open file {name}"))?,
            OpenKind::ReadPipe => self
                .io
                .open_pipe_read(name)
                .map_err(|_| format!("can't open pipe {name}"))?,
            OpenKind::WritePipe => self
                .io
                .open_pipe_write(name)
                .map_err(|_| format!("can't open pipe {name}"))?,
        };
        self.open_files.push(OpenEntry {
            name: String::from(name),
            kind,
            handle,
        });
        Ok(handle)
    }

    fn close_named(&mut self, name: &str) -> i32 {
        let mut status = 0;
        let mut idx = 0;
        while idx < self.open_files.len() {
            if self.open_files[idx].name == name {
                let entry = self.open_files.remove(idx);
                if entry.handle > HANDLE_STDERR {
                    status = self.io.close(entry.handle).unwrap_or(-1);
                }
            } else {
                idx += 1;
            }
        }
        status
    }

    fn close_all(&mut self) {
        let _ = self.io.flush(HANDLE_STDOUT);
        let _ = self.io.flush(HANDLE_STDERR);
        for entry in self.open_files.drain(..) {
            if entry.handle > HANDLE_STDERR {
                let _ = self.io.close(entry.handle);
            }
        }
        if let Some(h) = self.cur_in.take()
            && !self.cur_in_is_stdin
        {
            let _ = self.io.close(h);
        }
    }

    fn eval_lvalue_read(&mut self, lv: &LValue) -> EvalRes<Value> {
        match lv {
            LValue::Var(name) => self.lookup_var(name),
            LValue::Field(idx_expr) => {
                let idx = self.eval_field_index(idx_expr)?;
                self.get_field(idx)
            }
            LValue::ArrayElem { array, indices } => {
                let id = self.ensure_array(array)?;
                let key = self.make_key(indices)?;
                Ok(self.arrays[id.0].entry(key).or_insert_with(Value::empty).clone())
            }
        }
    }

    fn eval_lvalue_write(&mut self, lv: &LValue, val: Value) -> EvalRes<()> {
        match lv {
            LValue::Var(name) => self.set_var(name, val),
            LValue::Field(idx_expr) => {
                let idx = self.eval_field_index(idx_expr)?;
                self.set_field(idx, val)
            }
            LValue::ArrayElem { array, indices } => {
                let id = self.ensure_array(array)?;
                let key = self.make_key(indices)?;
                self.arrays[id.0].insert(key, val);
                Ok(())
            }
        }
    }

    fn eval_field_index(&mut self, expr: &Expr) -> EvalRes<isize> {
        let v = self.eval_expr(expr)?;
        #[allow(clippy::cast_possible_truncation)]
        let idx = v.as_num() as isize;
        Ok(idx)
    }

    fn eval_pattern(&mut self, pat: &PatternArg) -> EvalRes<String> {
        match pat {
            PatternArg::Regex(s) | PatternArg::StrConst(s) => Ok(s.clone()),
            PatternArg::Dynamic(e) => {
                let conv = self.convfmt();
                Ok(self.eval_expr(e)?.as_str(&conv))
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn eval_expr(&mut self, expr: &Expr) -> EvalRes<Value> {
        match expr {
            Expr::Num(n, _) => Ok(Value::number(*n)),
            Expr::Str(s) => Ok(Value::string(s.clone())),
            Expr::Regex(pat) => {
                let conv = self.convfmt();
                let rec = self.get_field(0)?.as_str(&conv);
                let prog = self.re_cache.compile(pat)?;
                Ok(Value::number(if is_match(&prog, &rec) { 1.0 } else { 0.0 }))
            }
            Expr::Var(name) => self.lookup_var(name),
            Expr::Field(idx_expr) => {
                let idx = self.eval_field_index(idx_expr)?;
                self.get_field(idx)
            }
            Expr::ArrayElem { array, indices } => {
                let id = self.ensure_array(array)?;
                let key = self.make_key(indices)?;
                Ok(self.arrays[id.0].entry(key).or_insert_with(Value::empty).clone())
            }
            Expr::Assign { op, target, value } => {
                let rhs = self.eval_expr(value)?;
                if *op == AssignOp::Assign {
                    self.eval_lvalue_write(target, rhs.clone())?;
                    return Ok(rhs);
                }
                let lhs = self.eval_lvalue_read(target)?;
                let a = lhs.as_num();
                let b = rhs.as_num();
                let res = match op {
                    AssignOp::Add => a + b,
                    AssignOp::Sub => a - b,
                    AssignOp::Mul => a * b,
                    AssignOp::Div => {
                        if b == 0.0 {
                            return Err(String::from("division by zero in /="));
                        }
                        a / b
                    }
                    AssignOp::Mod => {
                        if b == 0.0 {
                            return Err(String::from("division by zero in %="));
                        }
                        a - b * math::trunc(a / b)
                    }
                    AssignOp::Pow => self.checked_pow(a, b),
                    AssignOp::Assign => unreachable!(),
                };
                let out = Value::number(res);
                self.eval_lvalue_write(target, out.clone())?;
                Ok(out)
            }
            Expr::PreInc(lv) => {
                let v = Value::number(self.eval_lvalue_read(lv)?.as_num() + 1.0);
                self.eval_lvalue_write(lv, v.clone())?;
                Ok(v)
            }
            Expr::PreDec(lv) => {
                let v = Value::number(self.eval_lvalue_read(lv)?.as_num() - 1.0);
                self.eval_lvalue_write(lv, v.clone())?;
                Ok(v)
            }
            Expr::PostInc(lv) => {
                let old = self.eval_lvalue_read(lv)?.as_num();
                self.eval_lvalue_write(lv, Value::number(old + 1.0))?;
                Ok(Value::number(old))
            }
            Expr::PostDec(lv) => {
                let old = self.eval_lvalue_read(lv)?.as_num();
                self.eval_lvalue_write(lv, Value::number(old - 1.0))?;
                Ok(Value::number(old))
            }
            Expr::Unary { op, expr } => {
                let v = self.eval_expr(expr)?;
                match op {
                    UnaryOp::Neg => Ok(Value::number(-v.as_num())),
                    UnaryOp::Not => Ok(Value::number(if v.is_truthy() { 0.0 } else { 1.0 })),
                }
            }
            Expr::Binary { op, lhs, rhs } => self.eval_binary(*op, lhs, rhs),
            Expr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                if self.eval_expr(cond)?.is_truthy() {
                    self.eval_expr(then_expr)
                } else {
                    self.eval_expr(else_expr)
                }
            }
            Expr::Match {
                negated,
                target,
                pattern,
            } => {
                let conv = self.convfmt();
                let s = self.eval_expr(target)?.as_str(&conv);
                let pat = self.eval_pattern(pattern)?;
                let prog = self.re_cache.compile(&pat)?;
                let matched = is_match(&prog, &s);
                let ok = if *negated { !matched } else { matched };
                Ok(Value::number(if ok { 1.0 } else { 0.0 }))
            }
            Expr::In { indices, array } => {
                let id = self.ensure_array(array)?;
                let key = self.make_key(indices)?;
                Ok(Value::number(if self.arrays[id.0].contains_key(&key) {
                    1.0
                } else {
                    0.0
                }))
            }
            Expr::Getline { target, source } => self.eval_getline(target.as_ref(), source),
            Expr::Call { name, args } => self.eval_call(name, args),
            Expr::Builtin { kind, args } => self.eval_builtin(*kind, args),
            Expr::Sub {
                global,
                pattern,
                repl,
                target,
            } => self.eval_sub(*global, pattern, repl, target.as_ref()),
            Expr::Split { text, array, sep } => self.eval_split(text, array, sep.as_ref()),
            Expr::MatchFn { text, pattern } => self.eval_match_fn(text, pattern),
            Expr::Substr { text, start, len } => self.eval_substr(text, start, len.as_deref()),
            Expr::Index { haystack, needle } => {
                let conv = self.convfmt();
                let s1 = self.eval_expr(haystack)?.as_str(&conv);
                let s2 = self.eval_expr(needle)?.as_str(&conv);
                let pos = if s2.is_empty() {
                    1
                } else if let Some(byte_idx) = s1.find(&s2) {
                    s1[..byte_idx].chars().count() + 1
                } else {
                    0
                };
                #[allow(clippy::cast_precision_loss)]
                Ok(Value::number(pos as f64))
            }
            Expr::Sprintf(args) => {
                let conv = self.convfmt();
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval_expr(a)?);
                }
                let fmt = vals[0].as_str(&conv);
                Ok(Value::string(format_printf(&fmt, &vals[1..], &conv)?))
            }
        }
    }

    fn eval_binary(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> EvalRes<Value> {
        match op {
            BinOp::And => {
                if !self.eval_expr(lhs)?.is_truthy() {
                    return Ok(Value::number(0.0));
                }
                Ok(Value::number(if self.eval_expr(rhs)?.is_truthy() { 1.0 } else { 0.0 }))
            }
            BinOp::Or => {
                if self.eval_expr(lhs)?.is_truthy() {
                    return Ok(Value::number(1.0));
                }
                Ok(Value::number(if self.eval_expr(rhs)?.is_truthy() { 1.0 } else { 0.0 }))
            }
            BinOp::Concat => {
                let conv = self.convfmt();
                let a = self.eval_expr(lhs)?.as_str(&conv);
                let b = self.eval_expr(rhs)?.as_str(&conv);
                Ok(Value::string(format!("{a}{b}")))
            }
            BinOp::Lt | BinOp::Le | BinOp::Eq | BinOp::Ne | BinOp::Ge | BinOp::Gt => {
                let conv = self.convfmt();
                let a = self.eval_expr(lhs)?;
                let b = self.eval_expr(rhs)?;
                let ord = a.cmp_rel(&b, &conv);
                let ok = match op {
                    BinOp::Lt => ord == Ordering::Less,
                    BinOp::Le => ord != Ordering::Greater,
                    BinOp::Eq => ord == Ordering::Equal,
                    BinOp::Ne => ord != Ordering::Equal,
                    BinOp::Ge => ord != Ordering::Less,
                    BinOp::Gt => ord == Ordering::Greater,
                    _ => unreachable!(),
                };
                Ok(Value::number(if ok { 1.0 } else { 0.0 }))
            }
            _ => {
                let a = self.eval_expr(lhs)?.as_num();
                let b = self.eval_expr(rhs)?.as_num();
                let res = match op {
                    BinOp::Add => a + b,
                    BinOp::Sub => a - b,
                    BinOp::Mul => a * b,
                    BinOp::Div => {
                        if b == 0.0 {
                            return Err(String::from("division by zero"));
                        }
                        a / b
                    }
                    BinOp::Mod => {
                        if b == 0.0 {
                            return Err(String::from("division by zero in mod"));
                        }
                        a - b * math::trunc(a / b)
                    }
                    BinOp::Pow => self.checked_pow(a, b),
                    _ => unreachable!(),
                };
                Ok(Value::number(res))
            }
        }
    }

    fn errcheck(&mut self, x: f64, name: &str) -> f64 {
        if x.is_nan() {
            self.io.warn(&format!("{name} argument out of domain"));
            1.0
        } else if x.is_infinite() {
            self.io.warn(&format!("{name} result out of range"));
            1.0
        } else {
            x
        }
    }

    fn checked_pow(&mut self, a: f64, b: f64) -> f64 {
        let r = math::pow(a, b);
        self.errcheck(r, "pow")
    }

    fn eval_getline(&mut self, target: Option<&LValue>, source: &GetlineSource) -> EvalRes<Value> {
        let _ = self.io.flush(HANDLE_STDOUT);
        match source {
            GetlineSource::Current => {
                if let Some(lv) = target {
                    match self.get_record(false)? {
                        Some(rec) => {
                            self.eval_lvalue_write(lv, Value::from_input(rec))?;
                            Ok(Value::number(1.0))
                        }
                        None => Ok(Value::number(0.0)),
                    }
                } else {
                    match self.get_record(true)? {
                        Some(_) => Ok(Value::number(1.0)),
                        None => Ok(Value::number(0.0)),
                    }
                }
            }
            GetlineSource::File(path_expr) | GetlineSource::Pipe(path_expr) => {
                let conv = self.convfmt();
                let name = self.eval_expr(path_expr)?.as_str(&conv);
                let kind = if matches!(source, GetlineSource::Pipe(_)) {
                    OpenKind::ReadPipe
                } else {
                    OpenKind::ReadFile
                };
                let Ok(handle) = self.open_stream(&name, kind, false) else {
                    return Ok(Value::number(-1.0));
                };
                match self.read_rec_from(handle) {
                    Some(rec) => {
                        if let Some(lv) = target {
                            self.eval_lvalue_write(lv, Value::from_input(rec))?;
                        } else {
                            self.set_field(0, Value::from_input(rec))?;
                        }
                        Ok(Value::number(1.0))
                    }
                    None => Ok(Value::number(0.0)),
                }
            }
        }
    }

    fn eval_call(&mut self, name: &str, args: &[Expr]) -> EvalRes<Value> {
        let Some(def) = self.prog.funcs.get(name) else {
            return Err(format!("calling undefined function {name}"));
        };
        if args.len() > def.params.len() {
            self.io.warn(&format!(
                "function {name} called with {} args, uses only {}",
                args.len(),
                def.params.len()
            ));
        }
        let caller_frame_idx = self.frames.len().checked_sub(1);
        let mut vars = BTreeMap::new();
        let mut out_refs = Vec::new();
        let ncall = args.len().min(def.params.len());

        for (i, arg_expr) in args.iter().take(ncall).enumerate() {
            let param = def.params[i].clone();
            if let Expr::Var(vname) = arg_expr {
                let slot_and_ref = self.inspect_caller_var(caller_frame_idx, vname);
                match slot_and_ref {
                    (Slot::Array(id), _) => {
                        vars.insert(param, Slot::Array(id));
                    }
                    (Slot::Uninit, tref) => {
                        vars.insert(param.clone(), Slot::Uninit);
                        out_refs.push((param, tref));
                    }
                    (Slot::Scalar(v), _) => {
                        vars.insert(param, Slot::Scalar(v));
                    }
                }
            } else {
                let v = self.eval_expr(arg_expr)?;
                vars.insert(param, Slot::Scalar(v));
            }
        }
        for param in def.params.iter().skip(ncall) {
            vars.insert(param.clone(), Slot::Uninit);
        }

        self.frames.push(Frame { vars, out_refs });
        let body_res = self.exec_stmts(&def.body);
        let frame = self.frames.pop().expect("frame pushed");

        // Propagate any uninitialized caller variable that became an array inside the callee.
        for (param, tref) in frame.out_refs {
            if let Some(Slot::Array(id)) = frame.vars.get(&param) {
                match tref {
                    TargetRef::Global(gname) => {
                        self.globals.insert(gname, Slot::Array(*id));
                    }
                    TargetRef::Frame(fidx, var_name) => {
                        if let Some(f) = self.frames.get_mut(fidx) {
                            f.vars.insert(var_name, Slot::Array(*id));
                        }
                    }
                }
            }
        }

        match body_res? {
            Flow::Return(v) => Ok(v),
            Flow::Normal | Flow::Exit | Flow::Break | Flow::Continue | Flow::Next | Flow::NextFile => {
                Ok(Value::empty())
            }
        }
    }

    fn inspect_caller_var(&mut self, caller_frame: Option<usize>, name: &str) -> (Slot, TargetRef) {
        if name == "ENVIRON" {
            self.ensure_environ();
        }
        if name == "NF" && !self.done_fld {
            let _ = self.build_fields();
        }
        if let Some(fidx) = caller_frame
            && let Some(slot) = self.frames[fidx].vars.get(name)
        {
            return (slot.clone(), TargetRef::Frame(fidx, String::from(name)));
        }
        let slot = self.globals.get(name).cloned().unwrap_or(Slot::Uninit);
        (slot, TargetRef::Global(String::from(name)))
    }

    fn eval_builtin(&mut self, kind: Builtin, args: &[Expr]) -> EvalRes<Value> {
        let conv = self.convfmt();
        match kind {
            Builtin::Length => {
                if args.is_empty() {
                    let s = self.get_field(0)?.as_str(&conv);
                    #[allow(clippy::cast_precision_loss)]
                    return Ok(Value::number(s.chars().count() as f64));
                }
                if let Expr::Var(vname) = &args[0]
                    && let Some(id) = self.get_array_id(vname)
                {
                    #[allow(clippy::cast_precision_loss)]
                    return Ok(Value::number(self.arrays[id.0].len() as f64));
                }
                let s = self.eval_expr(&args[0])?.as_str(&conv);
                #[allow(clippy::cast_precision_loss)]
                Ok(Value::number(s.chars().count() as f64))
            }
            Builtin::Sqrt => {
                let x = self.arg_num(args, 0)?;
                Ok(Value::number(self.errcheck(math::sqrt(x), "sqrt")))
            }
            Builtin::Exp => {
                let x = self.arg_num(args, 0)?;
                Ok(Value::number(self.errcheck(math::exp(x), "exp")))
            }
            Builtin::Log => {
                let x = self.arg_num(args, 0)?;
                Ok(Value::number(self.errcheck(math::ln(x), "log")))
            }
            Builtin::Int => {
                let x = self.arg_num(args, 0)?;
                Ok(Value::number(math::trunc(x)))
            }
            Builtin::Sin => Ok(Value::number(math::sin(self.arg_num(args, 0)?))),
            Builtin::Cos => Ok(Value::number(math::cos(self.arg_num(args, 0)?))),
            Builtin::Atan2 => {
                if args.len() < 2 {
                    self.io.warn("atan2 requires two arguments; returning 1.0");
                    return Ok(Value::number(1.0));
                }
                let y = self.eval_expr(&args[0])?.as_num();
                let x = self.eval_expr(&args[1])?.as_num();
                Ok(Value::number(math::atan2(y, x)))
            }
            Builtin::System => {
                let _ = self.io.flush(HANDLE_STDOUT);
                let cmd = self.arg_str(args, 0, &conv)?;
                Ok(Value::number(f64::from(self.io.system(&cmd))))
            }
            Builtin::Rand => Ok(Value::number(self.rng.frand())),
            Builtin::Srand => {
                let seed = if args.is_empty() {
                    #[allow(clippy::cast_precision_loss)]
                    let s = (self.io.random_seed() & 0x7fff_ffff) as f64;
                    s
                } else {
                    self.eval_expr(&args[0])?.as_num()
                };
                Ok(Value::number(self.rng.srand(seed)))
            }
            Builtin::ToUpper => {
                let s = self.arg_str(args, 0, &conv)?;
                let out: String = s.chars().map(r::runetype::to_upper_rune).collect();
                Ok(Value::string(out))
            }
            Builtin::ToLower => {
                let s = self.arg_str(args, 0, &conv)?;
                let out: String = s.chars().map(r::runetype::to_lower_rune).collect();
                Ok(Value::string(out))
            }
            Builtin::Fflush => {
                if args.is_empty() {
                    self.flush_all_outputs();
                    return Ok(Value::number(0.0));
                }
                let name = self.eval_expr(&args[0])?.as_str(&conv);
                if name.is_empty() {
                    self.flush_all_outputs();
                    return Ok(Value::number(0.0));
                }
                for e in &self.open_files {
                    if e.name == name && matches!(e.kind, OpenKind::WriteFile | OpenKind::WritePipe) {
                        let ok = self.io.flush(e.handle).is_ok();
                        return Ok(Value::number(if ok { 0.0 } else { -1.0 }));
                    }
                }
                Ok(Value::number(-1.0))
            }
            Builtin::Utf => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let code = self.arg_num(args, 0)? as u32;
                let ch = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
                let mut s = String::new();
                s.push(ch);
                Ok(Value::string(s))
            }
        }
    }

    fn flush_all_outputs(&mut self) {
        let handles: Vec<usize> = self
            .open_files
            .iter()
            .filter(|e| matches!(e.kind, OpenKind::WriteFile | OpenKind::WritePipe))
            .map(|e| e.handle)
            .collect();
        for h in handles {
            let _ = self.io.flush(h);
        }
    }

    fn arg_num(&mut self, args: &[Expr], idx: usize) -> EvalRes<f64> {
        if let Some(e) = args.get(idx) {
            Ok(self.eval_expr(e)?.as_num())
        } else {
            Ok(self.get_field(0)?.as_num())
        }
    }

    fn arg_str(&mut self, args: &[Expr], idx: usize, conv: &str) -> EvalRes<String> {
        if let Some(e) = args.get(idx) {
            Ok(self.eval_expr(e)?.as_str(conv))
        } else {
            Ok(self.get_field(0)?.as_str(conv))
        }
    }

    fn eval_split(&mut self, text_expr: &Expr, array: &str, sep: Option<&PatternArg>) -> EvalRes<Value> {
        let conv = self.convfmt();
        let text = self.eval_expr(text_expr)?.as_str(&conv);
        let (sep_str, force_regex) = match sep {
            None => (self.get_global_str("FS"), false),
            Some(PatternArg::Regex(r)) => (r.clone(), true),
            Some(PatternArg::StrConst(s)) => (s.clone(), false),
            Some(PatternArg::Dynamic(e)) => (self.eval_expr(e)?.as_str(&conv), false),
        };
        let id = self.ensure_array(array)?;
        self.arrays[id.0].clear();
        let parts = self.split_by_sep(&text, &sep_str, force_regex)?;
        let count = parts.len();
        for (i, part) in parts.into_iter().enumerate() {
            self.arrays[id.0].insert(format!("{}", i + 1), Value::from_input(part));
        }
        #[allow(clippy::cast_precision_loss)]
        Ok(Value::number(count as f64))
    }

    fn eval_match_fn(&mut self, text_expr: &Expr, pattern: &PatternArg) -> EvalRes<Value> {
        let conv = self.convfmt();
        let text = self.eval_expr(text_expr)?.as_str(&conv);
        let pat = self.eval_pattern(pattern)?;
        let prog = self.re_cache.compile(&pat)?;
        let (start, len) = if let Some((sp, ep)) = pmatch(&prog, &text, 0) {
            #[allow(clippy::cast_possible_wrap)]
            let st = text[..sp].chars().count() as isize + 1;
            #[allow(clippy::cast_possible_wrap)]
            let ln = text[sp..ep].chars().count() as isize;
            (st, ln)
        } else {
            (0, -1)
        };
        #[allow(clippy::cast_precision_loss)]
        {
            self.set_global_num("RSTART", start as f64);
            self.set_global_num("RLENGTH", len as f64);
            Ok(Value::number(start as f64))
        }
    }

    fn eval_substr(&mut self, text_expr: &Expr, start_expr: &Expr, len_expr: Option<&Expr>) -> EvalRes<Value> {
        let conv = self.convfmt();
        let text = self.eval_expr(text_expr)?.as_str(&conv);
        #[allow(clippy::cast_possible_truncation)]
        let mut m = self.eval_expr(start_expr)?.as_num() as isize;
        let n_opt = match len_expr {
            Some(e) =>
            {
                #[allow(clippy::cast_possible_truncation)]
                Some(self.eval_expr(e)?.as_num() as isize)
            }
            None => None,
        };
        let total = text.chars().count();
        if total == 0 {
            return Ok(Value::string(String::new()));
        }
        if m <= 0 {
            m = 1;
        }
        #[allow(clippy::cast_sign_loss)]
        let skip = (m - 1) as usize;
        if skip >= total {
            return Ok(Value::string(String::new()));
        }
        let out: String = match n_opt {
            Some(n) if n <= 0 => String::new(),
            #[allow(clippy::cast_sign_loss)]
            Some(n) => text.chars().skip(skip).take(n as usize).collect(),
            None => text.chars().skip(skip).collect(),
        };
        Ok(Value::string(out))
    }

    fn eval_sub(
        &mut self,
        global: bool,
        pattern: &PatternArg,
        repl_expr: &Expr,
        target: Option<&LValue>,
    ) -> EvalRes<Value> {
        let conv = self.convfmt();
        let text = match target {
            Some(lv) => self.eval_lvalue_read(lv)?.as_str(&conv),
            None => self.get_field(0)?.as_str(&conv),
        };
        let pat = self.eval_pattern(pattern)?;
        let repl = self.eval_expr(repl_expr)?.as_str(&conv);
        let prog = self.re_cache.compile(&pat)?;

        if !global {
            if let Some((sp, ep)) = pmatch(&prog, &text, 0) {
                let mut out = String::with_capacity(text.len() + repl.len());
                out.push_str(&text[..sp]);
                append_repl(&mut out, &repl, &text[sp..ep]);
                out.push_str(&text[ep..]);
                let val = Value::string(out);
                match target {
                    Some(lv) => self.eval_lvalue_write(lv, val)?,
                    None => self.set_field(0, val)?,
                }
                return Ok(Value::number(1.0));
            }
            return Ok(Value::number(0.0));
        }

        // Global substitution (`gsub`), matching 9front `run.c:1911-1975`.
        let mut out = String::with_capacity(text.len() + repl.len());
        let mut pos = 0usize;
        let mut count = 0usize;
        let mut skip_empty = false;
        while let Some((sp, ep)) = pmatch(&prog, &text, pos) {
            if sp == ep {
                if !skip_empty {
                    out.push_str(&text[pos..sp]);
                    append_repl(&mut out, &repl, "");
                    count += 1;
                }
                if sp >= text.len() {
                    pos = text.len();
                    break;
                }
                let ch = text[sp..].chars().next().expect("non-empty slice");
                out.push(ch);
                pos = sp + ch.len_utf8();
                skip_empty = false;
            } else {
                out.push_str(&text[pos..sp]);
                append_repl(&mut out, &repl, &text[sp..ep]);
                count += 1;
                pos = ep;
                if pos >= text.len() {
                    break;
                }
                skip_empty = true;
            }
        }
        if count > 0 {
            out.push_str(&text[pos..]);
            let val = Value::string(out);
            match target {
                Some(lv) => self.eval_lvalue_write(lv, val)?,
                None => self.set_field(0, val)?,
            }
        }
        #[allow(clippy::cast_precision_loss)]
        Ok(Value::number(count as f64))
    }
}

/// Appends replacement text expanding `&` and `\` escapes as 9front
/// `run.c:backsub` (`1987-2011`).
fn append_repl(out: &mut String, repl: &str, matched: &str) {
    let b = repl.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            if b.get(i + 1) == Some(&b'\\') {
                if b.get(i + 2) == Some(&b'\\') && b.get(i + 3) == Some(&b'&') {
                    out.push_str("\\&");
                    i += 4;
                } else if b.get(i + 2) == Some(&b'&') {
                    out.push('\\');
                    i += 2;
                } else {
                    out.push_str("\\\\");
                    i += 2;
                }
            } else if b.get(i + 1) == Some(&b'&') {
                out.push('&');
                i += 2;
            } else {
                out.push('\\');
                i += 1;
            }
        } else if b[i] == b'&' {
            out.push_str(matched);
            i += 1;
        } else {
            let (ch, w) = r::utf::decode(&b[i..]);
            out.push(ch);
            i += w.max(1);
        }
    }
}

/// Convenience helper for host unit tests: runs `program` on `stdin` and
/// returns `(stdout, stderr, outcome)`.
#[cfg(test)]
pub fn run_mem(program: &str, stdin: &[u8], cfg: &mut RunConfig) -> (String, String, RunOutcome) {
    struct MemIo {
        stdin: Vec<u8>,
        stdin_pos: usize,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        files: BTreeMap<String, Vec<u8>>,
        open: Vec<Option<(String, usize, bool)>>,
        env: Vec<(String, String)>,
    }

    impl Io for MemIo {
        fn open_read(&mut self, path: &str) -> Result<usize, String> {
            if !self.files.contains_key(path) {
                return Err(format!("not found: {path}"));
            }
            let id = self.open.len() + 3;
            self.open.push(Some((String::from(path), 0, false)));
            Ok(id)
        }
        fn open_write(&mut self, path: &str, append: bool) -> Result<usize, String> {
            if append {
                self.files.entry(String::from(path)).or_default();
            } else {
                self.files.insert(String::from(path), Vec::new());
            }
            let id = self.open.len() + 3;
            self.open.push(Some((String::from(path), 0, true)));
            Ok(id)
        }
        fn open_pipe_read(&mut self, _cmd: &str) -> Result<usize, String> {
            Err(String::from("pipes unsupported in MemIo"))
        }
        fn open_pipe_write(&mut self, _cmd: &str) -> Result<usize, String> {
            Err(String::from("pipes unsupported in MemIo"))
        }
        fn read_byte(&mut self, handle: usize) -> Option<u8> {
            if handle == HANDLE_STDIN {
                let b = *self.stdin.get(self.stdin_pos)?;
                self.stdin_pos += 1;
                return Some(b);
            }
            let entry = self.open.get_mut(handle - 3)?.as_mut()?;
            let data = self.files.get(&entry.0)?;
            let b = *data.get(entry.1)?;
            entry.1 += 1;
            Some(b)
        }
        fn write_all(&mut self, handle: usize, data: &[u8]) -> Result<(), String> {
            match handle {
                HANDLE_STDOUT => self.stdout.extend_from_slice(data),
                HANDLE_STDERR => self.stderr.extend_from_slice(data),
                h => {
                    let entry = self.open[h - 3].as_ref().expect("open");
                    self.files.entry(entry.0.clone()).or_default().extend_from_slice(data);
                }
            }
            Ok(())
        }
        fn flush(&mut self, _handle: usize) -> Result<(), String> {
            Ok(())
        }
        fn close(&mut self, handle: usize) -> Result<i32, String> {
            if handle >= 3 {
                self.open[handle - 3] = None;
            }
            Ok(0)
        }
        fn system(&mut self, _cmd: &str) -> i32 {
            0
        }
        fn environ(&mut self) -> Vec<(String, String)> {
            self.env.clone()
        }
        fn random_seed(&mut self) -> u64 {
            12345
        }
    }

    if cfg.argv.is_empty() {
        cfg.argv.push(String::from("awk"));
    }
    let prog = match crate::parse::parse(program, cfg.safe) {
        Ok(p) => p,
        Err(e) => return (String::new(), e.clone(), RunOutcome::Fatal(e)),
    };
    let mut io = MemIo {
        stdin: stdin.to_vec(),
        stdin_pos: 0,
        stdout: Vec::new(),
        stderr: Vec::new(),
        files: BTreeMap::new(),
        open: Vec::new(),
        env: vec![(String::from("USER"), String::from("glenda"))],
    };
    let outcome = run(&prog, cfg, &mut io);
    (
        String::from_utf8_lossy(&io.stdout).into_owned(),
        String::from_utf8_lossy(&io.stderr).into_owned(),
        outcome,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(prog: &str, input: &str) -> String {
        let mut cfg = RunConfig::default();
        let (out, err, res) = run_mem(prog, input.as_bytes(), &mut cfg);
        assert_eq!(res, RunOutcome::Exit(None), "err={err}");
        out
    }

    #[test]
    fn fields_patterns_ranges_and_arithmetic() {
        assert_eq!(
            eval("{ print NR, NF, $2, $1 }", "alpha beta\ngamma delta eps\n"),
            "1 2 beta alpha\n2 3 delta gamma\n"
        );
        assert_eq!(eval("/^b/,/^d/ { print }", "a\nb\nc\nd\ne\n"), "b\nc\nd\n");
        assert_eq!(
            eval(
                "BEGIN { x = 2 ^ 10; x /= 4; print x, 17 % 5, (3 > 2 ? \"yes\" : \"no\") }",
                ""
            ),
            "256 2 yes\n"
        );
        assert_eq!(eval("{ $2 = \"X\"; print $0 }", "one two three\n"), "one X three\n");
    }

    #[test]
    fn arrays_functions_and_builtins() {
        assert_eq!(
            eval(
                "function fib(n) { return n <= 1 ? n : fib(n-1) + fib(n-2) } BEGIN { print fib(10) }",
                ""
            ),
            "55\n"
        );
        assert_eq!(
            eval(
                "function fill(a) { return split(\"x:y:z\", a, \":\") } BEGIN { n = fill(b); print n, b[1], b[2], b[3], length(b) }",
                ""
            ),
            "3 x y z 3\n"
        );
        assert_eq!(
            eval(
                "BEGIN { s = \"hello world\"; sub(/l+/, \"[&]\", s); print s; n = gsub(/o/, \"O\", s); print n, s }",
                ""
            ),
            "he[ll]o world\n2 he[ll]O wOrld\n"
        );
        assert_eq!(
            eval(
                "BEGIN { print substr(\"café\", 2, 3), index(\"café\", \"é\"), toupper(\"abé\"), tolower(\"ABÉ\"), utf(65) }",
                ""
            ),
            "afé 4 ABÉ abé A\n"
        );
        assert_eq!(
            eval(
                "BEGIN { i = match(\"foo123bar\", /[0-9]+/); print i, RSTART, RLENGTH }",
                ""
            ),
            "4 4 3\n"
        );
        assert_eq!(
            eval(
                "BEGIN { printf \"%05d %-6s %.2f %x %c\\n\", 42, \"hi\", 3.14159, 255, 66 }",
                ""
            ),
            "00042 hi     3.14 ff B\n"
        );
        assert_eq!(
            eval(
                "BEGIN { a[1,2] = 99; print ((1,2) in a), a[1,2]; delete a[1,2]; print ((1,2) in a) }",
                ""
            ),
            "1 99\n0\n"
        );
        assert_eq!(eval("BEGIN { print ENVIRON[\"USER\"] }", ""), "glenda\n");
    }

    #[test]
    fn paragraph_mode_and_redirection() {
        assert_eq!(
            eval(
                "BEGIN { RS = \"\" } { print NR \": \" $1 \"/\" $NF }",
                "\na b\nc d\n\ne f\n"
            ),
            "1: a/d\n2: e/f\n"
        );
        assert_eq!(
            eval(
                "BEGIN { print \"one\" > \"f\"; print \"two\" >> \"f\"; close(\"f\"); while ((getline line < \"f\") > 0) print \"got:\", line }",
                ""
            ),
            "got: one\ngot: two\n"
        );
    }
}

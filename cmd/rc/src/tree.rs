//! rc's syntax tree, and its text as 9front's `pcmd.c` prints it: what
//! `whatis` shows of a function and what goes in `/env/fn#name`.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;
use core::fmt::{self, Display, Formatter, Write as _};

use crate::lex::RedirKind;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Word {
    /// Text as written, and whether it was quoted: unquoted, its `*`, `?`
    /// and `[` are patterns.
    Lit(Vec<u8>, bool),
    /// `$w`
    Var(Box<Word>),
    /// `$w(subscripts)`
    Sub(Box<Word>, Vec<Word>),
    /// `$#w`
    Count(Box<Word>),
    /// `$"w`
    Join(Box<Word>),
    /// `a^b`
    Concat(Box<Word>, Box<Word>),
    /// `(words)`
    List(Vec<Word>),
    /// `` `{cmd} ``.
    Backquote(Box<Cmd>),
    /// `<{cmd}`, `>{cmd}`: or any arrow, as 9front's grammar has it
    /// (`REDIR brace`); all but `<` give the end the command reads.
    PipeFd(RedirKind, u32, Box<Cmd>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redir {
    /// `<`, `>` and the rest: descriptor, file.
    File(RedirKind, u32, Word),
    /// `>[fd=from]`
    Dup(u32, u32),
    /// `>[fd=]`
    Close(u32),
    /// `<<tag`: descriptor, document.
    Here(u32, Here),
}

/// A here document: the lines after its command, up to one that is its
/// tag. Its text is read after the command's line, so it is shared with
/// the parser that fills it in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Here {
    pub tag: Vec<u8>,
    /// A quoted tag: no `$` substitution in the text.
    pub quoted: bool,
    pub text: Rc<RefCell<Vec<u8>>>,
}

/// A simple command's words and redirections, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    Word(Word),
    Redir(Redir),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Empty,
    /// A source line marker (`Xsrcline`), for runtime error locations.
    Line(u32, Box<Cmd>),
    Simple(Vec<Arg>),
    /// `{body}`
    Brace(Box<Cmd>),
    /// `a; b` (`same_line = true`) or `a\nb` (`same_line = false`).
    Seq(Box<Cmd>, Box<Cmd>, bool),
    /// `a&`
    Async(Box<Cmd>),
    And(Box<Cmd>, Box<Cmd>),
    Or(Box<Cmd>, Box<Cmd>),
    /// `a|[left=right]b`
    Pipe(Box<Cmd>, u32, u32, Box<Cmd>),
    /// `! cmd`
    Not(Box<Cmd>),
    /// `@ cmd`
    Subshell(Box<Cmd>),
    /// A redirection of a whole command: `>f cmd`, or `{…} >f`.
    Redir(Redir, Box<Cmd>),
    /// `name=value cmd`, or with no command, `name=value`.
    Assign(Word, Word, Box<Cmd>),
    /// `if(cond) cmd`
    If(Box<Cmd>, Box<Cmd>),
    /// `if not cmd`
    IfNot(Box<Cmd>),
    /// `for(name in words) cmd`; without `in`, `None`.
    For(Word, Option<Vec<Word>>, Box<Cmd>),
    /// `while(cond) cmd`
    While(Box<Cmd>, Box<Cmd>),
    /// `switch word {body}`
    Switch(Word, Box<Cmd>),
    /// `~ subject patterns`
    Match(Word, Vec<Word>),
    /// `fn names {body}`, or with no body, `fn names` (which deletes them).
    Fn(Vec<Word>, Option<Box<Cmd>>),
}

impl Cmd {
    /// `a; b` or `a\nb`, either of which may be empty.
    #[must_use]
    pub fn seq(a: Cmd, b: Cmd, same_line: bool) -> Cmd {
        match (a, b) {
            (Cmd::Empty, b) => b,
            (a, Cmd::Empty) => a,
            (a, b) => Cmd::Seq(Box::new(a), Box::new(b), same_line),
        }
    }

    /// Unwraps any leading [`Cmd::Line`] markers.
    #[must_use]
    pub fn strip_line(&self) -> &Cmd {
        let mut c = self;
        while let Cmd::Line(_, inner) = c {
            c = inner;
        }
        c
    }

    /// Whether this command is empty (after stripping line markers).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        matches!(self.strip_line(), Cmd::Empty)
    }

    /// Whether this is a simple command whose first word is `case`.
    #[must_use]
    pub fn is_case(&self) -> bool {
        matches!(self.strip_line(), Cmd::Simple(args) if matches!(args.first(),
            Some(Arg::Word(Word::Lit(w, false))) if w == b"case"))
    }
}

/// Writes a quoted word as rc reads it back: in quotes, with each quote
/// doubled.
fn quoted(f: &mut Formatter<'_>, w: &[u8]) -> fmt::Result {
    f.write_char('\'')?;
    for (i, part) in w.split(|&b| b == b'\'').enumerate() {
        if i > 0 {
            f.write_str("''")?;
        }
        bytes(f, part)?;
    }
    f.write_char('\'')
}

/// Writes bytes that should be UTF-8; a bad byte shows as U+FFFD.
fn bytes(f: &mut Formatter<'_>, b: &[u8]) -> fmt::Result {
    f.write_str(&String::from_utf8_lossy(b))
}

fn write_tabs(f: &mut Formatter<'_>, ntab: usize) -> fmt::Result {
    for _ in 0..(ntab % 8) {
        f.write_char('\t')?;
    }
    Ok(())
}

fn fmt_words(f: &mut Formatter<'_>, ws: &[Word], ntab: usize) -> fmt::Result {
    for (i, w) in ws.iter().enumerate() {
        if i > 0 {
            f.write_char(' ')?;
        }
        fmt_word(f, w, ntab)?;
    }
    Ok(())
}

fn fmt_brace(f: &mut Formatter<'_>, body: &Cmd, ntab: usize) -> fmt::Result {
    let inner = ntab + 1;
    f.write_str("{\n")?;
    write_tabs(f, inner)?;
    fmt_cmd(f, body, inner)?;
    f.write_char('\n')?;
    write_tabs(f, ntab)?;
    f.write_char('}')
}

fn fmt_word(f: &mut Formatter<'_>, w: &Word, ntab: usize) -> fmt::Result {
    match w {
        Word::Lit(w, true) => quoted(f, w),
        Word::Lit(w, false) => bytes(f, w),
        Word::Var(w) => {
            f.write_char('$')?;
            fmt_word(f, w, ntab)
        }
        Word::Sub(w, s) => {
            f.write_char('$')?;
            fmt_word(f, w, ntab)?;
            f.write_char('(')?;
            fmt_words(f, s, ntab)?;
            f.write_char(')')
        }
        Word::Count(w) => {
            f.write_str("$#")?;
            fmt_word(f, w, ntab)
        }
        Word::Join(w) => {
            f.write_str("$\"")?;
            fmt_word(f, w, ntab)
        }
        Word::Concat(a, b) => {
            fmt_word(f, a, ntab)?;
            f.write_char('^')?;
            fmt_word(f, b, ntab)
        }
        Word::List(ws) => {
            f.write_char('(')?;
            fmt_words(f, ws, ntab)?;
            f.write_char(')')
        }
        Word::Backquote(c) => {
            f.write_char('`')?;
            fmt_brace(f, c, ntab)
        }
        Word::PipeFd(k, fd, c) => {
            f.write_char(' ')?;
            arrow(f, *k, *fd)?;
            fmt_brace(f, c, ntab)
        }
    }
}

impl Display for Word {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        fmt_word(f, self, 0)
    }
}

/// A redirection's arrow, and its descriptor if it is not the usual one.
fn arrow(f: &mut Formatter<'_>, k: RedirKind, fd: u32) -> fmt::Result {
    let (arrow, std) = match k {
        RedirKind::Read => ("<", 0),
        RedirKind::ReadWrite => ("<>", 0),
        RedirKind::Here => ("<<", 0),
        RedirKind::Write => (">", 1),
        RedirKind::Append => (">>", 1),
    };
    f.write_str(arrow)?;
    if fd != std {
        write!(f, "[{fd}]")?;
    }
    Ok(())
}

fn fmt_redir_wrap<F>(f: &mut Formatter<'_>, r: &Redir, has_inner: bool, inner: F, ntab: usize) -> fmt::Result
where
    F: FnOnce(&mut Formatter<'_>, usize) -> fmt::Result,
{
    match r {
        Redir::Dup(fd, from) => {
            write!(f, ">[{fd}={from}]")?;
            if has_inner {
                inner(f, ntab)?;
            }
            Ok(())
        }
        Redir::Close(fd) => {
            write!(f, ">[{fd}=]")?;
            if has_inner {
                inner(f, ntab)?;
            }
            Ok(())
        }
        Redir::File(k, fd, w) => {
            f.write_char(' ')?;
            arrow(f, *k, *fd)?;
            fmt_word(f, w, ntab)?;
            if has_inner {
                f.write_char(' ')?;
                inner(f, ntab)?;
            }
            Ok(())
        }
        Redir::Here(fd, h) => {
            f.write_char(' ')?;
            if has_inner {
                inner(f, ntab)?;
                f.write_char(' ')?;
            }
            arrow(f, RedirKind::Here, *fd)?;
            if h.quoted {
                quoted(f, &h.tag)?;
            } else {
                bytes(f, &h.tag)?;
            }
            f.write_char('\n')?;
            bytes(f, &h.text.borrow())?;
            bytes(f, &h.tag)?;
            f.write_char('\n')
        }
    }
}

fn fmt_simple(f: &mut Formatter<'_>, redirs: &[&Redir], ws: &[&Word], ntab: usize) -> fmt::Result {
    if let Some((first, rest)) = redirs.split_first() {
        let has_inner = !rest.is_empty() || !ws.is_empty();
        fmt_redir_wrap(f, first, has_inner, |f, ntab| fmt_simple(f, rest, ws, ntab), ntab)
    } else {
        for (i, w) in ws.iter().enumerate() {
            if i > 0 {
                f.write_char(' ')?;
            }
            fmt_word(f, w, ntab)?;
        }
        Ok(())
    }
}

#[allow(clippy::too_many_lines)] // one arm per Cmd variant, as 9front's pcmd
fn fmt_cmd(f: &mut Formatter<'_>, c: &Cmd, ntab: usize) -> fmt::Result {
    match c {
        Cmd::Empty => Ok(()),
        Cmd::Line(_, inner) => fmt_cmd(f, inner, ntab),
        Cmd::Simple(args) => {
            let redirs: Vec<&Redir> = args
                .iter()
                .filter_map(|a| match a {
                    Arg::Redir(r) => Some(r),
                    Arg::Word(_) => None,
                })
                .collect();
            let ws: Vec<&Word> = args
                .iter()
                .filter_map(|a| match a {
                    Arg::Word(w) => Some(w),
                    Arg::Redir(_) => None,
                })
                .collect();
            fmt_simple(f, &redirs, &ws, ntab)
        }
        Cmd::Brace(c) => fmt_brace(f, c, ntab),
        Cmd::Seq(a, b, same_line) => {
            fmt_cmd(f, a, ntab)?;
            if *same_line {
                f.write_str("; ")?;
            } else {
                f.write_char('\n')?;
                write_tabs(f, ntab)?;
            }
            fmt_cmd(f, b, ntab)
        }
        Cmd::Async(c) => {
            fmt_cmd(f, c, ntab)?;
            f.write_char('&')
        }
        Cmd::And(a, b) => {
            fmt_cmd(f, a, ntab)?;
            f.write_str(" && ")?;
            fmt_cmd(f, b, ntab)
        }
        Cmd::Or(a, b) => {
            fmt_cmd(f, a, ntab)?;
            f.write_str(" || ")?;
            fmt_cmd(f, b, ntab)
        }
        Cmd::Pipe(left, lfd, rfd, right) => {
            fmt_cmd(f, left, ntab)?;
            f.write_char('|')?;
            if *rfd != 0 {
                write!(f, "[{lfd}={rfd}]")?;
            } else if *lfd != 1 {
                write!(f, "[{lfd}]")?;
            }
            fmt_cmd(f, right, ntab)
        }
        Cmd::Not(c) => {
            f.write_str("! ")?;
            fmt_cmd(f, c, ntab)
        }
        Cmd::Subshell(c) => {
            f.write_str("@ ")?;
            fmt_cmd(f, c, ntab)
        }
        Cmd::Redir(r, c) => fmt_redir_wrap(f, r, !c.is_empty(), |f, ntab| fmt_cmd(f, c, ntab), ntab),
        Cmd::Assign(n, v, c) => {
            fmt_word(f, n, ntab)?;
            f.write_char('=')?;
            fmt_word(f, v, ntab)?;
            if !c.is_empty() {
                f.write_char(' ')?;
                fmt_cmd(f, c, ntab)?;
            }
            Ok(())
        }
        Cmd::If(cond, c) => {
            f.write_str("if(")?;
            fmt_cmd(f, cond, ntab)?;
            f.write_char(')')?;
            fmt_cmd(f, c, ntab)
        }
        Cmd::IfNot(c) => {
            f.write_str("if not ")?;
            fmt_cmd(f, c, ntab)
        }
        Cmd::For(n, ws, c) => {
            f.write_str("for(")?;
            fmt_word(f, n, ntab)?;
            if let Some(ws) = ws {
                f.write_str(" in ")?;
                if ws.is_empty() {
                    f.write_str("()")?;
                }
                fmt_words(f, ws, ntab)?;
            }
            f.write_char(')')?;
            fmt_cmd(f, c, ntab)
        }
        Cmd::While(cond, c) => {
            f.write_str("while (")?;
            fmt_cmd(f, cond, ntab)?;
            f.write_char(')')?;
            fmt_cmd(f, c, ntab)
        }
        Cmd::Switch(w, body) => {
            f.write_str("switch ")?;
            fmt_word(f, w, ntab)?;
            f.write_char(' ')?;
            fmt_brace(f, body, ntab)
        }
        Cmd::Match(w, ps) => {
            f.write_str("~ ")?;
            fmt_word(f, w, ntab)?;
            f.write_char(' ')?;
            fmt_words(f, ps, ntab)
        }
        Cmd::Fn(names, body) => {
            f.write_str("fn ")?;
            fmt_words(f, names, ntab)?;
            f.write_char(' ')?;
            match body {
                Some(b) => fmt_brace(f, b, ntab),
                None => Ok(()),
            }
        }
    }
}

impl Display for Cmd {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        fmt_cmd(f, self, 0)
    }
}

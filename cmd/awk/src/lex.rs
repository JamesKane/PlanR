//! Lexer for `awk`, ported from 9front's `/sys/src/cmd/awk/lex.c`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::ast::Builtin;

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Eof,
    Nl,
    Semi,
    Comma,
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBrack,
    RBrack,
    Dollar,
    Question,
    Colon,
    Pipe,
    Slash,
    Plus,
    Minus,
    Star,
    Percent,
    Power,
    Not,
    Match,
    NotMatch,
    And,
    Or,
    Lt,
    Le,
    Eq,
    Ne,
    Ge,
    Gt,
    Append,
    Assign,
    AddEq,
    SubEq,
    MulEq,
    ModEq,
    PowEq,
    Incr,
    Decr,
    Number(f64, String),
    Str(String),
    Ident(String),
    // Keywords
    Begin,
    End,
    Break,
    Close,
    Continue,
    Delete,
    Do,
    Else,
    Exit,
    For,
    Func,
    Getline,
    Gsub,
    If,
    In,
    Index,
    MatchFn,
    Next,
    NextFile,
    Print,
    Printf,
    Return,
    Split,
    Sprintf,
    Sub,
    Substr,
    While,
    Builtin(Builtin),
}

#[derive(Debug, Clone)]
pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    pub lineno: usize,
    peeked: Option<(Tok, usize)>,
}

impl<'a> Lexer<'a> {
    #[must_use]
    pub const fn new(src: &'a [u8]) -> Self {
        Self {
            src,
            pos: 0,
            lineno: 1,
            peeked: None,
        }
    }

    pub fn peek(&mut self) -> Result<&Tok, String> {
        if self.peeked.is_none() {
            let line = self.lineno;
            let tok = self.read_tok()?;
            self.peeked = Some((tok, line));
        }
        Ok(&self.peeked.as_ref().expect("peeked").0)
    }

    pub fn next_tok(&mut self) -> Result<Tok, String> {
        if let Some((tok, _)) = self.peeked.take() {
            return Ok(tok);
        }
        self.read_tok()
    }

    /// Returns whether the next character immediately after the previous token
    /// (with no whitespace) is `(` — used to distinguish `foo(x)` calls from
    /// `foo (x)` concatenation, as 9front `lex.c:483` does.
    #[must_use]
    pub fn next_char_is_lparen(&self) -> bool {
        if self.peeked.is_some() {
            return false;
        }
        self.src.get(self.pos) == Some(&b'(')
    }

    /// Reads a regex literal after the opening `/` has already been consumed
    /// (9front `lex.c:regexpr`).
    pub fn scan_regex(&mut self) -> Result<String, String> {
        assert!(self.peeked.is_none(), "scan_regex with buffered token");
        let mut out = String::new();
        while self.pos < self.src.len() {
            let c = self.src[self.pos];
            self.pos += 1;
            if c == b'/' {
                return Ok(out);
            }
            if c == b'\n' {
                self.lineno += 1;
                return Err(format!(
                    "newline in regular expression {out} at line {}",
                    self.lineno - 1
                ));
            }
            if c == b'\\' {
                out.push('\\');
                if self.pos < self.src.len() {
                    let (ch, w) = r::utf::decode(&self.src[self.pos..]);
                    if ch == '\n' {
                        self.lineno += 1;
                    }
                    out.push(ch);
                    self.pos += w.max(1);
                }
            } else {
                let (ch, w) = r::utf::decode(&self.src[self.pos - 1..]);
                out.push(ch);
                self.pos += w.saturating_sub(1);
            }
        }
        Err(format!("unterminated regular expression at line {}", self.lineno))
    }

    #[allow(clippy::too_many_lines)]
    fn read_tok(&mut self) -> Result<Tok, String> {
        loop {
            if self.pos >= self.src.len() {
                return Ok(Tok::Eof);
            }
            let c = self.src[self.pos];
            match c {
                b' ' | b'\t' | b'\r' => {
                    self.pos += 1;
                }
                b'#' => {
                    while self.pos < self.src.len() && self.src[self.pos] != b'\n' {
                        self.pos += 1;
                    }
                }
                b'\\' => {
                    if self.src.get(self.pos + 1) == Some(&b'\n') {
                        self.pos += 2;
                        self.lineno += 1;
                    } else if self.src.get(self.pos + 1) == Some(&b'\r') && self.src.get(self.pos + 2) == Some(&b'\n') {
                        self.pos += 3;
                        self.lineno += 1;
                    } else {
                        self.pos += 1;
                        return Err(format!("illegal character '\\' at line {}", self.lineno));
                    }
                }
                b'\n' => {
                    self.pos += 1;
                    self.lineno += 1;
                    return Ok(Tok::Nl);
                }
                b';' => {
                    self.pos += 1;
                    return Ok(Tok::Semi);
                }
                b',' => {
                    self.pos += 1;
                    return Ok(Tok::Comma);
                }
                b'{' => {
                    self.pos += 1;
                    return Ok(Tok::LBrace);
                }
                b'}' => {
                    self.pos += 1;
                    return Ok(Tok::RBrace);
                }
                b'(' => {
                    self.pos += 1;
                    return Ok(Tok::LParen);
                }
                b')' => {
                    self.pos += 1;
                    return Ok(Tok::RParen);
                }
                b'[' => {
                    self.pos += 1;
                    return Ok(Tok::LBrack);
                }
                b']' => {
                    self.pos += 1;
                    return Ok(Tok::RBrack);
                }
                b'$' => {
                    self.pos += 1;
                    return Ok(Tok::Dollar);
                }
                b'?' => {
                    self.pos += 1;
                    return Ok(Tok::Question);
                }
                b':' => {
                    self.pos += 1;
                    return Ok(Tok::Colon);
                }
                b'/' => {
                    self.pos += 1;
                    return Ok(Tok::Slash);
                }
                b'~' => {
                    self.pos += 1;
                    return Ok(Tok::Match);
                }
                b'&' => {
                    self.pos += 1;
                    if self.src.get(self.pos) == Some(&b'&') {
                        self.pos += 1;
                        return Ok(Tok::And);
                    }
                    return Err(format!("syntax error near '&' at line {}", self.lineno));
                }
                b'|' => {
                    self.pos += 1;
                    if self.src.get(self.pos) == Some(&b'|') {
                        self.pos += 1;
                        return Ok(Tok::Or);
                    }
                    return Ok(Tok::Pipe);
                }
                b'!' => {
                    self.pos += 1;
                    match self.src.get(self.pos) {
                        Some(b'=') => {
                            self.pos += 1;
                            return Ok(Tok::Ne);
                        }
                        Some(b'~') => {
                            self.pos += 1;
                            return Ok(Tok::NotMatch);
                        }
                        _ => return Ok(Tok::Not),
                    }
                }
                b'<' => {
                    self.pos += 1;
                    if self.src.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                        return Ok(Tok::Le);
                    }
                    return Ok(Tok::Lt);
                }
                b'=' => {
                    self.pos += 1;
                    if self.src.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                        return Ok(Tok::Eq);
                    }
                    return Ok(Tok::Assign);
                }
                b'>' => {
                    self.pos += 1;
                    match self.src.get(self.pos) {
                        Some(b'=') => {
                            self.pos += 1;
                            return Ok(Tok::Ge);
                        }
                        Some(b'>') => {
                            self.pos += 1;
                            return Ok(Tok::Append);
                        }
                        _ => return Ok(Tok::Gt),
                    }
                }
                b'+' => {
                    self.pos += 1;
                    match self.src.get(self.pos) {
                        Some(b'+') => {
                            self.pos += 1;
                            return Ok(Tok::Incr);
                        }
                        Some(b'=') => {
                            self.pos += 1;
                            return Ok(Tok::AddEq);
                        }
                        _ => return Ok(Tok::Plus),
                    }
                }
                b'-' => {
                    self.pos += 1;
                    match self.src.get(self.pos) {
                        Some(b'-') => {
                            self.pos += 1;
                            return Ok(Tok::Decr);
                        }
                        Some(b'=') => {
                            self.pos += 1;
                            return Ok(Tok::SubEq);
                        }
                        _ => return Ok(Tok::Minus),
                    }
                }
                b'*' => {
                    self.pos += 1;
                    match self.src.get(self.pos) {
                        Some(b'=') => {
                            self.pos += 1;
                            return Ok(Tok::MulEq);
                        }
                        Some(b'*') => {
                            self.pos += 1;
                            if self.src.get(self.pos) == Some(&b'=') {
                                self.pos += 1;
                                return Ok(Tok::PowEq);
                            }
                            return Ok(Tok::Power);
                        }
                        _ => return Ok(Tok::Star),
                    }
                }
                b'%' => {
                    self.pos += 1;
                    if self.src.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                        return Ok(Tok::ModEq);
                    }
                    return Ok(Tok::Percent);
                }
                b'^' => {
                    self.pos += 1;
                    if self.src.get(self.pos) == Some(&b'=') {
                        self.pos += 1;
                        return Ok(Tok::PowEq);
                    }
                    return Ok(Tok::Power);
                }
                b'"' => return self.scan_string(),
                b'0'..=b'9' | b'.' => return self.scan_number(),
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => return Ok(self.scan_word()),
                _ => {
                    self.pos += 1;
                    return Err(format!("syntax error at line {}", self.lineno));
                }
            }
        }
    }

    fn scan_word(&mut self) -> Tok {
        let start = self.pos;
        while self
            .src
            .get(self.pos)
            .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
        {
            self.pos += 1;
        }
        let word = core::str::from_utf8(&self.src[start..self.pos]).unwrap_or("");
        match word {
            "BEGIN" => Tok::Begin,
            "END" => Tok::End,
            "break" => Tok::Break,
            "close" => Tok::Close,
            "continue" => Tok::Continue,
            "delete" => Tok::Delete,
            "do" => Tok::Do,
            "else" => Tok::Else,
            "exit" => Tok::Exit,
            "for" => Tok::For,
            "func" | "function" => Tok::Func,
            "getline" => Tok::Getline,
            "gsub" => Tok::Gsub,
            "if" => Tok::If,
            "in" => Tok::In,
            "index" => Tok::Index,
            "match" => Tok::MatchFn,
            "next" => Tok::Next,
            "nextfile" => Tok::NextFile,
            "print" => Tok::Print,
            "printf" => Tok::Printf,
            "return" => Tok::Return,
            "split" => Tok::Split,
            "sprintf" => Tok::Sprintf,
            "sub" => Tok::Sub,
            "substr" => Tok::Substr,
            "while" => Tok::While,
            "length" => Tok::Builtin(Builtin::Length),
            "sqrt" => Tok::Builtin(Builtin::Sqrt),
            "exp" => Tok::Builtin(Builtin::Exp),
            "log" => Tok::Builtin(Builtin::Log),
            "int" => Tok::Builtin(Builtin::Int),
            "system" => Tok::Builtin(Builtin::System),
            "rand" => Tok::Builtin(Builtin::Rand),
            "srand" => Tok::Builtin(Builtin::Srand),
            "sin" => Tok::Builtin(Builtin::Sin),
            "cos" => Tok::Builtin(Builtin::Cos),
            "atan2" => Tok::Builtin(Builtin::Atan2),
            "toupper" => Tok::Builtin(Builtin::ToUpper),
            "tolower" => Tok::Builtin(Builtin::ToLower),
            "fflush" => Tok::Builtin(Builtin::Fflush),
            "utf" => Tok::Builtin(Builtin::Utf),
            _ => Tok::Ident(String::from(word)),
        }
    }

    fn scan_number(&mut self) -> Result<Tok, String> {
        let start = self.pos;
        // Try hex integer literal first (9front `lex.c:152` calls `to_number` -> `strtoll(..., 0)`).
        if self.src[self.pos] == b'0' && matches!(self.src.get(self.pos + 1), Some(b'x' | b'X')) {
            let mut end = self.pos + 2;
            while self.src.get(end).is_some_and(u8::is_ascii_hexdigit) {
                end += 1;
            }
            if end > self.pos + 2 {
                let raw = core::str::from_utf8(&self.src[start..end]).unwrap_or("0");
                let (v, _) = r::num::strtol(&self.src[start..end], 16);
                self.pos = end;
                #[allow(clippy::cast_precision_loss)]
                return Ok(Tok::Number(v as f64, String::from(raw)));
            }
        }
        let (val, len) = r::num::strtod(&self.src[start..]);
        if len == 0 {
            return Err(format!("syntax error near '.' at line {}", self.lineno));
        }
        let raw = core::str::from_utf8(&self.src[start..start + len]).unwrap_or("0");
        self.pos = start + len;
        Ok(Tok::Number(val, String::from(raw)))
    }

    fn scan_string(&mut self) -> Result<Tok, String> {
        self.pos += 1; // opening '"'
        let mut out = Vec::new();
        while self.pos < self.src.len() {
            let c = self.src[self.pos];
            self.pos += 1;
            match c {
                b'"' => {
                    return Ok(Tok::Str(String::from_utf8_lossy(&out).into_owned()));
                }
                b'\n' | b'\r' => {
                    return Err(format!("non-terminated string at line {}", self.lineno));
                }
                b'\\' => {
                    if self.pos >= self.src.len() {
                        return Err(format!("non-terminated string at line {}", self.lineno));
                    }
                    let esc = self.src[self.pos];
                    self.pos += 1;
                    match esc {
                        b'"' => out.push(b'"'),
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'f' => out.push(0x0c),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(0x08),
                        b'v' => out.push(0x0b),
                        b'a' => out.push(0x07),
                        b'\\' => out.push(b'\\'),
                        b'0'..=b'7' => {
                            let mut val = u32::from(esc - b'0');
                            for _ in 0..2 {
                                if let Some(&d @ b'0'..=b'7') = self.src.get(self.pos) {
                                    val = val * 8 + u32::from(d - b'0');
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                            #[allow(clippy::cast_possible_truncation)]
                            out.push(val as u8);
                        }
                        b'x' => {
                            let mut val = 0u32;
                            let mut count = 0;
                            while count < 2 {
                                let Some(&d) = self.src.get(self.pos) else { break };
                                let digit = match d {
                                    b'0'..=b'9' => u32::from(d - b'0'),
                                    b'a'..=b'f' => u32::from(d - b'a') + 10,
                                    b'A'..=b'F' => u32::from(d - b'A') + 10,
                                    _ => break,
                                };
                                val = val * 16 + digit;
                                self.pos += 1;
                                count += 1;
                            }
                            #[allow(clippy::cast_possible_truncation)]
                            out.push(val as u8);
                        }
                        _ => out.push(esc),
                    }
                }
                _ => out.push(c),
            }
        }
        Err(format!("non-terminated string at line {}", self.lineno))
    }
}

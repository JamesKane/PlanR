//! Recursive-descent parser for `awk`, implementing 9front's `awkgram.y`
//! precedences and syntax rules.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::ast::{
    AssignOp, BinOp, Builtin, Expr, FuncDef, GetlineSource, LValue, PatternArg, Program, Redir, RedirKind, Rule,
    RulePat, Stmt, UnaryOp,
};
use crate::lex::{Lexer, Tok};

/// Parses an `awk` source string into a [`Program`].
pub fn parse(src: &str, safe: bool) -> Result<Program, String> {
    let mut p = Parser {
        lex: Lexer::new(src.as_bytes()),
        safe,
        in_func: false,
        in_loop: 0,
        range_slots: 0,
    };
    p.parse_program()
}

struct Parser<'a> {
    lex: Lexer<'a>,
    safe: bool,
    in_func: bool,
    in_loop: usize,
    range_slots: usize,
}

impl Parser<'_> {
    fn err(&self, msg: &str) -> String {
        format!("{msg} at line {}", self.lex.lineno)
    }

    fn skip_nl(&mut self) -> Result<(), String> {
        while matches!(self.lex.peek()?, Tok::Nl) {
            self.lex.next_tok()?;
        }
        Ok(())
    }

    fn skip_pst(&mut self) -> Result<(), String> {
        while matches!(self.lex.peek()?, Tok::Nl | Tok::Semi) {
            self.lex.next_tok()?;
        }
        Ok(())
    }

    fn expect(&mut self, want: &Tok) -> Result<(), String> {
        let got = self.lex.next_tok()?;
        if &got == want {
            Ok(())
        } else {
            Err(self.err("syntax error"))
        }
    }

    fn parse_program(&mut self) -> Result<Program, String> {
        let mut begin = Vec::new();
        let mut rules = Vec::new();
        let mut end = Vec::new();
        let mut funcs = BTreeMap::new();

        self.skip_pst()?;
        while !matches!(self.lex.peek()?, Tok::Eof) {
            match self.lex.peek()? {
                Tok::Begin => {
                    self.lex.next_tok()?;
                    let body = self.parse_block()?;
                    begin.extend(body);
                }
                Tok::End => {
                    self.lex.next_tok()?;
                    let body = self.parse_block()?;
                    end.extend(body);
                }
                Tok::Func => {
                    self.lex.next_tok()?;
                    let (name, def) = self.parse_func()?;
                    if funcs.contains_key(&name) {
                        return Err(self.err(&format!("you can't define function {name} more than once")));
                    }
                    funcs.insert(name, def);
                }
                Tok::LBrace => {
                    let body = self.parse_block()?;
                    rules.push(Rule {
                        pat: RulePat::Always,
                        body,
                    });
                }
                _ => {
                    let first = self.parse_expr(false)?;
                    let pat = if matches!(self.lex.peek()?, Tok::Comma) {
                        self.lex.next_tok()?;
                        self.skip_nl()?;
                        let second = self.parse_expr(false)?;
                        let slot = self.range_slots;
                        self.range_slots += 1;
                        RulePat::Range {
                            start: first,
                            end: second,
                            slot,
                        }
                    } else {
                        RulePat::Expr(first)
                    };
                    let body = if matches!(self.lex.peek()?, Tok::LBrace) {
                        self.parse_block()?
                    } else {
                        vec![Stmt::Print {
                            args: Vec::new(),
                            redir: None,
                        }]
                    };
                    rules.push(Rule { pat, body });
                }
            }
            if !matches!(self.lex.peek()?, Tok::Eof | Tok::Nl | Tok::Semi | Tok::LBrace) {
                // Allow another rule directly after `}` as `awkgram.y:pa_stats` does.
            }
            self.skip_pst()?;
        }

        Ok(Program {
            begin,
            rules,
            end,
            funcs,
            range_slots: self.range_slots,
        })
    }

    fn parse_func(&mut self) -> Result<(String, FuncDef), String> {
        if self.in_func {
            return Err(self.err("illegal nested function"));
        }
        let Tok::Ident(name) = self.lex.next_tok()? else {
            return Err(self.err("expected function name"));
        };
        self.expect(&Tok::LParen)?;
        let mut params = Vec::new();
        if !matches!(self.lex.peek()?, Tok::RParen) {
            loop {
                match self.lex.next_tok()? {
                    Tok::Ident(p) => {
                        if params.contains(&p) {
                            return Err(self.err(&format!("duplicate argument {p}")));
                        }
                        params.push(p);
                    }
                    _ => return Err(self.err("expected parameter name")),
                }
                if matches!(self.lex.peek()?, Tok::Comma) {
                    self.lex.next_tok()?;
                    self.skip_nl()?;
                } else {
                    break;
                }
            }
        }
        self.expect(&Tok::RParen)?;
        self.skip_nl()?;
        self.in_func = true;
        let body = self.parse_block();
        self.in_func = false;
        Ok((name, FuncDef { params, body: body? }))
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&Tok::LBrace)?;
        self.skip_pst()?;
        let mut stmts = Vec::new();
        while !matches!(self.lex.peek()?, Tok::RBrace | Tok::Eof) {
            stmts.push(self.parse_stmt()?);
            self.skip_pst()?;
        }
        self.expect(&Tok::RBrace)?;
        Ok(stmts)
    }

    fn eat_stmt_term(&mut self) -> Result<(), String> {
        match self.lex.peek()? {
            Tok::Nl | Tok::Semi => {
                self.lex.next_tok()?;
                self.skip_nl()?;
                Ok(())
            }
            Tok::RBrace | Tok::Eof | Tok::Else => Ok(()),
            _ => Err(self.err("syntax error")),
        }
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        match self.lex.peek()? {
            Tok::Semi => {
                self.lex.next_tok()?;
                self.skip_nl()?;
                Ok(Stmt::Empty)
            }
            Tok::LBrace => Ok(Stmt::Block(self.parse_block()?)),
            Tok::If => self.parse_if(),
            Tok::While => self.parse_while(),
            Tok::Do => self.parse_do_while(),
            Tok::For => self.parse_for(),
            Tok::Break => {
                self.lex.next_tok()?;
                if self.in_loop == 0 {
                    return Err(self.err("break illegal outside of loops"));
                }
                self.eat_stmt_term()?;
                Ok(Stmt::Break)
            }
            Tok::Continue => {
                self.lex.next_tok()?;
                if self.in_loop == 0 {
                    return Err(self.err("continue illegal outside of loops"));
                }
                self.eat_stmt_term()?;
                Ok(Stmt::Continue)
            }
            Tok::Next => {
                self.lex.next_tok()?;
                if self.in_func {
                    return Err(self.err("next is illegal inside a function"));
                }
                self.eat_stmt_term()?;
                Ok(Stmt::Next)
            }
            Tok::NextFile => {
                self.lex.next_tok()?;
                if self.in_func {
                    return Err(self.err("nextfile is illegal inside a function"));
                }
                self.eat_stmt_term()?;
                Ok(Stmt::NextFile)
            }
            Tok::Exit => {
                self.lex.next_tok()?;
                let val = if matches!(
                    self.lex.peek()?,
                    Tok::Nl | Tok::Semi | Tok::RBrace | Tok::Eof | Tok::Else
                ) {
                    None
                } else {
                    Some(self.parse_expr(false)?)
                };
                self.eat_stmt_term()?;
                Ok(Stmt::Exit(val))
            }
            Tok::Return => {
                self.lex.next_tok()?;
                if !self.in_func {
                    return Err(self.err("return not in function"));
                }
                let val = if matches!(
                    self.lex.peek()?,
                    Tok::Nl | Tok::Semi | Tok::RBrace | Tok::Eof | Tok::Else
                ) {
                    None
                } else {
                    Some(self.parse_expr(false)?)
                };
                self.eat_stmt_term()?;
                Ok(Stmt::Return(val))
            }
            Tok::Close => {
                self.lex.next_tok()?;
                let e = self.parse_expr(false)?;
                self.eat_stmt_term()?;
                Ok(Stmt::Close(e))
            }
            _ => {
                let s = self.parse_simple_stmt()?;
                self.eat_stmt_term()?;
                Ok(s)
            }
        }
    }

    fn parse_if(&mut self) -> Result<Stmt, String> {
        self.lex.next_tok()?; // if
        self.expect(&Tok::LParen)?;
        let cond = self.parse_expr(false)?;
        self.expect(&Tok::RParen)?;
        self.skip_nl()?;
        let then_branch = Box::new(self.parse_stmt()?);
        self.skip_nl()?;
        let else_branch = if matches!(self.lex.peek()?, Tok::Else) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            Some(Box::new(self.parse_stmt()?))
        } else {
            None
        };
        Ok(Stmt::If {
            cond,
            then_branch,
            else_branch,
        })
    }

    fn parse_while(&mut self) -> Result<Stmt, String> {
        self.lex.next_tok()?; // while
        self.expect(&Tok::LParen)?;
        let cond = self.parse_expr(false)?;
        self.expect(&Tok::RParen)?;
        self.skip_nl()?;
        self.in_loop += 1;
        let body = self.parse_stmt();
        self.in_loop -= 1;
        Ok(Stmt::While {
            cond,
            body: Box::new(body?),
        })
    }

    fn parse_do_while(&mut self) -> Result<Stmt, String> {
        self.lex.next_tok()?; // do
        self.skip_nl()?;
        self.in_loop += 1;
        let body = self.parse_stmt();
        self.in_loop -= 1;
        let body = Box::new(body?);
        self.skip_pst()?;
        self.expect(&Tok::While)?;
        self.expect(&Tok::LParen)?;
        let cond = self.parse_expr(false)?;
        self.expect(&Tok::RParen)?;
        self.eat_stmt_term()?;
        Ok(Stmt::DoWhile { body, cond })
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.lex.next_tok()?; // for
        self.expect(&Tok::LParen)?;
        self.skip_nl()?;

        // Check for `for (var in array)` vs `for (init; cond; step)`.
        if matches!(self.lex.peek()?, Tok::Semi) {
            // Empty init
            self.lex.next_tok()?;
            return self.finish_c_for(None);
        }

        // Parse first clause; if it's a `var in array` expression followed by `)`,
        // rewrite to `Stmt::ForIn`!
        let init_stmt = self.parse_simple_stmt()?;
        if matches!(self.lex.peek()?, Tok::RParen)
            && let Stmt::Expr(Expr::In { ref indices, ref array }) = init_stmt
            && indices.len() == 1
            && let Expr::Var(var) = &indices[0]
        {
            let var = var.clone();
            let array = array.clone();
            self.lex.next_tok()?; // ')'
            self.skip_nl()?;
            self.in_loop += 1;
            let body = self.parse_stmt();
            self.in_loop -= 1;
            return Ok(Stmt::ForIn {
                var,
                array,
                body: Box::new(body?),
            });
        }
        self.expect(&Tok::Semi)?;
        self.finish_c_for(Some(Box::new(init_stmt)))
    }

    fn finish_c_for(&mut self, init: Option<Box<Stmt>>) -> Result<Stmt, String> {
        self.skip_nl()?;
        let cond = if matches!(self.lex.peek()?, Tok::Semi) {
            None
        } else {
            Some(self.parse_expr(false)?)
        };
        self.expect(&Tok::Semi)?;
        self.skip_nl()?;
        let step = if matches!(self.lex.peek()?, Tok::RParen) {
            None
        } else {
            Some(Box::new(self.parse_simple_stmt()?))
        };
        self.expect(&Tok::RParen)?;
        self.skip_nl()?;
        self.in_loop += 1;
        let body = self.parse_stmt();
        self.in_loop -= 1;
        Ok(Stmt::For {
            init,
            cond,
            step,
            body: Box::new(body?),
        })
    }

    fn parse_simple_stmt(&mut self) -> Result<Stmt, String> {
        match self.lex.peek()? {
            Tok::Print | Tok::Printf => {
                let is_printf = matches!(self.lex.next_tok()?, Tok::Printf);
                let mut args = Vec::new();
                if !matches!(
                    self.lex.peek()?,
                    Tok::Nl | Tok::Semi | Tok::RBrace | Tok::Eof | Tok::Gt | Tok::Append | Tok::Pipe | Tok::Else
                ) {
                    args = self.parse_print_args()?;
                }
                let redir = match self.lex.peek()? {
                    Tok::Gt => {
                        self.lex.next_tok()?;
                        if self.safe {
                            return Err(self.err("print > is unsafe"));
                        }
                        Some(Redir {
                            kind: RedirKind::Trunc,
                            target: self.parse_term()?,
                        })
                    }
                    Tok::Append => {
                        self.lex.next_tok()?;
                        if self.safe {
                            return Err(self.err("print >> is unsafe"));
                        }
                        Some(Redir {
                            kind: RedirKind::Append,
                            target: self.parse_term()?,
                        })
                    }
                    Tok::Pipe => {
                        self.lex.next_tok()?;
                        if self.safe {
                            return Err(self.err("print | is unsafe"));
                        }
                        Some(Redir {
                            kind: RedirKind::Pipe,
                            target: self.parse_term()?,
                        })
                    }
                    _ => None,
                };
                if is_printf {
                    if args.is_empty() {
                        return Err(self.err("printf requires a format"));
                    }
                    Ok(Stmt::Printf { args, redir })
                } else {
                    Ok(Stmt::Print { args, redir })
                }
            }
            Tok::Delete => {
                self.lex.next_tok()?;
                let Tok::Ident(array) = self.lex.next_tok()? else {
                    return Err(self.err("expected array name after delete"));
                };
                let indices = if matches!(self.lex.peek()?, Tok::LBrack) {
                    self.lex.next_tok()?;
                    let list = self.parse_expr_list()?;
                    self.expect(&Tok::RBrack)?;
                    Some(list)
                } else {
                    None
                };
                Ok(Stmt::Delete { array, indices })
            }
            _ => Ok(Stmt::Expr(self.parse_expr(false)?)),
        }
    }

    /// Parses `prarg` (`pplist` or `'(' plist ')'`, handling `print (a, b)`
    /// as well as `print (a + b) * c`!).
    fn parse_print_args(&mut self) -> Result<Vec<Expr>, String> {
        if matches!(self.lex.peek()?, Tok::LParen) {
            // Check if this is `print (e1, e2, ...)` vs `print (e1) + e2`
            self.lex.next_tok()?;
            let first = self.parse_expr(false)?;
            if matches!(self.lex.peek()?, Tok::Comma) {
                let mut args = vec![first];
                while matches!(self.lex.peek()?, Tok::Comma) {
                    self.lex.next_tok()?;
                    self.skip_nl()?;
                    args.push(self.parse_expr(false)?);
                }
                self.expect(&Tok::RParen)?;
                return Ok(args);
            }
            self.expect(&Tok::RParen)?;
            // Continue parsing any suffix operators after `(first)` in print mode!
            let full = self.continue_expr(first, true)?;
            let mut args = vec![full];
            while matches!(self.lex.peek()?, Tok::Comma) {
                self.lex.next_tok()?;
                self.skip_nl()?;
                args.push(self.parse_expr(true)?);
            }
            return Ok(args);
        }
        let mut args = vec![self.parse_expr(true)?];
        while matches!(self.lex.peek()?, Tok::Comma) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            args.push(self.parse_expr(true)?);
        }
        Ok(args)
    }

    fn parse_expr_list(&mut self) -> Result<Vec<Expr>, String> {
        let mut list = vec![self.parse_expr(false)?];
        while matches!(self.lex.peek()?, Tok::Comma) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            list.push(self.parse_expr(false)?);
        }
        Ok(list)
    }

    /// Parses a full expression. When `in_print` is true (`ppattern` in
    /// `awkgram.y`), `>` and `|` are NOT consumed as relational/pipe-getline
    /// operators so `print` can claim them as redirections.
    fn parse_expr(&mut self, in_print: bool) -> Result<Expr, String> {
        let lhs = self.parse_ternary(in_print)?;
        self.continue_assign(lhs, in_print)
    }

    fn continue_expr(&mut self, lhs: Expr, in_print: bool) -> Result<Expr, String> {
        let lhs = self.continue_power(lhs)?;
        let lhs = self.continue_mul(lhs)?;
        let lhs = self.continue_add(lhs)?;
        let lhs = self.continue_concat(lhs, in_print)?;
        let lhs = self.continue_rel(lhs, in_print)?;
        let lhs = self.continue_and(lhs, in_print)?;
        let lhs = self.continue_or(lhs, in_print)?;
        let lhs = self.continue_ternary(lhs, in_print)?;
        self.continue_assign(lhs, in_print)
    }

    fn continue_assign(&mut self, lhs: Expr, in_print: bool) -> Result<Expr, String> {
        let op = match self.lex.peek()? {
            Tok::Assign => AssignOp::Assign,
            Tok::AddEq => AssignOp::Add,
            Tok::SubEq => AssignOp::Sub,
            Tok::MulEq => AssignOp::Mul,
            Tok::ModEq => AssignOp::Mod,
            Tok::PowEq => AssignOp::Pow,
            _ => return Ok(lhs),
        };
        let target = expr_to_lvalue(lhs).ok_or_else(|| self.err("illegal assignment target"))?;
        self.lex.next_tok()?;
        let rhs = self.parse_expr(in_print)?;
        Ok(Expr::Assign {
            op,
            target,
            value: Box::new(rhs),
        })
    }

    fn parse_ternary(&mut self, in_print: bool) -> Result<Expr, String> {
        let cond = self.parse_or(in_print)?;
        self.continue_ternary(cond, in_print)
    }

    fn continue_ternary(&mut self, cond: Expr, in_print: bool) -> Result<Expr, String> {
        if !matches!(self.lex.peek()?, Tok::Question) {
            return Ok(cond);
        }
        self.lex.next_tok()?;
        self.skip_nl()?;
        let then_expr = self.parse_expr(in_print)?;
        self.expect(&Tok::Colon)?;
        self.skip_nl()?;
        let else_expr = self.parse_expr(in_print)?;
        Ok(Expr::Ternary {
            cond: Box::new(cond),
            then_expr: Box::new(then_expr),
            else_expr: Box::new(else_expr),
        })
    }

    fn parse_or(&mut self, in_print: bool) -> Result<Expr, String> {
        let lhs = self.parse_and(in_print)?;
        self.continue_or(lhs, in_print)
    }

    fn continue_or(&mut self, mut lhs: Expr, in_print: bool) -> Result<Expr, String> {
        while matches!(self.lex.peek()?, Tok::Or) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            let rhs = self.parse_and(in_print)?;
            lhs = Expr::Binary {
                op: BinOp::Or,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_and(&mut self, in_print: bool) -> Result<Expr, String> {
        let lhs = self.parse_rel(in_print)?;
        self.continue_and(lhs, in_print)
    }

    fn continue_and(&mut self, mut lhs: Expr, in_print: bool) -> Result<Expr, String> {
        while matches!(self.lex.peek()?, Tok::And) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            let rhs = self.parse_rel(in_print)?;
            lhs = Expr::Binary {
                op: BinOp::And,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_rel(&mut self, in_print: bool) -> Result<Expr, String> {
        // Check `(e1, e2, ...) in array`!
        if matches!(self.lex.peek()?, Tok::LParen) {
            self.lex.next_tok()?;
            let first = self.parse_expr(false)?;
            if matches!(self.lex.peek()?, Tok::Comma) {
                let mut indices = vec![first];
                while matches!(self.lex.peek()?, Tok::Comma) {
                    self.lex.next_tok()?;
                    self.skip_nl()?;
                    indices.push(self.parse_expr(false)?);
                }
                self.expect(&Tok::RParen)?;
                self.expect(&Tok::In)?;
                let Tok::Ident(array) = self.lex.next_tok()? else {
                    return Err(self.err("expected array name after in"));
                };
                return Ok(Expr::In { indices, array });
            }
            self.expect(&Tok::RParen)?;
            let lhs = self.continue_power(first)?;
            let lhs = self.continue_mul(lhs)?;
            let lhs = self.continue_add(lhs)?;
            let lhs = self.continue_concat(lhs, in_print)?;
            return self.continue_rel(lhs, in_print);
        }
        let lhs = self.parse_concat(in_print)?;
        self.continue_rel(lhs, in_print)
    }

    fn continue_rel(&mut self, mut lhs: Expr, in_print: bool) -> Result<Expr, String> {
        loop {
            match self.lex.peek()? {
                Tok::In => {
                    self.lex.next_tok()?;
                    let Tok::Ident(array) = self.lex.next_tok()? else {
                        return Err(self.err("expected array name after in"));
                    };
                    lhs = Expr::In {
                        indices: vec![lhs],
                        array,
                    };
                }
                Tok::Match | Tok::NotMatch => {
                    let negated = matches!(self.lex.next_tok()?, Tok::NotMatch);
                    let pat = self.parse_pattern_arg(in_print)?;
                    lhs = Expr::Match {
                        negated,
                        target: Box::new(lhs),
                        pattern: pat,
                    };
                }
                Tok::Pipe if !in_print => {
                    self.lex.next_tok()?;
                    if self.safe {
                        return Err(self.err("cmd | getline is unsafe"));
                    }
                    self.expect(&Tok::Getline)?;
                    let target = self.maybe_getline_var()?;
                    lhs = Expr::Getline {
                        target,
                        source: GetlineSource::Pipe(Box::new(lhs)),
                    };
                }
                Tok::Lt | Tok::Le | Tok::Eq | Tok::Ne | Tok::Ge => {
                    let op = match self.lex.next_tok()? {
                        Tok::Lt => BinOp::Lt,
                        Tok::Le => BinOp::Le,
                        Tok::Eq => BinOp::Eq,
                        Tok::Ne => BinOp::Ne,
                        _ => BinOp::Ge,
                    };
                    let rhs = self.parse_concat(in_print)?;
                    lhs = Expr::Binary {
                        op,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    };
                }
                Tok::Gt if !in_print => {
                    self.lex.next_tok()?;
                    let rhs = self.parse_concat(in_print)?;
                    lhs = Expr::Binary {
                        op: BinOp::Gt,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    };
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_pattern_arg(&mut self, in_print: bool) -> Result<PatternArg, String> {
        if matches!(self.lex.peek()?, Tok::Slash) {
            self.lex.next_tok()?;
            Ok(PatternArg::Regex(self.lex.scan_regex()?))
        } else {
            let e = self.parse_concat(in_print)?;
            if let Expr::Str(s) | Expr::Num(_, s) = e {
                Ok(PatternArg::StrConst(s))
            } else {
                Ok(PatternArg::Dynamic(Box::new(e)))
            }
        }
    }

    fn parse_concat(&mut self, in_print: bool) -> Result<Expr, String> {
        let lhs = self.parse_add()?;
        self.continue_concat(lhs, in_print)
    }

    fn continue_concat(&mut self, mut lhs: Expr, _in_print: bool) -> Result<Expr, String> {
        while self.can_start_concat_term()? {
            let rhs = self.parse_add()?;
            lhs = Expr::Binary {
                op: BinOp::Concat,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn can_start_concat_term(&mut self) -> Result<bool, String> {
        Ok(matches!(
            self.lex.peek()?,
            Tok::Number(..)
                | Tok::Str(_)
                | Tok::Ident(_)
                | Tok::Dollar
                | Tok::LParen
                | Tok::Not
                | Tok::Incr
                | Tok::Decr
                | Tok::Builtin(_)
                | Tok::Sub
                | Tok::Gsub
                | Tok::Split
                | Tok::MatchFn
                | Tok::Substr
                | Tok::Index
                | Tok::Sprintf
                | Tok::Getline
        ))
    }

    fn parse_term(&mut self) -> Result<Expr, String> {
        self.parse_add()
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_mul()?;
        self.continue_add(lhs)
    }

    fn continue_add(&mut self, mut lhs: Expr) -> Result<Expr, String> {
        loop {
            let op = match self.lex.peek()? {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => break,
            };
            self.lex.next_tok()?;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            };
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_unary()?;
        self.continue_mul(lhs)
    }

    fn continue_mul(&mut self, mut lhs: Expr) -> Result<Expr, String> {
        loop {
            match self.lex.peek()? {
                Tok::Star => {
                    self.lex.next_tok()?;
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Binary {
                        op: BinOp::Mul,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    };
                }
                Tok::Slash => {
                    self.lex.next_tok()?;
                    // Handle `/=` (`term '/' ASGNOP term` in 9front `awkgram.y:356`)!
                    if matches!(self.lex.peek()?, Tok::Assign) {
                        self.lex.next_tok()?;
                        let target = expr_to_lvalue(lhs).ok_or_else(|| self.err("illegal assignment target"))?;
                        let rhs = self.parse_expr(false)?;
                        return Ok(Expr::Assign {
                            op: AssignOp::Div,
                            target,
                            value: Box::new(rhs),
                        });
                    }
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Binary {
                        op: BinOp::Div,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    };
                }
                Tok::Percent => {
                    self.lex.next_tok()?;
                    let rhs = self.parse_unary()?;
                    lhs = Expr::Binary {
                        op: BinOp::Mod,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    };
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        match self.lex.peek()? {
            Tok::Minus => {
                self.lex.next_tok()?;
                let e = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(e),
                })
            }
            Tok::Plus => {
                self.lex.next_tok()?;
                self.parse_unary()
            }
            Tok::Not => {
                self.lex.next_tok()?;
                let e = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(e),
                })
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_primary()?;
        self.continue_power(lhs)
    }

    fn continue_power(&mut self, lhs: Expr) -> Result<Expr, String> {
        if matches!(self.lex.peek()?, Tok::Power) {
            self.lex.next_tok()?;
            let rhs = self.parse_unary()?;
            Ok(Expr::Binary {
                op: BinOp::Pow,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        } else {
            Ok(lhs)
        }
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let tok = self.lex.next_tok()?;
        let base = match tok {
            Tok::Number(n, raw) => Expr::Num(n, raw),
            Tok::Str(s) => Expr::Str(s),
            Tok::Slash => Expr::Regex(self.lex.scan_regex()?),
            Tok::LParen => {
                let e = self.parse_expr(false)?;
                self.expect(&Tok::RParen)?;
                e
            }
            Tok::Dollar => {
                let idx = self.parse_unary()?;
                Expr::Field(Box::new(idx))
            }
            Tok::Incr => {
                let e = self.parse_primary()?;
                let lv = expr_to_lvalue(e).ok_or_else(|| self.err("illegal ++ target"))?;
                return Ok(Expr::PreInc(lv));
            }
            Tok::Decr => {
                let e = self.parse_primary()?;
                let lv = expr_to_lvalue(e).ok_or_else(|| self.err("illegal -- target"))?;
                return Ok(Expr::PreDec(lv));
            }
            Tok::Ident(name) => {
                if self.lex.next_char_is_lparen() {
                    self.lex.next_tok()?; // '('
                    let args = if matches!(self.lex.peek()?, Tok::RParen) {
                        Vec::new()
                    } else {
                        self.parse_expr_list()?
                    };
                    self.expect(&Tok::RParen)?;
                    Expr::Call { name, args }
                } else if matches!(self.lex.peek()?, Tok::LBrack) {
                    self.lex.next_tok()?;
                    let indices = self.parse_expr_list()?;
                    self.expect(&Tok::RBrack)?;
                    Expr::ArrayElem { array: name, indices }
                } else {
                    Expr::Var(name)
                }
            }
            Tok::Builtin(kind) => {
                if kind == Builtin::System && self.safe {
                    return Err(self.err("system is unsafe"));
                }
                let args = if matches!(self.lex.peek()?, Tok::LParen) {
                    self.lex.next_tok()?;
                    let list = if matches!(self.lex.peek()?, Tok::RParen) {
                        Vec::new()
                    } else {
                        self.parse_expr_list()?
                    };
                    self.expect(&Tok::RParen)?;
                    list
                } else {
                    Vec::new()
                };
                Expr::Builtin { kind, args }
            }
            Tok::Sub | Tok::Gsub => self.parse_sub(matches!(tok, Tok::Gsub))?,
            Tok::Split => self.parse_split()?,
            Tok::MatchFn => self.parse_match_fn()?,
            Tok::Substr => self.parse_substr()?,
            Tok::Index => self.parse_index()?,
            Tok::Sprintf => {
                self.expect(&Tok::LParen)?;
                let args = self.parse_expr_list()?;
                self.expect(&Tok::RParen)?;
                Expr::Sprintf(args)
            }
            Tok::Getline => {
                let target = self.maybe_getline_var()?;
                let source = if matches!(self.lex.peek()?, Tok::Lt) {
                    self.lex.next_tok()?;
                    GetlineSource::File(Box::new(self.parse_term()?))
                } else {
                    GetlineSource::Current
                };
                Expr::Getline { target, source }
            }
            _ => return Err(self.err("syntax error")),
        };

        // Postfix `++` / `--`
        match self.lex.peek()? {
            Tok::Incr => {
                self.lex.next_tok()?;
                let lv = expr_to_lvalue(base).ok_or_else(|| self.err("illegal ++ target"))?;
                Ok(Expr::PostInc(lv))
            }
            Tok::Decr => {
                self.lex.next_tok()?;
                let lv = expr_to_lvalue(base).ok_or_else(|| self.err("illegal -- target"))?;
                Ok(Expr::PostDec(lv))
            }
            _ => Ok(base),
        }
    }

    fn maybe_getline_var(&mut self) -> Result<Option<LValue>, String> {
        match self.lex.peek()? {
            Tok::Ident(_) | Tok::Dollar => {
                let e = self.parse_primary()?;
                let lv = expr_to_lvalue(e).ok_or_else(|| self.err("illegal getline target"))?;
                Ok(Some(lv))
            }
            _ => Ok(None),
        }
    }

    fn parse_sub(&mut self, global: bool) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let pattern = self.parse_call_pattern()?;
        self.expect(&Tok::Comma)?;
        self.skip_nl()?;
        let repl = Box::new(self.parse_expr(false)?);
        let target = if matches!(self.lex.peek()?, Tok::Comma) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            let e = self.parse_expr(false)?;
            Some(expr_to_lvalue(e).ok_or_else(|| self.err("illegal sub target"))?)
        } else {
            None
        };
        self.expect(&Tok::RParen)?;
        Ok(Expr::Sub {
            global,
            pattern,
            repl,
            target,
        })
    }

    fn parse_split(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let text = Box::new(self.parse_expr(false)?);
        self.expect(&Tok::Comma)?;
        self.skip_nl()?;
        let Tok::Ident(array) = self.lex.next_tok()? else {
            return Err(self.err("expected array name in split"));
        };
        let sep = if matches!(self.lex.peek()?, Tok::Comma) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            Some(self.parse_call_pattern()?)
        } else {
            None
        };
        self.expect(&Tok::RParen)?;
        Ok(Expr::Split { text, array, sep })
    }

    fn parse_match_fn(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let text = Box::new(self.parse_expr(false)?);
        self.expect(&Tok::Comma)?;
        self.skip_nl()?;
        let pattern = self.parse_call_pattern()?;
        self.expect(&Tok::RParen)?;
        Ok(Expr::MatchFn { text, pattern })
    }

    fn parse_substr(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let text = Box::new(self.parse_expr(false)?);
        self.expect(&Tok::Comma)?;
        self.skip_nl()?;
        let start = Box::new(self.parse_expr(false)?);
        let len = if matches!(self.lex.peek()?, Tok::Comma) {
            self.lex.next_tok()?;
            self.skip_nl()?;
            Some(Box::new(self.parse_expr(false)?))
        } else {
            None
        };
        self.expect(&Tok::RParen)?;
        Ok(Expr::Substr { text, start, len })
    }

    fn parse_index(&mut self) -> Result<Expr, String> {
        self.expect(&Tok::LParen)?;
        let haystack = Box::new(self.parse_expr(false)?);
        self.expect(&Tok::Comma)?;
        self.skip_nl()?;
        if matches!(self.lex.peek()?, Tok::Slash) {
            return Err(self.err("index() doesn't permit regular expressions"));
        }
        let needle = Box::new(self.parse_expr(false)?);
        self.expect(&Tok::RParen)?;
        Ok(Expr::Index { haystack, needle })
    }

    fn parse_call_pattern(&mut self) -> Result<PatternArg, String> {
        if matches!(self.lex.peek()?, Tok::Slash) {
            self.lex.next_tok()?;
            Ok(PatternArg::Regex(self.lex.scan_regex()?))
        } else {
            let e = self.parse_expr(false)?;
            if let Expr::Str(s) | Expr::Num(_, s) = e {
                Ok(PatternArg::StrConst(s))
            } else {
                Ok(PatternArg::Dynamic(Box::new(e)))
            }
        }
    }
}

fn expr_to_lvalue(e: Expr) -> Option<LValue> {
    match e {
        Expr::Var(name) => Some(LValue::Var(name)),
        Expr::Field(idx) => Some(LValue::Field(idx)),
        Expr::ArrayElem { array, indices } => Some(LValue::ArrayElem { array, indices }),
        _ => None,
    }
}

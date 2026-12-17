//! `awk`, ported from 9front's `/sys/src/cmd/awk`: lexer, parser,
//! regexp preprocessor, `printf` formatter, `no_std` math, and evaluator.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod ast;
pub mod eval;
pub mod lex;
pub mod math;
pub mod parse;
pub mod printf;
pub mod re;
pub mod value;

pub use eval::{HANDLE_STDERR, HANDLE_STDIN, HANDLE_STDOUT, Io, RunConfig, RunOutcome, run};
pub use parse::parse;
pub use value::{is_clvar, unescape_cl};

//! `mk`, ported from 9front's `/sys/src/cmd/mk`: word/variable expansion,
//! `%`/`&` and `:R:` metarules, dependency graph construction, cycle and
//! ambiguity checks, and parallel recipe execution.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

pub mod engine;
pub mod match_pat;
pub mod word;

pub use engine::{Options, Sys, run};

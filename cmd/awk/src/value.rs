//! Dual string/number values and number parsing/formatting for `awk`,
//! matching 9front's `tran.c` and `lib.c`.

use alloc::string::String;
use core::cmp::Ordering;

use crate::math;

/// An `awk` scalar value, mirroring 9front's `Cell` (`STR`, `NUM`, or `STR|NUM`).
#[derive(Debug, Clone)]
pub struct Value {
    pub num: f64,
    pub str_val: String,
    pub has_num: bool,
    pub has_str: bool,
}

impl Value {
    /// Uninitialized cell (`""` and `0.0`, both valid — matches `EMPTY` cell).
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            num: 0.0,
            str_val: String::new(),
            has_num: true,
            has_str: true,
        }
    }

    #[must_use]
    pub const fn number(n: f64) -> Self {
        Self {
            num: if n == 0.0 { 0.0 } else { n },
            str_val: String::new(),
            has_num: true,
            has_str: false,
        }
    }

    #[must_use]
    pub const fn string(s: String) -> Self {
        Self {
            num: 0.0,
            str_val: s,
            has_num: false,
            has_str: true,
        }
    }

    /// A numeric string (from input fields, `ARGV`, `ENVIRON`, `split`, `-v`):
    /// holds its string form AND numeric value if `to_number` succeeds.
    #[must_use]
    pub fn from_input(s: String) -> Self {
        if let Some(n) = to_number(&s) {
            Self {
                num: n,
                str_val: s,
                has_num: true,
                has_str: true,
            }
        } else {
            Self::string(s)
        }
    }

    /// Boolean truthiness (9front `notnull` / `relop` against `nullloc`):
    /// numeric if `has_num && !has_str` (nonzero), else string non-empty (or if
    /// both `has_num && has_str`, nonzero numeric — wait: for `STR|NUM` like
    /// `"0"` from a field, `relop` compares `x->tval&NUM && nullloc->tval&NUM`
    /// -> `0.0 != 0.0` is false! And for `"abc"` (`STR` only), `strcmp("abc", "") != 0`
    /// is true!).
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        if self.has_num {
            self.num != 0.0
        } else {
            !self.str_val.is_empty()
        }
    }

    #[must_use]
    pub fn as_num(&self) -> f64 {
        if self.has_num {
            self.num
        } else {
            parse_prefix_number(&self.str_val)
        }
    }

    #[must_use]
    pub fn as_str(&self, convfmt: &str) -> String {
        if self.has_str {
            self.str_val.clone()
        } else {
            format_number(self.num, convfmt)
        }
    }

    /// Relational comparison (`<`, `<=`, `==`, `!=`, `>=`, `>`), matching
    /// 9front `run.c:661-666`: numeric if BOTH have `NUM`, otherwise
    /// lexicographical string comparison!
    #[must_use]
    pub fn cmp_rel(&self, other: &Self, convfmt: &str) -> Ordering {
        if self.has_num && other.has_num {
            let diff = self.num - other.num;
            if diff < 0.0 {
                Ordering::Less
            } else if diff > 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        } else {
            self.as_str(convfmt).cmp(&other.as_str(convfmt))
        }
    }
}

/// Formats a numeric value to string as 9front `tran.c:395-398` does:
/// integral values use `%.30g`, non-integral values use `convfmt` (default `%.6g`).
#[must_use]
pub fn format_number(n: f64, convfmt: &str) -> String {
    let n = if n == 0.0 { 0.0 } else { n };
    if n.is_finite() && math::fract(n) == 0.0 {
        let spec = r::num::FloatSpec {
            prec: Some(30),
            verb: b'g',
            ..r::num::FloatSpec::default()
        };
        r::num::format_float(&spec, n)
    } else {
        let out = r::num::printf_float(convfmt.as_bytes(), n);
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// Parses the numeric prefix of a string when coerced to number (e.g. `"12abc" + 1 == 13`).
#[must_use]
pub fn parse_prefix_number(s: &str) -> f64 {
    let b = s.as_bytes();
    let (ival, iend) = r::num::strtol(b, 0);
    if iend > 0 {
        match b.get(iend) {
            Some(b'.' | b'e' | b'E') => {
                let (fval, fend) = r::num::strtod(b);
                if fend > 0 && fval.is_finite() {
                    return fval;
                }
            }
            _ => {
                #[allow(clippy::cast_precision_loss)]
                return ival as f64;
            }
        }
    }
    let (fval, fend) = r::num::strtod(b);
    if fend > 0 && fval.is_finite() { fval } else { 0.0 }
}

/// Full-string numeric check (`to_number` in 9front `lib.c:702-745`): returns
/// `Some(f)` iff `s` is a valid number with optional leading/trailing ASCII
/// whitespace (and not Inf/NaN).
#[must_use]
pub fn to_number(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let (ival, iend) = r::num::strtol(b, 0);
    if let Some(&next) = b.get(iend)
        && matches!(next, b'.' | b'E' | b'I' | b'N' | b'e' | b'i' | b'n')
    {
        return parse_full_float(b);
    }
    if iend == 0 {
        return parse_full_float(b);
    }
    if !rest_is_space(&b[iend..]) {
        return None;
    }
    #[allow(clippy::cast_precision_loss)]
    let f = ival as f64;
    Some(if f == 0.0 { 0.0 } else { f })
}

fn parse_full_float(b: &[u8]) -> Option<f64> {
    let (f, end) = r::num::strtod(b);
    if end == 0 || !f.is_finite() {
        return None;
    }
    if !rest_is_space(&b[end..]) {
        return None;
    }
    Some(if f == 0.0 { 0.0 } else { f })
}

fn rest_is_space(b: &[u8]) -> bool {
    b.iter()
        .all(|&c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
}

/// Unescapes a command-line string (`-F`, `-v`, `var=val`), matching 9front
/// `tran.c:qstring`.
#[must_use]
pub fn unescape_cl(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' {
            let (ch, w) = r::utf::decode(&b[i..]);
            out.push(ch);
            i += w.max(1);
            continue;
        }
        i += 1;
        if i >= b.len() {
            out.push('\\');
            break;
        }
        match b[i] {
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b't' => {
                out.push('\t');
                i += 1;
            }
            b'b' => {
                out.push('\x08');
                i += 1;
            }
            b'f' => {
                out.push('\x0c');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            c @ b'0'..=b'7' => {
                let mut val = u32::from(c - b'0');
                i += 1;
                for _ in 0..2 {
                    if let Some(&d @ b'0'..=b'7') = b.get(i) {
                        val = val * 8 + u32::from(d - b'0');
                        i += 1;
                    } else {
                        break;
                    }
                }
                out.push(char::from_u32(val).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            _ => {
                let (ch, w) = r::utf::decode(&b[i..]);
                out.push(ch);
                i += w.max(1);
            }
        }
    }
    out
}

/// Checks if `s` has the form `ident=value` (9front `lib.c:isclvar`).
#[must_use]
pub fn is_clvar(s: &str) -> bool {
    let b = s.as_bytes();
    let Some(&first) = b.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut i = 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    b.get(i) == Some(&b'=') && b.get(i + 1) != Some(&b'=')
}

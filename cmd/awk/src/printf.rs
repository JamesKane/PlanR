//! `printf` / `sprintf` formatting for `awk`, matching 9front's `run.c:format`
//! and Plan 9's `print(2)` float/integer/string/quoted conversions.

use alloc::format;
use alloc::string::String;
use core::fmt::Write as _;

use crate::value::Value;

/// Formats `fmt` with `args`, returning the formatted string or an error.
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn format_printf(fmt: &str, args: &[Value], convfmt: &str) -> Result<String, String> {
    let b = fmt.as_bytes();
    let mut out = String::with_capacity(fmt.len() + 32);
    let mut i = 0;
    let mut arg_idx = 0usize;

    while i < b.len() {
        if b[i] != b'%' {
            let (ch, w) = r::utf::decode(&b[i..]);
            out.push(ch);
            i += w.max(1);
            continue;
        }
        let start = i;
        i += 1;
        if b.get(i) == Some(&b'%') {
            out.push('%');
            i += 1;
            continue;
        }
        let mut left = false;
        let mut plus = false;
        let mut space = false;
        let mut sharp = false;
        let mut zero = false;
        while let Some(&c) = b.get(i) {
            match c {
                b'-' => left = true,
                b'+' => plus = true,
                b' ' => space = true,
                b'#' => sharp = true,
                b'0' => zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut width: Option<usize> = None;
        if b.get(i) == Some(&b'*') {
            i += 1;
            let v = next_arg(args, &mut arg_idx, fmt)?;
            #[allow(clippy::cast_possible_truncation)]
            let w = v.as_num() as isize;
            if w < 0 {
                left = true;
                width = Some(w.unsigned_abs());
            } else {
                width = Some(w.unsigned_abs());
            }
        } else {
            let w_start = i;
            let mut w = 0usize;
            while let Some(&c @ b'0'..=b'9') = b.get(i) {
                w = w.saturating_mul(10).saturating_add(usize::from(c - b'0'));
                i += 1;
            }
            if i > w_start {
                width = Some(w);
            }
        }
        let mut prec: Option<usize> = None;
        if b.get(i) == Some(&b'.') {
            i += 1;
            if b.get(i) == Some(&b'*') {
                i += 1;
                let v = next_arg(args, &mut arg_idx, fmt)?;
                #[allow(clippy::cast_possible_truncation)]
                let p = v.as_num() as isize;
                if p >= 0 {
                    prec = Some(p.unsigned_abs());
                }
            } else {
                let mut p = 0usize;
                while let Some(&c @ b'0'..=b'9') = b.get(i) {
                    p = p.saturating_mul(10).saturating_add(usize::from(c - b'0'));
                    i += 1;
                }
                prec = Some(p);
            }
        }
        // Skip optional length modifiers (`l`, `h`, `L`).
        while matches!(b.get(i), Some(b'l' | b'h' | b'L')) {
            i += 1;
        }
        let Some(&verb) = b.get(i) else {
            out.push_str(&fmt[start..]);
            break;
        };
        i += 1;
        let val = next_arg(args, &mut arg_idx, fmt)?;
        let w = width.unwrap_or(0);
        match verb {
            b'f' | b'e' | b'E' | b'g' | b'G' => {
                let spec = r::num::FloatSpec {
                    left,
                    plus,
                    space,
                    sharp,
                    width: w,
                    prec,
                    verb,
                };
                out.push_str(&r::num::format_float(&spec, val.as_num()));
            }
            b'd' | b'i' => {
                #[allow(clippy::cast_possible_truncation)]
                let n = val.as_num() as i64;
                let neg = n < 0;
                let abs = n.unsigned_abs();
                let mut digits = format!("{abs}");
                if prec == Some(0) && abs == 0 {
                    digits.clear();
                } else if let Some(p) = prec
                    && digits.len() < p
                {
                    let pad = p - digits.len();
                    let mut s = String::with_capacity(p);
                    for _ in 0..pad {
                        s.push('0');
                    }
                    s.push_str(&digits);
                    digits = s;
                }
                let sign = if neg {
                    "-"
                } else if plus {
                    "+"
                } else if space {
                    " "
                } else {
                    ""
                };
                emit_padded(&mut out, sign, &digits, w, left, zero && prec.is_none());
            }
            b'u' | b'o' | b'x' | b'X' => {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let n = val.as_num() as i64 as u64;
                let mut digits = match verb {
                    b'u' => format!("{n}"),
                    b'o' => format!("{n:o}"),
                    b'x' => format!("{n:x}"),
                    _ => format!("{n:X}"),
                };
                if prec == Some(0) && n == 0 {
                    digits.clear();
                } else if let Some(p) = prec
                    && digits.len() < p
                {
                    let pad = p - digits.len();
                    let mut s = String::with_capacity(p);
                    for _ in 0..pad {
                        s.push('0');
                    }
                    s.push_str(&digits);
                    digits = s;
                }
                let prefix = if sharp && n != 0 {
                    match verb {
                        b'o' if !digits.starts_with('0') => "0",
                        b'x' => "0x",
                        b'X' => "0X",
                        _ => "",
                    }
                } else {
                    ""
                };
                emit_padded(&mut out, prefix, &digits, w, left, zero && prec.is_none());
            }
            b's' | b'q' => {
                let raw = val.as_str(convfmt);
                let s = if verb == b'q' {
                    let quoted = r::quote(raw.as_bytes());
                    String::from_utf8_lossy(&quoted).into_owned()
                } else {
                    raw
                };
                let cut: String = match prec {
                    Some(p) => s.chars().take(p).collect(),
                    None => s,
                };
                let char_len = cut.chars().count();
                let pad = w.saturating_sub(char_len);
                if left {
                    out.push_str(&cut);
                    for _ in 0..pad {
                        out.push(' ');
                    }
                } else {
                    for _ in 0..pad {
                        out.push(' ');
                    }
                    out.push_str(&cut);
                }
            }
            b'c' => {
                let ch = if val.has_num && !val.has_str {
                    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                    let code = val.num as u32;
                    char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
                } else {
                    let s = val.as_str(convfmt);
                    s.chars().next().unwrap_or('\0')
                };
                let mut cs = String::new();
                if ch != '\0' || (val.has_num && !val.has_str) {
                    cs.push(ch);
                }
                let pad = w.saturating_sub(usize::from(!cs.is_empty()));
                if left {
                    out.push_str(&cs);
                    for _ in 0..pad {
                        out.push(' ');
                    }
                } else {
                    for _ in 0..pad {
                        out.push(' ');
                    }
                    out.push_str(&cs);
                }
            }
            _ => {
                let _ = write!(out, "{}{}", &fmt[start..i], val.as_str(convfmt));
            }
        }
    }
    Ok(out)
}

fn next_arg<'a>(args: &'a [Value], idx: &mut usize, fmt: &str) -> Result<&'a Value, String> {
    let v = args
        .get(*idx)
        .ok_or_else(|| format!("not enough args in printf({fmt})"))?;
    *idx += 1;
    Ok(v)
}

fn emit_padded(out: &mut String, prefix: &str, digits: &str, width: usize, left: bool, zero_pad: bool) {
    let total = prefix.len() + digits.len();
    let pad = width.saturating_sub(total);
    if left {
        out.push_str(prefix);
        out.push_str(digits);
        for _ in 0..pad {
            out.push(' ');
        }
    } else if zero_pad {
        out.push_str(prefix);
        for _ in 0..pad {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        for _ in 0..pad {
            out.push(' ');
        }
        out.push_str(prefix);
        out.push_str(digits);
    }
}

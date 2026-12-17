//! Bounded AML bytecode evaluator for `_STA`, `_CRS`, `_HID`, `_CID`, `_UID`,
//! `_ADR`, `_PRT`, `_S5`, `_INI`, `_OSC`, `_PR0`, `_DEP`, and general methods.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::parser::{Reader, is_name_start, skip_term_arg};
use super::{AmlContext, AmlError, AmlHost, AmlObject, Value};

const MAX_CALL_DEPTH: usize = 32;
const MAX_STEPS: usize = 100_000;

struct Frame {
    locals: [Value; 8],
    args: [Value; 7],
    scope: String,
    returned: Option<Value>,
    broke: bool,
    continued: bool,
}

impl Frame {
    fn new(scope: String, args: &[Value]) -> Self {
        let mut arr: [Value; 7] = core::array::from_fn(|_| Value::Integer(0));
        for (i, a) in args.iter().take(7).enumerate() {
            arr[i] = a.clone();
        }
        Self {
            locals: core::array::from_fn(|_| Value::Uninitialized),
            args: arr,
            scope,
            returned: None,
            broke: false,
            continued: false,
        }
    }
}

struct Exec<'a> {
    ctx: &'a mut AmlContext,
    host: &'a mut dyn AmlHost,
    steps: usize,
    depth: usize,
}

pub(crate) fn eval_method(
    ctx: &mut AmlContext,
    scope: &str,
    body: &[u8],
    args: &[Value],
    host: &mut dyn AmlHost,
) -> Result<Value, AmlError> {
    let mut exec = Exec {
        ctx,
        host,
        steps: 0,
        depth: 0,
    };
    let mut frame = Frame::new(String::from(scope), args);
    exec.run_block(&mut frame, body)?;
    Ok(frame.returned.unwrap_or(Value::Integer(0)))
}

#[derive(Clone)]
enum Target {
    Null,
    Local(usize),
    Arg(usize),
    Named(String),
}

impl Exec<'_> {
    fn tick(&mut self) -> Result<(), AmlError> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err(AmlError::StepLimit);
        }
        Ok(())
    }

    fn run_block(&mut self, frame: &mut Frame, bytes: &[u8]) -> Result<(), AmlError> {
        let mut r = Reader::new(bytes);
        while r.remaining() > 0 && frame.returned.is_none() && !frame.broke && !frame.continued {
            self.tick()?;
            let _ = self.eval_term(frame, &mut r)?;
        }
        Ok(())
    }

    fn read_target(&mut self, frame: &Frame, r: &mut Reader<'_>) -> Result<Target, AmlError> {
        match r.peek() {
            Some(0x00) => {
                r.pos += 1;
                Ok(Target::Null)
            }
            Some(b @ 0x60..=0x67) => {
                r.pos += 1;
                Ok(Target::Local(usize::from(b - 0x60)))
            }
            Some(b @ 0x68..=0x6e) => {
                r.pos += 1;
                Ok(Target::Arg(usize::from(b - 0x68)))
            }
            Some(b) if is_name_start(b) => {
                let name = r.name_string()?;
                let resolved = self
                    .ctx
                    .lookup_path(&frame.scope, &name)
                    .unwrap_or_else(|| name.resolve_in(&frame.scope));
                Ok(Target::Named(resolved))
            }
            _ => {
                let _ = skip_term_arg(r, 0);
                Ok(Target::Null)
            }
        }
    }

    fn store_target(&mut self, frame: &mut Frame, target: Target, val: Value) {
        match target {
            Target::Null => {}
            Target::Local(i) => frame.locals[i] = val,
            Target::Arg(i) => frame.args[i] = val,
            Target::Named(path) => {
                if let Some(AmlObject::Field(f)) = self.ctx.get(&path).cloned() {
                    if let Some(AmlObject::OpRegion { space, offset, .. }) = self.ctx.get(&f.region).cloned() {
                        let byte_off = offset + u64::from(f.bit_offset / 8);
                        self.host.write_region(space, byte_off, f.access_width, val.as_int());
                    }
                } else {
                    self.ctx.insert(path, AmlObject::Value(val));
                }
            }
        }
    }

    fn read_named(&mut self, frame: &Frame, path: &str, r: &mut Reader<'_>) -> Result<Value, AmlError> {
        let Some(obj) = self.ctx.get(path).cloned() else {
            self.ctx.record_unresolved(path);
            return Ok(Value::Integer(0));
        };
        match obj {
            AmlObject::Value(v) => Ok(v),
            AmlObject::Alias(target) => self.read_named(frame, &target, r),
            AmlObject::Field(f) => {
                if let Some(AmlObject::OpRegion { space, offset, .. }) = self.ctx.get(&f.region).cloned() {
                    let byte_off = offset + u64::from(f.bit_offset / 8);
                    let raw = self.host.read_region(space, byte_off, f.access_width);
                    let shift = f.bit_offset % 8;
                    let mask = if f.bit_len >= 64 {
                        u64::MAX
                    } else {
                        (1u64 << f.bit_len) - 1
                    };
                    Ok(Value::Integer((raw >> shift) & mask))
                } else {
                    Ok(Value::Integer(0))
                }
            }
            AmlObject::Method {
                arg_count, scope, body, ..
            } => {
                let mut call_args = Vec::with_capacity(usize::from(arg_count));
                for _ in 0..arg_count {
                    call_args.push(self.eval_term(frame_mut_hack(frame), r)?);
                }
                if self.depth >= MAX_CALL_DEPTH {
                    return Err(AmlError::DepthExceeded);
                }
                self.depth += 1;
                let mut child = Frame::new(scope, &call_args);
                let res = self.run_block(&mut child, &body);
                self.depth -= 1;
                res?;
                Ok(child.returned.unwrap_or(Value::Integer(0)))
            }
            _ => Ok(Value::Integer(0)),
        }
    }

    #[allow(clippy::too_many_lines, clippy::match_same_arms)]
    fn eval_term(&mut self, frame: &mut Frame, r: &mut Reader<'_>) -> Result<Value, AmlError> {
        self.tick()?;
        let op = r.u8()?;
        match op {
            0x00 => Ok(Value::Integer(0)),
            0x01 => Ok(Value::Integer(1)),
            0xff => Ok(Value::Integer(u64::MAX)),
            0x0a => Ok(Value::Integer(u64::from(r.u8()?))),
            0x0b => Ok(Value::Integer(u64::from(r.u16()?))),
            0x0c => Ok(Value::Integer(u64::from(r.u32()?))),
            0x0e => Ok(Value::Integer(r.u64()?)),
            0x0d => Ok(Value::String(r.cstring()?)),
            0x60..=0x67 => Ok(frame.locals[usize::from(op - 0x60)].clone()),
            0x68..=0x6e => Ok(frame.args[usize::from(op - 0x68)].clone()),
            0x08 => {
                // Local NameOp inside method
                let name = r.name_string()?;
                let val = self.eval_term(frame, r)?;
                self.ctx.insert(name.resolve_in(&frame.scope), AmlObject::Value(val));
                Ok(Value::Integer(0))
            }
            0x11 => {
                // BufferOp
                let body = r.pkg_body()?;
                let mut br = Reader::new(body);
                let len = self.eval_term(frame, &mut br)?.as_int();
                let raw = &br.data[br.pos..];
                let target = usize::try_from(len).unwrap_or(raw.len()).min(1 << 20);
                let mut buf = raw.to_vec();
                if buf.len() < target {
                    buf.resize(target, 0);
                }
                Ok(Value::Buffer(buf))
            }
            0x12 => {
                // PackageOp
                let body = r.pkg_body()?;
                let mut pr = Reader::new(body);
                let _count = pr.u8()?;
                let mut items = Vec::new();
                while pr.remaining() > 0 {
                    if let Some(b) = pr.peek()
                        && is_name_start(b)
                    {
                        let n = pr.name_string()?;
                        let p = self
                            .ctx
                            .lookup_path(&frame.scope, &n)
                            .unwrap_or_else(|| n.resolve_in(&frame.scope));
                        items.push(Value::NameRef(p));
                    } else {
                        items.push(self.eval_term(frame, &mut pr)?);
                    }
                }
                Ok(Value::Package(items))
            }
            0x13 => {
                // VarPackageOp
                let body = r.pkg_body()?;
                let mut pr = Reader::new(body);
                let _ = self.eval_term(frame, &mut pr)?;
                let mut items = Vec::new();
                while pr.remaining() > 0 {
                    items.push(self.eval_term(frame, &mut pr)?);
                }
                Ok(Value::Package(items))
            }
            0x70 => {
                // StoreOp: TermArg SuperName
                let v = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                self.store_target(frame, t, v.clone());
                Ok(v)
            }
            0x71 => {
                // RefOfOp
                let _ = self.read_target(frame, r)?;
                Ok(Value::Integer(0))
            }
            0x72 | 0x74 | 0x77 | 0x79..=0x7f | 0x85 => {
                // Binary arithmetic/bitwise with target: op lhs rhs target
                let a = self.eval_term(frame, r)?.as_int();
                let b = self.eval_term(frame, r)?.as_int();
                let t = self.read_target(frame, r)?;
                let res = match op {
                    0x72 => a.wrapping_add(b),
                    0x74 => a.wrapping_sub(b),
                    0x77 => a.wrapping_mul(b),
                    0x79 => a.wrapping_shl(u32::try_from(b & 63).unwrap_or(0)),
                    0x7a => a.wrapping_shr(u32::try_from(b & 63).unwrap_or(0)),
                    0x7b => a & b,
                    0x7c => !(a & b),
                    0x7d => a | b,
                    0x7e => !(a | b),
                    0x7f => a ^ b,
                    0x85 => a.checked_rem(b).unwrap_or(0),
                    _ => 0,
                };
                let val = Value::Integer(res);
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x73 => {
                // ConcatenateOp: TermArg TermArg Target
                let a = self.eval_term(frame, r)?;
                let b = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                let val = match (a, b) {
                    (Value::String(sa), Value::String(sb)) => Value::String(format!("{sa}{sb}")),
                    (Value::Buffer(mut ba), Value::Buffer(bb)) => {
                        ba.extend_from_slice(&bb);
                        Value::Buffer(ba)
                    }
                    (va, _) => va,
                };
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x75 | 0x76 => {
                // Increment / Decrement
                let t = self.read_target(frame, r)?;
                let cur = self.load_target(frame, &t).as_int();
                let next = if op == 0x75 {
                    cur.wrapping_add(1)
                } else {
                    cur.wrapping_sub(1)
                };
                let val = Value::Integer(next);
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x78 => {
                // DivideOp: Dividend Divisor Remainder Quotient
                let a = self.eval_term(frame, r)?.as_int();
                let b = self.eval_term(frame, r)?.as_int();
                let rem_t = self.read_target(frame, r)?;
                let quo_t = self.read_target(frame, r)?;
                let (q, rem) = a
                    .checked_div(b)
                    .map_or((0, 0), |quot| (quot, a.checked_rem(b).unwrap_or(0)));
                self.store_target(frame, rem_t, Value::Integer(rem));
                self.store_target(frame, quo_t, Value::Integer(q));
                Ok(Value::Integer(q))
            }
            0x80 => {
                // NotOp: Operand Target
                let a = self.eval_term(frame, r)?.as_int();
                let t = self.read_target(frame, r)?;
                let val = Value::Integer(!a);
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x81 | 0x82 => {
                // FindSetLeftBit / FindSetRightBit
                let a = self.eval_term(frame, r)?.as_int();
                let t = self.read_target(frame, r)?;
                let res = if a == 0 {
                    0
                } else if op == 0x81 {
                    u64::from(64 - a.leading_zeros())
                } else {
                    u64::from(a.trailing_zeros() + 1)
                };
                let val = Value::Integer(res);
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x83 => {
                // DerefOfOp
                self.eval_term(frame, r)
            }
            0x87 => {
                // SizeOfOp
                let v = self.eval_term(frame, r)?;
                let sz = match v {
                    Value::Buffer(b) => b.len() as u64,
                    Value::String(s) => s.len() as u64,
                    Value::Package(p) => p.len() as u64,
                    _ => 0,
                };
                Ok(Value::Integer(sz))
            }
            0x88 => {
                // IndexOp: BuffPkgStrObj IndexValue Target
                let obj = self.eval_term(frame, r)?;
                let idx = usize::try_from(self.eval_term(frame, r)?.as_int()).unwrap_or(usize::MAX);
                let t = self.read_target(frame, r)?;
                let val = match obj {
                    Value::Package(p) => p.get(idx).cloned().unwrap_or(Value::Integer(0)),
                    Value::Buffer(b) => Value::Integer(u64::from(b.get(idx).copied().unwrap_or(0))),
                    Value::String(s) => Value::Integer(u64::from(s.as_bytes().get(idx).copied().unwrap_or(0))),
                    _ => Value::Integer(0),
                };
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x8a..=0x8d | 0x8f => {
                // CreateDWord/Word/Byte/Bit/QWordField: SourceBuff ByteIdx NameString
                let _ = self.eval_term(frame, r)?;
                let _ = self.eval_term(frame, r)?;
                let _ = r.name_string();
                Ok(Value::Integer(0))
            }
            0x90 | 0x91 | 0x93..=0x95 => {
                // Logical / comparison ops
                let a = self.eval_term(frame, r)?;
                let b = self.eval_term(frame, r)?;
                let res = match op {
                    0x90 => a.as_int() != 0 && b.as_int() != 0,
                    0x91 => a.as_int() != 0 || b.as_int() != 0,
                    0x93 => a == b || a.as_int() == b.as_int(),
                    0x94 => a.as_int() > b.as_int(),
                    0x95 => a.as_int() < b.as_int(),
                    _ => false,
                };
                Ok(Value::Integer(if res { u64::MAX } else { 0 }))
            }
            0x92 => {
                // LNotOp (also prefix for LNotEqual 0x93, LLessEqual 0x94, LGreaterEqual 0x95)
                if let Some(sub @ 0x93..=0x95) = r.peek() {
                    r.pos += 1;
                    let a = self.eval_term(frame, r)?;
                    let b = self.eval_term(frame, r)?;
                    let res = match sub {
                        0x93 => a != b && a.as_int() != b.as_int(),
                        0x94 => a.as_int() <= b.as_int(),
                        0x95 => a.as_int() >= b.as_int(),
                        _ => false,
                    };
                    Ok(Value::Integer(if res { u64::MAX } else { 0 }))
                } else {
                    let a = self.eval_term(frame, r)?.as_int();
                    Ok(Value::Integer(if a == 0 { u64::MAX } else { 0 }))
                }
            }
            0x96 => {
                // ToBuffer
                let v = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                let b = match v {
                    Value::Buffer(b) => b,
                    Value::String(s) => s.into_bytes(),
                    Value::Integer(i) => i.to_le_bytes().to_vec(),
                    _ => Vec::new(),
                };
                let val = Value::Buffer(b);
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x99 => {
                // ToInteger
                let v = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                let val = Value::Integer(v.as_int());
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0x9e => {
                // MidOp: Source Index Length Target
                let src = self.eval_term(frame, r)?;
                let idx = usize::try_from(self.eval_term(frame, r)?.as_int()).unwrap_or(0);
                let len = usize::try_from(self.eval_term(frame, r)?.as_int()).unwrap_or(0);
                let t = self.read_target(frame, r)?;
                let val = match src {
                    Value::Buffer(b) => {
                        let start = idx.min(b.len());
                        let end = start.saturating_add(len).min(b.len());
                        Value::Buffer(b[start..end].to_vec())
                    }
                    Value::String(s) => {
                        let bytes = s.as_bytes();
                        let start = idx.min(bytes.len());
                        let end = start.saturating_add(len).min(bytes.len());
                        Value::String(String::from_utf8_lossy(&bytes[start..end]).into_owned())
                    }
                    _ => Value::Buffer(Vec::new()),
                };
                self.store_target(frame, t, val.clone());
                Ok(val)
            }
            0xa0 => {
                // IfOp: PkgLength Predicate TermList [ElseOp PkgLength TermList]
                let body = r.pkg_body()?;
                let else_body = if r.peek() == Some(0xa1) {
                    r.pos += 1;
                    Some(r.pkg_body()?)
                } else {
                    None
                };
                let mut ir = Reader::new(body);
                let cond = self.eval_term(frame, &mut ir)?.as_int() != 0;
                if cond {
                    self.run_block(frame, &ir.data[ir.pos..])?;
                } else if let Some(eb) = else_body {
                    self.run_block(frame, eb)?;
                }
                Ok(Value::Integer(0))
            }
            0xa1 => {
                // Standalone ElseOp (if skipped earlier)
                let _ = r.pkg_body()?;
                Ok(Value::Integer(0))
            }
            0xa2 => {
                // WhileOp: PkgLength Predicate TermList
                let body = r.pkg_body()?;
                loop {
                    self.tick()?;
                    let mut wr = Reader::new(body);
                    let cond = self.eval_term(frame, &mut wr)?.as_int() != 0;
                    if !cond {
                        break;
                    }
                    self.run_block(frame, &wr.data[wr.pos..])?;
                    if frame.returned.is_some() {
                        break;
                    }
                    if frame.broke {
                        frame.broke = false;
                        break;
                    }
                    frame.continued = false;
                }
                Ok(Value::Integer(0))
            }
            0xa3 => Ok(Value::Integer(0)), // Noop
            0xa4 => {
                // ReturnOp
                let v = self.eval_term(frame, r)?;
                frame.returned = Some(v.clone());
                Ok(v)
            }
            0xa5 => {
                frame.broke = true;
                Ok(Value::Integer(0))
            }
            0x9f => {
                frame.continued = true;
                Ok(Value::Integer(0))
            }
            0x86 => {
                // NotifyOp
                let _ = self.eval_term(frame, r)?;
                let _ = self.eval_term(frame, r)?;
                Ok(Value::Integer(0))
            }
            0x5b => {
                let ext = r.u8()?;
                match ext {
                    0x12 => {
                        // CondRefOfOp: SuperName Target
                        let src = self.read_target(frame, r)?;
                        let dst = self.read_target(frame, r)?;
                        let exists = match &src {
                            Target::Named(p) => self.ctx.get(p).is_some(),
                            Target::Local(_) | Target::Arg(_) => true,
                            Target::Null => false,
                        };
                        if exists {
                            let v = self.load_target(frame, &src);
                            self.store_target(frame, dst, v);
                        }
                        Ok(Value::Integer(if exists { u64::MAX } else { 0 }))
                    }
                    0x21 | 0x22 => {
                        // Stall / Sleep
                        let _ = self.eval_term(frame, r)?;
                        Ok(Value::Integer(0))
                    }
                    0x23 => {
                        // AcquireOp: Mutex Timeout -> 0 (acquired)
                        let _ = self.read_target(frame, r)?;
                        let _ = r.u16()?;
                        Ok(Value::Integer(0))
                    }
                    0x27 => {
                        // ReleaseOp
                        let _ = self.read_target(frame, r)?;
                        Ok(Value::Integer(0))
                    }
                    0x30 => Ok(Value::Integer(2)), // RevisionOp
                    _ => Ok(Value::Integer(0)),
                }
            }
            b if is_name_start(b) => {
                r.pos -= 1;
                let name = r.name_string()?;
                let resolved = self
                    .ctx
                    .lookup_path(&frame.scope, &name)
                    .unwrap_or_else(|| name.resolve_in(&frame.scope));
                // Evaluate named object (or invoke method with arguments).
                let Some(obj) = self.ctx.get(&resolved).cloned() else {
                    self.ctx.record_unresolved(&resolved);
                    return Ok(Value::Integer(0));
                };
                match obj {
                    AmlObject::Method {
                        arg_count, scope, body, ..
                    } => {
                        let mut call_args = Vec::with_capacity(usize::from(arg_count));
                        for _ in 0..arg_count {
                            call_args.push(self.eval_term(frame, r)?);
                        }
                        if self.depth >= MAX_CALL_DEPTH {
                            return Err(AmlError::DepthExceeded);
                        }
                        self.depth += 1;
                        let mut child = Frame::new(scope, &call_args);
                        let res = self.run_block(&mut child, &body);
                        self.depth -= 1;
                        res?;
                        Ok(child.returned.unwrap_or(Value::Integer(0)))
                    }
                    _ => self.read_named(frame, &resolved, r),
                }
            }
            _ => Ok(Value::Integer(0)),
        }
    }

    fn load_target(&mut self, frame: &Frame, target: &Target) -> Value {
        match target {
            Target::Null => Value::Integer(0),
            Target::Local(i) => frame.locals[*i].clone(),
            Target::Arg(i) => frame.args[*i].clone(),
            Target::Named(path) => match self.ctx.get(path) {
                Some(AmlObject::Value(v)) => v.clone(),
                _ => Value::Integer(0),
            },
        }
    }
}

// Helper: `read_named` only reaches the Method arm via `Alias`, never directly.
fn frame_mut_hack(_: &Frame) -> &mut Frame {
    unreachable!("direct method calls are handled before read_named")
}

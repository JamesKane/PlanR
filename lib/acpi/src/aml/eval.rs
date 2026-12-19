//! Bounded AML bytecode evaluator for `_STA`, `_CRS`, `_HID`, `_CID`, `_UID`,
//! `_ADR`, `_PRT`, `_S5`, `_INI`, `_OSC`, `_PR0`, `_DEP`, and general methods.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use super::parser::{Reader, is_name_start, parse_field_list, skip_term_arg};
use super::{
    AmlContext, AmlError, AmlHost, AmlObject, BufSrc, Builtin, FieldEntry, OpRegionSpace, PciLoc, Value, parent_path,
};

const MAX_CALL_DEPTH: usize = 32;
const MAX_STEPS: usize = 100_000;
/// The most time one evaluation may spend in `Stall` and `Sleep`.
const MAX_WAIT_US: u64 = 5_000_000;
/// The most one `Sleep` waits; `Stall` is limited to 100 µs by the spec.
const MAX_SLEEP_MS: u64 = 2_000;

struct Frame {
    locals: [Value; 8],
    args: [Value; 7],
    scope: String,
    returned: Option<Value>,
    broke: bool,
    continued: bool,
    /// Objects this call created (`Name`, `CreateField`), with what they
    /// replaced: they are the method's own, and go when it returns.
    created: Vec<(String, Option<AmlObject>)>,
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
            created: Vec::new(),
        }
    }
}

struct Exec<'a> {
    ctx: &'a mut AmlContext,
    host: &'a mut dyn AmlHost,
    steps: usize,
    depth: usize,
    waited_us: u64,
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
        waited_us: 0,
    };
    exec.call_method(String::from(scope), body, args)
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

    /// Runs a method body in a fresh frame; its own objects go when it ends.
    fn call_method(&mut self, scope: String, body: &[u8], args: &[Value]) -> Result<Value, AmlError> {
        if self.depth >= MAX_CALL_DEPTH {
            return Err(AmlError::DepthExceeded);
        }
        self.depth += 1;
        let mut child = Box::new(Frame::new(scope, args));
        let res = self.run_block(&mut child, body);
        self.depth -= 1;
        self.drop_created(&mut child);
        res?;
        Ok(child.returned.unwrap_or(Value::Integer(0)))
    }

    /// Defines `obj` at `path` for the life of `frame`, putting back what it
    /// hid.
    fn define_local(&mut self, frame: &mut Frame, path: String, obj: AmlObject) {
        let old = self.ctx.ns.insert(path.clone(), obj);
        if !frame.created.iter().any(|(p, _)| *p == path) {
            frame.created.push((path, old));
        }
    }

    fn drop_created(&mut self, frame: &mut Frame) {
        while let Some((path, old)) = frame.created.pop() {
            match old {
                Some(o) => {
                    self.ctx.ns.insert(path, o);
                }
                None => {
                    self.ctx.ns.remove(&path);
                }
            }
        }
    }

    fn spend_wait(&mut self, us: u64) -> Result<(), AmlError> {
        self.waited_us = self.waited_us.saturating_add(us);
        if self.waited_us > MAX_WAIT_US {
            return Err(AmlError::Timeout);
        }
        Ok(())
    }

    /// Evaluates a name without arguments: a value, or a method that takes
    /// none. `None` if it is neither.
    fn eval_path(&mut self, path: &str) -> Result<Option<Value>, AmlError> {
        match self.ctx.get(path).cloned() {
            Some(AmlObject::Value(v)) => Ok(Some(v)),
            Some(AmlObject::Method { scope, body, .. }) => self.call_method(scope, &body, &[]).map(Some),
            _ => Ok(None),
        }
    }

    /// Evaluates the bytecode of a region's offset or length.
    fn eval_expr(&mut self, scope: &str, bytes: &[u8]) -> Result<u64, AmlError> {
        if self.depth >= MAX_CALL_DEPTH {
            return Err(AmlError::DepthExceeded);
        }
        self.depth += 1;
        let mut frame = Box::new(Frame::new(String::from(scope), &[]));
        let v = self.eval_term(&mut frame, &mut Reader::new(bytes));
        self.depth -= 1;
        self.drop_created(&mut frame);
        match v? {
            Value::Integer(n) => Ok(n),
            _ => Err(AmlError::BadRegion),
        }
    }

    fn region_info(&mut self, path: &str) -> Result<RegionInfo, AmlError> {
        let Some(AmlObject::OpRegion {
            space,
            offset,
            length,
            offset_expr,
            length_expr,
        }) = self.ctx.get(path).cloned()
        else {
            self.ctx.note_error(path, AmlError::BadRegion);
            return Err(AmlError::BadRegion);
        };
        let scope = parent_path(path);
        let base = match offset_expr {
            Some(b) => self.eval_expr(scope, &b)?,
            None => offset,
        };
        let len = match length_expr {
            Some(b) => self.eval_expr(scope, &b)?,
            None => length,
        };
        Ok(RegionInfo {
            space,
            base,
            len,
            path: String::from(path),
        })
    }

    /// Where a `PCI_Config` region's function is: the nearest enclosing
    /// device gives device and function (`_ADR`), the host bridge above it
    /// the segment and bus (`_SEG`, `_BBN`). A device behind another bridge
    /// has a bus only enumeration can tell, so it is refused.
    fn pci_loc(&mut self, region_path: &str) -> Result<PciLoc, AmlError> {
        let mut scope = String::from(parent_path(region_path));
        let mut devfn: Option<u64> = None;
        loop {
            if matches!(self.ctx.get(&scope), Some(AmlObject::Device)) {
                let hid = self
                    .eval_path(&alloc::format!("{scope}._HID"))?
                    .and_then(|v| v.as_hid());
                let cid_hit = match self.eval_path(&alloc::format!("{scope}._CID"))? {
                    Some(Value::Package(items)) => items.iter().filter_map(Value::as_hid).any(|h| is_pci_root(&h)),
                    Some(v) => v.as_hid().is_some_and(|h| is_pci_root(&h)),
                    None => false,
                };
                let adr = self.eval_path(&alloc::format!("{scope}._ADR"))?.map(|v| v.as_int());
                if hid.as_deref().is_some_and(is_pci_root) || cid_hit {
                    let bus = self
                        .eval_path(&alloc::format!("{scope}._BBN"))?
                        .map_or(0, |v| v.as_int());
                    let seg = self
                        .eval_path(&alloc::format!("{scope}._SEG"))?
                        .map_or(0, |v| v.as_int());
                    let adr = devfn.or(adr).unwrap_or(0);
                    return Ok(PciLoc {
                        seg: u16::try_from(seg).map_err(|_| AmlError::BadRegion)?,
                        bus: u8::try_from(bus).map_err(|_| AmlError::BadRegion)?,
                        dev: u8::try_from((adr >> 16) & 0x1f).unwrap_or(0),
                        func: u8::try_from(adr & 7).unwrap_or(0),
                    });
                }
                if let Some(a) = adr {
                    if devfn.is_some() {
                        return Err(AmlError::RegionUnsupported);
                    }
                    devfn = Some(a);
                }
            }
            if scope == "\\" {
                return Err(AmlError::BadRegion);
            }
            scope = String::from(parent_path(&scope));
        }
    }

    fn region_read(&mut self, ri: &RegionInfo, byte_off: u64, bits: u8) -> Result<u64, AmlError> {
        ri.check(byte_off, bits)?;
        if ri.space == OpRegionSpace::PciConfig {
            let loc = self.pci_loc(&ri.path)?;
            let off = u16::try_from(byte_off).map_err(|_| AmlError::OutOfRegion)?;
            return self.host.read_pci(loc, off, bits);
        }
        let addr = ri.base.checked_add(byte_off).ok_or(AmlError::OutOfRegion)?;
        self.host.read_region(ri.space, addr, bits)
    }

    fn region_write(&mut self, ri: &RegionInfo, byte_off: u64, bits: u8, val: u64) -> Result<(), AmlError> {
        ri.check(byte_off, bits)?;
        if ri.space == OpRegionSpace::PciConfig {
            let loc = self.pci_loc(&ri.path)?;
            let off = u16::try_from(byte_off).map_err(|_| AmlError::OutOfRegion)?;
            return self.host.write_pci(loc, off, bits, val);
        }
        let addr = ri.base.checked_add(byte_off).ok_or(AmlError::OutOfRegion)?;
        self.host.write_region(ri.space, addr, bits, val)
    }

    /// Reads a field: every access unit it touches, at its own aligned
    /// address, then the field's bits out of them.
    fn read_field(&mut self, f: &FieldEntry) -> Result<Value, AmlError> {
        if f.bit_len == 0 {
            return Ok(Value::Integer(0));
        }
        let ri = self.region_info(&f.region)?;
        let aw = u32::from(f.access_width);
        let end = f.bit_offset.checked_add(f.bit_len).ok_or(AmlError::OutOfRegion)?;
        let mut out = alloc::vec![0u8; usize::try_from(f.bit_len.div_ceil(8)).map_err(|_| AmlError::OutOfRegion)?];
        for u in (f.bit_offset / aw)..=((end - 1) / aw) {
            let raw = self.region_read(&ri, u64::from(u) * u64::from(aw / 8), f.access_width)?;
            let lo = (u * aw).max(f.bit_offset);
            let hi = ((u + 1) * aw).min(end);
            copy_bits(
                &raw.to_le_bytes(),
                u64::from(lo - u * aw),
                &mut out,
                u64::from(lo - f.bit_offset),
                u64::from(hi - lo),
            );
        }
        Ok(bits_value(out, u64::from(f.bit_len)))
    }

    /// Writes a field. A unit the field covers only in part keeps the rest
    /// as the field's update rule says: what it held, ones, or zeros.
    fn write_field(&mut self, f: &FieldEntry, val: &Value) -> Result<(), AmlError> {
        if f.bit_len == 0 {
            return Ok(());
        }
        let ri = self.region_info(&f.region)?;
        let aw = u32::from(f.access_width);
        let end = f.bit_offset.checked_add(f.bit_len).ok_or(AmlError::OutOfRegion)?;
        let mut data = value_bytes(val);
        data.resize(data.len().max(usize::try_from(f.bit_len.div_ceil(8)).unwrap_or(0)), 0);
        for u in (f.bit_offset / aw)..=((end - 1) / aw) {
            let lo = (u * aw).max(f.bit_offset);
            let hi = ((u + 1) * aw).min(end);
            let byte_off = u64::from(u) * u64::from(aw / 8);
            let whole = hi - lo == aw;
            let base = if whole {
                0
            } else {
                match f.update {
                    0 => self.region_read(&ri, byte_off, f.access_width)?,
                    1 => u64::MAX,
                    _ => 0,
                }
            };
            let mut unit = base.to_le_bytes();
            copy_bits(
                &data,
                u64::from(lo - f.bit_offset),
                &mut unit,
                u64::from(lo - u * aw),
                u64::from(hi - lo),
            );
            self.region_write(&ri, byte_off, f.access_width, u64::from_le_bytes(unit))?;
        }
        Ok(())
    }

    fn buffer_bytes<'a>(&'a mut self, frame: &'a mut Frame, src: &BufSrc) -> Result<&'a mut Vec<u8>, AmlError> {
        let v = match src {
            BufSrc::Local(i) => &mut frame.locals[*i],
            BufSrc::Arg(i) => &mut frame.args[*i],
            BufSrc::Named(p) => match self.ctx.ns.get_mut(p) {
                Some(AmlObject::Value(v)) => v,
                _ => return Err(AmlError::BadReturn),
            },
        };
        match v {
            Value::Buffer(b) => Ok(b),
            _ => Err(AmlError::BadReturn),
        }
    }

    fn read_buffer_field(&mut self, frame: &mut Frame, src: &BufSrc, off: u64, len: u64) -> Result<Value, AmlError> {
        let buf = self.buffer_bytes(frame, src)?;
        let end = off.checked_add(len).ok_or(AmlError::OutOfRegion)?;
        if end > buf.len() as u64 * 8 {
            return Err(AmlError::OutOfRegion);
        }
        let mut out = alloc::vec![0u8; usize::try_from(len.div_ceil(8)).map_err(|_| AmlError::OutOfRegion)?];
        copy_bits(buf, off, &mut out, 0, len);
        Ok(bits_value(out, len))
    }

    fn write_buffer_field(
        &mut self,
        frame: &mut Frame,
        src: &BufSrc,
        off: u64,
        len: u64,
        val: &Value,
    ) -> Result<(), AmlError> {
        let mut data = value_bytes(val);
        data.resize(data.len().max(usize::try_from(len.div_ceil(8)).unwrap_or(0)), 0);
        let buf = self.buffer_bytes(frame, src)?;
        let end = off.checked_add(len).ok_or(AmlError::OutOfRegion)?;
        if end > buf.len() as u64 * 8 {
            return Err(AmlError::OutOfRegion);
        }
        copy_bits(&data, 0, buf, off, len);
        Ok(())
    }

    fn store_target(&mut self, frame: &mut Frame, target: Target, val: Value) -> Result<(), AmlError> {
        match target {
            Target::Null => Ok(()),
            Target::Local(i) => {
                frame.locals[i] = val;
                Ok(())
            }
            Target::Arg(i) => {
                frame.args[i] = val;
                Ok(())
            }
            Target::Named(path) => match self.ctx.get(&path).cloned() {
                Some(AmlObject::Field(f)) => self.write_field(&f, &val),
                Some(AmlObject::BufferField {
                    src,
                    bit_offset,
                    bit_len,
                }) => self.write_buffer_field(frame, &src, bit_offset, bit_len, &val),
                Some(AmlObject::Alias(t)) if t != path => {
                    if self.depth >= MAX_CALL_DEPTH {
                        return Err(AmlError::DepthExceeded);
                    }
                    self.depth += 1;
                    let r = self.store_target(frame, Target::Named(t), val);
                    self.depth -= 1;
                    r
                }
                _ => {
                    self.ctx.insert(path, AmlObject::Value(val));
                    Ok(())
                }
            },
        }
    }

    /// The value of the name at `path`: a method is called, taking its
    /// arguments from `r`.
    fn read_named(&mut self, frame: &mut Frame, path: &str, r: &mut Reader<'_>) -> Result<Value, AmlError> {
        let Some(obj) = self.ctx.get(path).cloned() else {
            self.ctx.record_unresolved(path);
            return Ok(Value::Integer(0));
        };
        match obj {
            AmlObject::Value(v) => Ok(v),
            AmlObject::Alias(target) => {
                if target == path || self.depth >= MAX_CALL_DEPTH {
                    return Err(AmlError::DepthExceeded);
                }
                self.depth += 1;
                let v = self.read_named(frame, &target, r);
                self.depth -= 1;
                v
            }
            AmlObject::Field(f) => self.read_field(&f),
            AmlObject::BufferField {
                src,
                bit_offset,
                bit_len,
            } => self.read_buffer_field(frame, &src, bit_offset, bit_len),
            AmlObject::Method {
                arg_count, scope, body, ..
            } => {
                let mut call_args = Vec::with_capacity(usize::from(arg_count));
                for _ in 0..arg_count {
                    call_args.push(self.eval_term(frame, r)?);
                }
                self.call_method(scope, &body, &call_args)
            }
            AmlObject::Builtin(Builtin::Osi) => {
                let arg = self.eval_term(frame, r)?;
                let known = matches!(&arg, Value::String(s) if AmlContext::osi_supported(s));
                Ok(Value::Integer(if known { u64::MAX } else { 0 }))
            }
            _ => Ok(Value::Integer(0)),
        }
    }

    #[inline(never)]
    fn eval_buffer(&mut self, frame: &mut Frame, r: &mut Reader<'_>) -> Result<Value, AmlError> {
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

    #[inline(never)]
    fn eval_package(&mut self, frame: &mut Frame, r: &mut Reader<'_>, var: bool) -> Result<Value, AmlError> {
        let body = r.pkg_body()?;
        let mut pr = Reader::new(body);
        if var {
            let _ = self.eval_term(frame, &mut pr)?;
        } else {
            let _count = pr.u8()?;
        }
        let mut items = Vec::new();
        while pr.remaining() > 0 {
            if !var
                && let Some(b) = pr.peek()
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

    #[inline(never)]
    fn eval_if(&mut self, frame: &mut Frame, r: &mut Reader<'_>) -> Result<Value, AmlError> {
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

    #[inline(never)]
    fn eval_while(&mut self, frame: &mut Frame, r: &mut Reader<'_>) -> Result<Value, AmlError> {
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

    #[inline(never)]
    fn eval_binop(&mut self, frame: &mut Frame, r: &mut Reader<'_>, op: u8) -> Result<Value, AmlError> {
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
        self.store_target(frame, t, val.clone())?;
        Ok(val)
    }

    #[inline(never)]
    fn eval_named_or_call(&mut self, frame: &mut Frame, r: &mut Reader<'_>) -> Result<Value, AmlError> {
        let name = r.name_string()?;
        let resolved = self
            .ctx
            .lookup_path(&frame.scope, &name)
            .unwrap_or_else(|| name.resolve_in(&frame.scope));
        self.read_named(frame, &resolved, r)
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
                let name = r.name_string()?;
                let val = self.eval_term(frame, r)?;
                self.define_local(frame, name.resolve_in(&frame.scope), AmlObject::Value(val));
                Ok(Value::Integer(0))
            }
            0x11 => self.eval_buffer(frame, r),
            0x12 => self.eval_package(frame, r, false),
            0x13 => self.eval_package(frame, r, true),
            0x70 => {
                let v = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                self.store_target(frame, t, v.clone())?;
                Ok(v)
            }
            0x71 => {
                let _ = self.read_target(frame, r)?;
                Ok(Value::Integer(0))
            }
            0x72 | 0x74 | 0x77 | 0x79..=0x7f | 0x85 => self.eval_binop(frame, r, op),
            0x73 => {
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
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x75 | 0x76 => {
                let t = self.read_target(frame, r)?;
                let cur = self.load_target(frame, &t)?.as_int();
                let next = if op == 0x75 {
                    cur.wrapping_add(1)
                } else {
                    cur.wrapping_sub(1)
                };
                let val = Value::Integer(next);
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x78 => {
                let a = self.eval_term(frame, r)?.as_int();
                let b = self.eval_term(frame, r)?.as_int();
                let rem_t = self.read_target(frame, r)?;
                let quo_t = self.read_target(frame, r)?;
                let (q, rem) = a
                    .checked_div(b)
                    .map_or((0, 0), |quot| (quot, a.checked_rem(b).unwrap_or(0)));
                self.store_target(frame, rem_t, Value::Integer(rem))?;
                self.store_target(frame, quo_t, Value::Integer(q))?;
                Ok(Value::Integer(q))
            }
            0x80 => {
                let a = self.eval_term(frame, r)?.as_int();
                let t = self.read_target(frame, r)?;
                let val = Value::Integer(!a);
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x81 | 0x82 => {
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
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x83 => self.eval_term(frame, r),
            0x87 => {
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
                let obj = self.eval_term(frame, r)?;
                let idx = usize::try_from(self.eval_term(frame, r)?.as_int()).unwrap_or(usize::MAX);
                let t = self.read_target(frame, r)?;
                let val = match obj {
                    Value::Package(p) => p.get(idx).cloned().unwrap_or(Value::Integer(0)),
                    Value::Buffer(b) => Value::Integer(u64::from(b.get(idx).copied().unwrap_or(0))),
                    Value::String(s) => Value::Integer(u64::from(s.as_bytes().get(idx).copied().unwrap_or(0))),
                    _ => Value::Integer(0),
                };
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x8a..=0x8d | 0x8f => {
                // CreateDWord/Word/Byte/Bit/QWordField: SourceBuff Index Name.
                let src = self.read_target(frame, r)?;
                let index = self.eval_term(frame, r)?.as_int();
                let name = r.name_string()?;
                let (bit_offset, bit_len) = match op {
                    0x8a => (index.saturating_mul(8), 32),
                    0x8b => (index.saturating_mul(8), 16),
                    0x8c => (index.saturating_mul(8), 8),
                    0x8d => (index, 1),
                    _ => (index.saturating_mul(8), 64),
                };
                self.create_buffer_field(frame, src, name.resolve_in(&frame.scope), bit_offset, bit_len, op)?;
                Ok(Value::Integer(0))
            }
            0x90 | 0x91 | 0x93..=0x95 => {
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
                let v = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                let b = match v {
                    Value::Buffer(b) => b,
                    Value::String(s) => s.into_bytes(),
                    Value::Integer(i) => i.to_le_bytes().to_vec(),
                    _ => Vec::new(),
                };
                let val = Value::Buffer(b);
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x99 => {
                let v = self.eval_term(frame, r)?;
                let t = self.read_target(frame, r)?;
                let val = Value::Integer(v.as_int());
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0x9e => {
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
                self.store_target(frame, t, val.clone())?;
                Ok(val)
            }
            0xa0 => self.eval_if(frame, r),
            0xa1 => {
                let _ = r.pkg_body()?;
                Ok(Value::Integer(0))
            }
            0xa2 => self.eval_while(frame, r),
            0xa3 => Ok(Value::Integer(0)),
            0xa4 => {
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
                let _ = self.eval_term(frame, r)?;
                let _ = self.eval_term(frame, r)?;
                Ok(Value::Integer(0))
            }
            0x5b => self.eval_ext(frame, r),
            b if is_name_start(b) => {
                r.pos -= 1;
                self.eval_named_or_call(frame, r)
            }
            other => Err(AmlError::UnsupportedOpcode(u16::from(other))),
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_lines)]
    fn eval_ext(&mut self, frame: &mut Frame, r: &mut Reader<'_>) -> Result<Value, AmlError> {
        let ext = r.u8()?;
        match ext {
            0x12 => {
                let src = self.read_target(frame, r)?;
                let dst = self.read_target(frame, r)?;
                let exists = match &src {
                    Target::Named(p) => self.ctx.get(p).is_some(),
                    Target::Local(_) | Target::Arg(_) => true,
                    Target::Null => false,
                };
                if exists {
                    let v = self.load_target(frame, &src)?;
                    self.store_target(frame, dst, v)?;
                }
                Ok(Value::Integer(if exists { u64::MAX } else { 0 }))
            }
            0x13 => {
                // CreateField: SourceBuff BitIndex NumBits Name.
                let src = self.read_target(frame, r)?;
                let bit_offset = self.eval_term(frame, r)?.as_int();
                let bit_len = self.eval_term(frame, r)?.as_int();
                let name = r.name_string()?;
                self.create_buffer_field(frame, src, name.resolve_in(&frame.scope), bit_offset, bit_len, 0x13)?;
                Ok(Value::Integer(0))
            }
            0x01 => {
                // Mutex: Name SyncFlags.
                let name = r.name_string()?;
                let _ = r.u8()?;
                self.define_local(frame, name.resolve_in(&frame.scope), AmlObject::Mutex);
                Ok(Value::Integer(0))
            }
            0x02 | 0x24 | 0x26 => {
                // Event Name; Signal / Reset SuperName: no threads to wake.
                if ext == 0x02 {
                    let _ = r.name_string()?;
                } else {
                    let _ = self.read_target(frame, r)?;
                }
                Ok(Value::Integer(0))
            }
            0x25 => {
                // Wait: nothing signals, so it times out (nonzero).
                let _ = self.read_target(frame, r)?;
                let _ = self.eval_term(frame, r)?;
                Ok(Value::Integer(1))
            }
            0x28 | 0x29 => {
                // FromBCD / ToBCD.
                let v = self.eval_term(frame, r)?.as_int();
                let t = self.read_target(frame, r)?;
                let out = if ext == 0x28 { from_bcd(v) } else { to_bcd(v) };
                self.store_target(frame, t, Value::Integer(out))?;
                Ok(Value::Integer(out))
            }
            0x31 => Ok(Value::Integer(0)), // Debug
            0x32 => {
                // Fatal: Type Code Arg. Firmware asks the OS to stop.
                let _ = r.u8()?;
                let _ = r.u32()?;
                let _ = self.eval_term(frame, r)?;
                Err(AmlError::UnsupportedOpcode(0x5b32))
            }
            0x80 => {
                // OperationRegion: Name Space Offset Length. In a method the
                // offset is usually a variable, evaluated now.
                let name = r.name_string()?;
                let space = OpRegionSpace::from_byte(r.u8()?);
                let offset = self.eval_term(frame, r)?.as_int();
                let length = self.eval_term(frame, r)?.as_int();
                self.define_local(
                    frame,
                    name.resolve_in(&frame.scope),
                    AmlObject::OpRegion {
                        space,
                        offset,
                        length,
                        offset_expr: None,
                        length_expr: None,
                    },
                );
                Ok(Value::Integer(0))
            }
            0x81 => {
                // Field: Region Flags FieldList.
                let body = r.pkg_body()?;
                let mut fr = Reader::new(body);
                let region = fr.name_string()?;
                let flags = fr.u8()?;
                let rpath = region.resolve_in(&frame.scope);
                let rpath = self.ctx.lookup_path(&frame.scope, &region).unwrap_or(rpath);
                for (path, f) in parse_field_list(&frame.scope, &rpath, Reader::new(&fr.data[fr.pos..]), flags) {
                    self.define_local(frame, path, AmlObject::Field(f));
                }
                Ok(Value::Integer(0))
            }
            0x21 => {
                // Stall: at most 100 microseconds, by the spec.
                let us = self.eval_term(frame, r)?.as_int().min(100);
                self.spend_wait(us)?;
                self.host.stall_us(us);
                Ok(Value::Integer(0))
            }
            0x22 => {
                let ms = self.eval_term(frame, r)?.as_int().min(MAX_SLEEP_MS);
                self.spend_wait(ms * 1000)?;
                self.host.sleep_ms(ms);
                Ok(Value::Integer(0))
            }
            0x23 => {
                let _ = self.read_target(frame, r)?;
                let _ = r.u16()?;
                Ok(Value::Integer(0))
            }
            0x27 => {
                let _ = self.read_target(frame, r)?;
                Ok(Value::Integer(0))
            }
            0x30 => Ok(Value::Integer(2)),
            0x33 => Ok(Value::Integer(self.host.timer_100ns())),
            other => Err(AmlError::UnsupportedOpcode(0x5b00 | u16::from(other))),
        }
    }

    /// Defines the buffer field `path` over the bytes named by `src`, for
    /// the rest of this call.
    fn create_buffer_field(
        &mut self,
        frame: &mut Frame,
        src: Target,
        path: String,
        bit_offset: u64,
        bit_len: u64,
        op: u8,
    ) -> Result<(), AmlError> {
        let src = match src {
            Target::Local(i) => BufSrc::Local(i),
            Target::Arg(i) => BufSrc::Arg(i),
            Target::Named(p) => BufSrc::Named(p),
            Target::Null => return Err(AmlError::UnsupportedOpcode(u16::from(op))),
        };
        self.define_local(
            frame,
            path,
            AmlObject::BufferField {
                src,
                bit_offset,
                bit_len,
            },
        );
        Ok(())
    }

    fn load_target(&mut self, frame: &mut Frame, target: &Target) -> Result<Value, AmlError> {
        match target {
            Target::Null => Ok(Value::Integer(0)),
            Target::Local(i) => Ok(frame.locals[*i].clone()),
            Target::Arg(i) => Ok(frame.args[*i].clone()),
            Target::Named(path) => match self.ctx.get(path).cloned() {
                Some(AmlObject::Value(v)) => Ok(v),
                Some(AmlObject::Field(f)) => self.read_field(&f),
                Some(AmlObject::BufferField {
                    src,
                    bit_offset,
                    bit_len,
                }) => self.read_buffer_field(frame, &src, bit_offset, bit_len),
                _ => Ok(Value::Integer(0)),
            },
        }
    }
}

// A region's extent once its offset and length are worked out.
struct RegionInfo {
    space: OpRegionSpace,
    base: u64,
    len: u64,
    path: String,
}

impl RegionInfo {
    /// An access of `bits` at `byte_off` must lie inside the region.
    fn check(&self, byte_off: u64, bits: u8) -> Result<(), AmlError> {
        let end = byte_off.checked_add(u64::from(bits / 8)).ok_or(AmlError::OutOfRegion)?;
        if self.len != 0 && end > self.len {
            return Err(AmlError::OutOfRegion);
        }
        Ok(())
    }
}

fn from_bcd(v: u64) -> u64 {
    (0..16).fold(0, |acc, i| acc + ((v >> (i * 4)) & 0xf) * 10u64.pow(i))
}

fn to_bcd(mut v: u64) -> u64 {
    let mut out = 0;
    for i in 0..16 {
        out |= (v % 10) << (i * 4);
        v /= 10;
    }
    out
}

fn is_pci_root(hid: &str) -> bool {
    hid == "PNP0A03" || hid == "PNP0A08"
}

/// Copies `n` bits from bit `src_off` of `src` to bit `dst_off` of `dst`
/// (bit 0 is the low bit of byte 0). Bits past `src` read as zero.
fn copy_bits(src: &[u8], src_off: u64, dst: &mut [u8], dst_off: u64, n: u64) {
    for i in 0..n {
        let (s, d) = (src_off + i, dst_off + i);
        let bit = src.get((s / 8) as usize).is_some_and(|b| b >> (s % 8) & 1 != 0);
        if let Some(byte) = dst.get_mut((d / 8) as usize) {
            if bit {
                *byte |= 1 << (d % 8);
            } else {
                *byte &= !(1 << (d % 8));
            }
        }
    }
}

/// What a store writes, as bytes.
fn value_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Integer(n) => n.to_le_bytes().to_vec(),
        Value::Buffer(b) => b.clone(),
        Value::String(s) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    }
}

/// A field's bits as an AML value: an integer up to 64 bits, else a buffer.
fn bits_value(bytes: Vec<u8>, bit_len: u64) -> Value {
    if bit_len <= 64 {
        let mut le = [0u8; 8];
        le[..bytes.len().min(8)].copy_from_slice(&bytes[..bytes.len().min(8)]);
        Value::Integer(u64::from_le_bytes(le))
    } else {
        Value::Buffer(bytes)
    }
}
